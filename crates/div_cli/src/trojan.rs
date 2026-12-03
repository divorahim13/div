use divc_codegen_cranelift::ExportedFn;
use divc_parser::ast::ParamMode;
use divc_sema::types::Type;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Supported native compilation & linking targets for DIV's cross-platform driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPlatform {
    WindowsX64,
    LinuxX64,
    LinuxArm64,
    MacOsX64,
    MacOsArm64,
    BareX64,
    BareArm64,
}

impl TargetPlatform {
    pub fn host() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::WindowsX64
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            Self::LinuxArm64
        }
        #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
        {
            Self::LinuxX64
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Self::MacOsArm64
        }
        #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
        {
            Self::MacOsX64
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.to_ascii_lowercase().as_str() {
            "windows-x64" | "win64" | "windows" | "x86_64-pc-windows-msvc" => Ok(Self::WindowsX64),
            "linux-x64" | "linux" | "x86_64-unknown-linux-gnu" => Ok(Self::LinuxX64),
            "linux-arm64" | "aarch64-unknown-linux-gnu" => Ok(Self::LinuxArm64),
            "macos-x64" | "x86_64-apple-darwin" => Ok(Self::MacOsX64),
            "macos-arm64" | "macos" | "darwin-arm64" | "aarch64-apple-darwin" => {
                Ok(Self::MacOsArm64)
            }
            "x86_64-none" | "x64-none" | "x86_64-unknown-none" | "x86_64-unknown-none-elf" => {
                Ok(Self::BareX64)
            }
            "aarch64-none"
            | "arm64-none"
            | "aarch64-unknown-none"
            | "aarch64-unknown-none-elf" => Ok(Self::BareArm64),
            other => Err(format!(
                "unsupported `--target {other}` (supported: `windows-x64`, `linux-x64`, `linux-arm64`, `macos-x64`, `macos-arm64`, `x86_64-none`, `aarch64-none`)"
            )),
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::WindowsX64 => "windows-x64",
            Self::LinuxX64 => "linux-x64",
            Self::LinuxArm64 => "linux-arm64",
            Self::MacOsX64 => "macos-x64",
            Self::MacOsArm64 => "macos-arm64",
            Self::BareX64 => "x86_64-none",
            Self::BareArm64 => "aarch64-none",
        }
    }

    pub fn llvm_triple(self) -> &'static str {
        match self {
            Self::WindowsX64 => "x86_64-pc-windows-msvc",
            Self::LinuxX64 => "x86_64-unknown-linux-gnu",
            Self::LinuxArm64 => "aarch64-unknown-linux-gnu",
            Self::MacOsX64 => "x86_64-apple-darwin",
            Self::MacOsArm64 => "aarch64-apple-darwin",
            Self::BareX64 => "x86_64-unknown-none-elf",
            Self::BareArm64 => "aarch64-unknown-none-elf",
        }
    }

    pub fn is_windows(self) -> bool {
        matches!(self, Self::WindowsX64)
    }

    pub fn is_linux(self) -> bool {
        matches!(self, Self::LinuxX64 | Self::LinuxArm64)
    }

    pub fn is_macos(self) -> bool {
        matches!(self, Self::MacOsX64 | Self::MacOsArm64)
    }

    pub fn is_bare_metal(self) -> bool {
        matches!(self, Self::BareX64 | Self::BareArm64)
    }

    pub fn exe_filename(self, stem: &str) -> String {
        if self.is_windows() {
            format!("{stem}.exe")
        } else {
            stem.to_string()
        }
    }

    pub fn shared_lib_filename(self, stem: &str) -> String {
        if self.is_windows() {
            format!("{stem}.dll")
        } else if self.is_macos() {
            format!("{stem}.dylib")
        } else {
            format!("{stem}.so")
        }
    }

    pub fn obj_ext(self) -> &'static str {
        if self.is_windows() { "obj" } else { "o" }
    }

    pub fn runtime_lib_filename(self) -> &'static str {
        if self.is_windows() {
            "div_rt.dll"
        } else if self.is_macos() {
            "libdiv_rt.dylib"
        } else {
            "libdiv_rt.so"
        }
    }
}

