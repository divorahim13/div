pub mod compiler;

use compiler::{
    compile_c_to_freestanding_object, compile_c_to_object, compile_c_to_target_object,
    compile_c_to_wasm_object, ReleaseCompilerInfo,
};
use divc_parser::ast::*;
use divc_sema::types::{ParamInfo, Type, TypedProgram};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

/// Codegen target for the freestanding C11 emitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CEmitTarget {
    Native,
    Wasm32,
    Freestanding,
}

/// All Node-API (N-API v8) symbols referenced by DIV's zero-dependency `.node` addon shim.
/// Used by `trojan.rs` to synthesize `node_napi.def` -> `node_napi.lib` via `rust-lld` (zero `node-gyp`!).
pub const NAPI_IMPORT_SYMBOLS: &[&str] = &[
    "napi_create_function",
    "napi_set_named_property",
    "napi_get_cb_info",
    "napi_typeof",
    "napi_get_value_double",
    "napi_create_double",
    "napi_get_value_int64",
    "napi_create_int64",
    "napi_get_value_bigint_int64",
    "napi_get_value_bigint_uint64",
    "napi_get_value_bool",
    "napi_get_boolean",
    "napi_is_typedarray",
    "napi_get_typedarray_info",
    "napi_get_undefined",
    "napi_throw_type_error",
];

/// Metadata for an `@export(...)` / `pub fn` emitted by the C/LLVM release backend.
#[derive(Debug, Clone)]
pub struct ReleaseExportedFn {
    pub name: String,
    pub targets: Vec<String>,
    pub params: Vec<ParamInfo>,
    pub ret: Type,
}

/// Output of `--release` / `--for wasm` / `--for node --release` compilation via freestanding C11 + LLVM Clang.
pub struct ReleaseBuildOutput {
    pub c_source: String,
    pub obj_bytes: Vec<u8>,
    pub exported_fns: Vec<ReleaseExportedFn>,
    pub compiler: ReleaseCompilerInfo,
}

/// Emits freestanding zero-header C11 source for a verified DIV program (native x86_64/arm64).
pub fn emit_c_source(
    program: &Program,
    typed: &TypedProgram,
    aot_dll_mode: bool,
    emit_exe_entry: bool,
) -> Result<(String, Vec<ReleaseExportedFn>), String> {
    emit_c_source_for_target(
        program,
        typed,
        aot_dll_mode,
        emit_exe_entry,
        CEmitTarget::Native,
    )
}

/// Emits freestanding zero-header C11 source targeting WebAssembly (`wasm32`) with built-in O(1) bump arena.
pub fn emit_wasm_c_source(
    program: &Program,
    typed: &TypedProgram,
) -> Result<(String, Vec<ReleaseExportedFn>), String> {
    emit_c_source_for_target(program, typed, true, false, CEmitTarget::Wasm32)
}

/// Emits true bare-metal `no_std` freestanding C11 source with ZERO `div_rt_*` and ZERO `libc` external symbols!
pub fn emit_freestanding_c_source(
    program: &Program,
    typed: &TypedProgram,
) -> Result<(String, Vec<ReleaseExportedFn>), String> {
    emit_c_source_for_target(program, typed, true, false, CEmitTarget::Freestanding)
}

fn emit_c_source_for_target(
    program: &Program,
    typed: &TypedProgram,
    aot_dll_mode: bool,
    emit_exe_entry: bool,
    target: CEmitTarget,
) -> Result<(String, Vec<ReleaseExportedFn>), String> {
    emit_c_source_internal(program, typed, aot_dll_mode, emit_exe_entry, false, target)
}

fn emit_c_source_internal(
    program: &Program,
    typed: &TypedProgram,
    aot_dll_mode: bool,
    emit_exe_entry: bool,
    emit_bench_entry: bool,
    target: CEmitTarget,
) -> Result<(String, Vec<ReleaseExportedFn>), String> {
    let mut emitter = CEmitter::new(typed, aot_dll_mode, emit_exe_entry, emit_bench_entry, target);
    emitter.emit_program(program)?;
    let exported = std::mem::take(&mut emitter.exported_fns);
    Ok((emitter.finish(), exported))
}

fn compile_c_source_temp(
    c_source: &str,
    module_name: &str,
    keep_c_path: Option<&Path>,
    wasm: bool,
) -> Result<(Vec<u8>, ReleaseCompilerInfo), String> {
    let tmp_dir = std::env::temp_dir();
    let pid = std::process::id();
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let safe_mod: String = module_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    let tag = if wasm { "wasm" } else { "rel" };
    let ext = if wasm { "o" } else { "obj" };
    let c_path = match keep_c_path {
        Some(p) => p.to_path_buf(),
        None => tmp_dir.join(format!("div_{tag}_{safe_mod}_{pid}_{unique}.c")),
    };
    let obj_path = tmp_dir.join(format!("div_{tag}_{safe_mod}_{pid}_{unique}.{ext}"));

    fs::write(&c_path, c_source)
        .map_err(|e| format!("failed to write C intermediate `{}`: {e}", c_path.display()))?;

    let compiler = if wasm {
        compile_c_to_wasm_object(&c_path, &obj_path)?
    } else {
        compile_c_to_object(&c_path, &obj_path)?
    };
    let obj_bytes = fs::read(&obj_path)
        .map_err(|e| format!("failed to read compiled object `{}`: {e}", obj_path.display()))?;

    let _ = fs::remove_file(&obj_path);
    if keep_c_path.is_none() {
        let _ = fs::remove_file(&c_path);
    }

    Ok((obj_bytes, compiler))
}

/// Compiles a verified DIV program through freestanding C11 -> LLVM Clang `-O3 -march=native` -> native `.obj`!
pub fn compile_release_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
    aot_dll_mode: bool,
    emit_exe_entry: bool,
    keep_c_path: Option<&Path>,
) -> Result<ReleaseBuildOutput, String> {
    let (c_source, exported_fns) = emit_c_source(program, typed, aot_dll_mode, emit_exe_entry)?;
    let (obj_bytes, compiler) =
        compile_c_source_temp(&c_source, module_name, keep_c_path, false)?;
    Ok(ReleaseBuildOutput {
        c_source,
        obj_bytes,
        exported_fns,
        compiler,
    })
}

/// Compiles all `bench "..."` blocks of a DIV program via LLVM Clang `-O3 -march=native` into a
/// standalone benchmark runner object file (`div bench --release` & `--compare`)!
pub fn compile_bench_release_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
    keep_c_path: Option<&Path>,
) -> Result<ReleaseBuildOutput, String> {
    let (c_source, exported_fns) =
        emit_c_source_internal(program, typed, false, false, true, CEmitTarget::Native)?;
    let (obj_bytes, compiler) =
        compile_c_source_temp(&c_source, module_name, keep_c_path, false)?;
    Ok(ReleaseBuildOutput {
        c_source,
        obj_bytes,
        exported_fns,
        compiler,
    })
}

/// Compiles a verified DIV program through freestanding C11 -> LLVM Clang `--target=<triple> -O3 -fPIC` -> `.o`!
/// Enables cross-compiling pure DIV Trojan Horse shared libraries (e.g. Linux ELF64 `.so` right from Windows!).
pub fn compile_target_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
    target_triple: &str,
    keep_c_path: Option<&Path>,
) -> Result<ReleaseBuildOutput, String> {
    let (c_source, exported_fns) = emit_c_source(program, typed, true, false)?;
    let (obj_bytes, compiler) =
        compile_c_source_for_triple(&c_source, module_name, target_triple, keep_c_path)?;
    Ok(ReleaseBuildOutput {
        c_source,
        obj_bytes,
        exported_fns,
        compiler,
    })
}

/// Compiles a verified DIV program fused with a Node-API v8 shim for a specific LLVM target triple!
pub fn compile_target_node_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
    target_triple: &str,
    keep_c_path: Option<&Path>,
) -> Result<ReleaseBuildOutput, String> {
    let (mut c_source, exported_fns) = emit_c_source(program, typed, true, false)?;
    if exported_fns.is_empty() {
        return Err("no exported functions found for `--for node`".to_string());
    }
    c_source.push('\n');
    c_source.push_str(&generate_napi_c_shim(&exported_fns, false)?);
    let (obj_bytes, compiler) =
        compile_c_source_for_triple(&c_source, module_name, target_triple, keep_c_path)?;
    Ok(ReleaseBuildOutput {
        c_source,
        obj_bytes,
        exported_fns,
        compiler,
    })
}

fn compile_c_source_for_triple(
    c_source: &str,
    module_name: &str,
    target_triple: &str,
    keep_c_path: Option<&Path>,
) -> Result<(Vec<u8>, ReleaseCompilerInfo), String> {
    let tmp_dir = std::env::temp_dir();
    let pid = std::process::id();
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let safe_mod: String = module_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let c_path = match keep_c_path {
        Some(p) => p.to_path_buf(),
        None => tmp_dir.join(format!("div_x_{safe_mod}_{pid}_{unique}.c")),
    };
    let obj_path = tmp_dir.join(format!("div_x_{safe_mod}_{pid}_{unique}.o"));

    fs::write(&c_path, c_source)
        .map_err(|e| format!("failed to write C intermediate `{}`: {e}", c_path.display()))?;
    let compiler = compile_c_to_target_object(&c_path, &obj_path, target_triple)?;
    let obj_bytes = fs::read(&obj_path)
        .map_err(|e| format!("failed to read compiled object `{}`: {e}", obj_path.display()))?;
    let _ = fs::remove_file(&obj_path);
    if keep_c_path.is_none() {
        let _ = fs::remove_file(&c_path);
    }
    Ok((obj_bytes, compiler))
}

/// Compiles a verified `no_std` DIV program through true freestanding C11 -> LLVM Clang
/// (`-ffreestanding -fno-builtin -fno-stack-protector [-mno-red-zone]`) -> bare-metal `.o`/`.obj`
/// with ZERO `div_rt_*` and ZERO `libc` runtime dependencies!
pub fn compile_freestanding_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
    target_triple: &str,
    keep_c_path: Option<&Path>,
) -> Result<ReleaseBuildOutput, String> {
    let (c_source, exported_fns) = emit_freestanding_c_source(program, typed)?;
    let tmp_dir = std::env::temp_dir();
    let pid = std::process::id();
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let safe_mod: String = module_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let c_path = match keep_c_path {
        Some(p) => p.to_path_buf(),
        None => tmp_dir.join(format!("div_nostd_{safe_mod}_{pid}_{unique}.c")),
    };
    let ext = if target_triple.contains("windows") {
        "obj"
    } else {
        "o"
    };
    let obj_path = tmp_dir.join(format!("div_nostd_{safe_mod}_{pid}_{unique}.{ext}"));

    fs::write(&c_path, &c_source)
        .map_err(|e| format!("failed to write C intermediate `{}`: {e}", c_path.display()))?;
    let compiler = compile_c_to_freestanding_object(&c_path, &obj_path, target_triple)?;
    let obj_bytes = fs::read(&obj_path)
        .map_err(|e| format!("failed to read compiled object `{}`: {e}", obj_path.display()))?;
    let _ = fs::remove_file(&obj_path);
    if keep_c_path.is_none() {
        let _ = fs::remove_file(&c_path);
    }

    Ok(ReleaseBuildOutput {
        c_source,
        obj_bytes,
        exported_fns,
        compiler,
    })
}

/// Compiles a verified DIV program through freestanding C11 -> LLVM Clang `--target=wasm32 -O3 -msimd128` -> `.o`!
pub fn compile_wasm_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
    keep_c_path: Option<&Path>,
) -> Result<ReleaseBuildOutput, String> {
    let (c_source, exported_fns) = emit_wasm_c_source(program, typed)?;
    let (obj_bytes, compiler) =
        compile_c_source_temp(&c_source, module_name, keep_c_path, true)?;
    Ok(ReleaseBuildOutput {
        c_source,
        obj_bytes,
        exported_fns,
        compiler,
    })
}

/// Compiles a verified DIV program fused with a zero-header Node-API (N-API v8) native addon shim
/// in a single LLVM Clang `-O3 -march=native` translation unit so DIV functions inline into V8 callbacks!
pub fn compile_node_release_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
    keep_c_path: Option<&Path>,
) -> Result<ReleaseBuildOutput, String> {
    let (mut c_source, exported_fns) = emit_c_source(program, typed, true, false)?;
    if exported_fns.is_empty() {
        return Err("no exported functions found for `--for node`".to_string());
    }
    c_source.push('\n');
    c_source.push_str(&generate_napi_c_shim(&exported_fns, false)?);
    let (obj_bytes, compiler) =
        compile_c_source_temp(&c_source, module_name, keep_c_path, false)?;
    Ok(ReleaseBuildOutput {
        c_source,
        obj_bytes,
        exported_fns,
        compiler,
    })
}

/// Compiles a standalone zero-header Node-API (N-API v8) C11 shim `.obj` that calls into
/// Cranelift-compiled DIV `@export` functions (enabling fast `--dev` `div build --for node`!).
pub fn compile_napi_shim_object(
    exported_fns: &[ReleaseExportedFn],
    module_name: &str,
) -> Result<(Vec<u8>, ReleaseCompilerInfo), String> {
    let shim_c = generate_napi_c_shim(exported_fns, true)?;
    compile_c_source_temp(&shim_c, &format!("{module_name}_napi"), None, false)
}

/// Generates a 100% zero-header freestanding Node-API (N-API v8) C11 binding layer.
/// Supports zero-copy `Float64Array`/`BigInt64Array`/`BigUint64Array` slices (including in-place `mut Slice<T>`)
/// and throws proper JS `TypeError` exceptions on invalid argument counts or types.
pub fn generate_napi_c_shim(
    exported_fns: &[ReleaseExportedFn],
    standalone_unit: bool,
) -> Result<String, String> {
    let mut out = String::with_capacity(4096);
    out.push_str("/* === DIV Auto-Generated Zero-Header Node-API (N-API v8) Native Addon Shim === */\n");
    if standalone_unit {
        out.push_str(
            "typedef signed long long   div_i64;\n\
             typedef unsigned long long div_u64;\n\
             typedef double             div_f64;\n\
             typedef unsigned char      div_bool;\n\
             typedef unsigned long long div_usize;\n\
             #if defined(_WIN32)\n\
             int _fltused = 0;\n\
             #endif\n\n",
        );
    }

    out.push_str(
        "typedef struct napi_env__* div_napi_env;\n\
         typedef struct napi_value__* div_napi_value;\n\
         typedef struct napi_callback_info__* div_napi_cb_info;\n\
         typedef int div_napi_status;\n\
         typedef div_napi_value (*div_napi_callback)(div_napi_env env, div_napi_cb_info info);\n\n\
         /* Verified Node-API v8 constants (probed live on Node.js v22): */\n\
         enum { DIV_NAPI_BIGINT = 9 };\n\
         enum { DIV_NAPI_TA_FLOAT64 = 8, DIV_NAPI_TA_BIGINT64 = 9, DIV_NAPI_TA_BIGUINT64 = 10 };\n\n\
         extern div_napi_status napi_create_function(div_napi_env, const char*, div_usize, div_napi_callback, void*, div_napi_value*);\n\
         extern div_napi_status napi_set_named_property(div_napi_env, div_napi_value, const char*, div_napi_value);\n\
         extern div_napi_status napi_get_cb_info(div_napi_env, div_napi_cb_info, div_usize*, div_napi_value*, div_napi_value*, void**);\n\
         extern div_napi_status napi_typeof(div_napi_env, div_napi_value, int*);\n\
         extern div_napi_status napi_get_value_double(div_napi_env, div_napi_value, double*);\n\
         extern div_napi_status napi_create_double(div_napi_env, double, div_napi_value*);\n\
         extern div_napi_status napi_get_value_int64(div_napi_env, div_napi_value, div_i64*);\n\
         extern div_napi_status napi_create_int64(div_napi_env, div_i64, div_napi_value*);\n\
         extern div_napi_status napi_get_value_bigint_int64(div_napi_env, div_napi_value, div_i64*, div_bool*);\n\
         extern div_napi_status napi_get_value_bigint_uint64(div_napi_env, div_napi_value, div_u64*, div_bool*);\n\
         extern div_napi_status napi_get_value_bool(div_napi_env, div_napi_value, div_bool*);\n\
         extern div_napi_status napi_get_boolean(div_napi_env, div_bool, div_napi_value*);\n\
         extern div_napi_status napi_is_typedarray(div_napi_env, div_napi_value, div_bool*);\n\
         extern div_napi_status napi_get_typedarray_info(div_napi_env, div_napi_value, int*, div_usize*, void**, div_napi_value*, div_usize*);\n\
         extern div_napi_status napi_get_undefined(div_napi_env, div_napi_value*);\n\
         extern div_napi_status napi_throw_type_error(div_napi_env, const char*, const char*);\n\n",
    );

    if standalone_unit {
        for f in exported_fns {
            let ret_c = napi_abi_c_type(&f.ret)?;
            let mut plist = Vec::new();
            for p in &f.params {
                if let Some(elem) = slice_elem_type(&p.ty) {
                    let qual = if p.mode == ParamMode::Mut { "" } else { "const " };
                    let ec = napi_abi_c_type(elem)?;
                    plist.push(format!("{qual}{ec}*"));
                    plist.push("div_i64".to_string());
                } else {
                    plist.push(napi_abi_c_type(&p.ty)?.to_string());
                }
            }
            let pstr = if plist.is_empty() {
                "void".to_string()
            } else {
                plist.join(", ")
            };
            let _ = writeln!(out, "extern {ret_c} {}({pstr});", f.name);
        }
        out.push('\n');
    }

    for f in exported_fns {
        let safe = sanitize_ident(&f.name);
        let arity = f.params.len();
        let _ = writeln!(
            out,
            "static div_napi_value div_napi_wrap_{safe}(div_napi_env env, div_napi_cb_info info) {{"
        );
        if arity > 0 {
            let _ = writeln!(out, "    div_usize argc = {arity};");
            let _ = writeln!(out, "    div_napi_value argv[{arity}];");
            let _ = writeln!(out, "    napi_get_cb_info(env, info, &argc, argv, 0, 0);");
            let _ = writeln!(
                out,
                "    if (argc < {arity}) {{ napi_throw_type_error(env, \"ERR_DIV_ARGC\", \"DIV `{}` expected {arity} argument(s)\"); return 0; }}",
                f.name
            );
        }

        let mut call_args = Vec::new();
        for (idx, p) in f.params.iter().enumerate() {
            if let Some(elem) = slice_elem_type(&p.ty) {
                let (expected_ta, expected_name, ec) = match elem {
                    Type::F64 => ("DIV_NAPI_TA_FLOAT64", "Float64Array", "div_f64"),
                    Type::I64 => ("DIV_NAPI_TA_BIGINT64", "BigInt64Array", "div_i64"),
                    Type::U64 => ("DIV_NAPI_TA_BIGUINT64", "BigUint64Array", "div_u64"),
                    other => {
                        return Err(format!(
                            "unsupported Slice element type `{}` in `--for node` function `{}`",
                            other, f.name
                        ));
                    }
                };
                let qual = if p.mode == ParamMode::Mut { "" } else { "const " };
                let _ = writeln!(out, "    div_bool is_ta_{idx} = 0;");
                let _ = writeln!(out, "    napi_is_typedarray(env, argv[{idx}], &is_ta_{idx});");
                let _ = writeln!(
                    out,
                    "    if (!is_ta_{idx}) {{ napi_throw_type_error(env, \"ERR_DIV_TYPE\", \"argument `{}` expects {expected_name}\"); return 0; }}",
                    p.name
                );
                let _ = writeln!(out, "    int ta_ty_{idx} = -1; div_usize ta_len_{idx} = 0; void* ta_ptr_{idx} = 0;");
                let _ = writeln!(
                    out,
                    "    napi_get_typedarray_info(env, argv[{idx}], &ta_ty_{idx}, &ta_len_{idx}, &ta_ptr_{idx}, 0, 0);"
                );
                let _ = writeln!(
                    out,
                    "    if (ta_ty_{idx} != {expected_ta}) {{ napi_throw_type_error(env, \"ERR_DIV_TYPE\", \"argument `{}` expects {expected_name}\"); return 0; }}",
                    p.name
                );
                call_args.push(format!("({qual}{ec}*)ta_ptr_{idx}"));
                call_args.push(format!("(div_i64)ta_len_{idx}"));
            } else {
                match &p.ty {
                    Type::F64 => {
                        let _ = writeln!(out, "    div_f64 a_{idx} = 0.0;");
                        let _ = writeln!(
                            out,
                            "    if (napi_get_value_double(env, argv[{idx}], &a_{idx}) != 0) {{ napi_throw_type_error(env, \"ERR_DIV_TYPE\", \"argument `{}` expects number\"); return 0; }}",
                            p.name
                        );
                        call_args.push(format!("a_{idx}"));
                    }
                    Type::I64 => {
                        let _ = writeln!(out, "    int vt_{idx} = 0; div_i64 a_{idx} = 0;");
                        let _ = writeln!(out, "    napi_typeof(env, argv[{idx}], &vt_{idx});");
                        let _ = writeln!(
                            out,
                            "    if (vt_{idx} == DIV_NAPI_BIGINT) {{ div_bool ll_{idx} = 0; napi_get_value_bigint_int64(env, argv[{idx}], &a_{idx}, &ll_{idx}); }} else if (napi_get_value_int64(env, argv[{idx}], &a_{idx}) != 0) {{ napi_throw_type_error(env, \"ERR_DIV_TYPE\", \"argument `{}` expects number or bigint\"); return 0; }}",
                            p.name
                        );
                        call_args.push(format!("a_{idx}"));
                    }
                    Type::U64 => {
                        let _ = writeln!(out, "    int vt_{idx} = 0; div_u64 a_{idx} = 0;");
                        let _ = writeln!(out, "    napi_typeof(env, argv[{idx}], &vt_{idx});");
                        let _ = writeln!(
                            out,
                            "    if (vt_{idx} == DIV_NAPI_BIGINT) {{ div_bool ll_{idx} = 0; napi_get_value_bigint_uint64(env, argv[{idx}], &a_{idx}, &ll_{idx}); }} else {{ div_i64 tmp_{idx} = 0; if (napi_get_value_int64(env, argv[{idx}], &tmp_{idx}) != 0) {{ napi_throw_type_error(env, \"ERR_DIV_TYPE\", \"argument `{}` expects number or bigint\"); return 0; }} a_{idx} = (div_u64)tmp_{idx}; }}",
                            p.name
                        );
                        call_args.push(format!("a_{idx}"));
                    }
                    Type::Bool => {
                        let _ = writeln!(out, "    div_bool a_{idx} = 0;");
                        let _ = writeln!(
                            out,
                            "    if (napi_get_value_bool(env, argv[{idx}], &a_{idx}) != 0) {{ napi_throw_type_error(env, \"ERR_DIV_TYPE\", \"argument `{}` expects boolean\"); return 0; }}",
                            p.name
                        );
                        call_args.push(format!("a_{idx}"));
                    }
                    other => {
                        return Err(format!(
                            "unsupported parameter type `{}` in `--for node` function `{}`",
                            other, f.name
                        ));
                    }
                }
            }
        }

        let call_expr = format!("{}({})", f.name, call_args.join(", "));
        let _ = writeln!(out, "    div_napi_value out_val = 0;");
        match &f.ret {
            Type::Void => {
                let _ = writeln!(out, "    {call_expr};");
                let _ = writeln!(out, "    napi_get_undefined(env, &out_val);");
            }
            Type::F64 => {
                let _ = writeln!(out, "    div_f64 res = {call_expr};");
                let _ = writeln!(out, "    napi_create_double(env, res, &out_val);");
            }
            Type::I64 => {
                let _ = writeln!(out, "    div_i64 res = {call_expr};");
                let _ = writeln!(out, "    napi_create_int64(env, res, &out_val);");
            }
            Type::U64 => {
                let _ = writeln!(out, "    div_u64 res = {call_expr};");
                let _ = writeln!(out, "    napi_create_int64(env, (div_i64)res, &out_val);");
            }
            Type::Bool => {
                let _ = writeln!(out, "    div_bool res = {call_expr};");
                let _ = writeln!(out, "    napi_get_boolean(env, res ? 1 : 0, &out_val);");
            }
            other => {
                return Err(format!(
                    "unsupported return type `{}` in `--for node` function `{}`",
                    other, f.name
                ));
            }
        }
        let _ = writeln!(out, "    return out_val;\n}}\n");
    }

    out.push_str(
        "#if defined(_WIN32)\n\
         __declspec(dllexport)\n\
         #else\n\
         __attribute__((visibility(\"default\")))\n\
         #endif\n\
         div_napi_value napi_register_module_v1(div_napi_env env, div_napi_value exports) {\n\
             div_napi_value fn_val = 0;\n",
    );
    for f in exported_fns {
        let safe = sanitize_ident(&f.name);
        let _ = writeln!(
            out,
            "    napi_create_function(env, \"{}\", (div_usize)-1, div_napi_wrap_{safe}, 0, &fn_val);",
            f.name
        );
        let _ = writeln!(
            out,
            "    napi_set_named_property(env, exports, \"{}\", fn_val);",
            f.name
        );
    }
    out.push_str("    return exports;\n}\n");
    Ok(out)
}

fn napi_abi_c_type(ty: &Type) -> Result<&'static str, String> {
    match ty {
        Type::Void => Ok("void"),
        Type::F64 => Ok("div_f64"),
        Type::I64 => Ok("div_i64"),
        Type::U64 => Ok("div_u64"),
        Type::Bool => Ok("div_bool"),
        other => Err(format!("unsupported N-API ABI type `{other}`")),
    }
}

// ============================================================================
// Internal C11 Emitter State
// ============================================================================

#[derive(Clone)]
struct CVar {
    c_name: String,
    ty: Type,
    owned: bool,
    is_ptr: bool,
    /// For `Slice<T>` flattened into `(ptr, len)` parameters
    slice_len_c: Option<String>,
}

#[derive(Clone)]
struct CSoaCursor {
    idx_c: String,
    col_c_names: HashMap<String, String>,
}

#[derive(Clone)]
struct CLoopInfo {
    scope_depth: usize,
    continue_label: Option<String>,
}

struct CEmitter<'a> {
    typed: &'a TypedProgram,
    aot_dll_mode: bool,
    emit_exe_entry: bool,
    emit_bench_entry: bool,
    target: CEmitTarget,
    exported_fns: Vec<ReleaseExportedFn>,
    fn_c_names: HashMap<String, String>,
    fn_param_modes: HashMap<String, Vec<ParamMode>>,

    prelude: String,
    type_defs: String,
    drop_helpers: String,
    fn_decls: String,
    thunk_defs: String,
    fn_defs: String,

    // Active function state
    body: String,
    indent: usize,
    tmp_id: usize,
    thunk_id: usize,
    vars: Vec<Vec<(String, CVar)>>,
    soa_cursors: HashMap<String, CSoaCursor>,
    loop_stack: Vec<CLoopInfo>,
    cur_ret_ty: Type,
    thunk_mode: bool,
    has_arena_head: bool,
    terminated: bool,
}

