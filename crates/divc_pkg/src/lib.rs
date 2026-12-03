pub mod lockfile;
pub mod manifest;
pub mod sha256;

use lockfile::{DivLockfile, LockedPackage};
use manifest::{validate_package_name, DepSpec, DivManifest};
use sha256::hash_package_dir;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A single resolved external package node in the transitive dependency graph.
#[derive(Debug, Clone)]
pub struct ResolvedPackage {
    pub name: String,
    pub version: String,
    pub source: String,
    pub root_dir: PathBuf,
    pub sha256: String,
    pub dependencies: Vec<String>,
}

/// Complete resolved package graph rooted at a DIV project (`div.toml`).
#[derive(Debug, Clone)]
pub struct ResolvedGraph {
    pub root_manifest: DivManifest,
    pub root_dir: PathBuf,
    pub packages: BTreeMap<String, ResolvedPackage>,
}

impl ResolvedGraph {
    /// Generates a deterministic `div.lock` from the resolved dependency graph.
    pub fn to_lockfile(&self) -> DivLockfile {
        let packages = self
            .packages
            .values()
            .map(|p| LockedPackage {
                name: p.name.clone(),
                version: p.version.clone(),
                source: p.source.clone(),
                sha256: p.sha256.clone(),
                dependencies: p.dependencies.clone(),
            })
            .collect();
        DivLockfile {
            lock_version: 1,
            packages,
        }
    }

    /// Formats a clean human-readable ASCII dependency tree (for `div pkg tree`).
    pub fn format_tree(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{} v{} ({})",
            self.root_manifest.package.name,
            self.root_manifest.package.version,
            self.root_dir.display()
        );
        let direct: Vec<&String> = self.root_manifest.dependencies.keys().collect();
        if direct.is_empty() {
            let _ = writeln!(out, "  (no external dependencies)");
            return out;
        }
        for (idx, dep_name) in direct.iter().enumerate() {
            let is_last = idx + 1 == direct.len();
            self.write_tree_node(&mut out, dep_name, "", is_last);
        }
        out
    }

    fn write_tree_node(&self, out: &mut String, name: &str, prefix: &str, is_last: bool) {
        let branch = if is_last { "+-- " } else { "|-- " };
        if let Some(pkg) = self.packages.get(name) {
            let short_hash = &pkg.sha256[..12.min(pkg.sha256.len())];
            let _ = writeln!(
                out,
                "{prefix}{branch}{} v{} [{}] (sha256:{short_hash})",
                pkg.name, pkg.version, pkg.source
            );
            let child_prefix = format!("{prefix}{}", if is_last { "    " } else { "|   " });
            for (i, child) in pkg.dependencies.iter().enumerate() {
                let child_last = i + 1 == pkg.dependencies.len();
                self.write_tree_node(out, child, &child_prefix, child_last);
            }
        } else {
            let _ = writeln!(out, "{prefix}{branch}{name} (unresolved)");
        }
    }
}

/// Resolves all direct and transitive dependencies declared in `<project_root>/div.toml`,
/// detecting cycles (`E_PKG_CYCLE`) and diamond path/version conflicts cleanly.
pub fn resolve_project(project_root: &Path) -> Result<ResolvedGraph, String> {
    let manifest_path = project_root.join("div.toml");
    let root_manifest = DivManifest::load(&manifest_path)?;
    let canon_root = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());

    let mut packages: BTreeMap<String, ResolvedPackage> = BTreeMap::new();
    let mut stack: Vec<String> = vec![root_manifest.package.name.clone()];

    for (dep_name, spec) in &root_manifest.dependencies {
        resolve_dep_recursive(
            &canon_root,
            &canon_root,
            dep_name,
            spec,
            &mut stack,
            &mut packages,
        )?;
    }

    Ok(ResolvedGraph {
        root_manifest,
        root_dir: canon_root,
        packages,
    })
}

