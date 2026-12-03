use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

/// Parsed representation of `div.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DivManifest {
    pub package: PackageMeta,
    pub dependencies: BTreeMap<String, DepSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageMeta {
    pub name: String,
    pub version: String,
    pub edition: String,
    pub license: String,
    pub description: Option<String>,
}

/// Source specification for an external DIV package dependency in `[dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepSpec {
    /// Local path dependency: `mathkit = { path = "../mathkit" }`
    Path {
        path: String,
        version: Option<String>,
    },
    /// Local/offline registry version dependency: `mathkit = "0.1.0"`
    Registry { version: String },
    /// Git repository dependency: `mathkit = { git = "https://...", rev = "...", tag = "...", branch = "..." }`
    Git {
        git: String,
        rev: Option<String>,
        tag: Option<String>,
        branch: Option<String>,
    },
}

impl DivManifest {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read `{}`: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = self.to_toml();
        fs::write(path, text)
            .map_err(|e| format!("failed to write `{}`: {e}", path.display()))
    }

    /// Parses a clean subset of TOML tailored for `div.toml` (zero external crates!).
    pub fn parse(src: &str) -> Result<Self, String> {
        let mut section = String::new();
        let mut name = String::new();
        let mut version = "0.1.0".to_string();
        let mut edition = "2026".to_string();
        let mut license = "MIT".to_string();
        let mut description: Option<String> = None;
        let mut dependencies = BTreeMap::new();

        for (line_no, raw_line) in src.lines().enumerate() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_string();
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(format!(
                    "div.toml:{}: expected `key = value`, got `{line}`",
                    line_no + 1
                ));
            };
            let key = raw_key.trim();
            let val = raw_val.trim();

            match section.as_str() {
                "package" => match key {
                    "name" => name = parse_toml_string(val, line_no + 1)?,
                    "version" => version = parse_toml_string(val, line_no + 1)?,
                    "edition" => edition = parse_toml_string(val, line_no + 1)?,
                    "license" => license = parse_toml_string(val, line_no + 1)?,
                    "description" => description = Some(parse_toml_string(val, line_no + 1)?),
                    _ => {}
                },
                "dependencies" => {
                    validate_package_name(key)?;
                    let spec = parse_dep_spec(val, line_no + 1)?;
                    dependencies.insert(key.to_string(), spec);
                }
                _ => {}
            }
        }

        if name.is_empty() {
            return Err("div.toml: missing `[package] name = \"...\"`".to_string());
        }
        validate_package_name(&name)?;
        validate_semver(&version)?;

        Ok(DivManifest {
            package: PackageMeta {
                name,
                version,
                edition,
                license,
                description,
            },
            dependencies,
        })
    }

    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "[package]");
        let _ = writeln!(out, "name = \"{}\"", escape_toml(&self.package.name));
        let _ = writeln!(out, "version = \"{}\"", escape_toml(&self.package.version));
        let _ = writeln!(out, "edition = \"{}\"", escape_toml(&self.package.edition));
        let _ = writeln!(out, "license = \"{}\"", escape_toml(&self.package.license));
        if let Some(desc) = &self.package.description {
            let _ = writeln!(out, "description = \"{}\"", escape_toml(desc));
        }

        if !self.dependencies.is_empty() {
            out.push('\n');
            let _ = writeln!(out, "[dependencies]");
            for (dep_name, spec) in &self.dependencies {
                match spec {
                    DepSpec::Registry { version } => {
                        let _ = writeln!(out, "{dep_name} = \"{}\"", escape_toml(version));
                    }
                    DepSpec::Path { path, version } => {
                        if let Some(ver) = version {
                            let _ = writeln!(
                                out,
                                "{dep_name} = {{ path = \"{}\", version = \"{}\" }}",
                                escape_toml(path),
                                escape_toml(ver)
                            );
                        } else {
                            let _ = writeln!(
                                out,
                                "{dep_name} = {{ path = \"{}\" }}",
                                escape_toml(path)
                            );
                        }
                    }
                    DepSpec::Git {
                        git,
                        rev,
                        tag,
                        branch,
                    } => {
                        let mut parts = vec![format!("git = \"{}\"", escape_toml(git))];
                        if let Some(r) = rev {
                            parts.push(format!("rev = \"{}\"", escape_toml(r)));
                        }
                        if let Some(t) = tag {
                            parts.push(format!("tag = \"{}\"", escape_toml(t)));
                        }
                        if let Some(b) = branch {
                            parts.push(format!("branch = \"{}\"", escape_toml(b)));
                        }
                        let _ = writeln!(out, "{dep_name} = {{ {} }}", parts.join(", "));
                    }
                }
            }
        }

        out
    }
}

pub fn validate_package_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err("package name cannot be empty".to_string());
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(format!(
            "invalid package name `{name}`: must start with an ASCII letter or `_`"
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!(
            "invalid package name `{name}`: only ASCII letters, digits, `_`, and `-` are allowed"
        ));
    }
    if name == "std" {
        return Err("package name `std` is reserved by the DIV standard library".to_string());
    }
    Ok(())
}

pub fn validate_semver(ver: &str) -> Result<(), String> {
    let core = ver.split('-').next().unwrap_or(ver);
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 || !parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
        return Err(format!(
            "invalid SemVer version `{ver}` (expected `MAJOR.MINOR.PATCH`, e.g. `0.1.0`)"
        ));
    }
    Ok(())
}

fn parse_dep_spec(val: &str, line_no: usize) -> Result<DepSpec, String> {
    if val.starts_with('"') {
        let ver = parse_toml_string(val, line_no)?;
        validate_semver(&ver)?;
        return Ok(DepSpec::Registry { version: ver });
    }
    if val.starts_with('{') && val.ends_with('}') {
        let inner = &val[1..val.len() - 1];
        let mut fields = BTreeMap::new();
        for pair in split_inline_table(inner) {
            let trimmed = pair.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else {
                return Err(format!(
                    "div.toml:{line_no}: expected `k = \"v\"` inside inline table, got `{trimmed}`"
                ));
            };
            fields.insert(k.trim().to_string(), parse_toml_string(v.trim(), line_no)?);
        }

        if let Some(path) = fields.remove("path") {
            let version = fields.remove("version");
            if let Some(ref v) = version {
                validate_semver(v)?;
            }
            return Ok(DepSpec::Path { path, version });
        }
        if let Some(git) = fields.remove("git") {
            let rev = fields.remove("rev");
            let tag = fields.remove("tag");
            let branch = fields.remove("branch");
            return Ok(DepSpec::Git {
                git,
                rev,
                tag,
                branch,
            });
        }
        if let Some(version) = fields.remove("version") {
            validate_semver(&version)?;
            return Ok(DepSpec::Registry { version });
        }
        return Err(format!(
            "div.toml:{line_no}: dependency table must contain `path`, `git`, or `version`"
        ));
    }
    Err(format!(
        "div.toml:{line_no}: invalid dependency specification `{val}`"
    ))
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
        } else if ch == '"' {
            in_str = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn split_inline_table(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
        } else if ch == '"' {
            in_str = true;
        } else if ch == ',' {
            parts.push(&s[start..idx]);
            start = idx + 1;
        }
    }
    parts.push(&s[start..]);
    parts
}

pub(crate) fn parse_toml_string(val: &str, line_no: usize) -> Result<String, String> {
    let v = val.trim();
    if !(v.starts_with('"') && v.ends_with('"') && v.len() >= 2) {
        return Err(format!(
            "line {line_no}: expected quoted string, got `{v}`"
        ));
    }
    let inner = &v[1..v.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

pub(crate) fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}
