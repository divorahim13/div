use std::path::{Path, PathBuf};
use std::process::Command;

/// Describes the native C/LLVM optimizing compiler invoked for `--release` builds.
#[derive(Debug, Clone)]
pub struct ReleaseCompilerInfo {
    pub kind: CompilerKind,
    pub path: PathBuf,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompilerKind {
    Clang,
    Gcc,
    Msvc,
}

impl CompilerKind {
    pub fn display_name(self) -> &'static str {
        match self {
            CompilerKind::Clang => "LLVM Clang",
            CompilerKind::Gcc => "GCC",
            CompilerKind::Msvc => "MSVC cl.exe",
        }
    }
}

/// Discovers LLVM Clang specifically (required for `--target=wasm32` WebAssembly & bare-metal codegen).
pub fn discover_clang_compiler() -> Result<ReleaseCompilerInfo, String> {
    if let Ok(explicit) = std::env::var("DIV_CLANG") {
        let p = PathBuf::from(explicit);
        if let Some(info) = probe_clang(&p) {
            return Ok(info);
        }
    }
    // On macOS, prefer full Homebrew LLVM (supports wasm32 + ELF64 bare-metal) over Apple Xcode clang.
    #[cfg(target_os = "macos")]
    {
        for candidate in [
            "/opt/homebrew/opt/llvm/bin/clang",
            "/usr/local/opt/llvm/bin/clang",
        ] {
            let p = Path::new(candidate);
            if p.exists() {
                if let Some(info) = probe_clang(p) {
                    return Ok(info);
                }
            }
        }
    }
    if let Some(info) = probe_clang(Path::new("clang")) {
        return Ok(info);
    }
    #[cfg(windows)]
    {
        for candidate in find_windows_clang_candidates() {
            if candidate.exists() {
                if let Some(info) = probe_clang(&candidate) {
                    return Ok(info);
                }
            }
        }
    }
    Err(
        "WebAssembly (`--for wasm`) requires LLVM `clang` (install LLVM, Homebrew `llvm`, or Visual Studio Clang component)"
            .to_string(),
    )
}

/// Discovers the best installed native optimizing compiler (LLVM Clang preferred for `-O3 -march=native` AVX2!).
pub fn discover_release_compiler() -> Result<ReleaseCompilerInfo, String> {
    if let Ok(info) = discover_clang_compiler() {
        return Ok(info);
    }

    // 3. Check `gcc` on PATH
    if let Ok(out) = Command::new("gcc").arg("--version").output() {
        if out.status.success() {
            let ver = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("gcc")
                .trim()
                .to_string();
            return Ok(ReleaseCompilerInfo {
                kind: CompilerKind::Gcc,
                path: PathBuf::from("gcc"),
                version: ver,
            });
        }
    }

    // 4. Fallback to MSVC `cl.exe` on Windows
    #[cfg(windows)]
    {
        for candidate in find_windows_msvc_candidates() {
            if candidate.exists() {
                return Ok(ReleaseCompilerInfo {
                    kind: CompilerKind::Msvc,
                    path: candidate,
                    version: "MSVC cl.exe".to_string(),
                });
            }
        }
    }

    Err(
        "no native optimizing compiler found for `--release` (install LLVM `clang`, `gcc`, or Visual Studio LLVM BuildTools)"
            .to_string(),
    )
}

fn probe_clang(path: &Path) -> Option<ReleaseCompilerInfo> {
    let out = Command::new(path).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let ver = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("clang")
        .trim()
        .to_string();
    Some(ReleaseCompilerInfo {
        kind: CompilerKind::Clang,
        path: path.to_path_buf(),
        version: ver,
    })
}

#[cfg(windows)]
fn find_windows_clang_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    // Standard LLVM installer
    out.push(PathBuf::from(r"C:\Program Files\LLVM\bin\clang.exe"));

    // Query `vswhere.exe` for any installed Visual Studio / BuildTools LLVM component
    let vswhere = PathBuf::from(
        r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe",
    );
    if vswhere.exists() {
        if let Ok(res) = Command::new(&vswhere)
            .args(["-all", "-products", "*", "-property", "installationPath"])
            .output()
        {
            if res.status.success() {
                for line in String::from_utf8_lossy(&res.stdout).lines() {
                    let base = PathBuf::from(line.trim());
                    out.push(base.join(r"VC\Tools\Llvm\x64\bin\clang.exe"));
                    out.push(base.join(r"VC\Tools\Llvm\bin\clang.exe"));
                }
            }
        }
    }
    out
}

#[cfg(windows)]
fn find_windows_msvc_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let vswhere = PathBuf::from(
        r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe",
    );
    if vswhere.exists() {
        if let Ok(res) = Command::new(&vswhere)
            .args(["-latest", "-products", "*", "-property", "installationPath"])
            .output()
        {
            if res.status.success() {
                let base = PathBuf::from(String::from_utf8_lossy(&res.stdout).trim());
                let msvc_root = base.join(r"VC\Tools\MSVC");
                if let Ok(entries) = std::fs::read_dir(&msvc_root) {
                    let mut vers: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path().join(r"bin\Hostx64\x64\cl.exe"))
                        .collect();
                    vers.sort();
                    vers.reverse();
                    out.extend(vers);
                }
            }
        }
    }
    out
}