impl<'a> CEmitter<'a> {
    fn new(
        typed: &'a TypedProgram,
        aot_dll_mode: bool,
        emit_exe_entry: bool,
        emit_bench_entry: bool,
        target: CEmitTarget,
    ) -> Self {
        Self {
            typed,
            aot_dll_mode,
            emit_exe_entry,
            emit_bench_entry,
            target,
            exported_fns: Vec::new(),
            fn_c_names: HashMap::new(),
            fn_param_modes: HashMap::new(),
            prelude: String::with_capacity(4096),
            type_defs: String::new(),
            drop_helpers: String::new(),
            fn_decls: String::new(),
            thunk_defs: String::new(),
            fn_defs: String::with_capacity(8192),
            body: String::new(),
            indent: 1,
            tmp_id: 0,
            thunk_id: 0,
            vars: Vec::new(),
            soa_cursors: HashMap::new(),
            loop_stack: Vec::new(),
            cur_ret_ty: Type::Void,
            thunk_mode: false,
            has_arena_head: false,
            terminated: false,
        }
    }

    fn finish(self) -> String {
        let mut out = String::with_capacity(
            self.prelude.len()
                + self.type_defs.len()
                + self.drop_helpers.len()
                + self.fn_decls.len()
                + self.thunk_defs.len()
                + self.fn_defs.len()
                + 256,
        );
        out.push_str(&self.prelude);
        out.push_str(&self.type_defs);
        out.push_str(&self.drop_helpers);
        out.push_str(&self.fn_decls);
        out.push_str(&self.thunk_defs);
        out.push_str(&self.fn_defs);
        out
    }

    fn next_tmp(&mut self, prefix: &str) -> String {
        self.tmp_id += 1;
        format!("_{prefix}_{}", self.tmp_id)
    }

    fn pad(&self) -> String {
        "    ".repeat(self.indent)
    }

    fn push_line(&mut self, line: &str) {
        let p = self.pad();
        let _ = writeln!(self.body, "{p}{line}");
    }

    fn expr_type(&self, span: divc_span::Span) -> Type {
        self.typed
            .expr_types
            .get(&span)
            .cloned()
            .unwrap_or(Type::I64)
    }

    fn push_scope(&mut self) {
        self.vars.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        self.vars.pop();
    }

    fn define_var(&mut self, name: String, info: CVar) {
        if let Some(s) = self.vars.last_mut() {
            s.push((name, info));
        }
    }

    fn lookup_var(&self, name: &str) -> Option<CVar> {
        for s in self.vars.iter().rev() {
            for (k, v) in s.iter().rev() {
                if k == name {
                    return Some(v.clone());
                }
            }
        }
        None
    }

    fn emit_program(&mut self, program: &Program) -> Result<(), String> {
        self.emit_prelude();
        self.emit_user_types();
        self.emit_recursive_drop_helpers();

        // Pass 1: Assign C symbol names & emit forward declarations for all DIV functions
        for item in &program.items {
            if let Item::Function(f) = item {
                let sig = self
                    .typed
                    .functions
                    .get(&f.name.name)
                    .ok_or_else(|| format!("missing signature for `{}`", f.name.name))?;
                let export_targets = extract_export_targets(&f.attrs);
                let is_exported = !export_targets.is_empty() || (self.aot_dll_mode && f.is_pub);
                let c_name = if is_exported {
                    f.name.name.clone()
                } else {
                    format!("div_fn_{}", sanitize_ident(&f.name.name))
                };
                self.fn_c_names.insert(f.name.name.clone(), c_name.clone());
                self.fn_param_modes.insert(
                    f.name.name.clone(),
                    sig.params.iter().map(|p| p.mode).collect(),
                );
                if is_exported {
                    self.exported_fns.push(ReleaseExportedFn {
                        name: f.name.name.clone(),
                        targets: if export_targets.is_empty() {
                            vec!["c".to_string()]
                        } else {
                            export_targets
                        },
                        params: sig.params.clone(),
                        ret: sig.ret.clone(),
                    });
                }

                let decl = self.format_fn_header(&c_name, &sig.params, &sig.ret, is_exported);
                let _ = writeln!(self.fn_decls, "{decl};");
            }
        }
        self.fn_decls.push('\n');

        // Pass 2: Compile every function body
        for item in &program.items {
            if let Item::Function(f) = item {
                self.compile_fn(f)?;
            }
        }

        // Optional standalone native executable OS entry wrapper (Windows `div_exe_entry` / POSIX `main`)
        if self.emit_exe_entry {
            let Some(main_c) = self.fn_c_names.get("main").cloned() else {
                return Err("standalone `--exe` build requires a `fn main()` function".to_string());
            };
            let _ = writeln!(self.fn_defs, "#if defined(_WIN32)");
            let _ = writeln!(self.fn_defs, "void div_exe_entry(void) {{");
            let _ = writeln!(self.fn_defs, "    {main_c}();");
            let _ = writeln!(self.fn_defs, "    div_rt_exit(0);");
            let _ = writeln!(self.fn_defs, "}}");
            let _ = writeln!(self.fn_defs, "#else");
            let _ = writeln!(self.fn_defs, "int main(void) {{");
            let _ = writeln!(self.fn_defs, "    {main_c}();");
            let _ = writeln!(self.fn_defs, "    return 0;");
            let _ = writeln!(self.fn_defs, "}}");
            let _ = writeln!(self.fn_defs, "#endif");
        } else if self.emit_bench_entry {
            let mut bench_entries: Vec<(String, String)> = Vec::new();
            for item in &program.items {
                if let Item::Bench(b) = item {
                    let idx = bench_entries.len();
                    let sym = format!("div_bench_{idx}");
                    self.compile_bench(b, &sym)?;
                    bench_entries.push((b.name.clone(), sym));
                }
            }
            let _ = writeln!(self.fn_defs, "static int div_run_all_benches(void) {{");
            if bench_entries.is_empty() {
                let _ = writeln!(self.fn_defs, "    return 0;");
            } else {
                let _ = writeln!(self.fn_defs, "    static const div_bench_entry entries[] = {{");
                for (name, sym) in &bench_entries {
                    let esc = escape_c_string(name);
                    let len = name.len();
                    let _ = writeln!(self.fn_defs, "        {{ \"{esc}\", {len}ULL, {sym} }},");
                }
                let _ = writeln!(self.fn_defs, "    }};");
                let _ = writeln!(
                    self.fn_defs,
                    "    return div_rt_bench_run_suite(entries, {}ULL);",
                    bench_entries.len()
                );
            }
            let _ = writeln!(self.fn_defs, "}}");
            let _ = writeln!(self.fn_defs, "#if defined(_WIN32)");
            let _ = writeln!(self.fn_defs, "void div_exe_entry(void) {{");
            let _ = writeln!(self.fn_defs, "    int rc = div_run_all_benches();");
            let _ = writeln!(self.fn_defs, "    div_rt_exit(rc);");
            let _ = writeln!(self.fn_defs, "}}");
            let _ = writeln!(self.fn_defs, "#else");
            let _ = writeln!(self.fn_defs, "int main(void) {{");
            let _ = writeln!(self.fn_defs, "    return div_run_all_benches();");
            let _ = writeln!(self.fn_defs, "}}");
            let _ = writeln!(self.fn_defs, "#endif");
        }

        Ok(())
    }

    fn emit_prelude(&mut self) {
        if self.target == CEmitTarget::Freestanding {
            self.prelude.push_str(
                r#"/* Auto-generated by DIV Compiler (divc v1.1.0 — div_abi_v1 Freestanding no_std Bare-Metal) */
/* ZERO libc headers. ZERO runtime library dependencies. VRA guarantees zero aliasing -> __restrict__ SIMD! */

typedef signed long long   div_i64;
typedef unsigned long long div_u64;
typedef signed int         div_i32;
typedef unsigned int       div_u32;
typedef unsigned short     div_u16;
typedef unsigned char      div_u8;
typedef double             div_f64;
typedef unsigned char      div_bool;
#if defined(__wasm__) || defined(__ILP32__)
typedef unsigned long      div_usize;
#else
typedef unsigned long long div_usize;
#endif

#if defined(__clang__) || defined(__GNUC__)
#define DIV_RESTRICT __restrict__
#define DIV_ASSUME_ALIGNED(p, a) __builtin_assume_aligned((p), (a))
#define DIV_INLINE static inline __attribute__((always_inline))
#else
#define DIV_RESTRICT __restrict
#define DIV_ASSUME_ALIGNED(p, a) (p)
#define DIV_INLINE static __forceinline
#endif

#if defined(_WIN32) && !defined(__wasm__)
int _fltused = 0;
#endif

typedef struct { const char* ptr; div_i64 len; } div_str;
typedef struct { div_u64 tag; div_u64 val; } div_res;

DIV_INLINE div_u64 div_f64_to_u64(div_f64 f) {
    union { div_f64 f; div_u64 u; } x;
    x.f = f;
    return x.u;
}
DIV_INLINE div_f64 div_u64_to_f64(div_u64 u) {
    union { div_f64 f; div_u64 u; } x;
    x.u = u;
    return x.f;
}

DIV_INLINE void div_freestanding_trap(void) {
#if defined(__clang__) || defined(__GNUC__)
    __builtin_trap();
#else
    *(volatile unsigned char*)0 = 0;
#endif
}

#if defined(__clang__) || defined(__GNUC__)
DIV_INLINE div_u64 div_black_box_u64(div_u64 x) { __asm__ volatile("" : "+r"(x) : : "memory"); return x; }
#if defined(__x86_64__) || defined(__i386__)
DIV_INLINE div_f64 div_black_box_f64(div_f64 x) { __asm__ volatile("" : "+x"(x) : : "memory"); return x; }
#elif defined(__aarch64__)
DIV_INLINE div_f64 div_black_box_f64(div_f64 x) { __asm__ volatile("" : "+w"(x) : : "memory"); return x; }
#else
DIV_INLINE div_f64 div_black_box_f64(div_f64 x) { volatile div_f64 v = x; return v; }
#endif
#else
DIV_INLINE div_u64 div_black_box_u64(div_u64 x) { volatile div_u64 v = x; return v; }
DIV_INLINE div_f64 div_black_box_f64(div_f64 x) { volatile div_f64 v = x; return v; }
#endif

"#,
            );
            return;
        }
        self.prelude.push_str(
            r#"/* Auto-generated by DIV Compiler (divc v1.1.0 — div_abi_v1 Dual-Backend LLVM --release / WASM32) */
/* Zero CRT headers required. VRA guarantees zero aliasing -> __restrict__ SIMD enabled! */

typedef signed long long   div_i64;
typedef unsigned long long div_u64;
typedef signed int         div_i32;
typedef unsigned int       div_u32;
typedef unsigned short     div_u16;
typedef unsigned char      div_u8;
typedef double             div_f64;
typedef unsigned char      div_bool;
#if defined(__wasm__)
typedef unsigned long      div_usize;
#else
typedef unsigned long long div_usize;
#endif

#if defined(__clang__) || defined(__GNUC__)
#define DIV_RESTRICT __restrict__
#define DIV_ASSUME_ALIGNED(p, a) __builtin_assume_aligned((p), (a))
#define DIV_INLINE static inline __attribute__((always_inline))
#else
#define DIV_RESTRICT __restrict
#define DIV_ASSUME_ALIGNED(p, a) (p)
#define DIV_INLINE static __forceinline
#endif

#if defined(_WIN32) && !defined(__wasm__)
int _fltused = 0;
#endif
"#,
        );
        if self.target == CEmitTarget::Wasm32 {
            self.prelude.push_str(
                r#"
/* Built-in O(1) Linear-Memory Bump Arena for WebAssembly (`Slice<T>` & zero-leak scratch!) */
extern unsigned char __heap_base;
static unsigned int div_wasm_heap_ptr = 0;

__attribute__((export_name("div_wasm_alloc")))
unsigned int div_wasm_alloc(unsigned int size) {
    unsigned int base = ((unsigned int)(div_usize)&__heap_base + 15u) & ~15u;
    if (div_wasm_heap_ptr < base) {
        div_wasm_heap_ptr = base;
    }
    unsigned int aligned = (size + 15u) & ~15u;
    if (aligned == 0u) {
        aligned = 16u;
    }
    unsigned int ptr = div_wasm_heap_ptr;
    unsigned int next = ptr + aligned;
    unsigned int cur_bytes = (unsigned int)__builtin_wasm_memory_size(0) * 65536u;
    if (next > cur_bytes) {
        unsigned int needed_pages = ((next - cur_bytes) + 65535u) / 65536u;
        if (__builtin_wasm_memory_grow(0, needed_pages) == -1) {
            return 0u;
        }
    }
    div_wasm_heap_ptr = next;
    return ptr;
}

__attribute__((export_name("div_wasm_reset")))
void div_wasm_reset(void) {
    div_wasm_heap_ptr = ((unsigned int)(div_usize)&__heap_base + 15u) & ~15u;
}

__attribute__((export_name("div_wasm_heap_used")))
unsigned int div_wasm_heap_used(void) {
    unsigned int base = ((unsigned int)(div_usize)&__heap_base + 15u) & ~15u;
    if (div_wasm_heap_ptr <= base) {
        return 0u;
    }
    return div_wasm_heap_ptr - base;
}
"#,
            );
        }
        self.prelude.push_str(
            r#"
typedef struct { const char* ptr; div_i64 len; } div_str;
typedef struct { div_u64 tag; div_u64 val; } div_res;
typedef struct { char* ptr; char* end; div_usize chunk_id; } div_arena_head;
typedef struct { div_i64 len; div_i64 cap; char* ptr; } div_string_hdr;
typedef struct { div_i64 len; div_i64 cap; div_u64* data; } div_vec_hdr;
typedef struct { div_i64 len; div_i64 cap; div_i64 num_cols; void** cols; } div_table_hdr;

DIV_INLINE div_u64 div_f64_to_u64(div_f64 f) {
    union { div_f64 f; div_u64 u; } x;
    x.f = f;
    return x.u;
}
DIV_INLINE div_f64 div_u64_to_f64(div_u64 u) {
    union { div_f64 f; div_u64 u; } x;
    x.u = u;
    return x.f;
}

/* External DIV Runtime FFI (`div_rt.dll`) — lazily referenced; pure compute DLLs import 0! */
extern div_arena_head* div_rt_arena_head(void);
extern void* div_rt_region_alloc_slow(div_usize size);
extern void div_rt_region_exit_slow(char* saved_ptr, div_usize saved_chunk);
extern void div_rt_print_str(const char* ptr, div_usize len);
extern void div_rt_print_string(void* s);
extern void div_rt_print_i64(div_i64 v);
extern void div_rt_print_u64(div_u64 v);
extern void div_rt_print_f64(div_f64 v);
extern void div_rt_print_bool(div_bool v);
extern void div_rt_print_space(void);
extern void div_rt_print_newline(void);
extern div_bool div_rt_assert(div_bool cond);
extern div_bool div_rt_assert_msg(div_bool cond, const char* ptr, div_i64 len);
extern void div_rt_exit(int code);
extern div_f64 div_rt_now_ms(void);
extern div_i64 div_rt_live_allocs(void);
extern void* div_rt_table_new(div_i64 num_cols, div_i64 cap);
extern void div_rt_table_grow(void* t);
extern void div_rt_table_free(void* t);
extern void* div_rt_str_new(void);
extern void* div_rt_str_from(const char* ptr, div_usize len);
extern void div_rt_str_push_str(void* s, const char* ptr, div_usize len);
extern void div_rt_str_push_string(void* s, void* other);
extern void div_rt_str_push_i64(void* s, div_i64 v);
extern div_bool div_rt_str_equals(void* s, const char* ptr, div_usize len);
extern div_bool div_rt_str_contains(void* s, const char* ptr, div_usize len);
extern void div_rt_str_free(void* s);
extern void* div_rt_vec_new(void);
extern void* div_rt_vec_new_with_drop(void* elem_drop);
extern void div_rt_vec_push(void* v, div_u64 val);
extern void div_rt_vec_set(void* v, div_i64 idx, div_u64 val);
extern div_u64 div_rt_vec_pop(void* v);
extern void div_rt_vec_free(void* v);
extern void* div_rt_map_str_new(void);
extern void* div_rt_map_str_new_with_drop(void* val_drop);
extern void div_rt_map_str_set(void* m, const char* kp, div_usize kl, div_u64 val);
extern div_u64 div_rt_map_str_get(void* m, const char* kp, div_usize kl);
extern div_bool div_rt_map_str_has(void* m, const char* kp, div_usize kl);
extern div_i64 div_rt_map_str_len(void* m);
extern void div_rt_map_str_free(void* m);
extern void* div_rt_map_i64_new(void);
extern void* div_rt_map_i64_new_with_drop(void* val_drop);
extern void div_rt_map_i64_set(void* m, div_i64 k, div_u64 val);
extern div_u64 div_rt_map_i64_get(void* m, div_i64 k);
extern div_bool div_rt_map_i64_has(void* m, div_i64 k);
extern div_i64 div_rt_map_i64_len(void* m);
extern void div_rt_map_i64_free(void* m);
extern void div_rt_fs_read_to_string(div_res* out, const char* pp, div_usize pl);
extern void div_rt_fs_write_string(div_res* out, const char* pp, div_usize pl, const char* dp, div_usize dl);
extern void div_rt_fs_append_string(div_res* out, const char* pp, div_usize pl, const char* dp, div_usize dl);
extern div_bool div_rt_fs_exists(const char* pp, div_usize pl);
extern void div_rt_fs_remove(div_res* out, const char* pp, div_usize pl);
extern void div_rt_env_get(div_res* out, const char* kp, div_usize kl);
extern void div_rt_env_set(const char* kp, div_usize kl, const char* vp, div_usize vl);
extern div_i64 div_rt_env_args_count(void);
extern void div_rt_env_arg(div_res* out, div_i64 idx);
extern void div_rt_env_cwd(div_res* out);
extern void div_rt_json_parse(div_res* out, const char* p, div_usize l);
extern void* div_rt_json_object(void);
extern void* div_rt_json_array(void);
extern void div_rt_json_free(void* v);
extern div_i64 div_rt_json_len(void* v);
extern div_bool div_rt_json_is_null(void* v);
extern div_bool div_rt_json_has(void* v, const char* kp, div_usize kl);
extern void div_rt_json_get(div_res* out, void* v, const char* kp, div_usize kl);
extern void div_rt_json_get_str(div_res* out, void* v, const char* kp, div_usize kl);
extern void div_rt_json_get_i64(div_res* out, void* v, const char* kp, div_usize kl);
extern void div_rt_json_get_f64(div_res* out, void* v, const char* kp, div_usize kl);
extern void div_rt_json_get_bool(div_res* out, void* v, const char* kp, div_usize kl);
extern void div_rt_json_at(div_res* out, void* v, div_i64 idx);
extern void div_rt_json_at_i64(div_res* out, void* v, div_i64 idx);
extern void div_rt_json_at_str(div_res* out, void* v, div_i64 idx);
extern void div_rt_json_as_str(div_res* out, void* v);
extern void div_rt_json_as_i64(div_res* out, void* v);
extern void div_rt_json_as_f64(div_res* out, void* v);
extern void div_rt_json_as_bool(div_res* out, void* v);
extern void div_rt_json_set_str(void* v, const char* kp, div_usize kl, const char* vp, div_usize vl);
extern void div_rt_json_set_i64(void* v, const char* kp, div_usize kl, div_i64 val);
extern void div_rt_json_set_f64(void* v, const char* kp, div_usize kl, div_f64 val);
extern void div_rt_json_set_bool(void* v, const char* kp, div_usize kl, div_bool val);
extern void div_rt_json_set_null(void* v, const char* kp, div_usize kl);
extern void div_rt_json_set_val(void* v, const char* kp, div_usize kl, void* child);
extern void div_rt_json_push_str(void* v, const char* vp, div_usize vl);
extern void div_rt_json_push_i64(void* v, div_i64 val);
extern void div_rt_json_push_f64(void* v, div_f64 val);
extern void div_rt_json_push_bool(void* v, div_bool val);
extern void div_rt_json_push_val(void* v, void* child);
extern void* div_rt_json_stringify(void* v);
extern void* div_rt_http_server_new(const char* ap, div_usize al);
extern void* div_rt_http_server_get(void* srv, const char* pp, div_usize pl, void* handler);
extern void* div_rt_http_server_post(void* srv, const char* pp, div_usize pl, void* handler);
extern void* div_rt_http_server_put(void* srv, const char* pp, div_usize pl, void* handler);
extern void* div_rt_http_server_delete(void* srv, const char* pp, div_usize pl, void* handler);
extern void div_rt_http_server_listen(void* srv);
extern void div_rt_http_server_serve_n(void* srv, div_i64 n);
extern void* div_rt_http_req_method(const void* req);
extern void* div_rt_http_req_path(const void* req);
extern void* div_rt_http_req_body(const void* req);
extern div_i64 div_rt_http_req_query_i64(const void* req, const char* kp, div_usize kl);
extern void div_rt_http_req_query(div_res* out, const void* req, const char* kp, div_usize kl);
extern void div_rt_http_req_header(div_res* out, const void* req, const char* np, div_usize nl);
extern void div_rt_http_req_json(div_res* out, const void* req);
extern void div_rt_http_res_header(void* res, const char* np, div_usize nl, const char* vp, div_usize vl);
extern void div_rt_http_res_json(void* res, div_i64 status, const char* bp, div_usize bl);
extern void div_rt_http_res_send_json(void* res, div_i64 status, void* jval);
extern void div_rt_http_res_text(void* res, div_i64 status, const char* bp, div_usize bl);
extern void div_rt_http_res_json_i64(void* res, div_i64 status, const char* kp, div_usize kl, div_i64 val);
extern void* div_rt_scope_enter(void);
extern void* div_rt_scope_spawn(void* scope, div_u64 (*thunk)(void*), const void* env, div_usize env_sz);
extern void div_rt_scope_exit(void* scope);
extern div_u64 div_rt_task_join(void* task);
extern void div_rt_task_free(void* task);
extern void* div_rt_sret_box_alloc(div_usize sz);
extern void div_rt_sret_box_free(void* ptr, div_usize sz);
extern void div_rt_sleep_ms(div_i64 ms);
extern div_i64 div_rt_thread_id(void);
extern void* div_rt_shared_new(div_u64 payload, void* drop_fn);
extern void* div_rt_shared_clone(void* s);
extern div_u64 div_rt_shared_get(const void* s);
extern void* div_rt_shared_get_string(const void* s);
extern void div_rt_shared_set(void* s, div_u64 val);
extern div_i64 div_rt_shared_ref_count(const void* s);
extern div_bool div_rt_shared_is_unique(const void* s);
extern void div_rt_shared_drop(void* s);
extern void div_rt_tcp_bind(div_res* out, const char* ap, div_usize al);
extern div_i64 div_rt_tcp_listener_port(const void* l);
extern void div_rt_tcp_accept(div_res* out, void* l);
extern void div_rt_tcp_listener_close(void* l);
extern void div_rt_tcp_connect(div_res* out, const char* ap, div_usize al);
extern void div_rt_tcp_write(div_res* out, void* s, const char* dp, div_usize dl);
extern void div_rt_tcp_read_line(div_res* out, void* s);
extern void div_rt_tcp_read_bytes(div_res* out, void* s, div_i64 max_len);
extern void div_rt_tcp_stream_close(void* s);
extern void div_rt_db_open(div_res* out, const char* pp, div_usize pl);
extern void div_rt_db_set(div_res* out, void* db, const char* kp, div_usize kl, const char* vp, div_usize vl);
extern void div_rt_db_set_i64(div_res* out, void* db, const char* kp, div_usize kl, div_i64 val);
extern void div_rt_db_get(div_res* out, void* db, const char* kp, div_usize kl);
extern void div_rt_db_get_i64(div_res* out, void* db, const char* kp, div_usize kl);
extern div_bool div_rt_db_has(const void* db, const char* kp, div_usize kl);
extern void div_rt_db_delete(div_res* out, void* db, const char* kp, div_usize kl);
extern div_i64 div_rt_db_len(const void* db);
extern void div_rt_db_compact(div_res* out, void* db);
extern void div_rt_db_close(void* db);
extern void div_rt_redis_connect(div_res* out, const char* ap, div_usize al);
extern void div_rt_redis_ping(div_res* out, void* r);
extern void div_rt_redis_set(div_res* out, void* r, const char* kp, div_usize kl, const char* vp, div_usize vl);
extern void div_rt_redis_get(div_res* out, void* r, const char* kp, div_usize kl);
extern void div_rt_redis_incr(div_res* out, void* r, const char* kp, div_usize kl);
extern void div_rt_redis_del(div_res* out, void* r, const char* kp, div_usize kl);
extern void div_rt_redis_close(void* r);
extern void div_rt_pg_connect(div_res* out, const char* up, div_usize ul);
extern void div_rt_pg_ping(div_res* out, void* c);
extern void div_rt_pg_exec(div_res* out, void* c, const char* sp, div_usize sl);
extern void div_rt_pg_exec_param(div_res* out, void* c, const char* sp, div_usize sl, const char* pp, div_usize pl);
extern void div_rt_pg_query(div_res* out, void* c, const char* sp, div_usize sl);
extern void div_rt_pg_query_param(div_res* out, void* c, const char* sp, div_usize sl, const char* pp, div_usize pl);
extern void div_rt_pg_close(void* c);
extern div_i64 div_rt_pg_rows_len(const void* r);
extern div_i64 div_rt_pg_rows_cols(const void* r);
extern void* div_rt_pg_rows_col_name(const void* r, div_i64 col);
extern void* div_rt_pg_rows_get_str(const void* r, div_i64 row, div_i64 col);
extern void div_rt_pg_rows_get_i64(div_res* out, const void* r, div_i64 row, div_i64 col);
extern div_bool div_rt_pg_rows_is_null(const void* r, div_i64 row, div_i64 col);
extern void div_rt_pg_rows_free(void* r);
extern void div_rt_tls_connect(div_res* out, const char* hp, div_usize hl, div_i64 port);
extern void div_rt_tls_connect_insecure(div_res* out, const char* hp, div_usize hl, div_i64 port);
extern void div_rt_tls_write(div_res* out, void* s, const char* dp, div_usize dl);
extern void div_rt_tls_read_line(div_res* out, void* s);
extern void div_rt_tls_read_bytes(div_res* out, void* s, div_i64 max_len);
extern void div_rt_tls_close(void* s);
extern void div_rt_tls_https_get(div_res* out, const char* up, div_usize ul);
extern void div_rt_tls_https_get_insecure(div_res* out, const char* up, div_usize ul);
extern void div_rt_tls_https_post(div_res* out, const char* up, div_usize ul, const char* bp, div_usize bl, const char* cp, div_usize cl);
typedef struct { const char* name_ptr; div_usize name_len; void (*func)(void); } div_bench_entry;
extern int div_rt_bench_run_suite(const div_bench_entry* entries, div_usize count);
#if (defined(__clang__) || defined(__GNUC__)) && !defined(__wasm__)
DIV_INLINE div_u64 div_black_box_u64(div_u64 x) { __asm__ volatile("" : "+r"(x) : : "memory"); return x; }
#if defined(__x86_64__) || defined(__i386__)
DIV_INLINE div_f64 div_black_box_f64(div_f64 x) { __asm__ volatile("" : "+x"(x) : : "memory"); return x; }
#elif defined(__aarch64__)
DIV_INLINE div_f64 div_black_box_f64(div_f64 x) { __asm__ volatile("" : "+w"(x) : : "memory"); return x; }
#else
DIV_INLINE div_f64 div_black_box_f64(div_f64 x) { volatile div_f64 v = x; return v; }
#endif
#else
extern div_u64 div_rt_black_box_u64(div_u64 x);
extern div_f64 div_rt_black_box_f64(div_f64 x);
#define div_black_box_u64 div_rt_black_box_u64
#define div_black_box_f64 div_rt_black_box_f64
#endif

DIV_INLINE void* div_arena_alloc_fast(div_arena_head* head, div_usize size) {
    div_usize aligned = ((size < 8 ? 8 : size) + 7u) & ~(div_usize)7u;
    char* cur = head->ptr;
    char* next = cur + aligned;
    if (next <= head->end) {
        head->ptr = next;
        return (void*)cur;
    }
    return div_rt_region_alloc_slow(aligned);
}

"#,
        );
    }