/// Cross-platform shared library linker (`--for python|c`):
/// - Windows COFF: `rust-lld -flavor link /DLL /NOENTRY /MACHINE:X64 /EXPORT:...`
/// - Linux ELF64 : `rust-lld -flavor gnu -shared` (works even when cross-compiling from Windows!)
/// - macOS Mach-O: `clang -dynamiclib`
pub fn link_shared_library(
    platform: TargetPlatform,
    obj_path: &Path,
    lib_path: &Path,
    exported_fns: &[ExportedFn],
) -> Result<String, String> {
    let mut cmd = if platform.is_windows() {
        let mut c = find_coff_linker_command()?;
        c.arg("/DLL")
            .arg("/NOENTRY")
            .arg("/MACHINE:X64")
            .arg(format!("/OUT:{}", lib_path.display()))
            .arg(obj_path);
        for f in exported_fns {
            c.arg(format!("/EXPORT:{}", f.name));
        }
        c
    } else if platform.is_linux() {
        let mut c = find_elf_linker_command()?;
        c.arg("-shared")
            .arg("--export-dynamic")
            .arg("-o")
            .arg(lib_path)
            .arg(obj_path);
        c
    } else {
        let mut c = find_posix_cc_command()?;
        c.arg("-dynamiclib")
            .arg("-o")
            .arg(lib_path)
            .arg(obj_path);
        c
    };

    let output = cmd
        .output()
        .map_err(|e| format!("failed to invoke native linker ({}): {e}", platform.display_name()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "native linker failed for `{}` ({}):\n{}\n{}",
            platform.display_name(),
            output.status,
            stdout,
            stderr
        ));
    }

    Ok(format!("{:?}", cmd.get_program()))
}

/// Cross-platform standalone executable linker (`div build app.div --exe`):
/// - Windows: `rust-lld -flavor link /SUBSYSTEM:CONSOLE /ENTRY:div_exe_entry` + copies `div_rt.dll`
/// - Linux  : `cc <obj> -L<rt_dir> -ldiv_rt -Wl,-rpath,$ORIGIN -o <exe>` + copies `libdiv_rt.so`
/// - macOS  : `clang <obj> -L<rt_dir> -ldiv_rt -Wl,-rpath,@loader_path -o <exe>` + copies `libdiv_rt.dylib`
pub fn link_standalone_exe(
    platform: TargetPlatform,
    obj_path: &Path,
    exe_path: &Path,
) -> Result<PathBuf, String> {
    if platform != TargetPlatform::host() {
        return Err(format!(
            "cross-linking standalone `--exe` from `{}` to `{}` requires a target-native `{}` runtime; for cross-target builds from this host, use `--for python|node|c --target {}` or `--for wasm`",
            TargetPlatform::host().display_name(),
            platform.display_name(),
            platform.runtime_lib_filename(),
            platform.display_name(),
        ));
    }

    let (rt_shared, rt_link_input) = find_div_rt_artifacts(platform)?;
    let rt_dir = rt_shared.parent().unwrap_or_else(|| Path::new("."));

    let mut cmd = if platform.is_windows() {
        let mut c = find_coff_linker_command()?;
        c.arg("/SUBSYSTEM:CONSOLE")
            .arg("/ENTRY:div_exe_entry")
            .arg("/MACHINE:X64")
            .arg(format!("/OUT:{}", exe_path.display()))
            .arg(obj_path)
            .arg(&rt_link_input);
        c
    } else if platform.is_linux() {
        let mut c = find_posix_cc_command()?;
        c.arg(obj_path)
            .arg(format!("-L{}", rt_dir.display()))
            .arg("-ldiv_rt")
            .arg("-Wl,-rpath,$ORIGIN")
            .arg("-o")
            .arg(exe_path);
        c
    } else {
        let mut c = find_posix_cc_command()?;
        c.arg(obj_path)
            .arg(format!("-L{}", rt_dir.display()))
            .arg("-ldiv_rt")
            .arg("-Wl,-rpath,@loader_path")
            .arg("-o")
            .arg(exe_path);
        c
    };

    let output = cmd
        .output()
        .map_err(|e| format!("failed to invoke native linker: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "standalone exe linker failed ({}):\n{}\n{}",
            output.status, stdout, stderr
        ));
    }

    let out_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));
    let dst_rt = out_dir.join(platform.runtime_lib_filename());
    std::fs::copy(&rt_shared, &dst_rt).map_err(|e| {
        format!(
            "failed to copy `{}` to `{}`: {e}",
            platform.runtime_lib_filename(),
            dst_rt.display()
        )
    })?;

    Ok(dst_rt)
}