/// Lightweight map `package_name -> canonical_root_dir` used by `divc_modules` during `import` resolution!
/// Returns empty map if `div.toml` does not exist or has no `[dependencies]`.
pub fn resolve_package_roots(project_root: &Path) -> Result<HashMap<String, PathBuf>, String> {
    let manifest_path = project_root.join("div.toml");
    if !manifest_path.is_file() {
        return Ok(HashMap::new());
    }
    let manifest = DivManifest::load(&manifest_path)?;
    if manifest.dependencies.is_empty() {
        return Ok(HashMap::new());
    }
    let graph = resolve_project(project_root)?;
    let mut map = HashMap::with_capacity(graph.packages.len());
    for (name, pkg) in graph.packages {
        map.insert(name, pkg.root_dir);
    }
    Ok(map)
}

/// Resolves the project and writes deterministic `<project_root>/div.lock`.
pub fn sync_lockfile(project_root: &Path) -> Result<(ResolvedGraph, PathBuf), String> {
    let graph = resolve_project(project_root)?;
    let lock_path = project_root.join("div.lock");
    graph.to_lockfile().save(&lock_path)?;
    Ok((graph, lock_path))
}

/// Re-hashes every locked dependency on disk and verifies exact SHA-256 + version parity against `div.lock`.
pub fn verify_lockfile(project_root: &Path) -> Result<Vec<String>, String> {
    let lock_path = project_root.join("div.lock");
    if !lock_path.is_file() {
        return Err(format!(
            "missing `{}` — run `div pkg install` to generate a deterministic lockfile",
            lock_path.display()
        ));
    }
    let lock = DivLockfile::load(&lock_path)?;
    let graph = resolve_project(project_root)?;

    let mut errors = Vec::new();
    let mut verified = Vec::new();

    // Check every package in current graph matches locked version & SHA-256
    for (name, pkg) in &graph.packages {
        match lock.packages.iter().find(|lp| lp.name == *name) {
            None => errors.push(format!(
                "package `{name}` v{} is in div.toml graph but missing from div.lock (run `div pkg install`)",
                pkg.version
            )),
            Some(lp) => {
                if lp.version != pkg.version {
                    errors.push(format!(
                        "version drift for `{name}`: div.lock has `{}`, disk has `{}`",
                        lp.version, pkg.version
                    ));
                } else if lp.sha256 != pkg.sha256 {
                    errors.push(format!(
                        "SHA-256 MISMATCH for `{name}` v{}!\n  locked : {}\n  actual : {}",
                        pkg.version, lp.sha256, pkg.sha256
                    ));
                } else {
                    verified.push(format!("{name} v{} ({})", pkg.version, &pkg.sha256[..12]));
                }
            }
        }
    }

    // Also catch stale entries in div.lock no longer in div.toml
    for lp in &lock.packages {
        if !graph.packages.contains_key(&lp.name) {
            errors.push(format!(
                "stale package `{}` in div.lock is no longer declared in div.toml (run `div pkg install`)",
                lp.name
            ));
        }
    }

    if !errors.is_empty() {
        return Err(format!(
            "lockfile verification FAILED ({} issue(s)):\n- {}",
            errors.len(),
            errors.join("\n- ")
        ));
    }

    Ok(verified)
}

/// Adds a dependency to `div.toml`, validates resolution, and updates `div.lock`.
pub fn add_dependency(
    project_root: &Path,
    name: &str,
    spec: DepSpec,
) -> Result<(ResolvedGraph, PathBuf), String> {
    validate_package_name(name)?;
    let manifest_path = project_root.join("div.toml");
    let mut manifest = DivManifest::load(&manifest_path)?;
    let prev = manifest.dependencies.insert(name.to_string(), spec);
    manifest.save(&manifest_path)?;

    match sync_lockfile(project_root) {
        Ok(res) => Ok(res),
        Err(err) => {
            // Roll back `div.toml` cleanly if dependency resolution fails!
            if let Some(old) = prev {
                manifest.dependencies.insert(name.to_string(), old);
            } else {
                manifest.dependencies.remove(name);
            }
            let _ = manifest.save(&manifest_path);
            Err(err)
        }
    }
}