    fn emit_user_types(&mut self) {
        // Topological sort structs so nested struct fields are always defined before their parents!
        let mut names: Vec<String> = self.typed.structs.keys().cloned().collect();
        names.sort();
        let mut emitted = HashSet::new();
        let mut ordered = Vec::new();
        for name in &names {
            self.topo_visit_struct(name, &mut emitted, &mut ordered);
        }

        for sname in &ordered {
            if let Some(sinfo) = self.typed.structs.get(sname) {
                let c_ty = struct_c_type(sname);
                let _ = writeln!(self.type_defs, "typedef struct {c_ty} {{");
                if sinfo.fields.is_empty() {
                    let _ = writeln!(self.type_defs, "    div_i64 _dummy;");
                } else {
                    for (fname, fty) in &sinfo.fields {
                        let c_fty = self.c_type(fty);
                        let _ = writeln!(self.type_defs, "    {c_fty} f_{};", sanitize_ident(fname));
                    }
                }
                let _ = writeln!(self.type_defs, "}} {c_ty};\n");
            }
        }

        // Emit tagged-union structs for user `enum` declarations
        let mut enames: Vec<String> = self.typed.enums.keys().cloned().collect();
        enames.sort();
        for ename in &enames {
            if let Some(einfo) = self.typed.enums.get(ename) {
                let c_ty = enum_c_type(ename);
                let _ = writeln!(self.type_defs, "typedef struct {c_ty} {{");
                let _ = writeln!(self.type_defs, "    div_i64 tag;");
                let has_payload = einfo.variants.iter().any(|v| !v.fields.is_empty());
                if has_payload {
                    let _ = writeln!(self.type_defs, "    union {{");
                    for (v_idx, vinfo) in einfo.variants.iter().enumerate() {
                        if !vinfo.fields.is_empty() {
                            let _ = writeln!(self.type_defs, "        struct {{");
                            for (fi, fty) in vinfo.fields.iter().enumerate() {
                                let c_fty = self.c_type(fty);
                                let _ = writeln!(self.type_defs, "            {c_fty} p{fi};");
                            }
                            let _ = writeln!(self.type_defs, "        }} v{v_idx};");
                        }
                    }
                    let _ = writeln!(self.type_defs, "    }} u;");
                }
                let _ = writeln!(self.type_defs, "}} {c_ty};\n");
            }
        }
    }

    fn topo_visit_struct(
        &self,
        name: &str,
        visited: &mut HashSet<String>,
        ordered: &mut Vec<String>,
    ) {
        if !visited.insert(name.to_string()) {
            return;
        }
        if let Some(sinfo) = self.typed.structs.get(name) {
            for (_, fty) in &sinfo.fields {
                if let Type::Struct { name: dep, .. } = fty {
                    self.topo_visit_struct(dep, visited, ordered);
                }
            }
        }
        ordered.push(name.to_string());
    }

    fn emit_recursive_drop_helpers(&mut self) {
        // Emit forward declarations for all drop-needing structs & enums
        let mut snames: Vec<String> = self.typed.structs.keys().cloned().collect();
        snames.sort();
        let mut enames: Vec<String> = self.typed.enums.keys().cloned().collect();
        enames.sort();

        for sname in &snames {
            let sty = Type::Struct {
                name: sname.clone(),
                layout: self.typed.structs[sname].layout,
            };
            if type_needs_drop(&sty, self.typed) {
                let c_ty = struct_c_type(sname);
                let _ = writeln!(
                    self.drop_helpers,
                    "static void div_drop_s_{}({c_ty}* p);",
                    sanitize_ident(sname)
                );
            }
        }
        for ename in &enames {
            let ety = Type::Enum { name: ename.clone() };
            if type_needs_drop(&ety, self.typed) {
                let c_ty = enum_c_type(ename);
                let _ = writeln!(
                    self.drop_helpers,
                    "static void div_drop_e_{}({c_ty}* p);",
                    sanitize_ident(ename)
                );
            }
        }

        for sname in &snames {
            let sty = Type::Struct {
                name: sname.clone(),
                layout: self.typed.structs[sname].layout,
            };
            if !type_needs_drop(&sty, self.typed) {
                continue;
            }
            let c_ty = struct_c_type(sname);
            let _ = writeln!(
                self.drop_helpers,
                "static void div_drop_s_{}({c_ty}* p) {{",
                sanitize_ident(sname)
            );
            let _ = writeln!(self.drop_helpers, "    if (!p) return;");
            let fields = self.typed.structs[sname].fields.clone();
            for (fname, fty) in fields.iter().rev() {
                if type_needs_drop(fty, self.typed) {
                    let expr = format!("p->f_{}", sanitize_ident(fname));
                    let code = self.drop_stmt_for_lvalue(&expr, fty, "    ");
                    self.drop_helpers.push_str(&code);
                }
            }
            let _ = writeln!(self.drop_helpers, "}}\n");
        }

        for ename in &enames {
            let ety = Type::Enum { name: ename.clone() };
            if !type_needs_drop(&ety, self.typed) {
                continue;
            }
            let c_ty = enum_c_type(ename);
            let _ = writeln!(
                self.drop_helpers,
                "static void div_drop_e_{}({c_ty}* p) {{",
                sanitize_ident(ename)
            );
            let _ = writeln!(self.drop_helpers, "    if (!p) return;");
            let _ = writeln!(self.drop_helpers, "    switch (p->tag) {{");
            let variants = self.typed.enums[ename].variants.clone();
            for (v_idx, vinfo) in variants.iter().enumerate() {
                if vinfo.fields.iter().any(|f| type_needs_drop(f, self.typed)) {
                    let _ = writeln!(self.drop_helpers, "        case {v_idx}: {{");
                    for (fi, fty) in vinfo.fields.iter().enumerate().rev() {
                        if type_needs_drop(fty, self.typed) {
                            let expr = format!("p->u.v{v_idx}.p{fi}");
                            let code = self.drop_stmt_for_lvalue(&expr, fty, "            ");
                            self.drop_helpers.push_str(&code);
                        }
                    }
                    let _ = writeln!(self.drop_helpers, "            break;");
                    let _ = writeln!(self.drop_helpers, "        }}");
                }
            }
            let _ = writeln!(self.drop_helpers, "        default: break;");
            let _ = writeln!(self.drop_helpers, "    }}");
            let _ = writeln!(self.drop_helpers, "    p->tag = -1;");
            let _ = writeln!(self.drop_helpers, "}}\n");
        }
    }

    fn c_type(&self, ty: &Type) -> String {
        match ty {
            Type::I64 => "div_i64".to_string(),
            Type::U64 => "div_u64".to_string(),
            Type::I32 => "div_i32".to_string(),
            Type::U32 => "div_u32".to_string(),
            Type::U16 => "div_u16".to_string(),
            Type::U8 => "div_u8".to_string(),
            Type::F64 => "div_f64".to_string(),
            Type::Bool => "div_bool".to_string(),
            Type::Void | Type::Never => "void".to_string(),
            Type::Str => "div_str".to_string(),
            Type::OwnedString | Type::JsonValue => "void*".to_string(),
            Type::Struct { name, .. } => struct_c_type(name),
            Type::Enum { name } => enum_c_type(name),
            Type::RegionRef { inner, .. } => format!("{}*", self.c_type(inner)),
            Type::Generic { name, .. } if name == "Result" => "div_res".to_string(),
            Type::Generic { .. } | Type::Extern(_) => "void*".to_string(),
            _ => "div_i64".to_string(),
        }
    }

    fn format_fn_header(
        &self,
        c_name: &str,
        params: &[ParamInfo],
        ret: &Type,
        is_exported: bool,
    ) -> String {
        let storage = if is_exported {
            if self.target == CEmitTarget::Wasm32 {
                format!("__attribute__((export_name(\"{c_name}\"))) ")
            } else {
                String::new()
            }
        } else {
            "static ".to_string()
        };
        let ret_c = self.c_type(ret);
        let mut plist = Vec::new();
        for p in params {
            let safe = sanitize_ident(&p.name);
            if let Some(elem_ty) = slice_elem_type(&p.ty) {
                let qual = if p.mode == ParamMode::Mut { "" } else { "const " };
                let ec = self.c_type(elem_ty);
                plist.push(format!("{qual}{ec}* DIV_RESTRICT p_{safe}_ptr"));
                plist.push(format!("div_i64 p_{safe}_len"));
            } else if p.ty == Type::Str {
                plist.push(format!("const char* p_{safe}_ptr"));
                plist.push(format!("div_i64 p_{safe}_len"));
            } else if matches!(p.ty, Type::Struct { .. }) && p.mode == ParamMode::Mut {
                plist.push(format!("{}* p_{safe}", self.c_type(&p.ty)));
            } else if matches!(p.ty, Type::Extern(ref e) if e == "http.Request") {
                plist.push(format!("const void* p_{safe}"));
            } else {
                plist.push(format!("{} p_{safe}", self.c_type(&p.ty)));
            }
        }
        let params_str = if plist.is_empty() {
            "void".to_string()
        } else {
            plist.join(", ")
        };
        format!("{storage}{ret_c} {c_name}({params_str})")
    }

    fn compile_fn(&mut self, f: &FnDecl) -> Result<(), String> {
        let sig = self.typed.functions[&f.name.name].clone();
        let export_targets = extract_export_targets(&f.attrs);
        let is_exported = !export_targets.is_empty() || (self.aot_dll_mode && f.is_pub);
        let c_name = self.fn_c_names[&f.name.name].clone();

        self.body.clear();
        self.indent = 1;
        self.vars.clear();
        self.soa_cursors.clear();
        self.loop_stack.clear();
        self.cur_ret_ty = sig.ret.clone();
        self.thunk_mode = false;
        self.has_arena_head = false;
        self.terminated = false;

        self.push_scope();
        for p in &sig.params {
            let safe = sanitize_ident(&p.name);
            if slice_elem_type(&p.ty).is_some() {
                self.define_var(
                    p.name.clone(),
                    CVar {
                        c_name: format!("p_{safe}_ptr"),
                        ty: p.ty.clone(),
                        owned: false,
                        is_ptr: false,
                        slice_len_c: Some(format!("p_{safe}_len")),
                    },
                );
            } else if p.ty == Type::Str {
                let s_c = self.next_tmp(&format!("p_{safe}"));
                self.push_line(&format!("div_str {s_c} = {{ p_{safe}_ptr, p_{safe}_len }};"));
                self.define_var(
                    p.name.clone(),
                    CVar {
                        c_name: s_c,
                        ty: Type::Str,
                        owned: false,
                        is_ptr: false,
                        slice_len_c: None,
                    },
                );
            } else {
                let is_mut_struct = matches!(p.ty, Type::Struct { .. }) && p.mode == ParamMode::Mut;
                let owned = p.mode == ParamMode::Take && type_needs_drop(&p.ty, self.typed);
                self.define_var(
                    p.name.clone(),
                    CVar {
                        c_name: format!("p_{safe}"),
                        ty: p.ty.clone(),
                        owned,
                        is_ptr: is_mut_struct || matches!(p.ty, Type::RegionRef { .. }),
                        slice_len_c: None,
                    },
                );
            }
        }

        let tail_val = self.compile_block(&f.body)?;
        if !self.terminated {
            self.emit_drop_scope_at(0);
            self.emit_return_stmt(tail_val);
        }
        self.pop_scope();

        let header = self.format_fn_header(&c_name, &sig.params, &sig.ret, is_exported);
        let _ = writeln!(self.fn_defs, "{header} {{");
        if self.has_arena_head {
            let _ = writeln!(
                self.fn_defs,
                "    div_arena_head* _div_arena = div_rt_arena_head();"
            );
        }
        self.fn_defs.push_str(&self.body);
        let _ = writeln!(self.fn_defs, "}}\n");
        Ok(())
    }

    fn compile_bench(&mut self, b: &BenchDecl, c_name: &str) -> Result<(), String> {
        self.body.clear();
        self.indent = 1;
        self.vars.clear();
        self.soa_cursors.clear();
        self.loop_stack.clear();
        self.cur_ret_ty = Type::Void;
        self.thunk_mode = false;
        self.has_arena_head = false;
        self.terminated = false;

        self.push_scope();
        let _ = self.compile_block(&b.body)?;
        if !self.terminated {
            self.emit_drop_scope_at(0);
        }
        self.pop_scope();

        let _ = writeln!(self.fn_defs, "static void {c_name}(void) {{");
        if self.has_arena_head {
            let _ = writeln!(
                self.fn_defs,
                "    div_arena_head* _div_arena = div_rt_arena_head();"
            );
        }
        self.fn_defs.push_str(&self.body);
        let _ = writeln!(self.fn_defs, "}}\n");
        Ok(())
    }

    fn emit_return_stmt(&mut self, val: Option<String>) {
        if self.thunk_mode {
            if self.cur_ret_ty == Type::Void {
                self.push_line("return 0ULL;");
            } else if let Some(v) = val {
                if type_needs_sret_box(&self.cur_ret_ty) {
                    let c_ty = self.c_type(&self.cur_ret_ty);
                    let box_c = self.next_tmp("sret_box");
                    self.push_line(&format!(
                        "{c_ty}* {box_c} = ({c_ty}*)div_rt_sret_box_alloc(sizeof({c_ty}));"
                    ));
                    self.push_line(&format!("*{box_c} = {v};"));
                    self.push_line(&format!("return (div_u64)(div_usize){box_c};"));
                } else {
                    let packed = self.pack_u64_expr(&v, &self.cur_ret_ty);
                    self.push_line(&format!("return {packed};"));
                }
            } else {
                self.push_line("return 0ULL;");
            }
            return;
        }
        if self.cur_ret_ty == Type::Void {
            self.push_line("return;");
        } else if let Some(v) = val {
            self.push_line(&format!("return {v};"));
        } else {
            let z = self.zero_init_expr(&self.cur_ret_ty);
            self.push_line(&format!("return {z};"));
        }
    }

    fn zero_init_expr(&self, ty: &Type) -> String {
        match ty {
            Type::I64 | Type::U64 | Type::I32 | Type::U32 | Type::U16 | Type::U8 | Type::Bool => {
                "0".to_string()
            }
            Type::F64 => "0.0".to_string(),
            Type::Str => "(div_str){0, 0}".to_string(),
            Type::Generic { name, .. } if name == "Result" => "(div_res){0, 0}".to_string(),
            Type::Struct { name, .. } => format!("({}){{0}}", struct_c_type(name)),
            Type::Enum { name } => format!("({}){{-1}}", enum_c_type(name)),
            _ => "0".to_string(),
        }
    }

    fn pack_u64_expr(&self, expr: &str, ty: &Type) -> String {
        match ty {
            Type::F64 => format!("div_f64_to_u64({expr})"),
            Type::Bool
            | Type::I64
            | Type::U64
            | Type::I32
            | Type::U32
            | Type::U16
            | Type::U8 => format!("(div_u64)({expr})"),
            _ => format!("(div_u64)(div_usize)({expr})"),
        }
    }

    fn unpack_u64_expr(&self, expr: &str, ty: &Type) -> String {
        match ty {
            Type::F64 => format!("div_u64_to_f64({expr})"),
            Type::Bool => format!("(div_bool)(({expr}) != 0)"),
            Type::I64 => format!("(div_i64)({expr})"),
            Type::U64 => format!("(div_u64)({expr})"),
            Type::I32 => format!("(div_i32)({expr})"),
            Type::U32 => format!("(div_u32)({expr})"),
            Type::U16 => format!("(div_u16)({expr})"),
            Type::U8 => format!("(div_u8)({expr})"),
            _ => format!("({})(div_usize)({expr})", self.c_type(ty)),
        }
    }