/// Cross-platform Node-API (N-API v8) `.node` native addon linker (`--for node`):
/// - Windows: synthesizes `node_napi.def -> node_napi.lib` via `rust-lld` (zero `node-gyp`!)
/// - Linux  : `rust-lld -flavor gnu -shared --allow-shlib-undefined` (cross-compiles right from Windows!)
/// - macOS  : `clang -bundle -undefined dynamic_lookup`
pub fn link_node_addon(
    platform: TargetPlatform,
    obj_paths: &[&Path],
    node_path: &Path,
    napi_symbols: &[&str],
) -> Result<String, String> {
    if platform.is_linux() {
        let mut cmd = find_elf_linker_command()?;
        cmd.arg("-shared")
            .arg("--allow-shlib-undefined")
            .arg("--export-dynamic")
            .arg("-o")
            .arg(node_path);
        for obj in obj_paths {
            cmd.arg(obj);
        }
        let output = cmd
            .output()
            .map_err(|e| format!("failed to invoke ELF linker for `.node` addon: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "Linux `.node` addon linker failed ({}):\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        return Ok(format!("{:?}", cmd.get_program()));
    }

    if platform.is_macos() {
        let mut cmd = find_posix_cc_command()?;
        cmd.arg("-bundle")
            .arg("-undefined")
            .arg("dynamic_lookup")
            .arg("-o")
            .arg(node_path);
        for obj in obj_paths {
            cmd.arg(obj);
        }
        let output = cmd
            .output()
            .map_err(|e| format!("failed to invoke macOS linker for `.node` addon: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "macOS `.node` addon linker failed ({}):\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        return Ok(format!("{:?}", cmd.get_program()));
    }

    // Windows COFF N-API v8 linking via synthesized `node_napi.def -> node_napi.lib`
    let tmp_dir = std::env::temp_dir();
    let pid = std::process::id();
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let def_path = tmp_dir.join(format!("div_node_napi_{pid}_{unique}.def"));
    let lib_path = tmp_dir.join(format!("div_node_napi_{pid}_{unique}.lib"));
    let exp_path = tmp_dir.join(format!("div_node_napi_{pid}_{unique}.exp"));

    let mut def_content = String::from("LIBRARY node.exe\nEXPORTS\n");
    for sym in napi_symbols {
        writeln!(def_content, "    {sym}").unwrap();
    }
    std::fs::write(&def_path, def_content)
        .map_err(|e| format!("failed to write temporary N-API `.def`: {e}"))?;

    let mut def_cmd = find_coff_linker_command()?;
    def_cmd
        .arg(format!("/DEF:{}", def_path.display()))
        .arg("/MACHINE:X64")
        .arg(format!("/OUT:{}", lib_path.display()));
    let def_out = def_cmd
        .output()
        .map_err(|e| format!("failed to invoke linker for N-API import library: {e}"))?;
    if !def_out.status.success() {
        let _ = std::fs::remove_file(&def_path);
        let _ = std::fs::remove_file(&lib_path);
        let _ = std::fs::remove_file(&exp_path);
        return Err(format!(
            "N-API import library generation failed ({}):\n{}\n{}",
            def_out.status,
            String::from_utf8_lossy(&def_out.stdout),
            String::from_utf8_lossy(&def_out.stderr)
        ));
    }

    let mut cmd = find_coff_linker_command()?;
    cmd.arg("/DLL")
        .arg("/NOENTRY")
        .arg("/MACHINE:X64")
        .arg(format!("/OUT:{}", node_path.display()));
    for obj in obj_paths {
        cmd.arg(obj);
    }
    cmd.arg(&lib_path).arg("/EXPORT:napi_register_module_v1");

    let output = cmd
        .output()
        .map_err(|e| format!("failed to invoke native linker for `.node` addon: {e}"))?;

    let _ = std::fs::remove_file(&def_path);
    let _ = std::fs::remove_file(&lib_path);
    let _ = std::fs::remove_file(&exp_path);

    if !output.status.success() {
        return Err(format!(
            "Node.js `.node` addon linker failed ({}):\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    Ok(format!("{:?}", cmd.get_program()))
}

/// Links a Clang `--target=wasm32` `.o` file into a standalone WebAssembly `.wasm` binary
/// via `rust-lld -flavor wasm` (or `wasm-ld`), zero WASI/libc required!
pub fn link_wasm_module(obj_path: &Path, wasm_path: &Path) -> Result<String, String> {
    let mut cmd = find_wasm_linker_command()?;
    cmd.arg("--no-entry")
        .arg("--export-dynamic")
        .arg("--initial-memory=131072")
        .arg(obj_path)
        .arg("-o")
        .arg(wasm_path);

    let output = cmd
        .output()
        .map_err(|e| format!("failed to invoke WebAssembly linker: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "WebAssembly linker failed ({}):\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    Ok(format!("{:?}", cmd.get_program()))
}

pub fn find_rust_lld_path() -> Option<PathBuf> {
    let sysroot_out = Command::new("rustc").args(["--print", "sysroot"]).output().ok()?;
    if !sysroot_out.status.success() {
        return None;
    }
    let sysroot = String::from_utf8_lossy(&sysroot_out.stdout).trim().to_string();
    let vv_out = Command::new("rustc").arg("-vV").output().ok()?;
    let host_triple = String::from_utf8_lossy(&vv_out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host:").map(|s| s.trim().to_string()))
        .unwrap_or_else(|| TargetPlatform::host().llvm_triple().to_string());

    let bin_name = if cfg!(windows) {
        "rust-lld.exe"
    } else {
        "rust-lld"
    };
    let candidate = PathBuf::from(&sysroot)
        .join("lib")
        .join("rustlib")
        .join(&host_triple)
        .join("bin")
        .join(bin_name);
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

fn find_wasm_linker_command() -> Result<Command, String> {
    if let Some(lld) = find_rust_lld_path() {
        let mut cmd = Command::new(lld);
        cmd.arg("-flavor").arg("wasm");
        return Ok(cmd);
    }
    if Command::new("wasm-ld").arg("--version").output().is_ok() {
        return Ok(Command::new("wasm-ld"));
    }
    Err("no WebAssembly linker found (`rust-lld` or `wasm-ld`)".to_string())
}

fn find_elf_linker_command() -> Result<Command, String> {
    if let Some(lld) = find_rust_lld_path() {
        let mut cmd = Command::new(lld);
        cmd.arg("-flavor").arg("gnu");
        return Ok(cmd);
    }
    for name in ["ld.lld", "ld"] {
        if Command::new(name).arg("--version").output().is_ok() {
            return Ok(Command::new(name));
        }
    }
    Err("no ELF linker found (`rust-lld`, `ld.lld`, or `ld`)".to_string())
}

fn find_posix_cc_command() -> Result<Command, String> {
    for name in ["clang", "cc", "gcc"] {
        if Command::new(name).arg("--version").output().is_ok() {
            return Ok(Command::new(name));
        }
    }
    Err("no POSIX C compiler/linker driver found (`clang`, `cc`, or `gcc`)".to_string())
}

pub fn find_div_rt_artifacts(platform: TargetPlatform) -> Result<(PathBuf, PathBuf), String> {
    let mut search_dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            search_dirs.push(dir.to_path_buf());
            if let Some(parent) = dir.parent() {
                search_dirs.push(parent.join("lib"));
            }
        }
    }
    search_dirs.push(PathBuf::from("target/release"));
    search_dirs.push(PathBuf::from("target/debug"));

    let rt_name = platform.runtime_lib_filename();
    for dir in search_dirs {
        let shared = dir.join(rt_name);
        if platform.is_windows() {
            let lib = dir.join("div_rt.dll.lib");
            if shared.exists() && lib.exists() {
                return Ok((shared, lib));
            }
        } else if shared.exists() {
            return Ok((shared.clone(), shared));
        }
    }

    Err(format!(
        "could not locate `{rt_name}` (run `cargo build --release --workspace` first)"
    ))
}

fn find_coff_linker_command() -> Result<Command, String> {
    if let Some(lld) = find_rust_lld_path() {
        let mut cmd = Command::new(lld);
        cmd.arg("-flavor").arg("link");
        return Ok(cmd);
    }

    for name in ["lld-link", "link.exe"] {
        if Command::new(name).arg("/?").output().is_ok() {
            return Ok(Command::new(name));
        }
    }

    Err("no Windows COFF linker found (`rust-lld.exe`, `lld-link`, or `link.exe`)".to_string())
}

/// Generates a clean, versioned C99 header (`div_abi_v1`) for C/C++/Go/Rust/Node FFI.
pub fn generate_c_header(module_name: &str, exported_fns: &[ExportedFn]) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "// Auto-generated by DIV Compiler (divc v1.1.0 — div_abi_v1)"
    )
    .unwrap();
    writeln!(out, "// Module: {module_name}").unwrap();
    writeln!(out, "#pragma once").unwrap();
    writeln!(out, "#include <stdint.h>").unwrap();
    writeln!(out, "#include <stdbool.h>\n").unwrap();
    writeln!(out, "#ifdef __cplusplus").unwrap();
    writeln!(out, "extern \"C\" {{").unwrap();
    writeln!(out, "#endif\n").unwrap();

    for f in exported_fns {
        let ret_c = div_type_to_c(&f.ret);
        let mut params_c = Vec::new();
        for p in &f.params {
            if let Some(elem) = slice_elem(&p.ty) {
                let qual = if p.mode == ParamMode::Mut {
                    ""
                } else {
                    "const "
                };
                let elem_c = div_type_to_c(elem);
                params_c.push(format!("{qual}{elem_c}* {}_ptr", p.name));
                params_c.push(format!("int64_t {}_len", p.name));
            } else {
                params_c.push(format!("{} {}", div_type_to_c(&p.ty), p.name));
            }
        }
        let param_list = if params_c.is_empty() {
            "void".to_string()
        } else {
            params_c.join(", ")
        };
        writeln!(out, "{ret_c} {}({param_list});", f.name).unwrap();
    }

    writeln!(out, "\n#ifdef __cplusplus").unwrap();
    writeln!(out, "}}").unwrap();
    writeln!(out, "#endif").unwrap();
    out
}

/// Generates a zero-copy Python wrapper module (`<module>.py`) powered by `<module>.dll`!
/// Supports zero-copy `array.array`, `numpy.ndarray`, `ctypes` arrays, plus automatic `list` fallback.
pub fn generate_python_wrapper(
    module_name: &str,
    dll_filename: &str,
    exported_fns: &[ExportedFn],
) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "\"\"\"Auto-generated DIV Trojan Horse Python native module (divc v1.1.0 — div_abi_v1)."
    )
    .unwrap();
    writeln!(
        out,
        "Zero-copy native x86_64 execution backed by `{dll_filename}`.\"\"\"\n"
    )
    .unwrap();
    writeln!(out, "import array").unwrap();
    writeln!(out, "import ctypes").unwrap();
    writeln!(out, "import os\n").unwrap();

    writeln!(
        out,
        "_DLL_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), {dll_filename:?})"
    )
    .unwrap();
    writeln!(out, "_lib = ctypes.CDLL(_DLL_PATH)\n").unwrap();

    writeln!(
        out,
        r#"def _slice_ptr_len(buf, c_elem_type, arr_typecode):
    """Extracts a zero-copy (ptr, len) view from array.array, numpy.ndarray, ctypes, or list."""
    # Fast path 1: Python built-in array.array (0-copy!)
    if isinstance(buf, array.array):
        addr, length = buf.buffer_info()
        return ctypes.cast(addr, ctypes.POINTER(c_elem_type)), length, buf
    # Fast path 2: NumPy ndarray or any buffer exposing `.ctypes.data` (0-copy!)
    ct = getattr(buf, "ctypes", None)
    if ct is not None and hasattr(ct, "data"):
        return ctypes.cast(ct.data, ctypes.POINTER(c_elem_type)), len(buf), buf
    # Fast path 3: ctypes array (0-copy!)
    if isinstance(buf, ctypes.Array):
        return ctypes.cast(buf, ctypes.POINTER(c_elem_type)), len(buf), buf
    # Fallback: plain Python list -> contiguous array.array
    converted = array.array(arr_typecode, buf)
    addr, length = converted.buffer_info()
    return ctypes.cast(addr, ctypes.POINTER(c_elem_type)), length, converted
"#
    )
    .unwrap();

    for f in exported_fns {
        let mut argtypes = Vec::new();
        let mut py_params = Vec::new();
        let mut prep_lines = Vec::new();
        let mut call_args = Vec::new();

        for p in &f.params {
            py_params.push(p.name.clone());
            if let Some(elem) = slice_elem(&p.ty) {
                let (ct_elem, code) = div_type_to_ctypes_and_code(elem);
                argtypes.push(format!("ctypes.POINTER({ct_elem})"));
                argtypes.push("ctypes.c_int64".to_string());
                prep_lines.push(format!(
                    "    _{}_ptr, _{}_len, _{}_keep = _slice_ptr_len({}, {ct_elem}, {code:?})",
                    p.name, p.name, p.name, p.name
                ));
                call_args.push(format!("_{}_ptr", p.name));
                call_args.push(format!("_{}_len", p.name));
            } else {
                let (ct, _) = div_type_to_ctypes_and_code(&p.ty);
                argtypes.push(ct.to_string());
                call_args.push(p.name.clone());
            }
        }

        let restype = if f.ret == Type::Void {
            "None".to_string()
        } else {
            div_type_to_ctypes_and_code(&f.ret).0.to_string()
        };

        writeln!(
            out,
            "_lib.{}.argtypes = [{}]",
            f.name,
            argtypes.join(", ")
        )
        .unwrap();
        writeln!(out, "_lib.{}.restype = {restype}\n", f.name).unwrap();

        writeln!(out, "def {}({}):", f.name, py_params.join(", ")).unwrap();
        writeln!(
            out,
            "    \"\"\"Calls DIV native function `{module_name}.{}` with zero-copy ABI.\"\"\"",
            f.name
        )
        .unwrap();
        for line in prep_lines {
            writeln!(out, "{line}").unwrap();
        }
        if f.ret == Type::Void {
            writeln!(out, "    _lib.{}({})", f.name, call_args.join(", ")).unwrap();
        } else {
            writeln!(out, "    return _lib.{}({})", f.name, call_args.join(", ")).unwrap();
        }
        writeln!(out).unwrap();
    }

    out
}

/// Generates a zero-copy ES Module wrapper (`<module>.mjs`) for a DIV native Node-API `.node` addon.
pub fn generate_node_esm_wrapper(
    module_name: &str,
    node_filename: &str,
    exported_fns: &[ExportedFn],
) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "// Auto-generated DIV Trojan Horse Node.js ESM Wrapper (divc v1.1.0 — div_abi_v1 / N-API v8)"
    )
    .unwrap();
    writeln!(
        out,
        "// Zero-copy native x86_64 execution backed by `{node_filename}` (zero node-gyp, zero npm deps!).\n"
    )
    .unwrap();
    writeln!(out, "import {{ createRequire }} from \"node:module\";").unwrap();
    writeln!(out, "const require = createRequire(import.meta.url);").unwrap();
    writeln!(out, "const native = require(\"./{node_filename}\");\n").unwrap();
    for f in exported_fns {
        writeln!(out, "export const {} = native.{};", f.name, f.name).unwrap();
    }
    writeln!(out, "\nexport default native; // module `{module_name}`").unwrap();
    out
}

/// Generates a universal WebAssembly ES Module wrapper (`<module>.wasm.mjs`) that runs in
/// Node.js 22, Browsers, Deno, Bun, and Edge runtimes with built-in O(1) linear-memory arena marshaling!
pub fn generate_wasm_js_wrapper(
    module_name: &str,
    wasm_filename: &str,
    exported_fns: &[ExportedFn],
) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "// Auto-generated DIV Trojan Horse WebAssembly Module (divc v1.1.0 — div_abi_v1 / WASM32 SIMD128)"
    )
    .unwrap();
    writeln!(
        out,
        "// Universal ESM loader (Node.js + Browser + Edge) backed by `{wasm_filename}`.\n"
    )
    .unwrap();

    out.push_str(&format!(
        r#"async function _loadWasmBytes(source) {{
  if (source instanceof Uint8Array || source instanceof ArrayBuffer) {{
    return source;
  }}
  const wasmUrl = source ? new URL(source, import.meta.url) : new URL("./{wasm_filename}", import.meta.url);
  if (typeof process !== "undefined" && process.versions && process.versions.node && wasmUrl.protocol === "file:") {{
    const {{ readFile }} = await import("node:fs/promises");
    return await readFile(wasmUrl);
  }}
  const res = await fetch(wasmUrl);
  return await res.arrayBuffer();
}}

function _toNumber(v) {{
  return typeof v === "bigint" ? Number(v) : v;
}}

/**
 * Instantiates the DIV WebAssembly module `{module_name}`.
 * High-level methods automatically marshal TypedArray slices via DIV's built-in O(1) bump arena.
 * For zero-copy reuse across calls, access `mod._wasm` (`memory`, `alloc`, `reset`, `exports`).
 */
export async function load(source) {{
  const bytes = await _loadWasmBytes(source);
  const {{ instance }} = await WebAssembly.instantiate(bytes, {{}});
  const raw = instance.exports;
  const memory = raw.memory;
  const alloc = raw.div_wasm_alloc;
  const reset = raw.div_wasm_reset;
  const heapUsed = raw.div_wasm_heap_used;

  function _copyIn(arr, TypedArr, elemBytes) {{
    const len = arr.length;
    const ptr = alloc(len * elemBytes);
    if (ptr === 0 && len > 0) throw new RangeError("DIV WASM arena out of memory");
    const view = new TypedArr(memory.buffer, ptr, len);
    if (arr instanceof TypedArr) {{
      view.set(arr);
    }} else {{
      for (let i = 0; i < len; i++) view[i] = arr[i];
    }}
    return {{ ptr, len }};
  }}

  return {{
    _wasm: {{ memory, alloc, reset, heapUsed, exports: raw }},
"#
    ));

    for f in exported_fns {
        let param_names: Vec<&str> = f.params.iter().map(|p| p.name.as_str()).collect();
        writeln!(out, "    {}({}) {{", f.name, param_names.join(", ")).unwrap();
        let has_slice = f.params.iter().any(|p| slice_elem(&p.ty).is_some());
        if has_slice {
            writeln!(out, "      try {{").unwrap();
        }
        let indent = if has_slice { "        " } else { "      " };
        let mut call_args = Vec::new();
        let mut writebacks = Vec::new();
        for p in &f.params {
            if let Some(elem) = slice_elem(&p.ty) {
                let (ta_ctor, elem_bytes) = match elem {
                    Type::F64 => ("Float64Array", 8),
                    Type::I64 => ("BigInt64Array", 8),
                    Type::U64 => ("BigUint64Array", 8),
                    Type::I32 => ("Int32Array", 4),
                    Type::U32 => ("Uint32Array", 4),
                    Type::U16 => ("Uint16Array", 2),
                    Type::U8 => ("Uint8Array", 1),
                    _ => ("Float64Array", 8),
                };
                writeln!(
                    out,
                    "{indent}const _{}_buf = _copyIn({}, {ta_ctor}, {elem_bytes});",
                    p.name, p.name
                )
                .unwrap();
                call_args.push(format!("_{}_buf.ptr", p.name));
                call_args.push(format!("BigInt(_{}_buf.len)", p.name));
                if p.mode == ParamMode::Mut {
                    writebacks.push(format!(
                        "{indent}if ({0} instanceof {ta_ctor}) {{ {0}.set(new {ta_ctor}(memory.buffer, _{0}_buf.ptr, _{0}_buf.len)); }} else {{ const _wb = new {ta_ctor}(memory.buffer, _{0}_buf.ptr, _{0}_buf.len); for (let _i = 0; _i < _{0}_buf.len; _i++) {0}[_i] = _wb[_i]; }}",
                        p.name
                    ));
                }
            } else {
                match &p.ty {
                    Type::I64 | Type::U64 => call_args.push(format!("BigInt({})", p.name)),
                    Type::Bool => call_args.push(format!("{} ? 1 : 0", p.name)),
                    _ => call_args.push(p.name.clone()),
                }
            }
        }

        let call_expr = format!("raw.{}({})", f.name, call_args.join(", "));
        if f.ret == Type::Void {
            writeln!(out, "{indent}{call_expr};").unwrap();
            for wb in &writebacks {
                writeln!(out, "{wb}").unwrap();
            }
        } else {
            writeln!(out, "{indent}const _res = {call_expr};").unwrap();
            for wb in &writebacks {
                writeln!(out, "{wb}").unwrap();
            }
            match &f.ret {
                Type::I64 | Type::U64 => writeln!(out, "{indent}return _toNumber(_res);").unwrap(),
                Type::Bool => writeln!(out, "{indent}return _res !== 0;").unwrap(),
                _ => writeln!(out, "{indent}return _res;").unwrap(),
            }
        }

        if has_slice {
            writeln!(out, "      }} finally {{").unwrap();
            writeln!(out, "        reset();").unwrap();
            writeln!(out, "      }}").unwrap();
        }
        writeln!(out, "    }},").unwrap();
    }

    out.push_str("  };\n}\n");
    out
}

/// Generates strict TypeScript `.d.ts` declarations for `--for node` or `--for wasm`.
pub fn generate_typescript_dts(
    module_name: &str,
    exported_fns: &[ExportedFn],
    is_wasm: bool,
) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "// Auto-generated TypeScript declarations by DIV Compiler (divc v1.1.0 — div_abi_v1)"
    )
    .unwrap();
    writeln!(out, "// Module: {module_name}\n").unwrap();

    if is_wasm {
        writeln!(out, "export interface DivWasmLowLevel {{").unwrap();
        writeln!(out, "  memory: WebAssembly.Memory;").unwrap();
        writeln!(out, "  alloc(byteLength: number): number;").unwrap();
        writeln!(out, "  reset(): void;").unwrap();
        writeln!(out, "  heapUsed(): number;").unwrap();
        writeln!(out, "  exports: Record<string, unknown>;").unwrap();
        writeln!(out, "}}\n").unwrap();

        writeln!(out, "export interface DivWasmModule {{").unwrap();
        writeln!(out, "  _wasm: DivWasmLowLevel;").unwrap();
        for f in exported_fns {
            writeln!(out, "  {};", format_ts_signature(f)).unwrap();
        }
        writeln!(out, "}}\n").unwrap();
        writeln!(
            out,
            "export function load(source?: string | URL | Uint8Array | ArrayBuffer): Promise<DivWasmModule>;"
        )
        .unwrap();
    } else {
        for f in exported_fns {
            writeln!(out, "export function {};", format_ts_signature(f)).unwrap();
        }
    }

    out
}

fn format_ts_signature(f: &ExportedFn) -> String {
    let mut params = Vec::new();
    for p in &f.params {
        let ts_ty = if let Some(elem) = slice_elem(&p.ty) {
            match elem {
                Type::F64 => "Float64Array",
                Type::I64 => "BigInt64Array",
                Type::U64 => "BigUint64Array",
                Type::I32 => "Int32Array",
                Type::U32 => "Uint32Array",
                Type::U16 => "Uint16Array",
                Type::U8 => "Uint8Array",
                _ => "Float64Array",
            }
        } else {
            div_type_to_ts(&p.ty)
        };
        params.push(format!("{}: {ts_ty}", p.name));
    }
    format!("{}({}): {}", f.name, params.join(", "), div_type_to_ts(&f.ret))
}

fn div_type_to_ts(ty: &Type) -> &'static str {
    match ty {
        Type::I64 | Type::U64 | Type::I32 | Type::U32 | Type::U16 | Type::U8 | Type::F64 => {
            "number"
        }
        Type::Bool => "boolean",
        Type::Void => "void",
        _ => "unknown",
    }
}