/// Removes a dependency from `div.toml` and regenerates `div.lock`.
pub fn remove_dependency(
    project_root: &Path,
    name: &str,
) -> Result<(ResolvedGraph, PathBuf), String> {
    let manifest_path = project_root.join("div.toml");
    let mut manifest = DivManifest::load(&manifest_path)?;
    if manifest.dependencies.remove(name).is_none() {
        return Err(format!("dependency `{name}` is not declared in div.toml"));
    }
    manifest.save(&manifest_path)?;
    sync_lockfile(project_root)
}

fn resolve_dep_recursive(
    workspace_root: &Path,
    declaring_dir: &Path,
    dep_name: &str,
    spec: &DepSpec,
    stack: &mut Vec<String>,
    packages: &mut BTreeMap<String, ResolvedPackage>,
) -> Result<(), String> {
    if let Some(pos) = stack.iter().position(|n| n == dep_name) {
        let mut cycle: Vec<String> = stack[pos..].to_vec();
        cycle.push(dep_name.to_string());
        return Err(format!(
            "E_PKG_CYCLE: circular package dependency detected: {}",
            cycle.join(" -> ")
        ));
    }

    let (dep_root, source_label, expected_version) =
        locate_dep_dir(workspace_root, declaring_dir, dep_name, spec)?;
    let canon_dep = fs::canonicalize(&dep_root).unwrap_or(dep_root);

    let dep_manifest_path = canon_dep.join("div.toml");
    let dep_manifest = DivManifest::load(&dep_manifest_path).map_err(|e| {
        format!(
            "dependency `{dep_name}` at `{}` is missing a valid `div.toml`: {e}",
            canon_dep.display()
        )
    })?;

    if dep_manifest.package.name != dep_name {
        return Err(format!(
            "package name mismatch: `div.toml` declared dependency `{dep_name}`, but `{}` defines `[package] name = \"{}\"`",
            dep_manifest_path.display(),
            dep_manifest.package.name
        ));
    }

    if let Some(req_ver) = expected_version {
        if dep_manifest.package.version != req_ver {
            return Err(format!(
                "version mismatch for `{dep_name}`: requested `{req_ver}`, but `{}` has version `{}`",
                dep_manifest_path.display(),
                dep_manifest.package.version
            ));
        }
    }

    // Diamond deduplication & conflict detection
    if let Some(existing) = packages.get(dep_name) {
        if existing.root_dir != canon_dep || existing.version != dep_manifest.package.version {
            return Err(format!(
                "dependency conflict for `{dep_name}`: already resolved to v{} (`{}`), conflicting with v{} (`{}`)",
                existing.version,
                existing.root_dir.display(),
                dep_manifest.package.version,
                canon_dep.display()
            ));
        }
        return Ok(());
    }

    let digest = hash_package_dir(&canon_dep)?;
    let child_deps: Vec<String> = dep_manifest.dependencies.keys().cloned().collect();

    stack.push(dep_name.to_string());
    for (child_name, child_spec) in &dep_manifest.dependencies {
        resolve_dep_recursive(
            workspace_root,
            &canon_dep,
            child_name,
            child_spec,
            stack,
            packages,
        )?;
    }
    stack.pop();

    packages.insert(
        dep_name.to_string(),
        ResolvedPackage {
            name: dep_name.to_string(),
            version: dep_manifest.package.version,
            source: source_label,
            root_dir: canon_dep,
            sha256: digest,
            dependencies: child_deps,
        },
    );

    Ok(())
}