    fn drop_stmt_for_lvalue(&self, lval: &str, ty: &Type, pad: &str) -> String {
        let mut s = String::new();
        match ty {
            Type::OwnedString => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_str_free({lval}); {lval} = 0; }}");
            }
            Type::JsonValue => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_json_free({lval}); {lval} = 0; }}");
            }
            Type::Extern(n) if n == "ScopeHandle" => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_scope_exit({lval}); {lval} = 0; }}");
            }
            Type::Extern(n) if n == "tcp.Listener" => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_tcp_listener_close({lval}); {lval} = 0; }}");
            }
            Type::Extern(n) if n == "tcp.Stream" => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_tcp_stream_close({lval}); {lval} = 0; }}");
            }
            Type::Extern(n) if n == "db.Store" => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_db_close({lval}); {lval} = 0; }}");
            }
            Type::Extern(n) if n == "db.Redis" => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_redis_close({lval}); {lval} = 0; }}");
            }
            Type::Extern(n) if n == "pg.Client" => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_pg_close({lval}); {lval} = 0; }}");
            }
            Type::Extern(n) if n == "pg.Rows" => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_pg_rows_free({lval}); {lval} = 0; }}");
            }
            Type::Extern(n) if n == "tls.Stream" => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_tls_close({lval}); {lval} = 0; }}");
            }
            Type::Generic { name, args } if name == "Vec" && args.len() == 1 => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_vec_free({lval}); {lval} = 0; }}");
            }
            Type::Generic { name, args } if name == "HashMap" && args.len() == 2 => {
                let fn_name = if matches!(args[0], Type::Str | Type::OwnedString) {
                    "div_rt_map_str_free"
                } else {
                    "div_rt_map_i64_free"
                };
                let _ = writeln!(s, "{pad}if ({lval}) {{ {fn_name}({lval}); {lval} = 0; }}");
            }
            Type::Generic { name, args } if name == "Table" && args.len() == 1 => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_table_free({lval}); {lval} = 0; }}");
            }
            Type::Generic { name, args } if name == "Task" && args.len() == 1 => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_task_free({lval}); {lval} = 0; }}");
            }
            Type::Generic { name, args } if name == "shared" && args.len() == 1 => {
                let _ = writeln!(s, "{pad}if ({lval}) {{ div_rt_shared_drop({lval}); {lval} = 0; }}");
            }
            Type::Generic { name, args } if name == "Result" && args.len() == 2 => {
                let drop_ok = type_needs_drop(&args[0], self.typed);
                let drop_err = type_needs_drop(&args[1], self.typed);
                if drop_ok {
                    let _ = writeln!(s, "{pad}if ({lval}.tag == 0 && {lval}.val) {{");
                    let tmp_c = format!("({})(div_usize){lval}.val", self.c_type(&args[0]));
                    let inner = self.drop_rvalue_stmt(&tmp_c, &args[0], &format!("{pad}    "));
                    s.push_str(&inner);
                    let _ = writeln!(s, "{pad}    {lval}.val = 0;");
                    let _ = writeln!(s, "{pad}}}");
                }
                if drop_err {
                    let _ = writeln!(s, "{pad}if ({lval}.tag == 1 && {lval}.val) {{");
                    let tmp_c = format!("({})(div_usize){lval}.val", self.c_type(&args[1]));
                    let inner = self.drop_rvalue_stmt(&tmp_c, &args[1], &format!("{pad}    "));
                    s.push_str(&inner);
                    let _ = writeln!(s, "{pad}    {lval}.val = 0;");
                    let _ = writeln!(s, "{pad}}}");
                }
            }
            Type::Struct { name, .. } if type_needs_drop(ty, self.typed) => {
                let _ = writeln!(s, "{pad}div_drop_s_{}(&{lval});", sanitize_ident(name));
            }
            Type::Enum { name } if type_needs_drop(ty, self.typed) => {
                let _ = writeln!(s, "{pad}div_drop_e_{}(&{lval});", sanitize_ident(name));
            }
            _ => {}
        }
        s
    }

    fn drop_rvalue_stmt(&self, rval: &str, ty: &Type, pad: &str) -> String {
        match ty {
            Type::OwnedString => format!("{pad}div_rt_str_free({rval});\n"),
            Type::JsonValue => format!("{pad}div_rt_json_free({rval});\n"),
            Type::Extern(n) if n == "tcp.Listener" => format!("{pad}div_rt_tcp_listener_close({rval});\n"),
            Type::Extern(n) if n == "tcp.Stream" => format!("{pad}div_rt_tcp_stream_close({rval});\n"),
            Type::Extern(n) if n == "db.Store" => format!("{pad}div_rt_db_close({rval});\n"),
            Type::Extern(n) if n == "db.Redis" => format!("{pad}div_rt_redis_close({rval});\n"),
            Type::Extern(n) if n == "pg.Client" => format!("{pad}div_rt_pg_close({rval});\n"),
            Type::Extern(n) if n == "pg.Rows" => format!("{pad}div_rt_pg_rows_free({rval});\n"),
            Type::Extern(n) if n == "tls.Stream" => format!("{pad}div_rt_tls_close({rval});\n"),
            Type::Generic { name, args } if name == "Vec" && args.len() == 1 => {
                format!("{pad}div_rt_vec_free({rval});\n")
            }
            Type::Generic { name, args } if name == "HashMap" && args.len() == 2 => {
                let fn_name = if matches!(args[0], Type::Str | Type::OwnedString) {
                    "div_rt_map_str_free"
                } else {
                    "div_rt_map_i64_free"
                };
                format!("{pad}{fn_name}({rval});\n")
            }
            Type::Generic { name, args } if name == "Table" && args.len() == 1 => {
                format!("{pad}div_rt_table_free({rval});\n")
            }
            Type::Generic { name, args } if name == "Task" && args.len() == 1 => {
                format!("{pad}div_rt_task_free({rval});\n")
            }
            Type::Generic { name, args } if name == "shared" && args.len() == 1 => {
                format!("{pad}div_rt_shared_drop({rval});\n")
            }
            _ => String::new(),
        }
    }

    fn emit_drop_scope_at(&mut self, scope_idx: usize) {
        let to_drop: Vec<(String, Type)> = self.vars[scope_idx]
            .iter()
            .rev()
            .filter(|(_, v)| v.owned)
            .map(|(_, v)| (v.c_name.clone(), v.ty.clone()))
            .collect();
        let pad = self.pad();
        for (cname, ty) in to_drop {
            let code = self.drop_stmt_for_lvalue(&cname, &ty, &pad);
            self.body.push_str(&code);
        }
    }

    fn emit_drop_scopes_above(&mut self, min_depth: usize) {
        for idx in (min_depth..self.vars.len()).rev() {
            self.emit_drop_scope_at(idx);
        }
    }

    fn emit_drop_all_scopes(&mut self) {
        self.emit_drop_scopes_above(0);
    }

    fn null_out_var_expr(&mut self, expr: &Expr) {
        if let ExprKind::Ident(name) = &expr.kind {
            if let Some(v) = self.lookup_var(name) {
                if v.owned {
                    let z = self.zero_init_expr(&v.ty);
                    self.push_line(&format!("{} = {z};", v.c_name));
                }
            }
        }
    }

    fn null_out_returned_expr(&mut self, expr: &Expr) {
        if matches!(expr.kind, ExprKind::Ident(_)) {
            self.null_out_var_expr(expr);
            return;
        }
        if let ExprKind::Field { target, field } = &expr.kind {
            if let ExprKind::Ident(obj_name) = &target.kind {
                if let Some(obj) = self.lookup_var(obj_name) {
                    if obj.owned {
                        if let Some(sname) = extract_struct_name(&obj.ty) {
                            if let Some(fty) = self
                                .typed
                                .structs
                                .get(&sname)
                                .and_then(|s| s.field_map.get(&field.name))
                                .cloned()
                            {
                                if type_needs_drop(&fty, self.typed) {
                                    let op = if obj.is_ptr { "->" } else { "." };
                                    let z = self.zero_init_expr(&fty);
                                    self.push_line(&format!(
                                        "{}{op}f_{} = {z};",
                                        obj.c_name,
                                        sanitize_ident(&field.name)
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn compile_block(&mut self, block: &Block) -> Result<Option<String>, String> {
        self.push_scope();
        for stmt in &block.stmts {
            if self.terminated {
                break;
            }
            self.compile_stmt(stmt)?;
        }
        let res = if !self.terminated {
            if let Some(tail) = &block.tail_expr {
                let v = self.compile_expr(tail)?;
                if !self.terminated {
                    let tail_ty = self.expr_type(tail.span);
                    if let Some(expr_c) = v {
                        if !matches!(tail_ty, Type::Void | Type::Never) {
                            let bt = self.next_tmp("blk");
                            let ct = self.c_type(&tail_ty);
                            self.push_line(&format!("{ct} {bt} = {expr_c};"));
                            self.null_out_returned_expr(tail);
                            Some(bt)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if !self.terminated {
            let top = self.vars.len() - 1;
            self.emit_drop_scope_at(top);
        }
        self.pop_scope();
        Ok(res)
    }

    fn compile_stmt(&mut self, stmt: &Stmt) -> Result<(), String> {
        match &stmt.kind {
            StmtKind::Let { pattern, ty, value } => {
                let expr_ty = self.expr_type(value.span);
                let val_ty = annotated_int_type_c(ty).unwrap_or(expr_ty);
                let val_expr = self
                    .compile_expr(value)?
                    .unwrap_or_else(|| self.zero_init_expr(&val_ty));
                if self.terminated {
                    return Ok(());
                }
                if let Pattern::Ident { name, .. } = pattern {
                    if name.name == "_" {
                        if type_needs_drop(&val_ty, self.typed) {
                            if matches!(value.kind, ExprKind::Ident(_)) {
                                self.null_out_var_expr(value);
                                let tmp = self.next_tmp("disc");
                                let ct = self.c_type(&val_ty);
                                self.push_line(&format!("{ct} {tmp} = {val_expr};"));
                                let pad = self.pad();
                                let code = self.drop_stmt_for_lvalue(&tmp, &val_ty, &pad);
                                self.body.push_str(&code);
                            } else if !is_borrowed_expr(value, self.typed) {
                                let tmp = self.next_tmp("disc");
                                let ct = self.c_type(&val_ty);
                                self.push_line(&format!("{ct} {tmp} = {val_expr};"));
                                let pad = self.pad();
                                let code = self.drop_stmt_for_lvalue(&tmp, &val_ty, &pad);
                                self.body.push_str(&code);
                            }
                        }
                    } else {
                        let c_var = self.next_tmp(&format!("v_{}", sanitize_ident(&name.name)));
                        let is_field_borrow = matches!(
                            value.kind,
                            ExprKind::Field { .. } | ExprKind::Index { .. }
                        ) || is_map_get_call(value, self.typed);
                        let owned = !is_field_borrow && type_needs_drop(&val_ty, self.typed);

                        if let Some(elem_ty) = slice_elem_type(&val_ty) {
                            let len_c = if let ExprKind::Ident(src) = &value.kind {
                                self.lookup_var(src).and_then(|v| v.slice_len_c)
                            } else {
                                None
                            };
                            let ec = self.c_type(elem_ty);
                            self.push_line(&format!("{ec}* {c_var} = ({ec}*)({val_expr});"));
                            self.define_var(
                                name.name.clone(),
                                CVar {
                                    c_name: c_var,
                                    ty: val_ty,
                                    owned: false,
                                    is_ptr: false,
                                    slice_len_c: len_c,
                                },
                            );
                        } else {
                            let ct = self.c_type(&val_ty);
                            self.push_line(&format!("{ct} {c_var} = {val_expr};"));
                            if owned {
                                self.null_out_var_expr(value);
                            }
                            self.define_var(
                                name.name.clone(),
                                CVar {
                                    c_name: c_var,
                                    ty: val_ty.clone(),
                                    owned,
                                    is_ptr: matches!(val_ty, Type::RegionRef { .. }),
                                    slice_len_c: None,
                                },
                            );
                        }
                    }
                } else if type_needs_drop(&val_ty, self.typed) {
                    if matches!(value.kind, ExprKind::Ident(_)) {
                        self.null_out_var_expr(value);
                    }
                    if !is_borrowed_expr(value, self.typed) || matches!(value.kind, ExprKind::Ident(_)) {
                        let tmp = self.next_tmp("disc");
                        let ct = self.c_type(&val_ty);
                        self.push_line(&format!("{ct} {tmp} = {val_expr};"));
                        let pad = self.pad();
                        let code = self.drop_stmt_for_lvalue(&tmp, &val_ty, &pad);
                        self.body.push_str(&code);
                    }
                }
            }
            StmtKind::Assign { target, op, value } => {
                let rhs = self
                    .compile_expr(value)?
                    .ok_or_else(|| "assignment RHS missing value".to_string())?;
                if self.terminated {
                    return Ok(());
                }
                let op_str = assign_op_c(*op);
                match &target.kind {
                    ExprKind::Ident(name) => {
                        let local = self
                            .lookup_var(name)
                            .ok_or_else(|| format!("unknown local `{name}` in C codegen"))?;
                        if *op == AssignOp::Assign && local.owned {
                            let is_self =
                                matches!(&value.kind, ExprKind::Ident(src) if src == name);
                            if !is_self {
                                let rhs_tmp = self.next_tmp("rhs");
                                let ct = self.c_type(&local.ty);
                                self.push_line(&format!("{ct} {rhs_tmp} = {rhs};"));
                                self.null_out_var_expr(value);
                                let pad = self.pad();
                                let code = self.drop_stmt_for_lvalue(&local.c_name, &local.ty, &pad);
                                self.body.push_str(&code);
                                self.push_line(&format!("{} = {rhs_tmp};", local.c_name));
                                return Ok(());
                            }
                        }
                        self.push_line(&format!("{} {op_str} {rhs};", local.c_name));
                    }
                    ExprKind::Field {
                        target: obj_expr,
                        field,
                    } => {
                        let obj_ty = self.expr_type(obj_expr.span);
                        let sname = extract_struct_name(&obj_ty)
                            .ok_or_else(|| format!("field assign on non-struct `{obj_ty}`"))?;
                        let fty = self.typed.structs[&sname].field_map[&field.name].clone();
                        let is_ptr = match &obj_expr.kind {
                            ExprKind::Ident(n) => {
                                self.lookup_var(n).map(|v| v.is_ptr).unwrap_or(false)
                            }
                            _ => matches!(obj_ty, Type::RegionRef { .. }),
                        };
                        let obj_c = self
                            .compile_expr(obj_expr)?
                            .ok_or_else(|| "missing struct target".to_string())?;
                        let acc_op = if is_ptr { "->" } else { "." };
                        let lval = format!("{obj_c}{acc_op}f_{}", sanitize_ident(&field.name));
                        if *op == AssignOp::Assign && type_needs_drop(&fty, self.typed) {
                            let rhs_tmp = self.next_tmp("frhs");
                            let ct = self.c_type(&fty);
                            self.push_line(&format!("{ct} {rhs_tmp} = {rhs};"));
                            self.null_out_var_expr(value);
                            let pad = self.pad();
                            let code = self.drop_stmt_for_lvalue(&lval, &fty, &pad);
                            self.body.push_str(&code);
                            self.push_line(&format!("{lval} = {rhs_tmp};"));
                        } else {
                            self.push_line(&format!("{lval} {op_str} {rhs};"));
                        }
                    }
                    ExprKind::Index {
                        target: container_expr,
                        index: idx_expr,
                    } => {
                        let container_ty = self.expr_type(container_expr.span);
                        let cont_c = self
                            .compile_expr(container_expr)?
                            .ok_or_else(|| "missing container".to_string())?;
                        let idx_c = self
                            .compile_expr(idx_expr)?
                            .ok_or_else(|| "missing index".to_string())?;
                        if slice_elem_type(&container_ty).is_some() {
                            self.push_line(&format!("{cont_c}[{idx_c}] {op_str} {rhs};"));
                        } else if let Some(elem_ty) = vec_elem_type(&container_ty).cloned() {
                            let slot = format!("((div_vec_hdr*)({cont_c}))->data[{idx_c}]");
                            if *op == AssignOp::Assign {
                                let packed = self.pack_u64_expr(&rhs, &elem_ty);
                                if type_needs_drop(&elem_ty, self.typed) {
                                    self.push_line(&format!(
                                        "div_rt_vec_set({cont_c}, {idx_c}, {packed});"
                                    ));
                                    self.null_out_var_expr(value);
                                } else {
                                    self.push_line(&format!("{slot} = {packed};"));
                                }
                            } else {
                                let cur = self.unpack_u64_expr(&slot, &elem_ty);
                                let ct = self.c_type(&elem_ty);
                                let tmp = self.next_tmp("vidx");
                                self.push_line(&format!("{ct} {tmp} = {cur};"));
                                self.push_line(&format!("{tmp} {op_str} {rhs};"));
                                let packed = self.pack_u64_expr(&tmp, &elem_ty);
                                self.push_line(&format!("{slot} = {packed};"));
                            }
                        } else {
                            return Err(format!("unsupported index assign on `{container_ty}`"));
                        }
                    }
                    _ => return Err("unsupported assignment target in C codegen".to_string()),
                }
            }
            StmtKind::Return(expr_opt) => {
                let val = match expr_opt {
                    Some(e) => {
                        let v = self.compile_expr(e)?;
                        if !self.terminated {
                            if let Some(ref expr_c) = v {
                                // Copy return value into temporary BEFORE dropping locals!
                                let rt = self.next_tmp("ret");
                                let ct = self.c_type(&self.cur_ret_ty);
                                self.push_line(&format!("{ct} {rt} = {expr_c};"));
                                self.null_out_returned_expr(e);
                                Some(rt)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                if !self.terminated {
                    self.emit_drop_all_scopes();
                    self.emit_return_stmt(val);
                    self.terminated = true;
                }
            }
            StmtKind::While { cond, body } => {
                self.push_line("while (1) {");
                self.indent += 1;
                let cond_c = self
                    .compile_expr(cond)?
                    .ok_or_else(|| "missing while condition".to_string())?;
                self.push_line(&format!("if (!({cond_c})) break;"));
                let scope_depth = self.vars.len();
                self.loop_stack.push(CLoopInfo {
                    scope_depth,
                    continue_label: None,
                });
                let _ = self.compile_block(body)?;
                self.loop_stack.pop();
                self.terminated = false;
                self.indent -= 1;
                self.push_line("}");
            }
            StmtKind::For {
                binding,
                iter,
                body,
            } => {
                let iter_ty = self.expr_type(iter.span);
                if let ExprKind::Binary {
                    left,
                    op: BinaryOp::Range,
                    right,
                } = &iter.kind
                {
                    let start_c = self
                        .compile_expr(left)?
                        .ok_or_else(|| "missing range start".to_string())?;
                    let end_c = self
                        .compile_expr(right)?
                        .ok_or_else(|| "missing range end".to_string())?;
                    let idx_c = self.next_tmp(&format!("i_{}", sanitize_ident(&binding.name)));
                    let end_tmp = self.next_tmp("end");
                    self.push_line(&format!("div_i64 {end_tmp} = {end_c};"));
                    self.push_line(&format!(
                        "for (div_i64 {idx_c} = {start_c}; {idx_c} < {end_tmp}; ++{idx_c}) {{"
                    ));
                    self.indent += 1;
                    self.push_scope();
                    self.define_var(
                        binding.name.clone(),
                        CVar {
                            c_name: idx_c,
                            ty: Type::I64,
                            owned: false,
                            is_ptr: false,
                            slice_len_c: None,
                        },
                    );
                    let scope_depth = self.vars.len();
                    self.loop_stack.push(CLoopInfo {
                        scope_depth,
                        continue_label: None,
                    });
                    let _ = self.compile_block(body)?;
                    self.loop_stack.pop();
                    self.pop_scope();
                    self.terminated = false;
                    self.indent -= 1;
                    self.push_line("}");
                } else if let Some(elem_ty) = slice_elem_type(&iter_ty).cloned() {
                    let ExprKind::Ident(sname) = &iter.kind else {
                        return Err("slice iteration requires a slice variable".to_string());
                    };
                    let sv = self
                        .lookup_var(sname)
                        .ok_or_else(|| format!("unknown slice `{sname}`"))?;
                    let len_c = sv
                        .slice_len_c
                        .ok_or_else(|| format!("slice `{sname}` missing length"))?;
                    let idx_c = self.next_tmp("sidx");
                    let item_c = self.next_tmp(&format!("v_{}", sanitize_ident(&binding.name)));
                    let ec = self.c_type(&elem_ty);
                    self.push_line(&format!(
                        "for (div_i64 {idx_c} = 0; {idx_c} < {len_c}; ++{idx_c}) {{"
                    ));
                    self.indent += 1;
                    self.push_line(&format!("{ec} {item_c} = {}[{idx_c}];", sv.c_name));
                    self.push_scope();
                    self.define_var(
                        binding.name.clone(),
                        CVar {
                            c_name: item_c,
                            ty: elem_ty,
                            owned: false,
                            is_ptr: false,
                            slice_len_c: None,
                        },
                    );
                    let scope_depth = self.vars.len();
                    self.loop_stack.push(CLoopInfo {
                        scope_depth,
                        continue_label: None,
                    });
                    let _ = self.compile_block(body)?;
                    self.loop_stack.pop();
                    self.pop_scope();
                    self.terminated = false;
                    self.indent -= 1;
                    self.push_line("}");
                } else if let Some(elem_ty) = vec_elem_type(&iter_ty).cloned() {
                    let v_expr = self
                        .compile_expr(iter)?
                        .ok_or_else(|| "missing Vec".to_string())?;
                    let temp_iter = !is_borrowed_expr(iter, self.typed);
                    let vec_c = self.next_tmp("vec");
                    let len_c = self.next_tmp("vlen");
                    let data_c = self.next_tmp("vdata");
                    let idx_c = self.next_tmp("vidx");
                    let item_c = self.next_tmp(&format!("v_{}", sanitize_ident(&binding.name)));
                    self.push_scope();
                    self.push_line(&format!("void* {vec_c} = {v_expr};"));
                    if temp_iter {
                        self.define_var(
                            "__div_for_vec".to_string(),
                            CVar {
                                c_name: vec_c.clone(),
                                ty: iter_ty.clone(),
                                owned: true,
                                is_ptr: false,
                                slice_len_c: None,
                            },
                        );
                    }
                    self.push_line(&format!("div_i64 {len_c} = ((div_vec_hdr*)({vec_c}))->len;"));
                    self.push_line(&format!(
                        "const div_u64* DIV_RESTRICT {data_c} = ((div_vec_hdr*)({vec_c}))->data;"
                    ));
                    self.push_line(&format!(
                        "for (div_i64 {idx_c} = 0; {idx_c} < {len_c}; ++{idx_c}) {{"
                    ));
                    self.indent += 1;
                    let ec = self.c_type(&elem_ty);
                    let unpacked = self.unpack_u64_expr(&format!("{data_c}[{idx_c}]"), &elem_ty);
                    self.push_line(&format!("{ec} {item_c} = {unpacked};"));
                    self.push_scope();
                    self.define_var(
                        binding.name.clone(),
                        CVar {
                            c_name: item_c,
                            ty: elem_ty,
                            owned: false,
                            is_ptr: false,
                            slice_len_c: None,
                        },
                    );
                    let scope_depth = self.vars.len();
                    self.loop_stack.push(CLoopInfo {
                        scope_depth,
                        continue_label: None,
                    });
                    let _ = self.compile_block(body)?;
                    self.loop_stack.pop();
                    self.pop_scope();
                    self.terminated = false;
                    self.indent -= 1;
                    self.push_line("}");
                    if temp_iter {
                        let top = self.vars.len() - 1;
                        self.emit_drop_scope_at(top);
                    }
                    self.pop_scope();
                } else if let Some(struct_name) = table_struct_name(&iter_ty) {
                    // FIRST-CLASS DATA-ORIENTED SoA LOOP WITH 64-BYTE ALIGNMENT + `__restrict__` FOR AVX2 AUTO-SIMD!!
                    let t_expr = self
                        .compile_expr(iter)?
                        .ok_or_else(|| "missing Table".to_string())?;
                    let temp_iter = !is_borrowed_expr(iter, self.typed);
                    let tbl_c = self.next_tmp("tbl");
                    let len_c = self.next_tmp("tlen");
                    let cols_c = self.next_tmp("tcols");
                    let idx_c = self.next_tmp("tidx");
                    self.push_scope();
                    self.push_line(&format!("void* {tbl_c} = {t_expr};"));
                    if temp_iter {
                        self.define_var(
                            "__div_for_tbl".to_string(),
                            CVar {
                                c_name: tbl_c.clone(),
                                ty: iter_ty.clone(),
                                owned: true,
                                is_ptr: false,
                                slice_len_c: None,
                            },
                        );
                    }
                    self.push_line(&format!(
                        "div_i64 {len_c} = ((div_table_hdr*)({tbl_c}))->len;"
                    ));
                    self.push_line(&format!(
                        "void** {cols_c} = ((div_table_hdr*)({tbl_c}))->cols;"
                    ));

                    let fields = self.typed.structs[&struct_name].fields.clone();
                    let mut col_c_names = HashMap::new();
                    for (col_idx, (fname, fty)) in fields.iter().enumerate() {
                        let col_var = self.next_tmp(&format!("col_{}", sanitize_ident(fname)));
                        let f_ct = self.c_type(fty);
                        self.push_line(&format!(
                            "const {f_ct}* DIV_RESTRICT {col_var} = (const {f_ct}*)DIV_ASSUME_ALIGNED({cols_c}[{col_idx}], 64);"
                        ));
                        col_c_names.insert(fname.clone(), col_var);
                    }

                    self.push_line(&format!(
                        "for (div_i64 {idx_c} = 0; {idx_c} < {len_c}; ++{idx_c}) {{"
                    ));
                    self.indent += 1;
                    let _ = &struct_name;
                    let prev_cursor = self.soa_cursors.insert(
                        binding.name.clone(),
                        CSoaCursor {
                            idx_c,
                            col_c_names,
                        },
                    );
                    let scope_depth = self.vars.len();
                    self.loop_stack.push(CLoopInfo {
                        scope_depth,
                        continue_label: None,
                    });
                    let _ = self.compile_block(body)?;
                    self.loop_stack.pop();
                    if let Some(old) = prev_cursor {
                        self.soa_cursors.insert(binding.name.clone(), old);
                    } else {
                        self.soa_cursors.remove(&binding.name);
                    }
                    self.terminated = false;
                    self.indent -= 1;
                    self.push_line("}");
                    if temp_iter {
                        let top = self.vars.len() - 1;
                        self.emit_drop_scope_at(top);
                    }
                    self.pop_scope();
                } else {
                    return Err(format!("unsupported `for` iterator `{iter_ty}` in C codegen"));
                }
            }
            StmtKind::Break => {
                let info = self
                    .loop_stack
                    .last()
                    .ok_or_else(|| "break outside loop".to_string())?
                    .clone();
                self.emit_drop_scopes_above(info.scope_depth);
                self.push_line("break;");
                self.terminated = true;
            }
            StmtKind::Continue => {
                let info = self
                    .loop_stack
                    .last()
                    .ok_or_else(|| "continue outside loop".to_string())?
                    .clone();
                self.emit_drop_scopes_above(info.scope_depth);
                if let Some(lbl) = info.continue_label {
                    self.push_line(&format!("goto {lbl};"));
                } else {
                    self.push_line("continue;");
                }
                self.terminated = true;
            }
            StmtKind::Expr(e) => {
                let ty = self.expr_type(e.span);
                let val = self.compile_expr(e)?;
                if !self.terminated && !is_borrowed_expr(e, self.typed) && type_needs_drop(&ty, self.typed) {
                    if let Some(v) = val {
                        let tmp = self.next_tmp("expr_drop");
                        let ct = self.c_type(&ty);
                        self.push_line(&format!("{ct} {tmp} = {v};"));
                        let pad = self.pad();
                        let code = self.drop_stmt_for_lvalue(&tmp, &ty, &pad);
                        self.body.push_str(&code);
                    }
                }
            }
        }
        Ok(())
    }

    fn compile_expr(&mut self, expr: &Expr) -> Result<Option<String>, String> {
        match &expr.kind {
            ExprKind::Int(raw) => {
                let bits = parse_int_literal_u64(raw)?;
                if self.expr_type(expr.span) == Type::U64 {
                    Ok(Some(format!("((div_u64){bits}ULL)")))
                } else {
                    Ok(Some(format!("((div_i64){bits}ULL)")))
                }
            }
            ExprKind::Float(raw) => {
                let clean = raw.replace('_', "");
                let v: f64 = clean
                    .parse()
                    .map_err(|e| format!("invalid float literal `{raw}`: {e}"))?;
                Ok(Some(format!("((div_f64){v:?})")))
            }
            ExprKind::Bool(b) => Ok(Some(if *b { "1" } else { "0" }.to_string())),
            ExprKind::String(raw) => {
                let s = unescape_string(raw);
                let escaped = escape_c_string(&s);
                let len = s.len();
                Ok(Some(format!("((div_str){{ \"{escaped}\", {len}LL }})")))
            }
            ExprKind::Ident(name) => {
                if let Some(v) = self.lookup_var(name) {
                    Ok(Some(v.c_name))
                } else if let Some(fn_c) = self.fn_c_names.get(name) {
                    Ok(Some(format!("(void*)&{fn_c}")))
                } else {
                    Err(format!("unknown identifier `{name}` in C codegen"))
                }
            }
            ExprKind::Unary { op, expr: inner } => {
                let v = self
                    .compile_expr(inner)?
                    .ok_or_else(|| "missing unary operand".to_string())?;
                match op {
                    UnaryOp::Neg => Ok(Some(format!("(-({v}))"))),
                    UnaryOp::Not => Ok(Some(format!("((div_bool)(!({v})))"))),
                }
            }
            ExprKind::Binary { left, op, right } => {
                if matches!(op, BinaryOp::And | BinaryOp::Or) {
                    let lv = self
                        .compile_expr(left)?
                        .ok_or_else(|| "missing logical LHS".to_string())?;
                    let res = self.next_tmp("logic");
                    if *op == BinaryOp::And {
                        self.push_line(&format!("div_bool {res} = 0;"));
                        self.push_line(&format!("if ({lv}) {{"));
                    } else {
                        self.push_line(&format!("div_bool {res} = 1;"));
                        self.push_line(&format!("if (!({lv})) {{"));
                    }
                    self.indent += 1;
                    let rv = self
                        .compile_expr(right)?
                        .ok_or_else(|| "missing logical RHS".to_string())?;
                    self.push_line(&format!("{res} = (div_bool)(({rv}) != 0);"));
                    self.indent -= 1;
                    self.push_line("}");
                    return Ok(Some(res));
                }
                let lv = self
                    .compile_expr(left)?
                    .ok_or_else(|| "missing binary LHS".to_string())?;
                let rv = self
                    .compile_expr(right)?
                    .ok_or_else(|| "missing binary RHS".to_string())?;
                let op_c = match op {
                    BinaryOp::Add => "+",
                    BinaryOp::Sub => "-",
                    BinaryOp::Mul => "*",
                    BinaryOp::Div => "/",
                    BinaryOp::Rem => "%",
                    BinaryOp::Eq => "==",
                    BinaryOp::Neq => "!=",
                    BinaryOp::Lt => "<",
                    BinaryOp::Lte => "<=",
                    BinaryOp::Gt => ">",
                    BinaryOp::Gte => ">=",
                    _ => return Err(format!("unsupported binary op `{op:?}`")),
                };
                if matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Neq
                        | BinaryOp::Lt
                        | BinaryOp::Lte
                        | BinaryOp::Gt
                        | BinaryOp::Gte
                ) {
                    Ok(Some(format!("((div_bool)(({lv}) {op_c} ({rv})))")))
                } else {
                    Ok(Some(format!("(({lv}) {op_c} ({rv}))")))
                }
            }
            ExprKind::Try(inner) => {
                let res_c = self
                    .compile_expr(inner)?
                    .ok_or_else(|| "`?` missing Result".to_string())?;
                let tmp = self.next_tmp("try");
                self.push_line(&format!("div_res {tmp} = {res_c};"));
                self.null_out_var_expr(inner);
                self.push_line(&format!("if ({tmp}.tag != 0) {{"));
                self.indent += 1;
                let err_ret = self.next_tmp("try_err");
                self.push_line(&format!("div_res {err_ret} = {{ 1ULL, {tmp}.val }};"));
                self.emit_drop_all_scopes();
                self.emit_return_stmt(Some(err_ret));
                self.indent -= 1;
                self.push_line("}");
                let ok_ty = self.expr_type(expr.span);
                if ok_ty == Type::Void {
                    Ok(None)
                } else {
                    let ok_c = self.next_tmp("try_ok");
                    let ct = self.c_type(&ok_ty);
                    let unpacked = self.unpack_u64_expr(&format!("{tmp}.val"), &ok_ty);
                    self.push_line(&format!("{ct} {ok_c} = {unpacked};"));
                    Ok(Some(ok_c))
                }
            }
            ExprKind::StructLit { path, fields, .. } => {
                let sname = path
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                let c_ty = struct_c_type(&sname);
                let tmp = self.next_tmp("st");
                self.push_line(&format!("{c_ty} {tmp} = {{0}};"));
                for f in fields {
                    let v = self
                        .compile_expr(&f.value)?
                        .ok_or_else(|| format!("missing field `{}`", f.name.name))?;
                    self.push_line(&format!("{tmp}.f_{} = {v};", sanitize_ident(&f.name.name)));
                    self.null_out_var_expr(&f.value);
                }
                Ok(Some(tmp))
            }
            ExprKind::Region { body, .. } => {
                self.has_arena_head = true;
                let sp = self.next_tmp("reg_ptr");
                let sc = self.next_tmp("reg_chk");
                self.push_line(&format!("char* {sp} = _div_arena->ptr;"));
                self.push_line(&format!("div_usize {sc} = _div_arena->chunk_id;"));
                let res = self.compile_block(body)?;
                if !self.terminated {
                    self.push_line(&format!(
                        "if (_div_arena->chunk_id == {sc}) {{ _div_arena->ptr = {sp}; }} else {{ div_rt_region_exit_slow({sp}, {sc}); }}"
                    ));
                }
                Ok(res)
            }
            ExprKind::RegionAlloc { expr: inner, .. } => {
                self.has_arena_head = true;
                let ExprKind::StructLit { path, fields, .. } = &inner.kind else {
                    return self.compile_expr(inner);
                };
                let sname = path
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                let c_ty = struct_c_type(&sname);
                let ptr_c = self.next_tmp("ralloc");
                self.push_line(&format!(
                    "{c_ty}* {ptr_c} = ({c_ty}*)div_arena_alloc_fast(_div_arena, sizeof({c_ty}));"
                ));
                for f in fields {
                    let v = self
                        .compile_expr(&f.value)?
                        .ok_or_else(|| format!("missing field `{}`", f.name.name))?;
                    self.push_line(&format!(
                        "{ptr_c}->f_{} = {v};",
                        sanitize_ident(&f.name.name)
                    ));
                    self.null_out_var_expr(&f.value);
                }
                Ok(Some(ptr_c))
            }
            ExprKind::Scope { handle, body } => {
                let sc_c = self.next_tmp(&format!("scope_{}", sanitize_ident(&handle.name)));
                self.push_line(&format!("void* {sc_c} = div_rt_scope_enter();"));
                self.push_scope();
                self.define_var(
                    handle.name.clone(),
                    CVar {
                        c_name: sc_c,
                        ty: Type::Extern("ScopeHandle".to_string()),
                        owned: true,
                        is_ptr: false,
                        slice_len_c: None,
                    },
                );
                let res = self.compile_block(body)?;
                if !self.terminated {
                    let top = self.vars.len() - 1;
                    self.emit_drop_scope_at(top);
                }
                self.pop_scope();
                Ok(res)
            }
            ExprKind::Field { target, field } => {
                // Unit enum variant: `Shape.Point`
                if let ExprKind::Ident(ename) = &target.kind {
                    if let Some(einfo) = self.typed.enums.get(ename) {
                        let tag = einfo.variant_map[&field.name];
                        let c_ty = enum_c_type(ename);
                        let tmp = self.next_tmp("ev");
                        self.push_line(&format!("{c_ty} {tmp} = {{0}};"));
                        self.push_line(&format!("{tmp}.tag = {tag};"));
                        return Ok(Some(tmp));
                    }
                }
                // SoA row cursor hoisted column read: `acc.balance` -> `_col_balance[_tidx]`!
                if let ExprKind::Ident(cname) = &target.kind {
                    if let Some(cur) = self.soa_cursors.get(cname).cloned() {
                        let col_var = &cur.col_c_names[&field.name];
                        return Ok(Some(format!("{col_var}[{}]", cur.idx_c)));
                    }
                }
                let target_ty = self.expr_type(target.span);
                if is_slice_type(&target_ty) && field.name == "len" {
                    if let ExprKind::Ident(sname) = &target.kind {
                        if let Some(lv) = self.lookup_var(sname).and_then(|v| v.slice_len_c) {
                            return Ok(Some(lv));
                        }
                    }
                    return Err("slice `.len` requires variable".to_string());
                }
                if target_ty == Type::Str && field.name == "len" {
                    let s_c = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing str".to_string())?;
                    return Ok(Some(format!("({s_c}).len")));
                }
                if (is_table_type(&target_ty)
                    || target_ty == Type::OwnedString
                    || vec_elem_type(&target_ty).is_some())
                    && field.name == "len"
                {
                    let ptr_c = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing collection".to_string())?;
                    let tmp_p = self.next_tmp("cptr");
                    let tmp_l = self.next_tmp("clen");
                    self.push_line(&format!("void* {tmp_p} = {ptr_c};"));
                    self.push_line(&format!("div_i64 {tmp_l} = ((div_string_hdr*){tmp_p})->len;"));
                    if !is_borrowed_expr(target, self.typed) {
                        let pad = self.pad();
                        let code = self.drop_rvalue_stmt(&tmp_p, &target_ty, &pad);
                        self.body.push_str(&code);
                    }
                    return Ok(Some(tmp_l));
                }
                if let Some((kty, _)) = hashmap_kv_types(&target_ty) {
                    if field.name == "len" {
                        let m_c = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing map".to_string())?;
                        let tmp_p = self.next_tmp("mptr");
                        let tmp_l = self.next_tmp("mlen");
                        let fn_name = if matches!(kty, Type::Str | Type::OwnedString) {
                            "div_rt_map_str_len"
                        } else {
                            "div_rt_map_i64_len"
                        };
                        self.push_line(&format!("void* {tmp_p} = {m_c};"));
                        self.push_line(&format!("div_i64 {tmp_l} = {fn_name}({tmp_p});"));
                        if !is_borrowed_expr(target, self.typed) {
                            let pad = self.pad();
                            let code = self.drop_rvalue_stmt(&tmp_p, &target_ty, &pad);
                            self.body.push_str(&code);
                        }
                        return Ok(Some(tmp_l));
                    }
                }
                if target_ty == Type::JsonValue && field.name == "len" {
                    let j_c = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing json.Value".to_string())?;
                    let tmp_p = self.next_tmp("jptr");
                    let tmp_l = self.next_tmp("jlen");
                    self.push_line(&format!("void* {tmp_p} = {j_c};"));
                    self.push_line(&format!("div_i64 {tmp_l} = div_rt_json_len({tmp_p});"));
                    if !is_borrowed_expr(target, self.typed) {
                        let pad = self.pad();
                        let code = self.drop_rvalue_stmt(&tmp_p, &Type::JsonValue, &pad);
                        self.body.push_str(&code);
                    }
                    return Ok(Some(tmp_l));
                }
                let is_ptr = match &target.kind {
                    ExprKind::Ident(n) => self.lookup_var(n).map(|v| v.is_ptr).unwrap_or(false),
                    _ => matches!(target_ty, Type::RegionRef { .. }),
                };
                let obj_c = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing struct".to_string())?;
                let op = if is_ptr { "->" } else { "." };
                Ok(Some(format!(
                    "({obj_c}){op}f_{}",
                    sanitize_ident(&field.name)
                )))
            }
            ExprKind::Index { target, index } => {
                let target_ty = self.expr_type(target.span);
                let cont_c = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing index target".to_string())?;
                let idx_c = self
                    .compile_expr(index)?
                    .ok_or_else(|| "missing index".to_string())?;
                if slice_elem_type(&target_ty).is_some() {
                    Ok(Some(format!("({cont_c}[{idx_c}])")))
                } else if let Some(elem_ty) = vec_elem_type(&target_ty).cloned() {
                    let raw = format!("(((div_vec_hdr*)({cont_c}))->data[{idx_c}])");
                    Ok(Some(self.unpack_u64_expr(&raw, &elem_ty)))
                } else {
                    Err(format!("unsupported indexing on `{target_ty}`"))
                }
            }
            ExprKind::Call { callee, args, .. } => self.compile_call(callee, args, expr.span),
            ExprKind::If {
                cond,
                then_block,
                else_branch,
            } => {
                let res_ty = self.expr_type(expr.span);
                let has_val =
                    res_ty != Type::Void && res_ty != Type::Never && else_branch.is_some();
                let cond_c = self
                    .compile_expr(cond)?
                    .ok_or_else(|| "missing if condition".to_string())?;
                let res_var = if has_val {
                    let r = self.next_tmp("ifv");
                    let ct = self.c_type(&res_ty);
                    let z = self.zero_init_expr(&res_ty);
                    self.push_line(&format!("{ct} {r} = {z};"));
                    Some(r)
                } else {
                    None
                };

                self.push_line(&format!("if ({cond_c}) {{"));
                self.indent += 1;
                let tv = self.compile_block(then_block)?;
                let then_term = self.terminated;
                if !then_term {
                    if let (Some(rv), Some(v)) = (&res_var, tv) {
                        self.push_line(&format!("{rv} = {v};"));
                    }
                }
                self.indent -= 1;

                let else_term = if let Some(el) = else_branch {
                    self.terminated = false;
                    self.push_line("} else {");
                    self.indent += 1;
                    let ev = self.compile_expr(el)?;
                    let et = self.terminated;
                    if !et {
                        if let (Some(rv), Some(v)) = (&res_var, ev) {
                            self.push_line(&format!("{rv} = {v};"));
                        }
                    }
                    self.indent -= 1;
                    self.push_line("}");
                    et
                } else {
                    self.push_line("}");
                    false
                };

                self.terminated = then_term && else_term;
                Ok(res_var)
            }
            ExprKind::Match { scrutinee, arms } => self.compile_match(scrutinee, arms, expr.span),
            ExprKind::Block(b) | ExprKind::Unsafe(b) => self.compile_block(b),
            ExprKind::InlineAsm { template } => {
                let esc = escape_c_string(template);
                self.push_line("#if defined(__clang__) || defined(__GNUC__)");
                self.push_line(&format!("__asm__ volatile(\"{esc}\" ::: \"memory\");"));
                self.push_line("#endif");
                Ok(None)
            }
            other => Err(format!(
                "expression `{other:?}` not yet supported in DIV C/LLVM release backend"
            )),
        }
    }

    fn compile_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        match_span: divc_span::Span,
    ) -> Result<Option<String>, String> {
        let scrut_ty = self.expr_type(scrutinee.span);
        let scrut_expr = self
            .compile_expr(scrutinee)?
            .ok_or_else(|| "missing match scrutinee".to_string())?;
        let scrut_c = self.next_tmp("scrut");
        let scrut_ct = self.c_type(&scrut_ty);
        self.push_line(&format!("{scrut_ct} {scrut_c} = {scrut_expr};"));
        let scrut_owned = type_needs_drop(&scrut_ty, self.typed);
        if scrut_owned {
            self.null_out_var_expr(scrutinee);
        }

        let res_ty = self.expr_type(match_span);
        let has_val = res_ty != Type::Void && res_ty != Type::Never;
        let res_var = if has_val {
            let r = self.next_tmp("mv");
            let ct = self.c_type(&res_ty);
            let z = self.zero_init_expr(&res_ty);
            self.push_line(&format!("{ct} {r} = {z};"));
            Some(r)
        } else {
            None
        };

        let is_enum = matches!(scrut_ty, Type::Enum { .. });
        let is_result = matches!(&scrut_ty, Type::Generic { name, .. } if name == "Result");
        let discrim = if is_enum || is_result {
            format!("{scrut_c}.tag")
        } else {
            scrut_c.clone()
        };

        let mut all_terminated = true;

        for (arm_idx, arm) in arms.iter().enumerate() {
            let prefix = if arm_idx == 0 { "if" } else { "} else if" };
            match &arm.pattern {
                MatchPattern::Wildcard(_) => {
                    if arm_idx == 0 {
                        self.push_line("{");
                    } else {
                        self.push_line("} else {");
                    }
                }
                MatchPattern::Int(raw, _) => {
                    let bits = parse_int_literal_u64(raw)?;
                    if scrut_ty.is_unsigned_int() {
                        self.push_line(&format!("{prefix} ((div_u64)({discrim}) == (div_u64){bits}ULL) {{"));
                    } else {
                        self.push_line(&format!("{prefix} ((div_i64)({discrim}) == (div_i64){bits}ULL) {{"));
                    }
                }
                MatchPattern::Bool(b, _) => {
                    let c = if *b { 1 } else { 0 };
                    self.push_line(&format!("{prefix} ({discrim} == {c}) {{"));
                }
                MatchPattern::Variant { path, .. } => {
                    let vname = path.last().map(|p| p.name.as_str()).unwrap_or("");
                    let tag = match &scrut_ty {
                        Type::Enum { name: ename } => self.typed.enums[ename].variant_map[vname],
                        Type::Generic { name, .. } if name == "Result" => {
                            if vname == "Ok" { 0 } else { 1 }
                        }
                        _ => 0,
                    };
                    self.push_line(&format!("{prefix} ({discrim} == {tag}) {{"));
                }
            }

            self.indent += 1;
            self.terminated = false;
            self.push_scope();

            if let MatchPattern::Variant { path, bindings, .. } = &arm.pattern {
                if !bindings.is_empty() {
                    let vname = path.last().map(|p| p.name.as_str()).unwrap_or("");
                    if let Type::Enum { name: ename } = &scrut_ty {
                        let einfo = &self.typed.enums[ename];
                        let v_idx = einfo.variant_map[vname];
                        let ftys = einfo.variants[v_idx].fields.clone();
                        for (fi, (b, fty)) in bindings.iter().zip(ftys.iter()).enumerate() {
                            let owned = type_needs_drop(fty, self.typed);
                            let cname = self.next_tmp(&format!("mb_{}", sanitize_ident(&b.name)));
                            let ct = self.c_type(fty);
                            self.push_line(&format!("{ct} {cname} = {scrut_c}.u.v{v_idx}.p{fi};"));
                            let bkey = if b.name == "_" && owned {
                                format!("__div_mdrop_{fi}")
                            } else {
                                b.name.clone()
                            };
                            self.define_var(
                                bkey,
                                CVar {
                                    c_name: cname,
                                    ty: fty.clone(),
                                    owned,
                                    is_ptr: false,
                                    slice_len_c: None,
                                },
                            );
                        }
                    } else if let Type::Generic { name, args } = &scrut_ty {
                        if name == "Result" && args.len() == 2 {
                            let fty = if vname == "Ok" {
                                args[0].clone()
                            } else {
                                args[1].clone()
                            };
                            let b = &bindings[0];
                            let owned = type_needs_drop(&fty, self.typed);
                            let cname = self.next_tmp(&format!("rb_{}", sanitize_ident(&b.name)));
                            let ct = self.c_type(&fty);
                            let unpacked =
                                self.unpack_u64_expr(&format!("{scrut_c}.val"), &fty);
                            self.push_line(&format!("{ct} {cname} = {unpacked};"));
                            let bkey = if b.name == "_" && owned {
                                "__div_rdrop".to_string()
                            } else {
                                b.name.clone()
                            };
                            self.define_var(
                                bkey,
                                CVar {
                                    c_name: cname,
                                    ty: fty,
                                    owned,
                                    is_ptr: false,
                                    slice_len_c: None,
                                },
                            );
                        }
                    }
                }
            } else if matches!(arm.pattern, MatchPattern::Wildcard(_)) && scrut_owned {
                self.define_var(
                    "__div_mscrut".to_string(),
                    CVar {
                        c_name: scrut_c.clone(),
                        ty: scrut_ty.clone(),
                        owned: true,
                        is_ptr: false,
                        slice_len_c: None,
                    },
                );
            }

            let arm_val = self.compile_expr(&arm.body)?;
            if !self.terminated {
                all_terminated = false;
                if let (Some(rv), Some(v)) = (&res_var, arm_val.as_ref()) {
                    self.push_line(&format!("{rv} = {v};"));
                    self.null_out_returned_expr(&arm.body);
                } else if !has_val && !is_borrowed_expr(&arm.body, self.typed) && !matches!(arm.body.kind, ExprKind::Block(_)) {
                    let ab_ty = self.expr_type(arm.body.span);
                    if type_needs_drop(&ab_ty, self.typed) {
                        if let Some(v) = arm_val {
                            let tmp = self.next_tmp("adrop");
                            let ct = self.c_type(&ab_ty);
                            self.push_line(&format!("{ct} {tmp} = {v};"));
                            let pad = self.pad();
                            let code = self.drop_stmt_for_lvalue(&tmp, &ab_ty, &pad);
                            self.body.push_str(&code);
                        }
                    }
                }
                let top = self.vars.len() - 1;
                self.emit_drop_scope_at(top);
            }
            self.pop_scope();
            self.indent -= 1;

            if matches!(arm.pattern, MatchPattern::Wildcard(_)) {
                break;
            }
        }
        self.push_line("}");
        self.terminated = all_terminated;
        Ok(res_var)
    }

    fn compile_str_arg(
        &mut self,
        expr: &Expr,
    ) -> Result<(String, String, Option<String>), String> {
        if let ExprKind::String(raw) = &expr.kind {
            let s = unescape_string(raw);
            let esc = escape_c_string(&s);
            return Ok((format!("\"{esc}\""), format!("{}ULL", s.len()), None));
        }
        let ty = self.expr_type(expr.span);
        if ty == Type::OwnedString {
            let v = self
                .compile_expr(expr)?
                .ok_or_else(|| "missing String arg".to_string())?;
            let tmp = self.next_tmp("sarg");
            self.push_line(&format!("void* {tmp} = {v};"));
            let drop_me = if !is_borrowed_expr(expr, self.typed) {
                Some(tmp.clone())
            } else {
                None
            };
            return Ok((
                format!("((div_string_hdr*){tmp})->ptr"),
                format!("(div_usize)(((div_string_hdr*){tmp})->len)"),
                drop_me,
            ));
        }
        if ty == Type::Str {
            let v = self
                .compile_expr(expr)?
                .ok_or_else(|| "missing str arg".to_string())?;
            let tmp = self.next_tmp("strarg");
            self.push_line(&format!("div_str {tmp} = {v};"));
            return Ok((
                format!("{tmp}.ptr"),
                format!("(div_usize)({tmp}.len)"),
                None,
            ));
        }
        Err(format!("expected string arg, found `{ty}`"))
    }

    fn drop_temp_str(&mut self, temp: Option<String>) {
        if let Some(t) = temp {
            self.push_line(&format!("div_rt_str_free({t});"));
        }
    }

    fn compile_call(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        call_span: divc_span::Span,
    ) -> Result<Option<String>, String> {
        if let ExprKind::Field { target, field } = &callee.kind {
            // Enum payload constructor: `Shape.Rect(w, h)`
            if let ExprKind::Ident(ename) = &target.kind {
                if let Some(einfo) = self.typed.enums.get(ename) {
                    let v_idx = einfo.variant_map[&field.name];
                    let c_ty = enum_c_type(ename);
                    let tmp = self.next_tmp("ev");
                    self.push_line(&format!("{c_ty} {tmp} = {{0}};"));
                    self.push_line(&format!("{tmp}.tag = {v_idx};"));
                    for (fi, a) in args.iter().enumerate() {
                        let v = self
                            .compile_expr(&a.expr)?
                            .ok_or_else(|| "missing enum payload arg".to_string())?;
                        self.push_line(&format!("{tmp}.u.v{v_idx}.p{fi} = {v};"));
                        self.null_out_var_expr(&a.expr);
                    }
                    return Ok(Some(tmp));
                }
            }

            // `http.Server.new(addr)`
            if let ExprKind::Field {
                target: ns,
                field: cls,
            } = &target.kind
            {
                if matches!(&ns.kind, ExprKind::Ident(n) if n == "http")
                    && cls.name == "Server"
                    && field.name == "new"
                {
                    let (ap, al, tp) = self.compile_str_arg(&args[0].expr)?;
                    let r = self.next_tmp("srv");
                    self.push_line(&format!("void* {r} = div_rt_http_server_new({ap}, {al});"));
                    self.drop_temp_str(tp);
                    return Ok(Some(r));
                }
            }

            // Static module/type calls (`fs.*`, `env.*`, `json.*`, `shared.new`, `String.*`, `Vec.new`, `HashMap.new`, `Table.new`)
            if let ExprKind::Ident(cls) = &target.kind {
                if cls == "fs" {
                    return self.compile_fs_call(&field.name, args);
                }
                if cls == "env" {
                    return self.compile_env_call(&field.name, args);
                }
                if cls == "json" {
                    return self.compile_json_static(&field.name, args);
                }
                if cls == "tcp" {
                    return self.compile_tcp_static(&field.name, args);
                }
                if cls == "db" {
                    return self.compile_db_static(&field.name, args);
                }
                if cls == "pg" {
                    return self.compile_pg_static(&field.name, args);
                }
                if cls == "tls" {
                    return self.compile_tls_static(&field.name, args);
                }
                if cls == "shared" && field.name == "new" {
                    let inner_ty = self.expr_type(args[0].expr.span);
                    let v = self
                        .compile_expr(&args[0].expr)?
                        .ok_or_else(|| "missing shared.new arg".to_string())?;
                    let packed = self.pack_u64_expr(&v, &inner_ty);
                    let drop_fn = shared_c_drop_fn(&inner_ty);
                    self.null_out_var_expr(&args[0].expr);
                    let r = self.next_tmp("sh");
                    self.push_line(&format!(
                        "void* {r} = div_rt_shared_new({packed}, (void*){drop_fn});"
                    ));
                    return Ok(Some(r));
                }
                if cls == "String" && field.name == "new" {
                    let r = self.next_tmp("str");
                    self.push_line(&format!("void* {r} = div_rt_str_new();"));
                    return Ok(Some(r));
                }
                if cls == "String" && field.name == "from" {
                    let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                    let r = self.next_tmp("str");
                    self.push_line(&format!("void* {r} = div_rt_str_from({p}, {l});"));
                    self.drop_temp_str(tp);
                    return Ok(Some(r));
                }
                if cls == "Vec" && field.name == "new" {
                    let call_ty = self.expr_type(call_span);
                    let elem_ty = vec_elem_type(&call_ty).cloned().unwrap_or(Type::I64);
                    let r = self.next_tmp("vec");
                    if type_needs_drop(&elem_ty, self.typed) {
                        let drop_fn = shared_c_drop_fn(&elem_ty);
                        self.push_line(&format!(
                            "void* {r} = div_rt_vec_new_with_drop((void*){drop_fn});"
                        ));
                    } else {
                        self.push_line(&format!("void* {r} = div_rt_vec_new();"));
                    }
                    return Ok(Some(r));
                }
                if cls == "HashMap" && field.name == "new" {
                    let call_ty = self.expr_type(call_span);
                    let (is_str, val_ty) = hashmap_kv_types(&call_ty)
                        .map(|(k, v)| (matches!(k, Type::Str | Type::OwnedString), v.clone()))
                        .unwrap_or((true, Type::I64));
                    let r = self.next_tmp("map");
                    if type_needs_drop(&val_ty, self.typed) {
                        let drop_fn = shared_c_drop_fn(&val_ty);
                        let fn_name = if is_str {
                            "div_rt_map_str_new_with_drop"
                        } else {
                            "div_rt_map_i64_new_with_drop"
                        };
                        self.push_line(&format!("void* {r} = {fn_name}((void*){drop_fn});"));
                    } else {
                        let fn_name = if is_str {
                            "div_rt_map_str_new"
                        } else {
                            "div_rt_map_i64_new"
                        };
                        self.push_line(&format!("void* {r} = {fn_name}();"));
                    }
                    return Ok(Some(r));
                }
                if cls == "Table" && field.name == "new" {
                    let call_ty = self.expr_type(call_span);
                    let sname = table_struct_name(&call_ty)
                        .ok_or_else(|| format!("Table.new missing struct type ({call_ty})"))?;
                    let ncols = self.typed.structs[&sname].fields.len();
                    let cap = self
                        .compile_expr(&args[0].expr)?
                        .ok_or_else(|| "missing Table.new cap".to_string())?;
                    let r = self.next_tmp("tbl");
                    self.push_line(&format!(
                        "void* {r} = div_rt_table_new({ncols}LL, {cap});"
                    ));
                    return Ok(Some(r));
                }
            }

            let recv_ty = self.expr_type(target.span);

            // Structured Concurrency `ScopeHandle.spawn(|| ...)`
            if recv_ty == Type::Extern("ScopeHandle".to_string()) && field.name == "spawn" {
                let scope_c = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing ScopeHandle".to_string())?;
                return self.compile_spawn_c_thunk(&scope_c, &args[0].expr);
            }

            // `Task<T>.join()`
            if let Some(inner_ty) = task_inner_type(&recv_ty).cloned() {
                if field.name == "join" {
                    let t_c = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing Task".to_string())?;
                    let ttmp = self.next_tmp("tptr");
                    let raw = self.next_tmp("jraw");
                    self.push_line(&format!("void* {ttmp} = {t_c};"));
                    self.push_line(&format!("div_u64 {raw} = div_rt_task_join({ttmp});"));
                    if !is_borrowed_expr(target, self.typed) {
                        self.push_line(&format!("div_rt_task_free({ttmp});"));
                    }
                    if inner_ty == Type::Void {
                        return Ok(None);
                    }
                    if type_needs_sret_box(&inner_ty) {
                        let ct = self.c_type(&inner_ty);
                        let out_c = self.next_tmp("jval");
                        self.push_line(&format!("{ct} {out_c} = *({ct}*)(div_usize){raw};"));
                        self.push_line(&format!(
                            "div_rt_sret_box_free((void*)(div_usize){raw}, sizeof({ct}));"
                        ));
                        return Ok(Some(out_c));
                    }
                    let out_c = self.next_tmp("jval");
                    let ct = self.c_type(&inner_ty);
                    let unpacked = self.unpack_u64_expr(&raw, &inner_ty);
                    self.push_line(&format!("{ct} {out_c} = {unpacked};"));
                    return Ok(Some(out_c));
                }
            }

            // Perceus `shared<T>` instance methods
            if let Some(inner_ty) = shared_inner_type(&recv_ty).cloned() {
                return self.compile_shared_method(target, &field.name, args, &inner_ty);
            }

            // `json.Value` instance methods
            if recv_ty == Type::JsonValue {
                return self.compile_json_method(target, &field.name, args);
            }

            // `String` instance methods
            if recv_ty == Type::OwnedString {
                return self.compile_string_method(target, &field.name, args);
            }

            // `Vec<T>` instance methods
            if let Some(elem_ty) = vec_elem_type(&recv_ty).cloned() {
                return self.compile_vec_method(target, &field.name, args, &elem_ty);
            }

            // `HashMap<K, V>` instance methods
            if let Some((kty, vty)) = hashmap_kv_types(&recv_ty) {
                let kty = kty.clone();
                let vty = vty.clone();
                return self.compile_map_method(target, &field.name, args, &kty, &vty);
            }

            // `std.http`, `std.tcp`, & `std.db` instance methods
            if let Type::Extern(ref ename) = recv_ty {
                if ename.starts_with("http.") {
                    return self.compile_http_method(ename, target, &field.name, args);
                }
                if matches!(
                    ename.as_str(),
                    "tcp.Listener"
                        | "tcp.Stream"
                        | "db.Store"
                        | "db.Redis"
                        | "pg.Client"
                        | "pg.Rows"
                        | "tls.Stream"
                ) {
                    return self.compile_net_db_method(ename, target, &field.name, args);
                }
            }

            // `Table<soa struct>` instance methods (`.push(...)`, `.free()`)
            if let Some(sname) = table_struct_name(&recv_ty) {
                let t_c = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing Table".to_string())?;
                if field.name == "free" {
                    self.push_line(&format!("div_rt_table_free({t_c});"));
                    self.null_out_var_expr(target);
                    return Ok(None);
                }
                if field.name == "push" {
                    let ExprKind::StructLit { fields: inits, .. } = &args[0].expr.kind else {
                        return Err("Table.push expects a struct literal".to_string());
                    };
                    let th = self.next_tmp("th");
                    let idx = self.next_tmp("ti");
                    self.push_line(&format!("div_table_hdr* {th} = (div_table_hdr*)({t_c});"));
                    self.push_line(&format!("if ({th}->len >= {th}->cap) {{ div_rt_table_grow({th}); }}"));
                    self.push_line(&format!("div_i64 {idx} = {th}->len;"));
                    let field_pos: HashMap<String, (usize, Type)> = self.typed.structs[&sname]
                        .fields
                        .iter()
                        .enumerate()
                        .map(|(i, (n, t))| (n.clone(), (i, t.clone())))
                        .collect();
                    for fi in inits {
                        let (col_i, fty) = &field_pos[&fi.name.name];
                        let v = self
                            .compile_expr(&fi.value)?
                            .ok_or_else(|| format!("missing field `{}`", fi.name.name))?;
                        let fct = self.c_type(fty);
                        self.push_line(&format!("(({fct}*){th}->cols[{col_i}])[{idx}] = {v};"));
                    }
                    self.push_line(&format!("{th}->len = {idx} + 1;"));
                    return Ok(None);
                }
            }
        }

        let ExprKind::Ident(fn_name) = &callee.kind else {
            return Err("unsupported indirect call in C codegen".to_string());
        };

        // Built-ins: `Ok`, `Err`, `live_allocs`, `now_ms`, `thread_id`, `sleep_ms`, `print`, `assert`
        if fn_name == "Ok" || fn_name == "Err" {
            let tag = if fn_name == "Ok" { 0 } else { 1 };
            let arg_ty = self.expr_type(args[0].expr.span);
            let v = self
                .compile_expr(&args[0].expr)?
                .unwrap_or_else(|| "0".to_string());
            let packed = self.pack_u64_expr(&v, &arg_ty);
            let r = self.next_tmp("res");
            self.push_line(&format!("div_res {r} = {{ {tag}ULL, {packed} }};"));
            self.null_out_var_expr(&args[0].expr);
            return Ok(Some(r));
        }
        if fn_name == "live_allocs" {
            let r = self.next_tmp("la");
            self.push_line(&format!("div_i64 {r} = div_rt_live_allocs();"));
            return Ok(Some(r));
        }
        if fn_name == "black_box" {
            let arg_ty = self.expr_type(args[0].expr.span);
            let v = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `black_box` argument".to_string())?;
            if type_needs_drop(&arg_ty, self.typed) {
                self.null_out_var_expr(&args[0].expr);
            }
            let r = self.next_tmp("bb");
            match arg_ty {
                Type::F64 => {
                    self.push_line(&format!("div_f64 {r} = div_black_box_f64({v});"));
                    return Ok(Some(r));
                }
                Type::I64 => {
                    self.push_line(&format!("div_i64 {r} = (div_i64)div_black_box_u64((div_u64)({v}));"));
                    return Ok(Some(r));
                }
                Type::U64 => {
                    self.push_line(&format!("div_u64 {r} = div_black_box_u64({v});"));
                    return Ok(Some(r));
                }
                Type::I32 | Type::U32 | Type::U16 | Type::U8 => {
                    let ct = self.c_type(&arg_ty);
                    self.push_line(&format!("{ct} {r} = ({ct})div_black_box_u64((div_u64)({v}));"));
                    return Ok(Some(r));
                }
                Type::Bool => {
                    self.push_line(&format!("div_bool {r} = (div_bool)(div_black_box_u64((div_u64)({v})) != 0);"));
                    return Ok(Some(r));
                }
                _ => return Ok(Some(v)),
            }
        }
        if fn_name == "now_ms" {
            let r = self.next_tmp("now");
            self.push_line(&format!("div_f64 {r} = div_rt_now_ms();"));
            return Ok(Some(r));
        }
        if fn_name == "thread_id" {
            let r = self.next_tmp("tid");
            self.push_line(&format!("div_i64 {r} = div_rt_thread_id();"));
            return Ok(Some(r));
        }
        if fn_name == "sleep_ms" {
            let ms = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing sleep_ms arg".to_string())?;
            self.push_line(&format!("div_rt_sleep_ms({ms});"));
            return Ok(None);
        }
        if fn_name == "print" {
            for (idx, a) in args.iter().enumerate() {
                if idx > 0 {
                    self.push_line("div_rt_print_space();");
                }
                let ty = self.expr_type(a.expr.span);
                if matches!(a.expr.kind, ExprKind::String(_)) || ty == Type::Str {
                    let (p, l, tp) = self.compile_str_arg(&a.expr)?;
                    self.push_line(&format!("div_rt_print_str({p}, {l});"));
                    self.drop_temp_str(tp);
                } else {
                    let v = self
                        .compile_expr(&a.expr)?
                        .ok_or_else(|| "missing print arg".to_string())?;
                    match ty {
                        Type::OwnedString => {
                            let tmp = self.next_tmp("ps");
                            self.push_line(&format!("void* {tmp} = {v};"));
                            self.push_line(&format!("div_rt_print_string({tmp});"));
                            if !is_borrowed_expr(&a.expr, self.typed) {
                                self.push_line(&format!("div_rt_str_free({tmp});"));
                            }
                        }
                        Type::F64 => self.push_line(&format!("div_rt_print_f64({v});")),
                        Type::U64 | Type::U32 | Type::U16 | Type::U8 => {
                            self.push_line(&format!("div_rt_print_u64((div_u64)({v}));"))
                        }
                        Type::Bool => self.push_line(&format!("div_rt_print_bool({v});")),
                        _ => self.push_line(&format!("div_rt_print_i64((div_i64)({v}));")),
                    }
                }
            }
            self.push_line("div_rt_print_newline();");
            return Ok(None);
        }
        if fn_name == "assert" {
            let cond = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing assert cond".to_string())?;
            if self.target == CEmitTarget::Freestanding {
                self.push_line(&format!("if (!({cond})) {{ div_freestanding_trap(); }}"));
            } else if args.len() == 2 {
                let (mp, ml, tp) = self.compile_str_arg(&args[1].expr)?;
                self.push_line(&format!("div_rt_assert_msg({cond}, {mp}, (div_i64)({ml}));"));
                self.drop_temp_str(tp);
            } else {
                self.push_line(&format!("div_rt_assert({cond});"));
            }
            return Ok(None);
        }
        // Controlled `unsafe { ... }` raw-memory & volatile MMIO hardware intrinsics (zero runtime deps!)
        if fn_name == "addr_of" {
            let r = self.next_tmp("addr");
            if let ExprKind::Ident(vname) = &args[0].expr.kind {
                if let Some(v) = self.lookup_var(vname) {
                    if v.is_ptr {
                        self.push_line(&format!(
                            "div_u64 {r} = (div_u64)(div_usize)({});",
                            v.c_name
                        ));
                    } else {
                        self.push_line(&format!(
                            "div_u64 {r} = (div_u64)(div_usize)(&{});",
                            v.c_name
                        ));
                    }
                    return Ok(Some(r));
                }
            }
            let arg_ty = self.expr_type(args[0].expr.span);
            let ct = self.c_type(&arg_ty);
            let v = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `addr_of` argument".to_string())?;
            let tmp = self.next_tmp("addrtmp");
            self.push_line(&format!("{ct} {tmp} = {v};"));
            self.push_line(&format!("div_u64 {r} = (div_u64)(div_usize)(&{tmp});"));
            return Ok(Some(r));
        }
        if fn_name == "slice_ptr" {
            let v = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `slice_ptr` argument".to_string())?;
            let r = self.next_tmp("sptr");
            self.push_line(&format!("div_u64 {r} = (div_u64)(div_usize)({v});"));
            return Ok(Some(r));
        }
        if fn_name == "ptr_read_u8" {
            let addr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_read_u8` address".to_string())?;
            let r = self.next_tmp("r8");
            self.push_line(&format!(
                "div_u64 {r} = (div_u64)(*(volatile unsigned char*)(div_usize)({addr}));"
            ));
            return Ok(Some(r));
        }
        if fn_name == "ptr_write_u8" {
            let addr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_write_u8` address".to_string())?;
            let val = self
                .compile_expr(&args[1].expr)?
                .ok_or_else(|| "missing `ptr_write_u8` value".to_string())?;
            self.push_line(&format!(
                "*(volatile unsigned char*)(div_usize)({addr}) = (unsigned char)({val});"
            ));
            return Ok(None);
        }
        if fn_name == "ptr_read_u16" {
            let addr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_read_u16` address".to_string())?;
            let r = self.next_tmp("r16");
            self.push_line(&format!(
                "div_u16 {r} = *(volatile div_u16*)(div_usize)({addr});"
            ));
            return Ok(Some(r));
        }
        if fn_name == "ptr_write_u16" {
            let addr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_write_u16` address".to_string())?;
            let val = self
                .compile_expr(&args[1].expr)?
                .ok_or_else(|| "missing `ptr_write_u16` value".to_string())?;
            self.push_line(&format!(
                "*(volatile div_u16*)(div_usize)({addr}) = (div_u16)({val});"
            ));
            return Ok(None);
        }
        if fn_name == "ptr_read_u32" {
            let addr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_read_u32` address".to_string())?;
            let r = self.next_tmp("r32");
            self.push_line(&format!(
                "div_u32 {r} = *(volatile div_u32*)(div_usize)({addr});"
            ));
            return Ok(Some(r));
        }
        if fn_name == "ptr_write_u32" {
            let addr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_write_u32` address".to_string())?;
            let val = self
                .compile_expr(&args[1].expr)?
                .ok_or_else(|| "missing `ptr_write_u32` value".to_string())?;
            self.push_line(&format!(
                "*(volatile div_u32*)(div_usize)({addr}) = (div_u32)({val});"
            ));
            return Ok(None);
        }
        if fn_name == "ptr_read_u64" {
            let addr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_read_u64` address".to_string())?;
            let r = self.next_tmp("r64");
            self.push_line(&format!(
                "div_u64 {r} = *(volatile div_u64*)(div_usize)({addr});"
            ));
            return Ok(Some(r));
        }
        if fn_name == "ptr_write_u64" {
            let addr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_write_u64` address".to_string())?;
            let val = self
                .compile_expr(&args[1].expr)?
                .ok_or_else(|| "missing `ptr_write_u64` value".to_string())?;
            self.push_line(&format!(
                "*(volatile div_u64*)(div_usize)({addr}) = (div_u64)({val});"
            ));
            return Ok(None);
        }

        // User-defined function call
        let c_fn = self
            .fn_c_names
            .get(fn_name)
            .cloned()
            .ok_or_else(|| format!("unknown function `{fn_name}` in C codegen"))?;
        let param_modes = self
            .fn_param_modes
            .get(fn_name)
            .cloned()
            .unwrap_or_default();
        let ret_ty = self
            .typed
            .functions
            .get(fn_name)
            .map(|s| s.ret.clone())
            .unwrap_or(Type::Void);

        let mut c_args = Vec::new();
        let mut temp_drops: Vec<(String, Type)> = Vec::new();

        for (idx, a) in args.iter().enumerate() {
            let arg_ty = self.expr_type(a.expr.span);
            let pmode = param_modes.get(idx).copied().unwrap_or(ParamMode::In);
            if arg_ty == Type::Str {
                let (p, l, tp) = self.compile_str_arg(&a.expr)?;
                c_args.push(p);
                c_args.push(format!("(div_i64)({l})"));
                if let Some(t) = tp {
                    temp_drops.push((t, Type::OwnedString));
                }
            } else if is_slice_type(&arg_ty) {
                let ExprKind::Ident(sname) = &a.expr.kind else {
                    return Err("slice arg must be variable".to_string());
                };
                let sv = self
                    .lookup_var(sname)
                    .ok_or_else(|| format!("unknown slice `{sname}`"))?;
                let lv = sv
                    .slice_len_c
                    .ok_or_else(|| format!("slice `{sname}` missing len"))?;
                c_args.push(sv.c_name);
                c_args.push(lv);
            } else if matches!(arg_ty, Type::Struct { .. }) && pmode == ParamMode::Mut {
                let is_already_ptr = match &a.expr.kind {
                    ExprKind::Ident(n) => self.lookup_var(n).map(|v| v.is_ptr).unwrap_or(false),
                    _ => false,
                };
                let v = self
                    .compile_expr(&a.expr)?
                    .ok_or_else(|| "missing mut struct arg".to_string())?;
                if is_already_ptr {
                    c_args.push(v);
                } else {
                    c_args.push(format!("&{v}"));
                }
            } else {
                let v = self
                    .compile_expr(&a.expr)?
                    .ok_or_else(|| format!("missing arg to `{fn_name}`"))?;
                if a.mode == ParamMode::Take || pmode == ParamMode::Take {
                    let tmp = self.next_tmp("targ");
                    let ct = self.c_type(&arg_ty);
                    self.push_line(&format!("{ct} {tmp} = {v};"));
                    self.null_out_var_expr(&a.expr);
                    c_args.push(tmp);
                } else if !is_borrowed_expr(&a.expr, self.typed) && type_needs_drop(&arg_ty, self.typed) {
                    let tmp = self.next_tmp("tmparg");
                    let ct = self.c_type(&arg_ty);
                    self.push_line(&format!("{ct} {tmp} = {v};"));
                    temp_drops.push((tmp.clone(), arg_ty));
                    c_args.push(tmp);
                } else {
                    c_args.push(v);
                }
            }
        }

        let call_expr = format!("{c_fn}({})", c_args.join(", "));
        let res = if ret_ty == Type::Void {
            self.push_line(&format!("{call_expr};"));
            None
        } else {
            let r = self.next_tmp("call");
            let ct = self.c_type(&ret_ty);
            self.push_line(&format!("{ct} {r} = {call_expr};"));
            Some(r)
        };

        let pad = self.pad();
        for (tv, tty) in temp_drops {
            let code = self.drop_stmt_for_lvalue(&tv, &tty, &pad);
            self.body.push_str(&code);
        }
        Ok(res)
    }

    fn compile_fs_call(&mut self, method: &str, args: &[CallArg]) -> Result<Option<String>, String> {
        match method {
            "read_to_string" | "remove" => {
                let (pp, pl, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("fsr");
                let fn_name = if method == "read_to_string" {
                    "div_rt_fs_read_to_string"
                } else {
                    "div_rt_fs_remove"
                };
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("{fn_name}(&{r}, {pp}, {pl});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            "write_string" | "append_string" => {
                let (pp, pl, tp1) = self.compile_str_arg(&args[0].expr)?;
                let (dp, dl, tp2) = self.compile_str_arg(&args[1].expr)?;
                let r = self.next_tmp("fsr");
                let fn_name = if method == "write_string" {
                    "div_rt_fs_write_string"
                } else {
                    "div_rt_fs_append_string"
                };
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("{fn_name}(&{r}, {pp}, {pl}, {dp}, {dl});"));
                self.drop_temp_str(tp2);
                self.drop_temp_str(tp1);
                Ok(Some(r))
            }
            "exists" => {
                let (pp, pl, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("fse");
                self.push_line(&format!("div_bool {r} = div_rt_fs_exists({pp}, {pl});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            _ => Err(format!("unknown `fs.{method}`")),
        }
    }

    fn compile_env_call(
        &mut self,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        match method {
            "get" => {
                let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("envr");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_env_get(&{r}, {kp}, {kl});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            "set" => {
                let (kp, kl, tp1) = self.compile_str_arg(&args[0].expr)?;
                let (vp, vl, tp2) = self.compile_str_arg(&args[1].expr)?;
                self.push_line(&format!("div_rt_env_set({kp}, {kl}, {vp}, {vl});"));
                self.drop_temp_str(tp2);
                self.drop_temp_str(tp1);
                Ok(None)
            }
            "args_count" => {
                let r = self.next_tmp("argc");
                self.push_line(&format!("div_i64 {r} = div_rt_env_args_count();"));
                Ok(Some(r))
            }
            "arg" => {
                let idx = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing env.arg idx".to_string())?;
                let r = self.next_tmp("argv");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_env_arg(&{r}, {idx});"));
                Ok(Some(r))
            }
            "cwd" => {
                let r = self.next_tmp("cwd");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_env_cwd(&{r});"));
                Ok(Some(r))
            }
            _ => Err(format!("unknown `env.{method}`")),
        }
    }

    fn compile_json_static(
        &mut self,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        match method {
            "parse" => {
                let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("jp");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_json_parse(&{r}, {p}, {l});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            "object" => {
                let r = self.next_tmp("jobj");
                self.push_line(&format!("void* {r} = div_rt_json_object();"));
                Ok(Some(r))
            }
            "array" => {
                let r = self.next_tmp("jarr");
                self.push_line(&format!("void* {r} = div_rt_json_array();"));
                Ok(Some(r))
            }
            _ => Err(format!("unknown `json.{method}`")),
        }
    }

    fn compile_tcp_static(
        &mut self,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        match method {
            "bind" => {
                let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("tbind");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_tcp_bind(&{r}, {p}, {l});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            "connect" => {
                let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("tconn");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_tcp_connect(&{r}, {p}, {l});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            _ => Err(format!("unknown `tcp.{method}`")),
        }
    }

    fn compile_db_static(
        &mut self,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        match method {
            "open" => {
                let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("dbopen");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_db_open(&{r}, {p}, {l});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            "redis_connect" => {
                let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("rconn");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_redis_connect(&{r}, {p}, {l});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            _ => Err(format!("unknown `db.{method}`")),
        }
    }

    fn compile_pg_static(
        &mut self,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        match method {
            "connect" => {
                let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("pgconn");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_pg_connect(&{r}, {p}, {l});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            _ => Err(format!("unknown `pg.{method}`")),
        }
    }

    fn compile_tls_static(
        &mut self,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        match method {
            "connect" | "connect_insecure" => {
                let (hp, hl, th) = self.compile_str_arg(&args[0].expr)?;
                let port = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing tls port".to_string())?;
                let r = self.next_tmp("tlsc");
                let sym = if method == "connect" {
                    "div_rt_tls_connect"
                } else {
                    "div_rt_tls_connect_insecure"
                };
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("{sym}(&{r}, {hp}, {hl}, (div_i64)({port}));"));
                self.drop_temp_str(th);
                Ok(Some(r))
            }
            "https_get" | "https_get_insecure" => {
                let (up, ul, tu) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("hget");
                let sym = if method == "https_get" {
                    "div_rt_tls_https_get"
                } else {
                    "div_rt_tls_https_get_insecure"
                };
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("{sym}(&{r}, {up}, {ul});"));
                self.drop_temp_str(tu);
                Ok(Some(r))
            }
            "https_post" => {
                let (up, ul, tu) = self.compile_str_arg(&args[0].expr)?;
                let (bp, bl, tb) = self.compile_str_arg(&args[1].expr)?;
                let (cp, cl, tc) = self.compile_str_arg(&args[2].expr)?;
                let r = self.next_tmp("hpost");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!(
                    "div_rt_tls_https_post(&{r}, {up}, {ul}, {bp}, {bl}, {cp}, {cl});"
                ));
                self.drop_temp_str(tc);
                self.drop_temp_str(tb);
                self.drop_temp_str(tu);
                Ok(Some(r))
            }
            _ => Err(format!("unknown `tls.{method}`")),
        }
    }

    fn compile_net_db_method(
        &mut self,
        ename: &str,
        target: &Expr,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        let hv = self
            .compile_expr(target)?
            .ok_or_else(|| format!("missing `{ename}` handle"))?;
        let hptr = self.next_tmp("ndh");
        self.push_line(&format!("void* {hptr} = {hv};"));

        match (ename, method) {
            ("tcp.Listener", "local_port") => {
                let r = self.next_tmp("tport");
                self.push_line(&format!("div_i64 {r} = div_rt_tcp_listener_port({hptr});"));
                Ok(Some(r))
            }
            ("tcp.Listener", "accept") => {
                let r = self.next_tmp("tacc");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_tcp_accept(&{r}, {hptr});"));
                Ok(Some(r))
            }
            ("tcp.Listener", "close") => {
                self.push_line(&format!("div_rt_tcp_listener_close({hptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }

            ("tcp.Stream", "write") => {
                let (dp, dl, td) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("twr");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_tcp_write(&{r}, {hptr}, {dp}, {dl});"));
                self.drop_temp_str(td);
                Ok(Some(r))
            }
            ("tcp.Stream", "read_line") => {
                let r = self.next_tmp("trl");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_tcp_read_line(&{r}, {hptr});"));
                Ok(Some(r))
            }
            ("tcp.Stream", "read_bytes") => {
                let n = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing read_bytes max_len".to_string())?;
                let r = self.next_tmp("trb");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_tcp_read_bytes(&{r}, {hptr}, {n});"));
                Ok(Some(r))
            }
            ("tcp.Stream", "close") => {
                self.push_line(&format!("div_rt_tcp_stream_close({hptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }

            ("db.Store", "set") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let (vp, vl, tv) = self.compile_str_arg(&args[1].expr)?;
                let r = self.next_tmp("dbset");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!(
                    "div_rt_db_set(&{r}, {hptr}, {kp}, {kl}, {vp}, {vl});"
                ));
                self.drop_temp_str(tk);
                self.drop_temp_str(tv);
                Ok(Some(r))
            }
            ("db.Store", "set_i64") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let v = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing db.set_i64 value".to_string())?;
                let r = self.next_tmp("dbseti");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!(
                    "div_rt_db_set_i64(&{r}, {hptr}, {kp}, {kl}, {v});"
                ));
                self.drop_temp_str(tk);
                Ok(Some(r))
            }
            ("db.Store", "get") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("dbget");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_db_get(&{r}, {hptr}, {kp}, {kl});"));
                self.drop_temp_str(tk);
                Ok(Some(r))
            }
            ("db.Store", "get_i64") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("dbgeti");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_db_get_i64(&{r}, {hptr}, {kp}, {kl});"));
                self.drop_temp_str(tk);
                Ok(Some(r))
            }
            ("db.Store", "has") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("dbhas");
                self.push_line(&format!("div_bool {r} = div_rt_db_has({hptr}, {kp}, {kl});"));
                self.drop_temp_str(tk);
                Ok(Some(r))
            }
            ("db.Store", "delete") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("dbdel");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_db_delete(&{r}, {hptr}, {kp}, {kl});"));
                self.drop_temp_str(tk);
                Ok(Some(r))
            }
            ("db.Store", "len") => {
                let r = self.next_tmp("dblen");
                self.push_line(&format!("div_i64 {r} = div_rt_db_len({hptr});"));
                Ok(Some(r))
            }
            ("db.Store", "compact") => {
                let r = self.next_tmp("dbcmp");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_db_compact(&{r}, {hptr});"));
                Ok(Some(r))
            }
            ("db.Store", "close") => {
                self.push_line(&format!("div_rt_db_close({hptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }

            ("db.Redis", "ping") => {
                let r = self.next_tmp("rping");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_redis_ping(&{r}, {hptr});"));
                Ok(Some(r))
            }
            ("db.Redis", "set") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let (vp, vl, tv) = self.compile_str_arg(&args[1].expr)?;
                let r = self.next_tmp("rset");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!(
                    "div_rt_redis_set(&{r}, {hptr}, {kp}, {kl}, {vp}, {vl});"
                ));
                self.drop_temp_str(tk);
                self.drop_temp_str(tv);
                Ok(Some(r))
            }
            ("db.Redis", "get") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("rget");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_redis_get(&{r}, {hptr}, {kp}, {kl});"));
                self.drop_temp_str(tk);
                Ok(Some(r))
            }
            ("db.Redis", "incr") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("rincr");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_redis_incr(&{r}, {hptr}, {kp}, {kl});"));
                self.drop_temp_str(tk);
                Ok(Some(r))
            }
            ("db.Redis", "del") => {
                let (kp, kl, tk) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("rdel");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_redis_del(&{r}, {hptr}, {kp}, {kl});"));
                self.drop_temp_str(tk);
                Ok(Some(r))
            }
            ("db.Redis", "close") => {
                self.push_line(&format!("div_rt_redis_close({hptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }
            ("pg.Client", "ping") => {
                let r = self.next_tmp("pgping");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_pg_ping(&{r}, {hptr});"));
                Ok(Some(r))
            }
            ("pg.Client", "exec") => {
                let (sp, sl, ts) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("pgexec");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_pg_exec(&{r}, {hptr}, {sp}, {sl});"));
                self.drop_temp_str(ts);
                Ok(Some(r))
            }
            ("pg.Client", "exec_param") => {
                let (sp, sl, ts) = self.compile_str_arg(&args[0].expr)?;
                let (pp, pl, tp) = self.compile_str_arg(&args[1].expr)?;
                let r = self.next_tmp("pgexecp");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!(
                    "div_rt_pg_exec_param(&{r}, {hptr}, {sp}, {sl}, {pp}, {pl});"
                ));
                self.drop_temp_str(tp);
                self.drop_temp_str(ts);
                Ok(Some(r))
            }
            ("pg.Client", "query") => {
                let (sp, sl, ts) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("pgq");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_pg_query(&{r}, {hptr}, {sp}, {sl});"));
                self.drop_temp_str(ts);
                Ok(Some(r))
            }
            ("pg.Client", "query_param") => {
                let (sp, sl, ts) = self.compile_str_arg(&args[0].expr)?;
                let (pp, pl, tp) = self.compile_str_arg(&args[1].expr)?;
                let r = self.next_tmp("pgqp");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!(
                    "div_rt_pg_query_param(&{r}, {hptr}, {sp}, {sl}, {pp}, {pl});"
                ));
                self.drop_temp_str(tp);
                self.drop_temp_str(ts);
                Ok(Some(r))
            }
            ("pg.Client", "close") => {
                self.push_line(&format!("div_rt_pg_close({hptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }
            ("pg.Rows", "len") => {
                let r = self.next_tmp("pgrl");
                self.push_line(&format!("div_i64 {r} = div_rt_pg_rows_len({hptr});"));
                Ok(Some(r))
            }
            ("pg.Rows", "cols") => {
                let r = self.next_tmp("pgrc");
                self.push_line(&format!("div_i64 {r} = div_rt_pg_rows_cols({hptr});"));
                Ok(Some(r))
            }
            ("pg.Rows", "col_name") => {
                let col = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing col index".to_string())?;
                let r = self.next_tmp("pgcn");
                self.push_line(&format!(
                    "void* {r} = div_rt_pg_rows_col_name({hptr}, (div_i64)({col}));"
                ));
                Ok(Some(r))
            }
            ("pg.Rows", "get_str") => {
                let row = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing row index".to_string())?;
                let col = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing col index".to_string())?;
                let r = self.next_tmp("pgcs");
                self.push_line(&format!(
                    "void* {r} = div_rt_pg_rows_get_str({hptr}, (div_i64)({row}), (div_i64)({col}));"
                ));
                Ok(Some(r))
            }
            ("pg.Rows", "get_i64") => {
                let row = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing row index".to_string())?;
                let col = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing col index".to_string())?;
                let r = self.next_tmp("pgci");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!(
                    "div_rt_pg_rows_get_i64(&{r}, {hptr}, (div_i64)({row}), (div_i64)({col}));"
                ));
                Ok(Some(r))
            }
            ("pg.Rows", "is_null") => {
                let row = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing row index".to_string())?;
                let col = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing col index".to_string())?;
                let r = self.next_tmp("pgnull");
                self.push_line(&format!(
                    "div_bool {r} = div_rt_pg_rows_is_null({hptr}, (div_i64)({row}), (div_i64)({col}));"
                ));
                Ok(Some(r))
            }
            ("pg.Rows", "free") => {
                self.push_line(&format!("div_rt_pg_rows_free({hptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }
            ("tls.Stream", "write") => {
                let (dp, dl, td) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("tlsw");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_tls_write(&{r}, {hptr}, {dp}, {dl});"));
                self.drop_temp_str(td);
                Ok(Some(r))
            }
            ("tls.Stream", "read_line") => {
                let r = self.next_tmp("tlsrl");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_tls_read_line(&{r}, {hptr});"));
                Ok(Some(r))
            }
            ("tls.Stream", "read_bytes") => {
                let m = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing tls.Stream.read_bytes max_len".to_string())?;
                let r = self.next_tmp("tlsrb");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!(
                    "div_rt_tls_read_bytes(&{r}, {hptr}, (div_i64)({m}));"
                ));
                Ok(Some(r))
            }
            ("tls.Stream", "close") => {
                self.push_line(&format!("div_rt_tls_close({hptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }
            _ => Err(format!("unknown `{ename}.{method}`")),
        }
    }

    fn compile_json_method(
        &mut self,
        target: &Expr,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        let jv = self
            .compile_expr(target)?
            .ok_or_else(|| "missing json.Value".to_string())?;
        let jptr = self.next_tmp("jv");
        self.push_line(&format!("void* {jptr} = {jv};"));
        let temp_recv = !is_borrowed_expr(target, self.typed);

        let ret = match method {
            "get" | "get_str" | "get_i64" | "get_f64" | "get_bool" => {
                let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("jres");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_json_{method}(&{r}, {jptr}, {kp}, {kl});"));
                self.drop_temp_str(tp);
                Some(r)
            }
            "at" | "at_i64" | "at_str" => {
                let idx = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing index".to_string())?;
                let r = self.next_tmp("jres");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_json_{method}(&{r}, {jptr}, {idx});"));
                Some(r)
            }
            "as_str" | "as_i64" | "as_f64" | "as_bool" => {
                let r = self.next_tmp("jres");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_json_{method}(&{r}, {jptr});"));
                Some(r)
            }
            "has" => {
                let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("jhas");
                self.push_line(&format!("div_bool {r} = div_rt_json_has({jptr}, {kp}, {kl});"));
                self.drop_temp_str(tp);
                Some(r)
            }
            "is_null" => {
                let r = self.next_tmp("jnil");
                self.push_line(&format!("div_bool {r} = div_rt_json_is_null({jptr});"));
                Some(r)
            }
            "stringify" => {
                let r = self.next_tmp("jstr");
                self.push_line(&format!("void* {r} = div_rt_json_stringify({jptr});"));
                Some(r)
            }
            "set_str" => {
                let (kp, kl, tp1) = self.compile_str_arg(&args[0].expr)?;
                let (vp, vl, tp2) = self.compile_str_arg(&args[1].expr)?;
                self.push_line(&format!("div_rt_json_set_str({jptr}, {kp}, {kl}, {vp}, {vl});"));
                self.drop_temp_str(tp2);
                self.drop_temp_str(tp1);
                None
            }
            "set_i64" | "set_f64" | "set_bool" => {
                let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                let v = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing json set val".to_string())?;
                self.push_line(&format!("div_rt_json_{method}({jptr}, {kp}, {kl}, {v});"));
                self.drop_temp_str(tp);
                None
            }
            "set_null" => {
                let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                self.push_line(&format!("div_rt_json_set_null({jptr}, {kp}, {kl});"));
                self.drop_temp_str(tp);
                None
            }
            "set" => {
                let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                let ch = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing json child".to_string())?;
                let ctmp = self.next_tmp("jch");
                self.push_line(&format!("void* {ctmp} = {ch};"));
                self.push_line(&format!("div_rt_json_set_val({jptr}, {kp}, {kl}, {ctmp});"));
                if !is_borrowed_expr(&args[1].expr, self.typed) {
                    self.push_line(&format!("div_rt_json_free({ctmp});"));
                }
                self.drop_temp_str(tp);
                None
            }
            "push_str" => {
                let (vp, vl, tp) = self.compile_str_arg(&args[0].expr)?;
                self.push_line(&format!("div_rt_json_push_str({jptr}, {vp}, {vl});"));
                self.drop_temp_str(tp);
                None
            }
            "push_i64" | "push_f64" | "push_bool" => {
                let v = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing push val".to_string())?;
                self.push_line(&format!("div_rt_json_{method}({jptr}, {v});"));
                None
            }
            "push" => {
                let ch = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing push child".to_string())?;
                let ctmp = self.next_tmp("jch");
                self.push_line(&format!("void* {ctmp} = {ch};"));
                self.push_line(&format!("div_rt_json_push_val({jptr}, {ctmp});"));
                if !is_borrowed_expr(&args[0].expr, self.typed) {
                    self.push_line(&format!("div_rt_json_free({ctmp});"));
                }
                None
            }
            "free" => {
                self.push_line(&format!("div_rt_json_free({jptr});"));
                self.null_out_var_expr(target);
                return Ok(None);
            }
            _ => return Err(format!("unknown `json.Value.{method}`")),
        };

        if temp_recv {
            self.push_line(&format!("div_rt_json_free({jptr});"));
        }
        Ok(ret)
    }

    fn compile_string_method(
        &mut self,
        target: &Expr,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        let sv = self
            .compile_expr(target)?
            .ok_or_else(|| "missing String".to_string())?;
        let sptr = self.next_tmp("sp");
        self.push_line(&format!("void* {sptr} = {sv};"));
        let temp_recv = !is_borrowed_expr(target, self.typed);

        let ret = match method {
            "push_str" => {
                if self.expr_type(args[0].expr.span) == Type::OwnedString {
                    let ov = self
                        .compile_expr(&args[0].expr)?
                        .ok_or_else(|| "missing String arg".to_string())?;
                    let op = self.next_tmp("os");
                    self.push_line(&format!("void* {op} = {ov};"));
                    self.push_line(&format!("div_rt_str_push_string({sptr}, {op});"));
                    if !is_borrowed_expr(&args[0].expr, self.typed) {
                        self.push_line(&format!("div_rt_str_free({op});"));
                    }
                } else {
                    let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                    self.push_line(&format!("div_rt_str_push_str({sptr}, {p}, {l});"));
                    self.drop_temp_str(tp);
                }
                None
            }
            "push_i64" => {
                let v = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing i64 arg".to_string())?;
                self.push_line(&format!("div_rt_str_push_i64({sptr}, {v});"));
                None
            }
            "equals" | "contains" => {
                let (p, l, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("sb");
                self.push_line(&format!("div_bool {r} = div_rt_str_{method}({sptr}, {p}, {l});"));
                self.drop_temp_str(tp);
                Some(r)
            }
            "free" => {
                self.push_line(&format!("div_rt_str_free({sptr});"));
                self.null_out_var_expr(target);
                return Ok(None);
            }
            _ => return Err(format!("unknown `String.{method}`")),
        };

        if temp_recv {
            self.push_line(&format!("div_rt_str_free({sptr});"));
        }
        Ok(ret)
    }

    fn compile_vec_method(
        &mut self,
        target: &Expr,
        method: &str,
        args: &[CallArg],
        elem_ty: &Type,
    ) -> Result<Option<String>, String> {
        let vv = self
            .compile_expr(target)?
            .ok_or_else(|| "missing Vec".to_string())?;
        let vptr = self.next_tmp("vp");
        self.push_line(&format!("void* {vptr} = {vv};"));
        match method {
            "push" => {
                let val = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing Vec.push val".to_string())?;
                let packed = self.pack_u64_expr(&val, elem_ty);
                self.push_line(&format!("div_rt_vec_push({vptr}, {packed});"));
                if type_needs_drop(elem_ty, self.typed) {
                    self.null_out_var_expr(&args[0].expr);
                }
                Ok(None)
            }
            "pop" => {
                let r = self.next_tmp("vpop");
                let ct = self.c_type(elem_ty);
                let raw = self.next_tmp("vpop_u");
                self.push_line(&format!("div_u64 {raw} = div_rt_vec_pop({vptr});"));
                let unpacked = self.unpack_u64_expr(&raw, elem_ty);
                self.push_line(&format!("{ct} {r} = {unpacked};"));
                Ok(Some(r))
            }
            "free" => {
                self.push_line(&format!("div_rt_vec_free({vptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }
            _ => Err(format!("unknown `Vec.{method}`")),
        }
    }

    fn compile_map_method(
        &mut self,
        target: &Expr,
        method: &str,
        args: &[CallArg],
        kty: &Type,
        vty: &Type,
    ) -> Result<Option<String>, String> {
        let is_str = matches!(kty, Type::Str | Type::OwnedString);
        let mv = self
            .compile_expr(target)?
            .ok_or_else(|| "missing HashMap".to_string())?;
        let mptr = self.next_tmp("mp");
        self.push_line(&format!("void* {mptr} = {mv};"));
        match method {
            "set" => {
                let val = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing map value".to_string())?;
                let packed = self.pack_u64_expr(&val, vty);
                if is_str {
                    let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                    self.push_line(&format!(
                        "div_rt_map_str_set({mptr}, {kp}, {kl}, {packed});"
                    ));
                    self.drop_temp_str(tp);
                } else {
                    let k = self
                        .compile_expr(&args[0].expr)?
                        .ok_or_else(|| "missing map key".to_string())?;
                    self.push_line(&format!("div_rt_map_i64_set({mptr}, {k}, {packed});"));
                }
                if type_needs_drop(vty, self.typed) {
                    self.null_out_var_expr(&args[1].expr);
                }
                Ok(None)
            }
            "get" => {
                let raw = self.next_tmp("mraw");
                if is_str {
                    let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                    self.push_line(&format!(
                        "div_u64 {raw} = div_rt_map_str_get({mptr}, {kp}, {kl});"
                    ));
                    self.drop_temp_str(tp);
                } else {
                    let k = self
                        .compile_expr(&args[0].expr)?
                        .ok_or_else(|| "missing map key".to_string())?;
                    self.push_line(&format!("div_u64 {raw} = div_rt_map_i64_get({mptr}, {k});"));
                }
                let r = self.next_tmp("mval");
                let ct = self.c_type(vty);
                let unpacked = self.unpack_u64_expr(&raw, vty);
                self.push_line(&format!("{ct} {r} = {unpacked};"));
                Ok(Some(r))
            }
            "has" => {
                let r = self.next_tmp("mhas");
                if is_str {
                    let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                    self.push_line(&format!(
                        "div_bool {r} = div_rt_map_str_has({mptr}, {kp}, {kl});"
                    ));
                    self.drop_temp_str(tp);
                } else {
                    let k = self
                        .compile_expr(&args[0].expr)?
                        .ok_or_else(|| "missing map key".to_string())?;
                    self.push_line(&format!("div_bool {r} = div_rt_map_i64_has({mptr}, {k});"));
                }
                Ok(Some(r))
            }
            "free" => {
                let fn_name = if is_str {
                    "div_rt_map_str_free"
                } else {
                    "div_rt_map_i64_free"
                };
                self.push_line(&format!("{fn_name}({mptr});"));
                self.null_out_var_expr(target);
                Ok(None)
            }
            _ => Err(format!("unknown `HashMap.{method}`")),
        }
    }

    fn compile_shared_method(
        &mut self,
        target: &Expr,
        method: &str,
        args: &[CallArg],
        inner_ty: &Type,
    ) -> Result<Option<String>, String> {
        let sv = self
            .compile_expr(target)?
            .ok_or_else(|| "missing shared".to_string())?;
        let sptr = self.next_tmp("shp");
        self.push_line(&format!("void* {sptr} = {sv};"));
        let temp_recv = !is_borrowed_expr(target, self.typed);

        let ret = match method {
            "clone" => {
                let r = self.next_tmp("shc");
                self.push_line(&format!("void* {r} = div_rt_shared_clone({sptr});"));
                Some(r)
            }
            "get" => {
                let r = self.next_tmp("shg");
                if *inner_ty == Type::OwnedString {
                    self.push_line(&format!("void* {r} = div_rt_shared_get_string({sptr});"));
                } else {
                    let raw = self.next_tmp("shraw");
                    self.push_line(&format!("div_u64 {raw} = div_rt_shared_get({sptr});"));
                    let ct = self.c_type(inner_ty);
                    let unpacked = self.unpack_u64_expr(&raw, inner_ty);
                    self.push_line(&format!("{ct} {r} = {unpacked};"));
                }
                Some(r)
            }
            "set" => {
                let val = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing shared.set value".to_string())?;
                let packed = self.pack_u64_expr(&val, inner_ty);
                self.null_out_var_expr(&args[0].expr);
                self.push_line(&format!("div_rt_shared_set({sptr}, {packed});"));
                None
            }
            "ref_count" => {
                let r = self.next_tmp("shrc");
                self.push_line(&format!("div_i64 {r} = div_rt_shared_ref_count({sptr});"));
                Some(r)
            }
            "is_unique" => {
                let r = self.next_tmp("shu");
                self.push_line(&format!("div_bool {r} = div_rt_shared_is_unique({sptr});"));
                Some(r)
            }
            _ => return Err(format!("unknown `shared.{method}`")),
        };

        if temp_recv {
            self.push_line(&format!("div_rt_shared_drop({sptr});"));
        }
        Ok(ret)
    }

    fn compile_http_method(
        &mut self,
        ename: &str,
        target: &Expr,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<String>, String> {
        let ptr = self
            .compile_expr(target)?
            .ok_or_else(|| format!("missing `{ename}` pointer"))?;
        match (ename, method) {
            ("http.Server", "get" | "post" | "put" | "delete") => {
                let (pp, pl, tp) = self.compile_str_arg(&args[0].expr)?;
                let h = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing route handler".to_string())?;
                let r = self.next_tmp("srv");
                self.push_line(&format!(
                    "void* {r} = div_rt_http_server_{method}({ptr}, {pp}, {pl}, {h});"
                ));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            ("http.Server", "listen") => {
                self.push_line(&format!("div_rt_http_server_listen({ptr});"));
                Ok(None)
            }
            ("http.Server", "serve_n") => {
                let n = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing serve_n count".to_string())?;
                self.push_line(&format!("div_rt_http_server_serve_n({ptr}, {n});"));
                Ok(None)
            }
            ("http.Request", "method" | "path" | "body") => {
                let r = self.next_tmp("rq");
                self.push_line(&format!("void* {r} = div_rt_http_req_{method}({ptr});"));
                Ok(Some(r))
            }
            ("http.Request", "query_i64") => {
                let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("rqi");
                self.push_line(&format!(
                    "div_i64 {r} = div_rt_http_req_query_i64({ptr}, {kp}, {kl});"
                ));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            ("http.Request", "query" | "header") => {
                let (kp, kl, tp) = self.compile_str_arg(&args[0].expr)?;
                let r = self.next_tmp("rqr");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_http_req_{method}(&{r}, {ptr}, {kp}, {kl});"));
                self.drop_temp_str(tp);
                Ok(Some(r))
            }
            ("http.Request", "json") => {
                let r = self.next_tmp("rqj");
                self.push_line(&format!("div_res {r} = {{0, 0}};"));
                self.push_line(&format!("div_rt_http_req_json(&{r}, {ptr});"));
                Ok(Some(r))
            }
            ("http.Response", "header") => {
                let (np, nl, tp1) = self.compile_str_arg(&args[0].expr)?;
                let (vp, vl, tp2) = self.compile_str_arg(&args[1].expr)?;
                self.push_line(&format!(
                    "div_rt_http_res_header({ptr}, {np}, {nl}, {vp}, {vl});"
                ));
                self.drop_temp_str(tp2);
                self.drop_temp_str(tp1);
                Ok(None)
            }
            ("http.Response", "json" | "text") => {
                let st = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing status".to_string())?;
                let (bp, bl, tp) = self.compile_str_arg(&args[1].expr)?;
                self.push_line(&format!("div_rt_http_res_{method}({ptr}, {st}, {bp}, {bl});"));
                self.drop_temp_str(tp);
                Ok(None)
            }
            ("http.Response", "send_json") => {
                let st = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing status".to_string())?;
                let jv = self
                    .compile_expr(&args[1].expr)?
                    .ok_or_else(|| "missing json.Value".to_string())?;
                let jtmp = self.next_tmp("sj");
                self.push_line(&format!("void* {jtmp} = {jv};"));
                self.push_line(&format!("div_rt_http_res_send_json({ptr}, {st}, {jtmp});"));
                if !is_borrowed_expr(&args[1].expr, self.typed) {
                    self.push_line(&format!("div_rt_json_free({jtmp});"));
                }
                Ok(None)
            }
            ("http.Response", "json_i64") => {
                let st = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "missing status".to_string())?;
                let (kp, kl, tp) = self.compile_str_arg(&args[1].expr)?;
                let v = self
                    .compile_expr(&args[2].expr)?
                    .ok_or_else(|| "missing val".to_string())?;
                self.push_line(&format!(
                    "div_rt_http_res_json_i64({ptr}, {st}, {kp}, {kl}, {v});"
                ));
                self.drop_temp_str(tp);
                Ok(None)
            }
            _ => Err(format!("unknown `{ename}.{method}`")),
        }
    }

    fn compile_spawn_c_thunk(
        &mut self,
        scope_c: &str,
        closure_expr: &Expr,
    ) -> Result<Option<String>, String> {
        let ExprKind::Closure { body, .. } = &closure_expr.kind else {
            return Err("`scope.spawn` expects a closure".to_string());
        };
        let closure_ret = match self.expr_type(closure_expr.span) {
            Type::Closure { ret, .. } => *ret,
            _ => Type::Void,
        };

        let mut free_names = Vec::new();
        let mut seen = HashSet::new();
        let mut bound = HashSet::new();
        collect_free_vars_expr(body, &mut bound, &mut seen, &mut free_names);

        let mut captures: Vec<(String, CVar, bool)> = Vec::new();
        for name in free_names {
            if let Some(v) = self.lookup_var(&name) {
                if v.ty == Type::Extern("ScopeHandle".to_string()) {
                    continue;
                }
                let is_shared = shared_inner_type(&v.ty).is_some();
                captures.push((name, v, is_shared));
            }
        }

        self.thunk_id += 1;
        let tid = self.thunk_id;
        let env_ty = format!("div_env_{tid}");
        let thunk_fn = format!("__div_c_thunk_{tid}");

        // 1. Emit capture struct typedef + pack parent values
        let env_var = if captures.is_empty() {
            "0".to_string()
        } else {
            let _ = writeln!(self.thunk_defs, "typedef struct {env_ty} {{");
            for (name, cv, _) in &captures {
                let sn = sanitize_ident(name);
                if let Some(elem_ty) = slice_elem_type(&cv.ty) {
                    let ec = self.c_type(elem_ty);
                    let _ = writeln!(self.thunk_defs, "    {ec}* c_{sn}_ptr;");
                    let _ = writeln!(self.thunk_defs, "    div_i64 c_{sn}_len;");
                } else {
                    let ct = self.c_type(&cv.ty);
                    let _ = writeln!(self.thunk_defs, "    {ct} c_{sn};");
                }
            }
            let _ = writeln!(self.thunk_defs, "}} {env_ty};");

            let ev = self.next_tmp("env");
            self.push_line(&format!("{env_ty} {ev} = {{0}};"));
            for (name, cv, is_shared) in &captures {
                let sn = sanitize_ident(name);
                if slice_elem_type(&cv.ty).is_some() {
                    let len_c = cv.slice_len_c.as_deref().unwrap_or("0");
                    self.push_line(&format!("{ev}.c_{sn}_ptr = {};", cv.c_name));
                    self.push_line(&format!("{ev}.c_{sn}_len = {len_c};"));
                } else if *is_shared {
                    self.push_line(&format!(
                        "{ev}.c_{sn} = div_rt_shared_clone({});",
                        cv.c_name
                    ));
                } else {
                    self.push_line(&format!("{ev}.c_{sn} = {};", cv.c_name));
                }
            }
            format!("&{ev}")
        };
        let env_sz = if captures.is_empty() {
            "0ULL".to_string()
        } else {
            format!("sizeof({env_ty})")
        };

        // 2. Save parent compiler state & compile thunk body into `self.thunk_defs`!
        let saved_body = std::mem::take(&mut self.body);
        let saved_indent = self.indent;
        let saved_vars = std::mem::take(&mut self.vars);
        let saved_soa = std::mem::take(&mut self.soa_cursors);
        let saved_loops = std::mem::take(&mut self.loop_stack);
        let saved_ret = std::mem::replace(&mut self.cur_ret_ty, closure_ret);
        let saved_thunk_mode = std::mem::replace(&mut self.thunk_mode, true);
        let saved_arena = std::mem::replace(&mut self.has_arena_head, false);
        let saved_term = std::mem::replace(&mut self.terminated, false);

        self.indent = 1;
        self.push_scope();
        if !captures.is_empty() {
            self.push_line(&format!("{env_ty}* _env = ({env_ty}*)_raw_env;"));
            for (name, cv, is_shared) in &captures {
                let sn = sanitize_ident(name);
                let l_name = self.next_tmp(&format!("cap_{sn}"));
                if let Some(elem_ty) = slice_elem_type(&cv.ty) {
                    let ec = self.c_type(elem_ty);
                    let l_len = self.next_tmp(&format!("cap_{sn}_len"));
                    self.push_line(&format!("{ec}* {l_name} = _env->c_{sn}_ptr;"));
                    self.push_line(&format!("div_i64 {l_len} = _env->c_{sn}_len;"));
                    self.define_var(
                        name.clone(),
                        CVar {
                            c_name: l_name,
                            ty: cv.ty.clone(),
                            owned: false,
                            is_ptr: false,
                            slice_len_c: Some(l_len),
                        },
                    );
                } else {
                    let ct = self.c_type(&cv.ty);
                    self.push_line(&format!("{ct} {l_name} = _env->c_{sn};"));
                    self.define_var(
                        name.clone(),
                        CVar {
                            c_name: l_name,
                            ty: cv.ty.clone(),
                            owned: *is_shared,
                            is_ptr: cv.is_ptr,
                            slice_len_c: None,
                        },
                    );
                }
            }
        }

        let res_expr = self.compile_expr(body)?;
        if !self.terminated {
            let final_val = if let Some(v) = res_expr {
                let rt = self.next_tmp("tret");
                let ct = self.c_type(&self.cur_ret_ty);
                self.push_line(&format!("{ct} {rt} = {v};"));
                self.null_out_returned_expr(body);
                Some(rt)
            } else {
                None
            };
            self.emit_drop_scope_at(0);
            self.emit_return_stmt(final_val);
        }
        self.pop_scope();

        let thunk_body = std::mem::replace(&mut self.body, saved_body);
        let thunk_uses_arena = std::mem::replace(&mut self.has_arena_head, saved_arena);
        self.indent = saved_indent;
        self.vars = saved_vars;
        self.soa_cursors = saved_soa;
        self.loop_stack = saved_loops;
        self.cur_ret_ty = saved_ret;
        self.thunk_mode = saved_thunk_mode;
        self.terminated = saved_term;

        let _ = writeln!(self.thunk_defs, "static div_u64 {thunk_fn}(void* _raw_env) {{");
        let _ = writeln!(self.thunk_defs, "    (void)_raw_env;");
        if thunk_uses_arena {
            let _ = writeln!(
                self.thunk_defs,
                "    div_arena_head* _div_arena = div_rt_arena_head();"
            );
        }
        self.thunk_defs.push_str(&thunk_body);
        let _ = writeln!(self.thunk_defs, "}}\n");

        // 3. Emit spawn call in parent
        let t_var = self.next_tmp("task");
        self.push_line(&format!(
            "void* {t_var} = div_rt_scope_spawn({scope_c}, &{thunk_fn}, {env_var}, {env_sz});"
        ));
        Ok(Some(t_var))
    }
}

// ============================================================================
// Pure Helper Utilities
// ============================================================================

fn sanitize_ident(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect()
}

fn struct_c_type(name: &str) -> String {
    format!("div_s_{}", sanitize_ident(name))
}

fn enum_c_type(name: &str) -> String {
    format!("div_e_{}", sanitize_ident(name))
}

fn assign_op_c(op: AssignOp) -> &'static str {
    match op {
        AssignOp::Assign => "=",
        AssignOp::AddAssign => "+=",
        AssignOp::SubAssign => "-=",
        AssignOp::MulAssign => "*=",
        AssignOp::DivAssign => "/=",
    }
}

fn extract_export_targets(attrs: &[Attribute]) -> Vec<String> {
    let mut out = Vec::new();
    for attr in attrs {
        if attr.name.name == "export" {
            for arg in &attr.args {
                out.push(arg.name.clone());
            }
        }
    }
    out
}

fn is_place_expr(expr: &Expr) -> bool {
    matches!(
        expr.kind,
        ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. }
    )
}

fn is_map_get_call(expr: &Expr, typed: &TypedProgram) -> bool {
    if let ExprKind::Call { callee, .. } = &expr.kind {
        if let ExprKind::Field { target, field } = &callee.kind {
            if field.name == "get" {
                if let Some(ty) = typed.expr_types.get(&target.span) {
                    return hashmap_kv_types(ty).is_some();
                }
            }
        }
    }
    false
}

fn is_borrowed_expr(expr: &Expr, typed: &TypedProgram) -> bool {
    is_place_expr(expr) || is_map_get_call(expr, typed)
}

fn is_slice_type(ty: &Type) -> bool {
    matches!(ty, Type::Generic { name, args } if name == "Slice" && args.len() == 1)
}

fn slice_elem_type(ty: &Type) -> Option<&Type> {
    match ty {
        Type::Generic { name, args } if name == "Slice" && args.len() == 1 => Some(&args[0]),
        _ => None,
    }
}

fn is_table_type(ty: &Type) -> bool {
    matches!(ty, Type::Generic { name, args } if name == "Table" && args.len() == 1)
}

fn table_struct_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Generic { name, args } if name == "Table" && args.len() == 1 => {
            extract_struct_name(&args[0])
        }
        _ => None,
    }
}

fn vec_elem_type(ty: &Type) -> Option<&Type> {
    match ty {
        Type::Generic { name, args } if name == "Vec" && args.len() == 1 => Some(&args[0]),
        _ => None,
    }
}

fn hashmap_kv_types(ty: &Type) -> Option<(&Type, &Type)> {
    match ty {
        Type::Generic { name, args } if name == "HashMap" && args.len() == 2 => {
            Some((&args[0], &args[1]))
        }
        _ => None,
    }
}

fn task_inner_type(ty: &Type) -> Option<&Type> {
    match ty {
        Type::Generic { name, args } if name == "Task" && args.len() == 1 => Some(&args[0]),
        _ => None,
    }
}

fn shared_inner_type(ty: &Type) -> Option<&Type> {
    match ty {
        Type::Generic { name, args } if name == "shared" && args.len() == 1 => Some(&args[0]),
        _ => None,
    }
}

fn type_needs_sret_box(ty: &Type) -> bool {
    match ty {
        Type::Struct { .. } | Type::Enum { .. } | Type::Str => true,
        Type::Generic { name, .. } if name == "Result" => true,
        _ => false,
    }
}

fn shared_c_drop_fn(ty: &Type) -> &'static str {
    match ty {
        Type::OwnedString => "&div_rt_str_free",
        Type::JsonValue => "&div_rt_json_free",
        Type::Extern(n) if n == "tcp.Listener" => "&div_rt_tcp_listener_close",
        Type::Extern(n) if n == "tcp.Stream" => "&div_rt_tcp_stream_close",
        Type::Extern(n) if n == "db.Store" => "&div_rt_db_close",
        Type::Extern(n) if n == "db.Redis" => "&div_rt_redis_close",
        Type::Extern(n) if n == "pg.Client" => "&div_rt_pg_close",
        Type::Extern(n) if n == "pg.Rows" => "&div_rt_pg_rows_free",
        Type::Extern(n) if n == "tls.Stream" => "&div_rt_tls_close",
        Type::Generic { name, args } if name == "Vec" && args.len() == 1 => "&div_rt_vec_free",
        Type::Generic { name, args } if name == "HashMap" && args.len() == 2 => {
            if matches!(args[0], Type::Str | Type::OwnedString) {
                "&div_rt_map_str_free"
            } else {
                "&div_rt_map_i64_free"
            }
        }
        Type::Generic { name, args } if name == "Table" && args.len() == 1 => "&div_rt_table_free",
        Type::Generic { name, args } if name == "shared" && args.len() == 1 => "&div_rt_shared_drop",
        _ => "0",
    }
}

fn extract_struct_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Struct { name, .. } => Some(name.clone()),
        Type::RegionRef { inner, .. } => extract_struct_name(inner),
        _ => None,
    }
}

fn type_needs_drop(ty: &Type, typed: &TypedProgram) -> bool {
    let mut visited = HashSet::new();
    type_needs_drop_inner(ty, typed, &mut visited)
}

fn type_needs_drop_inner(ty: &Type, typed: &TypedProgram, visited: &mut HashSet<String>) -> bool {
    match ty {
        Type::OwnedString | Type::JsonValue => true,
        Type::Extern(n)
            if matches!(
                n.as_str(),
                "ScopeHandle"
                    | "tcp.Listener"
                    | "tcp.Stream"
                    | "db.Store"
                    | "db.Redis"
                    | "pg.Client"
                    | "pg.Rows"
                    | "tls.Stream"
            ) =>
        {
            true
        }
        Type::Generic { name, args } if name == "Vec" && args.len() == 1 => true,
        Type::Generic { name, args } if name == "HashMap" && args.len() == 2 => true,
        Type::Generic { name, args } if name == "Table" && args.len() == 1 => true,
        Type::Generic { name, args } if name == "Task" && args.len() == 1 => true,
        Type::Generic { name, args } if name == "shared" && args.len() == 1 => true,
        Type::Generic { name, args } if name == "Result" && args.len() == 2 => {
            type_needs_drop_inner(&args[0], typed, visited)
                || type_needs_drop_inner(&args[1], typed, visited)
        }
        Type::Struct { name, .. } => {
            if !visited.insert(format!("S:{name}")) {
                return false;
            }
            typed
                .structs
                .get(name)
                .map(|s| {
                    s.fields
                        .iter()
                        .any(|(_, fty)| type_needs_drop_inner(fty, typed, visited))
                })
                .unwrap_or(false)
        }
        Type::Enum { name } => {
            if !visited.insert(format!("E:{name}")) {
                return false;
            }
            typed
                .enums
                .get(name)
                .map(|e| {
                    e.variants.iter().any(|v| {
                        v.fields
                            .iter()
                            .any(|fty| type_needs_drop_inner(fty, typed, visited))
                    })
                })
                .unwrap_or(false)
        }
        _ => false,
    }
}

fn unescape_string(raw: &str) -> String {
    let trimmed = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_int_literal_u64(raw: &str) -> Result<u64, String> {
    let clean = raw.replace('_', "");
    if let Some(hex) = clean.strip_prefix("0x").or_else(|| clean.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
            .map_err(|e| format!("invalid hex int literal `{raw}`: {e}"))
    } else if let Some(bin) = clean.strip_prefix("0b").or_else(|| clean.strip_prefix("0B")) {
        u64::from_str_radix(bin, 2)
            .map_err(|e| format!("invalid binary int literal `{raw}`: {e}"))
    } else {
        clean
            .parse::<u64>()
            .map_err(|e| format!("invalid int literal `{raw}`: {e}"))
    }
}

fn annotated_int_type_c(ty_opt: &Option<TypeExpr>) -> Option<Type> {
    let te = ty_opt.as_ref()?;
    if let TypeKind::Named { path, generics } = &te.kind {
        if path.len() == 1 && generics.is_empty() {
            return match path[0].name.as_str() {
                "i64" => Some(Type::I64),
                "u64" => Some(Type::U64),
                "i32" => Some(Type::I32),
                "u32" => Some(Type::U32),
                "u16" => Some(Type::U16),
                "u8" => Some(Type::U8),
                _ => None,
            };
        }
    }
    None
}

fn escape_c_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7E => out.push(b as char),
            other => {
                let _ = write!(out, "\\x{other:02x}");
            }
        }
    }
    out
}

fn collect_free_vars_block(
    block: &Block,
    bound: &mut HashSet<String>,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    let mut lb = bound.clone();
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Let { pattern, value, .. } => {
                collect_free_vars_expr(value, &mut lb, seen, out);
                if let Pattern::Ident { name, .. } = pattern {
                    lb.insert(name.name.clone());
                }
            }
            StmtKind::Assign { target, value, .. } => {
                collect_free_vars_expr(target, &mut lb, seen, out);
                collect_free_vars_expr(value, &mut lb, seen, out);
            }
            StmtKind::Return(Some(e)) => collect_free_vars_expr(e, &mut lb, seen, out),
            StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue => {}
            StmtKind::While { cond, body } => {
                collect_free_vars_expr(cond, &mut lb, seen, out);
                collect_free_vars_block(body, &mut lb, seen, out);
            }
            StmtKind::For {
                binding,
                iter,
                body,
            } => {
                collect_free_vars_expr(iter, &mut lb, seen, out);
                let mut fb = lb.clone();
                fb.insert(binding.name.clone());
                collect_free_vars_block(body, &mut fb, seen, out);
            }
            StmtKind::Expr(e) => collect_free_vars_expr(e, &mut lb, seen, out),
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_free_vars_expr(tail, &mut lb, seen, out);
    }
}

fn collect_free_vars_expr(
    expr: &Expr,
    bound: &mut HashSet<String>,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    match &expr.kind {
        ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Bool(_) | ExprKind::String(_) => {}
        ExprKind::Ident(name) => {
            if !bound.contains(name) && seen.insert(name.clone()) {
                out.push(name.clone());
            }
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::Try(inner)
        | ExprKind::TypeApply { target: inner, .. }
        | ExprKind::RegionAlloc { expr: inner, .. } => {
            collect_free_vars_expr(inner, bound, seen, out);
        }
        ExprKind::Binary { left, right, .. } => {
            collect_free_vars_expr(left, bound, seen, out);
            collect_free_vars_expr(right, bound, seen, out);
        }
        ExprKind::Field { target, .. } => collect_free_vars_expr(target, bound, seen, out),
        ExprKind::Index { target, index } => {
            collect_free_vars_expr(target, bound, seen, out);
            collect_free_vars_expr(index, bound, seen, out);
        }
        ExprKind::Call { callee, args, .. } => {
            collect_free_vars_expr(callee, bound, seen, out);
            for a in args {
                collect_free_vars_expr(&a.expr, bound, seen, out);
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for f in fields {
                collect_free_vars_expr(&f.value, bound, seen, out);
            }
        }
        ExprKind::Tuple(elems) => {
            for e in elems {
                collect_free_vars_expr(e, bound, seen, out);
            }
        }
        ExprKind::Region { body, .. } | ExprKind::Block(body) | ExprKind::Unsafe(body) => {
            collect_free_vars_block(body, bound, seen, out);
        }
        ExprKind::InlineAsm { .. } => {}
        ExprKind::Scope { handle, body } => {
            let mut sb = bound.clone();
            sb.insert(handle.name.clone());
            collect_free_vars_block(body, &mut sb, seen, out);
        }
        ExprKind::Closure { params, body } => {
            let mut cb = bound.clone();
            for p in params {
                cb.insert(p.name.clone());
            }
            collect_free_vars_expr(body, &mut cb, seen, out);
        }
        ExprKind::If {
            cond,
            then_block,
            else_branch,
        } => {
            collect_free_vars_expr(cond, bound, seen, out);
            collect_free_vars_block(then_block, bound, seen, out);
            if let Some(el) = else_branch {
                collect_free_vars_expr(el, bound, seen, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_free_vars_expr(scrutinee, bound, seen, out);
            for arm in arms {
                let mut ab = bound.clone();
                if let MatchPattern::Variant { bindings, .. } = &arm.pattern {
                    for b in bindings {
                        ab.insert(b.name.clone());
                    }
                }
                collect_free_vars_expr(&arm.body, &mut ab, seen, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use divc_lexer::lex;
    use divc_parser::parse;
    use divc_sema::check;
    use divc_vra::verify;

    fn compile_release_test(src: &str, dll_mode: bool, exe_entry: bool) -> ReleaseBuildOutput {
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);
        compile_release_object(
            &checked.program,
            &checked.typed,
            "test_mod",
            dll_mode,
            exe_entry,
            None,
        )
        .expect("LLVM/C --release compilation failed")
    }

    #[test]
    fn llvm_release_compiles_fib_soa_simd_and_exports_to_native_obj() {
        let src = r#"
            soa struct Account {
                id: i64,
                balance: f64,
                active: i64,
            }

            @export(python, c)
            pub fn sum_discounted(prices: Slice<f64>, discount: f64) -> f64 {
                let factor = 1.0 - discount
                let mut total = 0.0
                for p in prices {
                    total += p * factor
                }
                return total
            }

            fn fib(n: i64) -> i64 {
                if n <= 1 { return n }
                return fib(n - 1) + fib(n - 2)
            }

            fn main() {
                let mut t: Table<Account> = Table.new(100)
                for i in 0..100 {
                    t.push(Account { id: i, balance: 10.0, active: i % 2 })
                }
                let mut s = 0.0
                for acc in t {
                    if acc.active != 0 {
                        s += acc.balance
                    }
                }
                print(fib(20), s)
            }
        "#;
        let out = compile_release_test(src, false, true);
        assert!(out.c_source.contains("DIV_RESTRICT"));
        assert!(out.c_source.contains("DIV_ASSUME_ALIGNED"));
        assert!(out.obj_bytes.len() > 200);
        assert_eq!(out.exported_fns.len(), 1);
        assert_eq!(out.exported_fns[0].name, "sum_discounted");
    }

    #[test]
    fn llvm_release_compiles_concurrency_shared_json_and_recursive_struct_drop() {
        let src = r#"
            import std.json

            struct Profile {
                name: String,
                meta: json.Value,
            }

            fn make_profile(n: str) -> Profile {
                let mut m = json.object()
                m.set_str("tag", n)
                return Profile { name: String.from(n), meta: m }
            }

            fn main() {
                let cfg = shared.new(String.from("DIV-LLVM"))
                let score = scope |s| {
                    let t1 = s.spawn(|| make_profile("a"))
                    let t2 = s.spawn(|| cfg.get().len)
                    let p = t1.join()
                    p.name.len + t2.join()
                }
                assert(score == 9)
            }
        "#;
        let out = compile_release_test(src, false, true);
        assert!(out.c_source.contains("div_drop_s_Profile"));
        assert!(out.c_source.contains("__div_c_thunk_1"));
        assert!(out.obj_bytes.len() > 200);
    }

    #[test]
    fn llvm_release_snapshots_owned_block_tail_before_null_out() {
        let src = r#"
            fn choose_banner(prod: bool) -> String {
                let a = String.from("PROD")
                let b = String.from("DEV")
                if prod { a } else { b }
            }

            fn main() {
                let s = choose_banner(true)
                assert(s.equals("PROD"))
            }
        "#;
        let out = compile_release_test(src, false, true);
        // The block tail temporary must copy `_v_a_` BEFORE `_v_a_... = 0;`
        let blk_pos = out
            .c_source
            .find("void* _blk_")
            .expect("expected block tail snapshot temp");
        let null_pos = out.c_source[blk_pos..]
            .find("= 0;")
            .expect("expected null-out after snapshot");
        assert!(null_pos > 0);
        assert!(out.obj_bytes.len() > 200);
    }

    #[test]
    fn llvm_wasm32_emits_bump_arena_and_compiles_simd128_object() {
        let src = r#"
            @export(wasm, node, python, c)
            pub fn apply_discount_inplace(mut prices: Slice<f64>, discount: f64) {
                let factor = 1.0 - discount
                for i in 0..prices.len {
                    prices[i] *= factor
                }
            }

            @export(wasm, node)
            pub fn fib(n: i64) -> i64 {
                if n <= 1 { return n }
                return fib(n - 1) + fib(n - 2)
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let out = compile_wasm_object(&checked.program, &checked.typed, "wasm_test", None)
            .expect("LLVM wasm32 compilation failed");
        assert!(out.c_source.contains("div_wasm_alloc"));
        assert!(out.c_source.contains("div_wasm_reset"));
        assert!(out.c_source.contains("__attribute__((export_name(\"apply_discount_inplace\")))"));
        assert!(out.c_source.contains("__attribute__((export_name(\"fib\")))"));
        assert!(out.obj_bytes.len() > 200);
        assert_eq!(out.exported_fns.len(), 2);
    }

    #[test]
    fn llvm_node_napi_shim_compiles_with_zero_copy_typedarray() {
        let src = r#"
            @export(node, python, c)
            pub fn sum_discounted(prices: Slice<f64>, discount: f64) -> f64 {
                let factor = 1.0 - discount
                let mut total = 0.0
                for p in prices {
                    total += p * factor
                }
                return total
            }

            @export(node)
            pub fn apply_discount_inplace(mut prices: Slice<f64>, discount: f64) {
                let factor = 1.0 - discount
                for i in 0..prices.len {
                    prices[i] *= factor
                }
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let fused = compile_node_release_object(&checked.program, &checked.typed, "node_test", None)
            .expect("LLVM N-API fused release compilation failed");
        assert!(fused.c_source.contains("napi_register_module_v1"));
        assert!(fused.c_source.contains("DIV_NAPI_TA_FLOAT64 = 8"));
        assert!(fused.obj_bytes.len() > 200);

        let (shim_obj, _) = compile_napi_shim_object(&fused.exported_fns, "node_test")
            .expect("standalone N-API shim compilation failed");
        assert!(shim_obj.len() > 200);
    }

    #[test]
    fn llvm_cross_compiles_linux_elf64_and_emits_recursive_collection_drop() {
        let src = r#"
            @export(python, node, c)
            pub fn scale_sum(values: Slice<f64>, k: f64) -> f64 {
                let mut total = 0.0
                for v in values {
                    total += v * k
                }
                return total
            }

            fn main() {
                let mut names: Vec<String> = Vec.new()
                names.push(String.from("hello"))
                names[0] = String.from("world")
                let mut m: HashMap<str, String> = HashMap.new()
                m.set("k", String.from("v"))
                assert(m.get("k").equals("v"))
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let elf_out = compile_target_object(
            &checked.program,
            &checked.typed,
            "linux_test",
            "x86_64-unknown-linux-gnu",
            None,
        )
        .expect("Linux ELF64 cross-compilation failed");
        // Verify authentic ELF64 magic bytes `\x7fELF`!
        assert!(elf_out.obj_bytes.len() > 200);
        assert_eq!(&elf_out.obj_bytes[0..4], b"\x7fELF");
        assert!(elf_out.c_source.contains("div_rt_vec_new_with_drop((void*)&div_rt_str_free)"));
        assert!(elf_out.c_source.contains("div_rt_vec_set("));
        assert!(elf_out.c_source.contains("div_rt_map_str_new_with_drop((void*)&div_rt_str_free)"));
    }

    #[test]
    fn llvm_release_compiles_std_tcp_wal_db_and_redis_with_raii_auto_drop() {
        let src = r#"
            import std.tcp
            import std.db

            fn demo() -> Result<i64, i64> {
                let mut store = db.open("test.db")?
                let _ = store.set("k", "v")?
                let _ = store.set_i64("n", 7)?
                let _ = store.delete("k")?
                let _ = store.compact()?
                let listener = tcp.bind("127.0.0.1:0")?
                let port = listener.local_port()
                let mut r = db.redis_connect("127.0.0.1:6379")?
                let _ = r.ping()?
                let n = r.incr("hits")?
                return Ok(port + n)
            }

            fn main() {
                let _ = demo()
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let out = compile_release_object(&checked.program, &checked.typed, "net_db_rel", false, true, None)
            .expect("LLVM release build for std.tcp & std.db failed");
        assert!(out.obj_bytes.len() > 200);
        assert!(out.c_source.contains("div_rt_db_open("));
        assert!(out.c_source.contains("div_rt_db_close("));
        assert!(out.c_source.contains("div_rt_tcp_bind("));
        assert!(out.c_source.contains("div_rt_tcp_listener_close("));
        assert!(out.c_source.contains("div_rt_redis_connect("));
        assert!(out.c_source.contains("div_rt_redis_close("));
    }

    #[test]
    fn llvm_release_compiles_bench_suite_runner_with_black_box() {
        let src = r#"
            fn fib(n: i64) -> i64 {
                if n <= 1 { return n }
                return fib(n - 1) + fib(n - 2)
            }

            bench "fib 20" {
                let v = black_box(fib(20))
                assert(v == 6765)
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let out = compile_bench_release_object(&checked.program, &checked.typed, "bench_rel", None)
            .expect("LLVM release bench runner build failed");
        assert!(out.obj_bytes.len() > 200);
        assert!(out.c_source.contains("div_bench_0"));
        assert!(out.c_source.contains("div_rt_bench_run_suite"));
        assert!(out.c_source.contains("div_black_box_u64"));
    }

    #[test]
    fn llvm_no_std_freestanding_emits_zero_runtime_symbols_for_bare_metal_elf64() {
        let src = r#"
            abi struct MmioRegs {
                control: u64,
                status: u64,
            }

            @no_std
            @export(c)
            pub fn vga_write_cell(base_addr: u64, index: u64, ch: u64, attr: u64) {
                let offset = index * 2
                unsafe {
                    ptr_write_u8(base_addr + offset, ch)
                    ptr_write_u8(base_addr + offset + 1, attr)
                }
            }

            @no_std
            @export(c)
            pub fn mmio_checksum(mut regs: MmioRegs, data: Slice<u64>) -> u64 {
                assert(data.len >= 0)
                let base = unsafe { addr_of(regs) }
                let buf = unsafe { slice_ptr(data) }
                let mut acc: u64 = 0xCAFE_0000
                unsafe {
                    ptr_write_u64(base, 0x0000_0001)
                    ptr_write_u64(base + 8, 0b1010_0101)
                    let ctrl = ptr_read_u64(base)
                    let stat = ptr_read_u8(base + 8)
                    acc = acc + ctrl + stat
                }
                for i in 0..data.len {
                    let elem = unsafe { ptr_read_u64(buf + (i * 8)) }
                    acc = acc + elem
                }
                return acc
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = divc_sema::check_with_options(
            &parsed.program,
            divc_sema::CheckOptions { no_std: true },
        );
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        // 1. x86_64-unknown-none-elf bare-metal ELF64 (EM_X86_64 = 62)
        let x64 = compile_freestanding_object(
            &checked.program,
            &checked.typed,
            "kernel_x64",
            "x86_64-unknown-none-elf",
            None,
        )
        .expect("x86_64-unknown-none-elf freestanding compilation failed");
        assert_eq!(&x64.obj_bytes[0..4], b"\x7fELF");
        assert_eq!(u16::from_le_bytes([x64.obj_bytes[18], x64.obj_bytes[19]]), 62);
        assert!(!x64.c_source.contains("div_rt_"), "found div_rt_ in freestanding C!");
        assert!(
            !x64.obj_bytes.windows(7).any(|w| w == b"div_rt_"),
            "found div_rt_ symbol inside x86_64 bare-metal ELF64!"
        );
        assert!(x64.c_source.contains("volatile unsigned char*"));
        assert!(x64.c_source.contains("volatile div_u64*"));
        assert!(x64.c_source.contains("div_freestanding_trap()"));

        // 2. aarch64-unknown-none-elf bare-metal ELF64 (EM_AARCH64 = 183)
        let arm64 = compile_freestanding_object(
            &checked.program,
            &checked.typed,
            "kernel_arm64",
            "aarch64-unknown-none-elf",
            None,
        )
        .expect("aarch64-unknown-none-elf freestanding compilation failed");
        assert_eq!(&arm64.obj_bytes[0..4], b"\x7fELF");
        assert_eq!(u16::from_le_bytes([arm64.obj_bytes[18], arm64.obj_bytes[19]]), 183);
        assert!(
            !arm64.obj_bytes.windows(7).any(|w| w == b"div_rt_"),
            "found div_rt_ symbol inside aarch64 bare-metal ELF64!"
        );
    }

    #[test]
    fn llvm_abi_v1_struct_slice_and_result_conformance() {
        let src = r#"
            abi struct PacketHeader {
                magic: u64,
                seq: i64,
                flags: u64,
                payload: i64,
            }

            @export(c)
            pub fn update_header(mut hdr: PacketHeader, xs: Slice<f64>) -> Result<i64, i64> {
                if xs.len < 0 {
                    return Err(400)
                }
                hdr.seq = hdr.seq + xs.len
                return Ok(hdr.seq)
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let out = compile_release_object(&checked.program, &checked.typed, "abi_v1_test", true, false, None)
            .expect("LLVM ABI v1 conformance build failed");
        assert!(out.obj_bytes.len() > 200);
        // Verify declaration-order struct fields (never reordered!)
        let m_pos = out.c_source.find("div_u64 f_magic;").expect("missing f_magic");
        let s_pos = out.c_source.find("div_i64 f_seq;").expect("missing f_seq");
        let f_pos = out.c_source.find("div_u64 f_flags;").expect("missing f_flags");
        let p_pos = out.c_source.find("div_i64 f_payload;").expect("missing f_payload");
        assert!(m_pos < s_pos && s_pos < f_pos && f_pos < p_pos);
        // Verify div_abi_v1 C signature for `mut abi struct` + `Slice<f64>` + `Result`
        assert!(out.c_source.contains(
            "div_res update_header(div_s_PacketHeader* p_hdr, const div_f64* DIV_RESTRICT p_xs_ptr, div_i64 p_xs_len)"
        ));
    }

    #[test]
    fn llvm_release_compiles_std_pg_with_raii_auto_drop() {
        let src = r#"
            import std.pg

            fn run_pg() -> Result<i64, i64> {
                let mut conn = pg.connect("postgres://div:secret@127.0.0.1:5432/prod")?
                let p = conn.ping()?
                let n = conn.exec("INSERT INTO t VALUES (1)")?
                let u = conn.exec_param("UPDATE t SET v = $1", "ok")?
                let rows = conn.query("SELECT id, name FROM t")?
                let prows = conn.query_param("SELECT id FROM t WHERE name = $1", "alice")?
                let id = rows.get_i64(0, 0)?
                let _ = rows.col_name(0)
                let _ = rows.get_str(0, 1)
                let _ = rows.is_null(0, 1)
                return Ok(p + n + u + id + prows.len() + rows.cols())
            }

            fn main() {
                let _ = run_pg()
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let out = compile_release_object(&checked.program, &checked.typed, "pg_rel", false, true, None)
            .expect("LLVM release build for std.pg failed");
        assert!(out.obj_bytes.len() > 200);
        assert!(out.c_source.contains("div_rt_pg_connect("));
        assert!(out.c_source.contains("div_rt_pg_query_param("));
        assert!(out.c_source.contains("div_rt_pg_rows_free("));
        assert!(out.c_source.contains("div_rt_pg_close("));
    }

    #[test]
    fn freestanding_no_std_compiles_fixed_width_abi_struct_and_inline_asm_x86_64_and_aarch64() {
        let src_x86 = r#"
            @no_std
            abi struct PciHeader {
                vendor: u16,
                device: u16,
                cmd: u16,
                status: u16,
                class_rev: u32,
                bar0: u32,
            }

            @no_std
            pub fn init_pci_x86(mmio_base: u64) -> u32 {
                let mut hdr = PciHeader {
                    vendor: 0x8086,
                    device: 0x100E,
                    cmd: 0x0007,
                    status: 0x0210,
                    class_rev: 0x02000001,
                    bar0: 0xFEBC0000,
                }
                unsafe {
                    asm!("cli")
                    asm!("mfence")
                    let p = addr_of(hdr)
                    let v: u16 = ptr_read_u16(p)
                    assert(v == 0x8086)
                    ptr_write_u16(mmio_base, v)
                    ptr_write_u32(mmio_base + 4, hdr.bar0)
                    asm!("pause")
                    asm!("sti")
                }
                return hdr.class_rev
            }
        "#;
        let lexed = lex(src_x86);
        let parsed = parse(src_x86, &lexed.tokens);
        let checked = divc_sema::check_with_options(
            &parsed.program,
            divc_sema::CheckOptions { no_std: true },
        );
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let x86_out = compile_freestanding_object(
            &checked.program,
            &checked.typed,
            "pci_x86",
            "x86_64-none",
            None,
        )
        .expect("x86_64-none freestanding build with fixed-width + asm! failed");
        assert!(x86_out.obj_bytes.starts_with(b"\x7fELF"), "expected ELF64");
        assert!(!x86_out.c_source.contains("div_rt_"), "zero div_rt_ deps allowed");
        assert!(x86_out.c_source.contains("div_u16 f_vendor;"));
        assert!(x86_out.c_source.contains("div_u32 f_bar0;"));
        assert!(x86_out.c_source.contains("__asm__ volatile(\"mfence\" ::: \"memory\");"));
        assert!(x86_out.c_source.contains("__asm__ volatile(\"cli\" ::: \"memory\");"));

        let src_arm = r#"
            @no_std
            abi struct UartRegs {
                dr: u32,
                rsr: u32,
                flags: u8,
            }

            @no_std
            pub fn init_uart_arm(base: u64) -> u8 {
                let regs = UartRegs { dr: 0x41, rsr: 0, flags: 0x05 }
                unsafe {
                    asm!("dsb sy")
                    ptr_write_u32(base, regs.dr)
                    asm!("isb")
                    asm!("wfi")
                }
                return regs.flags
            }
        "#;
        let lexed_a = lex(src_arm);
        let parsed_a = parse(src_arm, &lexed_a.tokens);
        let checked_a = divc_sema::check_with_options(
            &parsed_a.program,
            divc_sema::CheckOptions { no_std: true },
        );
        assert!(checked_a.diagnostics.is_empty(), "{:?}", checked_a.diagnostics);
        let arm_out = compile_freestanding_object(
            &checked_a.program,
            &checked_a.typed,
            "uart_arm",
            "aarch64-none",
            None,
        )
        .expect("aarch64-none freestanding build with fixed-width + asm! failed");
        assert!(arm_out.obj_bytes.starts_with(b"\x7fELF"), "expected ELF64");
        assert!(!arm_out.c_source.contains("div_rt_"), "zero div_rt_ deps allowed");
        assert!(arm_out.c_source.contains("__asm__ volatile(\"dsb sy\" ::: \"memory\");"));
        assert!(arm_out.c_source.contains("__asm__ volatile(\"wfi\" ::: \"memory\");"));
    }
}