/// Compiles freestanding zero-header C source into a peak-optimized native object file (`.obj`/`.o`)
/// using LLVM Clang `-O3 -march=native` (auto-vectorized AVX2/NEON SIMD + aggressive inlining!).
pub fn compile_c_to_object(c_path: &Path, obj_path: &Path) -> Result<ReleaseCompilerInfo, String> {
    let info = discover_release_compiler()?;
    let mut cmd = Command::new(&info.path);

    match info.kind {
        CompilerKind::Clang => {
            cmd.arg("-c")
                .arg("-O3")
                .arg("-march=native")
                .arg("-std=c11")
                // Match Rust/Cranelift strict IEEE-754 semantics and avoid 4-cycle FMA loop-carried
                // latency chains on scalar floating-point reductions (`total += p * factor`).
                .arg("-ffp-contract=off")
                .arg("-fno-builtin")
                .arg("-Wno-everything");
            #[cfg(windows)]
            {
                // Avoid MSVC CRT `__chkstk` probe on small/medium stack frames in CRT-free binaries
                cmd.arg("-mno-stack-arg-probe");
            }
            cmd.arg("-x")
                .arg("c")
                .arg(c_path)
                .arg("-o")
                .arg(obj_path);
        }
        CompilerKind::Gcc => {
            cmd.arg("-c")
                .arg("-O3")
                .arg("-march=native")
                .arg("-std=c11")
                .arg("-ffp-contract=off")
                .arg("-fno-builtin")
                .arg("-w")
                .arg(c_path)
                .arg("-o")
                .arg(obj_path);
        }
        CompilerKind::Msvc => {
            cmd.arg("/nologo")
                .arg("/c")
                .arg("/O2")
                .arg("/arch:AVX2")
                .arg("/GS-")
                .arg("/TC")
                .arg(format!("/Fo{}", obj_path.display()))
                .arg(c_path);
        }
    }

    let output = cmd
        .output()
        .map_err(|e| format!("failed to execute `{}`: {e}", info.path.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "{} optimization failed ({}):\n{}\n{}",
            info.kind.display_name(),
            output.status,
            stdout,
            stderr
        ));
    }

    Ok(info)
}

/// Compiles freestanding zero-header C11 source into a WebAssembly 32-bit object file (`.o`)
/// using LLVM Clang `--target=wasm32 -O3 -msimd128` (zero libc, zero WASI dependencies!).
pub fn compile_c_to_wasm_object(
    c_path: &Path,
    obj_path: &Path,
) -> Result<ReleaseCompilerInfo, String> {
    let info = discover_clang_compiler()?;
    let output = Command::new(&info.path)
        .arg("--target=wasm32")
        .arg("-c")
        .arg("-O3")
        .arg("-msimd128")
        .arg("-std=c11")
        .arg("-ffp-contract=off")
        .arg("-fno-builtin")
        .arg("-Wno-everything")
        .arg("-x")
        .arg("c")
        .arg(c_path)
        .arg("-o")
        .arg(obj_path)
        .output()
        .map_err(|e| format!("failed to execute `{}` for wasm32: {e}", info.path.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "LLVM Clang wasm32 compilation failed ({}):\n{}\n{}",
            output.status, stdout, stderr
        ));
    }

    Ok(info)
}

/// Compiles freestanding zero-header C11 source into a cross-target object file (`.o`/`.obj`)
/// for a specific LLVM target triple (e.g. `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`).
pub fn compile_c_to_target_object(
    c_path: &Path,
    obj_path: &Path,
    target_triple: &str,
) -> Result<ReleaseCompilerInfo, String> {
    let info = discover_clang_compiler()?;
    let mut cmd = Command::new(&info.path);
    cmd.arg(format!("--target={target_triple}"))
        .arg("-c")
        .arg("-O3")
        .arg("-std=c11")
        .arg("-ffp-contract=off")
        .arg("-fno-builtin")
        .arg("-Wno-everything");
    if target_triple.contains("windows") {
        cmd.arg("-mno-stack-arg-probe");
    } else {
        cmd.arg("-fPIC");
    }
    cmd.arg("-x")
        .arg("c")
        .arg(c_path)
        .arg("-o")
        .arg(obj_path);

    let output = cmd.output().map_err(|e| {
        format!(
            "failed to execute `{}` for target `{target_triple}`: {e}",
            info.path.display()
        )
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "LLVM Clang cross-compilation for `{target_triple}` failed ({}):\n{}\n{}",
            output.status, stdout, stderr
        ));
    }

    Ok(info)
}

/// Compiles pure `no_std` freestanding zero-header C11 source into a bare-metal object file (`.o`/`.obj`)
/// with `-ffreestanding -fno-builtin -fno-stack-protector` (+ `-mno-red-zone` on x86_64 non-Windows).
/// Produces ZERO `libc` and ZERO `div_rt_*` runtime dependencies — suitable for OS kernels & drivers!
pub fn compile_c_to_freestanding_object(
    c_path: &Path,
    obj_path: &Path,
    target_triple: &str,
) -> Result<ReleaseCompilerInfo, String> {
    let info = discover_clang_compiler()?;
    let mut cmd = Command::new(&info.path);
    cmd.arg(format!("--target={target_triple}"))
        .arg("-c")
        .arg("-O3")
        .arg("-std=c11")
        .arg("-ffreestanding")
        .arg("-fno-builtin")
        .arg("-fno-stack-protector")
        .arg("-ffp-contract=off")
        .arg("-Wno-everything");
    if target_triple.contains("windows") {
        cmd.arg("-mno-stack-arg-probe");
    } else if target_triple.starts_with("x86_64") {
        // Essential for x86_64 OS kernels / interrupt handlers so the CPU never clobbers the red zone!
        cmd.arg("-mno-red-zone");
    }
    cmd.arg("-x")
        .arg("c")
        .arg(c_path)
        .arg("-o")
        .arg(obj_path);

    let output = cmd.output().map_err(|e| {
        format!(
            "failed to execute `{}` for freestanding `{target_triple}`: {e}",
            info.path.display()
        )
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "LLVM Clang freestanding compilation for `{target_triple}` failed ({}):\n{}\n{}",
            output.status, stdout, stderr
        ));
    }

    Ok(info)
}