fn locate_dep_dir(
    workspace_root: &Path,
    declaring_dir: &Path,
    dep_name: &str,
    spec: &DepSpec,
) -> Result<(PathBuf, String, Option<String>), String> {
    match spec {
        DepSpec::Path { path, version } => {
            let joined = declaring_dir.join(path);
            if !joined.is_dir() {
                return Err(format!(
                    "path dependency `{dep_name}` not found at `{}`",
                    joined.display()
                ));
            }
            let norm = path.replace('\\', "/");
            Ok((joined, format!("path:{norm}"), version.clone()))
        }
        DepSpec::Registry { version } => {
            let mut search_roots = Vec::new();
            if let Ok(env_reg) = env::var("DIV_REGISTRY") {
                if !env_reg.trim().is_empty() {
                    search_roots.push(PathBuf::from(env_reg));
                }
            }
            search_roots.push(workspace_root.join(".div").join("registry"));
            if let Ok(home) = env::var("USERPROFILE").or_else(|_| env::var("HOME")) {
                search_roots.push(PathBuf::from(home).join(".div").join("registry"));
            }

            for root in &search_roots {
                let candidate = root.join(dep_name).join(version);
                if candidate.is_dir() {
                    return Ok((
                        candidate,
                        format!("registry:{dep_name}@{version}"),
                        Some(version.clone()),
                    ));
                }
            }
            let searched: Vec<String> = search_roots
                .iter()
                .map(|r| r.display().to_string())
                .collect();
            Err(format!(
                "registry package `{dep_name}` v{version} not found (searched: {}; set `DIV_REGISTRY` or use `{{ path = \"...\" }}`)",
                searched.join(", ")
            ))
        }
        DepSpec::Git {
            git,
            rev,
            tag,
            branch,
        } => {
            let cache_dir = workspace_root
                .join(".div")
                .join("cache")
                .join("git")
                .join(dep_name);
            if !cache_dir.is_dir() {
                if let Some(parent) = cache_dir.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("failed to create git cache dir: {e}"))?;
                }
                let mut cmd = Command::new("git");
                cmd.arg("clone").arg("--depth").arg("1");
                if let Some(b) = branch.as_ref().or(tag.as_ref()) {
                    cmd.arg("--branch").arg(b);
                }
                cmd.arg(git).arg(&cache_dir);
                let out = cmd
                    .output()
                    .map_err(|e| format!("failed to invoke `git` for `{dep_name}`: {e}"))?;
                if !out.status.success() {
                    return Err(format!(
                        "git clone failed for `{dep_name}` ({git}):\n{}",
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
            }
            if let Some(r) = rev {
                let out = Command::new("git")
                    .current_dir(&cache_dir)
                    .args(["checkout", r])
                    .output()
                    .map_err(|e| format!("failed to run `git checkout {r}`: {e}"))?;
                if !out.status.success() {
                    return Err(format!(
                        "git checkout `{r}` failed for `{dep_name}`:\n{}",
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
            }
            let ref_label = rev
                .as_deref()
                .or(tag.as_deref())
                .or(branch.as_deref())
                .unwrap_or("HEAD");
            Ok((cache_dir, format!("git:{git}#{ref_label}"), None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("div_pkg_test_{tag}_{}_{unique}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn manifest_roundtrip_and_validation() {
        let toml = r#"
[package]
name = "invoice_app"
version = "0.2.1"
edition = "2026"
license = "MIT"

[dependencies]
mathkit = { path = "../mathkit", version = "0.1.0" }
logger = "1.2.3"
"#;
        let m = DivManifest::parse(toml).unwrap();
        assert_eq!(m.package.name, "invoice_app");
        assert_eq!(m.package.version, "0.2.1");
        assert_eq!(m.dependencies.len(), 2);

        let re = DivManifest::parse(&m.to_toml()).unwrap();
        assert_eq!(m, re);

        // Reject reserved name `std` and invalid SemVer
        assert!(validate_package_name("std").is_err());
        assert!(validate_package_name("123bad").is_err());
        assert!(manifest::validate_semver("1.2").is_err());
    }

    #[test]
    fn transitive_resolution_lockfile_verify_and_tamper_detection() {
        let root = make_temp_dir("graph");
        let math_dir = root.join("mathkit");
        let bill_dir = root.join("billing");
        let app_dir = root.join("app");
        fs::create_dir_all(math_dir.join("src")).unwrap();
        fs::create_dir_all(bill_dir.join("src")).unwrap();
        fs::create_dir_all(app_dir.join("src")).unwrap();

        fs::write(
            math_dir.join("div.toml"),
            "[package]\nname = \"mathkit\"\nversion = \"0.1.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n",
        )
        .unwrap();
        fs::write(
            math_dir.join("src/lib.div"),
            "pub fn add(a: i64, b: i64) -> i64 { return a + b }\n",
        )
        .unwrap();

        fs::write(
            bill_dir.join("div.toml"),
            "[package]\nname = \"billing\"\nversion = \"0.2.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n\n[dependencies]\nmathkit = { path = \"../mathkit\" }\n",
        )
        .unwrap();
        fs::write(
            bill_dir.join("src/lib.div"),
            "import mathkit\npub fn total(a: i64, b: i64) -> i64 { return mathkit.add(a, b) }\n",
        )
        .unwrap();

        fs::write(
            app_dir.join("div.toml"),
            "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n",
        )
        .unwrap();
        fs::write(app_dir.join("src/main.div"), "fn main() {}\n").unwrap();

        // Add `billing` dynamically via API -> resolves transitive `mathkit` too!
        let (graph, lock_path) = add_dependency(
            &app_dir,
            "billing",
            DepSpec::Path {
                path: "../billing".to_string(),
                version: Some("0.2.0".to_string()),
            },
        )
        .unwrap();
        assert!(lock_path.is_file());
        assert_eq!(graph.packages.len(), 2);
        assert!(graph.packages.contains_key("billing"));
        assert!(graph.packages.contains_key("mathkit"));

        // Lockfile verification MUST pass cleanly!
        let verified = verify_lockfile(&app_dir).unwrap();
        assert_eq!(verified.len(), 2);

        // Tamper with `mathkit/src/lib.div` -> verify_lockfile MUST catch SHA-256 mismatch!
        fs::write(
            math_dir.join("src/lib.div"),
            "pub fn add(a: i64, b: i64) -> i64 { return a + b + 999 }\n",
        )
        .unwrap();
        let err = verify_lockfile(&app_dir).unwrap_err();
        assert!(err.contains("SHA-256 MISMATCH"), "got: {err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_circular_package_dependency_and_local_registry() {
        let root = make_temp_dir("cycle_reg");
        let a_dir = root.join("pkg_a");
        let b_dir = root.join("pkg_b");
        fs::create_dir_all(&a_dir).unwrap();
        fs::create_dir_all(&b_dir).unwrap();

        fs::write(
            a_dir.join("div.toml"),
            "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\n\n[dependencies]\npkg_b = { path = \"../pkg_b\" }\n",
        )
        .unwrap();
        fs::write(
            b_dir.join("div.toml"),
            "[package]\nname = \"pkg_b\"\nversion = \"0.1.0\"\n\n[dependencies]\npkg_a = { path = \"../pkg_a\" }\n",
        )
        .unwrap();

        let err = resolve_project(&a_dir).unwrap_err();
        assert!(err.contains("E_PKG_CYCLE"), "got: {err}");

        // Also test local `.div/registry/<name>/<version>` resolution!
        let reg_app = root.join("reg_app");
        let reg_pkg = reg_app.join(".div/registry/fastutil/0.3.0");
        fs::create_dir_all(reg_pkg.join("src")).unwrap();
        fs::write(
            reg_pkg.join("div.toml"),
            "[package]\nname = \"fastutil\"\nversion = \"0.3.0\"\n",
        )
        .unwrap();
        fs::write(reg_pkg.join("src/lib.div"), "pub fn id(x: i64) -> i64 { return x }\n").unwrap();
        fs::write(
            reg_app.join("div.toml"),
            "[package]\nname = \"reg_app\"\nversion = \"0.1.0\"\n\n[dependencies]\nfastutil = \"0.3.0\"\n",
        )
        .unwrap();

        let graph = resolve_project(&reg_app).unwrap();
        assert_eq!(graph.packages.len(), 1);
        assert_eq!(graph.packages["fastutil"].source, "registry:fastutil@0.3.0");

        let _ = fs::remove_dir_all(&root);
    }
}