fn slice_elem(ty: &Type) -> Option<&Type> {
    match ty {
        Type::Generic { name, args } if name == "Slice" && args.len() == 1 => Some(&args[0]),
        _ => None,
    }
}

fn div_type_to_c(ty: &Type) -> &'static str {
    match ty {
        Type::I64 => "int64_t",
        Type::U64 => "uint64_t",
        Type::I32 => "int32_t",
        Type::U32 => "uint32_t",
        Type::U16 => "uint16_t",
        Type::U8 => "uint8_t",
        Type::F64 => "double",
        Type::Bool => "bool",
        Type::Void => "void",
        _ => "void*",
    }
}

fn div_type_to_ctypes_and_code(ty: &Type) -> (&'static str, &'static str) {
    match ty {
        Type::I64 => ("ctypes.c_int64", "q"),
        Type::U64 => ("ctypes.c_uint64", "Q"),
        Type::I32 => ("ctypes.c_int32", "i"),
        Type::U32 => ("ctypes.c_uint32", "I"),
        Type::U16 => ("ctypes.c_uint16", "H"),
        Type::U8 => ("ctypes.c_uint8", "B"),
        Type::F64 => ("ctypes.c_double", "d"),
        Type::Bool => ("ctypes.c_bool", "b"),
        _ => ("ctypes.c_void_p", "q"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use divc_codegen_c::{compile_target_node_object, compile_target_object, NAPI_IMPORT_SYMBOLS};
    use divc_lexer::lex;
    use divc_parser::parse;
    use divc_sema::check;
    use divc_vra::verify;

    #[test]
    fn target_platform_parses_all_os_architectures_cleanly() {
        let w = TargetPlatform::parse("windows-x64").unwrap();
        assert_eq!(w.exe_filename("app"), "app.exe");
        assert_eq!(w.shared_lib_filename("mod"), "mod.dll");
        assert_eq!(w.runtime_lib_filename(), "div_rt.dll");

        let lx = TargetPlatform::parse("linux-x64").unwrap();
        assert_eq!(lx.exe_filename("app"), "app");
        assert_eq!(lx.shared_lib_filename("mod"), "mod.so");
        assert_eq!(lx.runtime_lib_filename(), "libdiv_rt.so");
        assert_eq!(lx.llvm_triple(), "x86_64-unknown-linux-gnu");

        let la = TargetPlatform::parse("linux-arm64").unwrap();
        assert_eq!(la.llvm_triple(), "aarch64-unknown-linux-gnu");

        let ma = TargetPlatform::parse("macos-arm64").unwrap();
        assert_eq!(ma.exe_filename("app"), "app");
        assert_eq!(ma.shared_lib_filename("mod"), "mod.dylib");
        assert_eq!(ma.runtime_lib_filename(), "libdiv_rt.dylib");
        assert_eq!(ma.llvm_triple(), "aarch64-apple-darwin");

        let bx = TargetPlatform::parse("x86_64-none").unwrap();
        assert!(bx.is_bare_metal());
        assert_eq!(bx.llvm_triple(), "x86_64-unknown-none-elf");
        assert_eq!(bx.obj_ext(), "o");

        let ba = TargetPlatform::parse("aarch64-none").unwrap();
        assert!(ba.is_bare_metal());
        assert_eq!(ba.llvm_triple(), "aarch64-unknown-none-elf");
        assert_eq!(ba.obj_ext(), "o");

        assert!(TargetPlatform::parse("plan9-mips").is_err());
    }

    #[test]
    fn cross_links_real_linux_elf64_so_and_node_addon_from_any_host() {
        let src = r#"
            @export(python, node, c)
            pub fn sum_scaled(values: Slice<f64>, k: f64) -> f64 {
                let mut total = 0.0
                for v in values {
                    total += v * k
                }
                return total
            }
        "#;
        let lexed = lex(src);
        let parsed = parse(src, &lexed.tokens);
        let checked = check(&parsed.program);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty());

        let platform = TargetPlatform::LinuxX64;
        let tmp = std::env::temp_dir();
        let pid = std::process::id();

        // 1. Cross-compile & link real Linux ELF64 shared library (`.so`)!
        let so_obj = compile_target_object(
            &checked.program,
            &checked.typed,
            "xlinux_so",
            platform.llvm_triple(),
            None,
        )
        .expect("linux-x64 .o compile failed");
        let obj_p = tmp.join(format!("div_xlinux_{pid}.o"));
        let so_p = tmp.join(format!("div_xlinux_{pid}.so"));
        std::fs::write(&obj_p, &so_obj.obj_bytes).unwrap();
        link_shared_library(platform, &obj_p, &so_p, &[]).expect("linux-x64 .so link failed");
        let so_bytes = std::fs::read(&so_p).unwrap();
        assert!(so_bytes.len() > 512);
        assert_eq!(&so_bytes[0..4], b"\x7fELF", "expected authentic ELF header");
        assert_eq!(so_bytes[4], 2, "expected ELFCLASS64");
        assert_eq!(so_bytes[16], 3, "expected ET_DYN shared object");
        let _ = std::fs::remove_file(&obj_p);
        let _ = std::fs::remove_file(&so_p);

        // 2. Cross-compile & link real Linux ELF64 Node.js N-API `.node` addon!
        let node_obj = compile_target_node_object(
            &checked.program,
            &checked.typed,
            "xlinux_node",
            platform.llvm_triple(),
            None,
        )
        .expect("linux-x64 N-API .o compile failed");
        let nobj_p = tmp.join(format!("div_xlinux_node_{pid}.o"));
        let node_p = tmp.join(format!("div_xlinux_node_{pid}.node"));
        std::fs::write(&nobj_p, &node_obj.obj_bytes).unwrap();
        link_node_addon(platform, &[nobj_p.as_path()], &node_p, NAPI_IMPORT_SYMBOLS)
            .expect("linux-x64 .node link failed");
        let node_bytes = std::fs::read(&node_p).unwrap();
        assert!(node_bytes.len() > 512);
        assert_eq!(&node_bytes[0..4], b"\x7fELF");
        assert_eq!(node_bytes[16], 3, "expected ET_DYN .node shared object");
        let _ = std::fs::remove_file(&nobj_p);
        let _ = std::fs::remove_file(&node_p);
    }
}
