use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    types as cl_types, AbiParam, Block as ClBlock, InstBuilder, MemFlagsData, StackSlotData,
    StackSlotKind, TrapCode, Type as ClType, Value as ClValue,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{DataDescription, FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use divc_parser::ast::*;
use divc_sema::types::{ParamInfo, Type, TypedProgram};
use std::collections::{HashMap, HashSet};
use std::mem;
use std::time::Instant;

/// A JIT-compiled native DIV program ready to execute directly on the host CPU.
pub struct CompiledProgram {
    module: JITModule,
    main_id: Option<FuncId>,
    fn_ids: HashMap<String, FuncId>,
}

impl CompiledProgram {
    /// Executes DIV's `fn main()` directly as native host machine code!
    pub fn run_main(&self) -> Result<(), String> {
        let Some(id) = self.main_id else {
            return Err("no `fn main()` found in program".to_string());
        };
        let ptr = self.module.get_finalized_function(id);
        let main_fn: extern "C" fn() = unsafe { mem::transmute(ptr) };
        main_fn();
        Ok(())
    }

    /// Calls a compiled zero-arg `fn name() -> i64` directly (useful for tests & benchmarks).
    pub fn call_i64(&self, name: &str) -> Result<i64, String> {
        let Some(&id) = self.fn_ids.get(name) else {
            return Err(format!("function `{}` not found", name));
        };
        let ptr = self.module.get_finalized_function(id);
        let f: extern "C" fn() -> i64 = unsafe { mem::transmute(ptr) };
        Ok(f())
    }

    /// Calls a compiled `fn name(ptr: *const f64, len: i64, extra: f64) -> f64` directly!
    pub fn call_slice_f64_f64(&self, name: &str, data: &[f64], extra: f64) -> Result<f64, String> {
        let Some(&id) = self.fn_ids.get(name) else {
            return Err(format!("function `{}` not found", name));
        };
        let ptr = self.module.get_finalized_function(id);
        let f: extern "C" fn(*const f64, i64, f64) -> f64 = unsafe { mem::transmute(ptr) };
        Ok(f(data.as_ptr(), data.len() as i64, extra))
    }

    /// Calls a compiled `fn name(ptr: *mut f64, len: i64, extra: f64)` in-place!
    pub fn call_mut_slice_f64_f64(
        &self,
        name: &str,
        data: &mut [f64],
        extra: f64,
    ) -> Result<(), String> {
        let Some(&id) = self.fn_ids.get(name) else {
            return Err(format!("function `{}` not found", name));
        };
        let ptr = self.module.get_finalized_function(id);
        let f: extern "C" fn(*mut f64, i64, f64) = unsafe { mem::transmute(ptr) };
        f(data.as_mut_ptr(), data.len() as i64, extra);
        Ok(())
    }
}

/// Execution result of a single DIV `test "..." { ... }` case.
#[derive(Debug, Clone)]
pub struct TestCaseResult {
    pub name: String,
    pub passed: bool,
    pub error: Option<String>,
    pub duration_ms: f64,
}

/// A JIT-compiled DIV test suite ready to execute every `test "..."` block natively on the host CPU.
pub struct CompiledTestSuite {
    module: JITModule,
    tests: Vec<(String, FuncId)>,
}

/// A JIT-compiled DIV benchmark suite ready to profile every `bench "..."` block natively on the host CPU.
pub struct CompiledBenchSuite {
    module: JITModule,
    benches: Vec<(String, FuncId)>,
}

impl CompiledBenchSuite {
    pub fn bench_count(&self) -> usize {
        self.benches.len()
    }

    pub fn run_all(
        &self,
        filter: Option<&str>,
        warmup_ms: u64,
        samples: usize,
        min_sample_ms: u64,
    ) -> Vec<div_rt::bench::BenchReport> {
        let mut out = Vec::new();
        for (name, id) in &self.benches {
            if let Some(substr) = filter {
                if !name.to_lowercase().contains(&substr.to_lowercase()) {
                    continue;
                }
            }
            let ptr = self.module.get_finalized_function(*id);
            let bench_fn: extern "C" fn() = unsafe { mem::transmute(ptr) };
            out.push(div_rt::bench::measure_fn(
                name,
                bench_fn,
                warmup_ms,
                samples,
                min_sample_ms,
            ));
        }
        out
    }
}

impl CompiledTestSuite {
    pub fn test_count(&self) -> usize {
        self.tests.len()
    }

    /// Runs all compiled `test "..."` cases (optionally filtered by substring),
    /// returning per-test pass/fail status, error message, and native execution time in ms.
    pub fn run_all(&self, filter: Option<&str>) -> Vec<TestCaseResult> {
        let mut results = Vec::new();
        for (name, id) in &self.tests {
            if let Some(substr) = filter {
                if !name.to_lowercase().contains(&substr.to_lowercase()) {
                    continue;
                }
            }
            let ptr = self.module.get_finalized_function(*id);
            let test_fn: extern "C" fn() = unsafe { mem::transmute(ptr) };

            let t0 = Instant::now();
            div_rt::test_begin();
            test_fn();
            let outcome = div_rt::test_end();
            let duration_ms = t0.elapsed().as_secs_f64() * 1000.0;

            results.push(TestCaseResult {
                name: name.clone(),
                passed: outcome.is_ok(),
                error: outcome.err(),
                duration_ms,
            });
        }
        results
    }
}

/// Metadata for an `@export(...)` / `pub fn` emitted into a native `.obj` / `.dll`.
#[derive(Debug, Clone)]
pub struct ExportedFn {
    pub name: String,
    pub targets: Vec<String>,
    pub params: Vec<ParamInfo>,
    pub ret: Type,
}

/// Output of AOT compilation (`div build --for python|c`).
pub struct ObjectBuildOutput {
    pub obj_bytes: Vec<u8>,
    pub exported_fns: Vec<ExportedFn>,
}

/// Struct memory layout: true C11 natural alignment for `u8`/`u16`/`u32`/`i32`/`bool`/`i64`/`u64`/`f64`/ptr.
#[derive(Debug, Clone)]
struct StructLayoutInfo {
    size: u32,
    field_offsets: HashMap<String, i32>,
    field_types: HashMap<String, Type>,
}

/// Lazily declared runtime FFI symbols (so standalone AOT DLLs have 0 unused imports!).
#[derive(Default)]
struct LazyRuntimeFns {
    arena_head: Option<FuncId>,
    alloc_slow: Option<FuncId>,
    exit_slow: Option<FuncId>,
    table_new: Option<FuncId>,
    table_grow: Option<FuncId>,
    table_free: Option<FuncId>,
    now_ms: Option<FuncId>,
    http_server_new: Option<FuncId>,
    http_server_get: Option<FuncId>,
    http_server_post: Option<FuncId>,
    http_server_put: Option<FuncId>,
    http_server_delete: Option<FuncId>,
    http_server_listen: Option<FuncId>,
    http_server_serve_n: Option<FuncId>,
    http_req_method: Option<FuncId>,
    http_req_path: Option<FuncId>,
    http_req_query: Option<FuncId>,
    http_req_query_i64: Option<FuncId>,
    http_req_header: Option<FuncId>,
    http_req_body: Option<FuncId>,
    http_req_json: Option<FuncId>,
    http_res_header: Option<FuncId>,
    http_res_json: Option<FuncId>,
    http_res_send_json: Option<FuncId>,
    http_res_text: Option<FuncId>,
    http_res_json_i64: Option<FuncId>,
    str_new: Option<FuncId>,
    str_from: Option<FuncId>,
    str_push_str: Option<FuncId>,
    str_push_string: Option<FuncId>,
    str_push_i64: Option<FuncId>,
    str_equals: Option<FuncId>,
    str_contains: Option<FuncId>,
    str_free: Option<FuncId>,
    print_string: Option<FuncId>,
    vec_new: Option<FuncId>,
    vec_new_with_drop: Option<FuncId>,
    vec_push: Option<FuncId>,
    vec_set: Option<FuncId>,
    vec_pop: Option<FuncId>,
    vec_free: Option<FuncId>,
    map_str_new: Option<FuncId>,
    map_str_new_with_drop: Option<FuncId>,
    map_str_set: Option<FuncId>,
    map_str_get: Option<FuncId>,
    map_str_has: Option<FuncId>,
    map_str_len: Option<FuncId>,
    map_str_free: Option<FuncId>,
    map_i64_new: Option<FuncId>,
    map_i64_new_with_drop: Option<FuncId>,
    map_i64_set: Option<FuncId>,
    map_i64_get: Option<FuncId>,
    map_i64_has: Option<FuncId>,
    map_i64_len: Option<FuncId>,
    map_i64_free: Option<FuncId>,
    print_str: Option<FuncId>,
    print_i64: Option<FuncId>,
    print_u64: Option<FuncId>,
    print_f64: Option<FuncId>,
    print_bool: Option<FuncId>,
    print_space: Option<FuncId>,
    print_newline: Option<FuncId>,
    assert_fn: Option<FuncId>,
    assert_msg_fn: Option<FuncId>,
    live_allocs: Option<FuncId>,
    fs_read_to_string: Option<FuncId>,
    fs_write_string: Option<FuncId>,
    fs_append_string: Option<FuncId>,
    fs_exists: Option<FuncId>,
    fs_remove: Option<FuncId>,
    env_get: Option<FuncId>,
    env_set: Option<FuncId>,
    env_args_count: Option<FuncId>,
    env_arg: Option<FuncId>,
    env_cwd: Option<FuncId>,
    json_parse: Option<FuncId>,
    json_object: Option<FuncId>,
    json_array: Option<FuncId>,
    json_free: Option<FuncId>,
    json_len: Option<FuncId>,
    json_is_null: Option<FuncId>,
    json_has: Option<FuncId>,
    json_get: Option<FuncId>,
    json_get_str: Option<FuncId>,
    json_get_i64: Option<FuncId>,
    json_get_f64: Option<FuncId>,
    json_get_bool: Option<FuncId>,
    json_at: Option<FuncId>,
    json_at_i64: Option<FuncId>,
    json_at_str: Option<FuncId>,
    json_as_str: Option<FuncId>,
    json_as_i64: Option<FuncId>,
    json_as_f64: Option<FuncId>,
    json_as_bool: Option<FuncId>,
    json_set_str: Option<FuncId>,
    json_set_i64: Option<FuncId>,
    json_set_f64: Option<FuncId>,
    json_set_bool: Option<FuncId>,
    json_set_null: Option<FuncId>,
    json_set_val: Option<FuncId>,
    json_push_str: Option<FuncId>,
    json_push_i64: Option<FuncId>,
    json_push_f64: Option<FuncId>,
    json_push_bool: Option<FuncId>,
    json_push_val: Option<FuncId>,
    json_stringify: Option<FuncId>,
    scope_enter: Option<FuncId>,
    scope_spawn: Option<FuncId>,
    scope_exit: Option<FuncId>,
    task_join: Option<FuncId>,
    task_free: Option<FuncId>,
    sret_box_alloc: Option<FuncId>,
    sret_box_free: Option<FuncId>,
    sleep_ms: Option<FuncId>,
    thread_id: Option<FuncId>,
    shared_new: Option<FuncId>,
    shared_clone: Option<FuncId>,
    shared_get: Option<FuncId>,
    shared_get_string: Option<FuncId>,
    shared_set: Option<FuncId>,
    shared_ref_count: Option<FuncId>,
    shared_is_unique: Option<FuncId>,
    shared_drop: Option<FuncId>,
    tcp_bind: Option<FuncId>,
    tcp_listener_port: Option<FuncId>,
    tcp_accept: Option<FuncId>,
    tcp_listener_close: Option<FuncId>,
    tcp_connect: Option<FuncId>,
    tcp_write: Option<FuncId>,
    tcp_read_line: Option<FuncId>,
    tcp_read_bytes: Option<FuncId>,
    tcp_stream_close: Option<FuncId>,
    db_open: Option<FuncId>,
    db_set: Option<FuncId>,
    db_set_i64: Option<FuncId>,
    db_get: Option<FuncId>,
    db_get_i64: Option<FuncId>,
    db_has: Option<FuncId>,
    db_delete: Option<FuncId>,
    db_len: Option<FuncId>,
    db_compact: Option<FuncId>,
    db_close: Option<FuncId>,
    redis_connect: Option<FuncId>,
    redis_ping: Option<FuncId>,
    redis_set: Option<FuncId>,
    redis_get: Option<FuncId>,
    redis_incr: Option<FuncId>,
    redis_del: Option<FuncId>,
    redis_close: Option<FuncId>,
    pg_connect: Option<FuncId>,
    pg_ping: Option<FuncId>,
    pg_exec: Option<FuncId>,
    pg_exec_param: Option<FuncId>,
    pg_query: Option<FuncId>,
    pg_query_param: Option<FuncId>,
    pg_close: Option<FuncId>,
    pg_rows_len: Option<FuncId>,
    pg_rows_cols: Option<FuncId>,
    pg_rows_col_name: Option<FuncId>,
    pg_rows_get_str: Option<FuncId>,
    pg_rows_get_i64: Option<FuncId>,
    pg_rows_is_null: Option<FuncId>,
    pg_rows_free: Option<FuncId>,
    tls_connect: Option<FuncId>,
    tls_connect_insecure: Option<FuncId>,
    tls_write: Option<FuncId>,
    tls_read_line: Option<FuncId>,
    tls_read_bytes: Option<FuncId>,
    tls_close: Option<FuncId>,
    tls_https_get: Option<FuncId>,
    tls_https_get_insecure: Option<FuncId>,
    tls_https_post: Option<FuncId>,
    black_box_u64: Option<FuncId>,
    black_box_f64: Option<FuncId>,
}

impl LazyRuntimeFns {
    fn get_or_decl<M: Module>(
        slot: &mut Option<FuncId>,
        module: &mut M,
        name: &str,
        params: &[ClType],
        rets: &[ClType],
    ) -> Result<FuncId, String> {
        if let Some(id) = *slot {
            return Ok(id);
        }
        let mut sig = module.make_signature();
        for &p in params {
            sig.params.push(AbiParam::new(p));
        }
        for &r in rets {
            sig.returns.push(AbiParam::new(r));
        }
        let id = module
            .declare_function(name, Linkage::Import, &sig)
            .map_err(|e| format!("failed to declare runtime fn `{name}`: {e}"))?;
        *slot = Some(id);
        Ok(id)
    }
}

fn build_host_isa(is_pic: bool) -> Result<std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa>, String> {
    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| format!("cranelift flag error: {e}"))?;
    flag_builder
        .set("is_pic", if is_pic { "true" } else { "false" })
        .map_err(|e| format!("cranelift flag error: {e}"))?;

    let isa_builder = cranelift_native::builder()
        .map_err(|msg| format!("host machine is not supported by Cranelift: {msg}"))?;
    isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| format!("failed to build native ISA: {e}"))
}

fn register_jit_runtime_symbols(jit_builder: &mut JITBuilder) {
    // Register DIV O(1) Arena & I/O runtime symbols directly into the JIT linker
    jit_builder.symbol("div_rt_arena_head", div_rt::div_rt_arena_head as *const u8);
    jit_builder.symbol(
        "div_rt_region_alloc_slow",
        div_rt::div_rt_region_alloc_slow as *const u8,
    );
    jit_builder.symbol(
        "div_rt_region_exit_slow",
        div_rt::div_rt_region_exit_slow as *const u8,
    );
    jit_builder.symbol("div_rt_print_str", div_rt::div_rt_print_str as *const u8);
    jit_builder.symbol("div_rt_print_i64", div_rt::div_rt_print_i64 as *const u8);
    jit_builder.symbol("div_rt_print_u64", div_rt::div_rt_print_u64 as *const u8);
    jit_builder.symbol("div_rt_print_f64", div_rt::div_rt_print_f64 as *const u8);
    jit_builder.symbol("div_rt_print_bool", div_rt::div_rt_print_bool as *const u8);
    jit_builder.symbol(
        "div_rt_print_space",
        div_rt::div_rt_print_space as *const u8,
    );
    jit_builder.symbol(
        "div_rt_print_newline",
        div_rt::div_rt_print_newline as *const u8,
    );
    jit_builder.symbol("div_rt_assert", div_rt::div_rt_assert as *const u8);
    jit_builder.symbol("div_rt_assert_msg", div_rt::div_rt_assert_msg as *const u8);
    jit_builder.symbol("div_rt_now_ms", div_rt::div_rt_now_ms as *const u8);
    jit_builder.symbol("div_rt_table_new", div_rt::div_rt_table_new as *const u8);
    jit_builder.symbol("div_rt_table_grow", div_rt::div_rt_table_grow as *const u8);
    jit_builder.symbol("div_rt_table_free", div_rt::div_rt_table_free as *const u8);
    jit_builder.symbol(
        "div_rt_http_server_new",
        div_rt::http::div_rt_http_server_new as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_server_get",
        div_rt::http::div_rt_http_server_get as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_server_listen",
        div_rt::http::div_rt_http_server_listen as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_req_query_i64",
        div_rt::http::div_rt_http_req_query_i64 as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_res_json",
        div_rt::http::div_rt_http_res_json as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_res_text",
        div_rt::http::div_rt_http_res_text as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_res_json_i64",
        div_rt::http::div_rt_http_res_json_i64 as *const u8,
    );
    jit_builder.symbol("div_rt_exit", div_rt::div_rt_exit as *const u8);
    jit_builder.symbol("div_rt_str_new", div_rt::collections::div_rt_str_new as *const u8);
    jit_builder.symbol("div_rt_str_from", div_rt::collections::div_rt_str_from as *const u8);
    jit_builder.symbol("div_rt_str_push_str", div_rt::collections::div_rt_str_push_str as *const u8);
    jit_builder.symbol("div_rt_str_push_string", div_rt::collections::div_rt_str_push_string as *const u8);
    jit_builder.symbol("div_rt_str_push_i64", div_rt::collections::div_rt_str_push_i64 as *const u8);
    jit_builder.symbol("div_rt_str_equals", div_rt::collections::div_rt_str_equals as *const u8);
    jit_builder.symbol("div_rt_str_contains", div_rt::collections::div_rt_str_contains as *const u8);
    jit_builder.symbol("div_rt_str_free", div_rt::collections::div_rt_str_free as *const u8);
    jit_builder.symbol("div_rt_print_string", div_rt::collections::div_rt_print_string as *const u8);
    jit_builder.symbol("div_rt_vec_new", div_rt::collections::div_rt_vec_new as *const u8);
    jit_builder.symbol(
        "div_rt_vec_new_with_drop",
        div_rt::collections::div_rt_vec_new_with_drop as *const u8,
    );
    jit_builder.symbol("div_rt_vec_push", div_rt::collections::div_rt_vec_push as *const u8);
    jit_builder.symbol("div_rt_vec_set", div_rt::collections::div_rt_vec_set as *const u8);
    jit_builder.symbol("div_rt_vec_pop", div_rt::collections::div_rt_vec_pop as *const u8);
    jit_builder.symbol("div_rt_vec_free", div_rt::collections::div_rt_vec_free as *const u8);
    jit_builder.symbol("div_rt_map_str_new", div_rt::collections::div_rt_map_str_new as *const u8);
    jit_builder.symbol(
        "div_rt_map_str_new_with_drop",
        div_rt::collections::div_rt_map_str_new_with_drop as *const u8,
    );
    jit_builder.symbol("div_rt_map_str_set", div_rt::collections::div_rt_map_str_set as *const u8);
    jit_builder.symbol("div_rt_map_str_get", div_rt::collections::div_rt_map_str_get as *const u8);
    jit_builder.symbol("div_rt_map_str_has", div_rt::collections::div_rt_map_str_has as *const u8);
    jit_builder.symbol("div_rt_map_str_len", div_rt::collections::div_rt_map_str_len as *const u8);
    jit_builder.symbol("div_rt_map_str_free", div_rt::collections::div_rt_map_str_free as *const u8);
    jit_builder.symbol("div_rt_map_i64_new", div_rt::collections::div_rt_map_i64_new as *const u8);
    jit_builder.symbol(
        "div_rt_map_i64_new_with_drop",
        div_rt::collections::div_rt_map_i64_new_with_drop as *const u8,
    );
    jit_builder.symbol("div_rt_map_i64_set", div_rt::collections::div_rt_map_i64_set as *const u8);
    jit_builder.symbol("div_rt_map_i64_get", div_rt::collections::div_rt_map_i64_get as *const u8);
    jit_builder.symbol("div_rt_map_i64_has", div_rt::collections::div_rt_map_i64_has as *const u8);
    jit_builder.symbol("div_rt_map_i64_len", div_rt::collections::div_rt_map_i64_len as *const u8);
    jit_builder.symbol("div_rt_map_i64_free", div_rt::collections::div_rt_map_i64_free as *const u8);
    jit_builder.symbol("div_rt_live_allocs", div_rt::div_rt_live_allocs as *const u8);
    jit_builder.symbol(
        "div_rt_fs_read_to_string",
        div_rt::fs_env::div_rt_fs_read_to_string as *const u8,
    );
    jit_builder.symbol(
        "div_rt_fs_write_string",
        div_rt::fs_env::div_rt_fs_write_string as *const u8,
    );
    jit_builder.symbol(
        "div_rt_fs_append_string",
        div_rt::fs_env::div_rt_fs_append_string as *const u8,
    );
    jit_builder.symbol(
        "div_rt_fs_exists",
        div_rt::fs_env::div_rt_fs_exists as *const u8,
    );
    jit_builder.symbol(
        "div_rt_fs_remove",
        div_rt::fs_env::div_rt_fs_remove as *const u8,
    );
    jit_builder.symbol(
        "div_rt_env_get",
        div_rt::fs_env::div_rt_env_get as *const u8,
    );
    jit_builder.symbol(
        "div_rt_env_set",
        div_rt::fs_env::div_rt_env_set as *const u8,
    );
    jit_builder.symbol(
        "div_rt_env_args_count",
        div_rt::fs_env::div_rt_env_args_count as *const u8,
    );
    jit_builder.symbol(
        "div_rt_env_arg",
        div_rt::fs_env::div_rt_env_arg as *const u8,
    );
    jit_builder.symbol(
        "div_rt_env_cwd",
        div_rt::fs_env::div_rt_env_cwd as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_server_post",
        div_rt::http::div_rt_http_server_post as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_server_put",
        div_rt::http::div_rt_http_server_put as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_server_delete",
        div_rt::http::div_rt_http_server_delete as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_server_serve_n",
        div_rt::http::div_rt_http_server_serve_n as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_req_method",
        div_rt::http::div_rt_http_req_method as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_req_path",
        div_rt::http::div_rt_http_req_path as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_req_query",
        div_rt::http::div_rt_http_req_query as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_req_header",
        div_rt::http::div_rt_http_req_header as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_req_body",
        div_rt::http::div_rt_http_req_body as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_req_json",
        div_rt::http::div_rt_http_req_json as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_res_header",
        div_rt::http::div_rt_http_res_header as *const u8,
    );
    jit_builder.symbol(
        "div_rt_http_res_send_json",
        div_rt::http::div_rt_http_res_send_json as *const u8,
    );
    jit_builder.symbol("div_rt_json_parse", div_rt::json::div_rt_json_parse as *const u8);
    jit_builder.symbol("div_rt_json_object", div_rt::json::div_rt_json_object as *const u8);
    jit_builder.symbol("div_rt_json_array", div_rt::json::div_rt_json_array as *const u8);
    jit_builder.symbol("div_rt_json_free", div_rt::json::div_rt_json_free as *const u8);
    jit_builder.symbol("div_rt_json_len", div_rt::json::div_rt_json_len as *const u8);
    jit_builder.symbol("div_rt_json_is_null", div_rt::json::div_rt_json_is_null as *const u8);
    jit_builder.symbol("div_rt_json_has", div_rt::json::div_rt_json_has as *const u8);
    jit_builder.symbol("div_rt_json_get", div_rt::json::div_rt_json_get as *const u8);
    jit_builder.symbol("div_rt_json_get_str", div_rt::json::div_rt_json_get_str as *const u8);
    jit_builder.symbol("div_rt_json_get_i64", div_rt::json::div_rt_json_get_i64 as *const u8);
    jit_builder.symbol("div_rt_json_get_f64", div_rt::json::div_rt_json_get_f64 as *const u8);
    jit_builder.symbol("div_rt_json_get_bool", div_rt::json::div_rt_json_get_bool as *const u8);
    jit_builder.symbol("div_rt_json_at", div_rt::json::div_rt_json_at as *const u8);
    jit_builder.symbol("div_rt_json_at_i64", div_rt::json::div_rt_json_at_i64 as *const u8);
    jit_builder.symbol("div_rt_json_at_str", div_rt::json::div_rt_json_at_str as *const u8);
    jit_builder.symbol("div_rt_json_as_str", div_rt::json::div_rt_json_as_str as *const u8);
    jit_builder.symbol("div_rt_json_as_i64", div_rt::json::div_rt_json_as_i64 as *const u8);
    jit_builder.symbol("div_rt_json_as_f64", div_rt::json::div_rt_json_as_f64 as *const u8);
    jit_builder.symbol("div_rt_json_as_bool", div_rt::json::div_rt_json_as_bool as *const u8);
    jit_builder.symbol("div_rt_json_set_str", div_rt::json::div_rt_json_set_str as *const u8);
    jit_builder.symbol("div_rt_json_set_i64", div_rt::json::div_rt_json_set_i64 as *const u8);
    jit_builder.symbol("div_rt_json_set_f64", div_rt::json::div_rt_json_set_f64 as *const u8);
    jit_builder.symbol("div_rt_json_set_bool", div_rt::json::div_rt_json_set_bool as *const u8);
    jit_builder.symbol("div_rt_json_set_null", div_rt::json::div_rt_json_set_null as *const u8);
    jit_builder.symbol("div_rt_json_set_val", div_rt::json::div_rt_json_set_val as *const u8);
    jit_builder.symbol("div_rt_json_push_str", div_rt::json::div_rt_json_push_str as *const u8);
    jit_builder.symbol("div_rt_json_push_i64", div_rt::json::div_rt_json_push_i64 as *const u8);
    jit_builder.symbol("div_rt_json_push_f64", div_rt::json::div_rt_json_push_f64 as *const u8);
    jit_builder.symbol("div_rt_json_push_bool", div_rt::json::div_rt_json_push_bool as *const u8);
    jit_builder.symbol("div_rt_json_push_val", div_rt::json::div_rt_json_push_val as *const u8);
    jit_builder.symbol("div_rt_json_stringify", div_rt::json::div_rt_json_stringify as *const u8);
    jit_builder.symbol(
        "div_rt_scope_enter",
        div_rt::concurrency::div_rt_scope_enter as *const u8,
    );
    jit_builder.symbol(
        "div_rt_scope_spawn",
        div_rt::concurrency::div_rt_scope_spawn as *const u8,
    );
    jit_builder.symbol(
        "div_rt_scope_exit",
        div_rt::concurrency::div_rt_scope_exit as *const u8,
    );
    jit_builder.symbol(
        "div_rt_task_join",
        div_rt::concurrency::div_rt_task_join as *const u8,
    );
    jit_builder.symbol(
        "div_rt_task_free",
        div_rt::concurrency::div_rt_task_free as *const u8,
    );
    jit_builder.symbol(
        "div_rt_sret_box_alloc",
        div_rt::concurrency::div_rt_sret_box_alloc as *const u8,
    );
    jit_builder.symbol(
        "div_rt_sret_box_free",
        div_rt::concurrency::div_rt_sret_box_free as *const u8,
    );
    jit_builder.symbol(
        "div_rt_sleep_ms",
        div_rt::concurrency::div_rt_sleep_ms as *const u8,
    );
    jit_builder.symbol(
        "div_rt_thread_id",
        div_rt::concurrency::div_rt_thread_id as *const u8,
    );
    jit_builder.symbol(
        "div_rt_shared_new",
        div_rt::concurrency::div_rt_shared_new as *const u8,
    );
    jit_builder.symbol(
        "div_rt_shared_clone",
        div_rt::concurrency::div_rt_shared_clone as *const u8,
    );
    jit_builder.symbol(
        "div_rt_shared_get",
        div_rt::concurrency::div_rt_shared_get as *const u8,
    );
    jit_builder.symbol(
        "div_rt_shared_get_string",
        div_rt::concurrency::div_rt_shared_get_string as *const u8,
    );
    jit_builder.symbol(
        "div_rt_shared_set",
        div_rt::concurrency::div_rt_shared_set as *const u8,
    );
    jit_builder.symbol(
        "div_rt_shared_ref_count",
        div_rt::concurrency::div_rt_shared_ref_count as *const u8,
    );
    jit_builder.symbol(
        "div_rt_shared_is_unique",
        div_rt::concurrency::div_rt_shared_is_unique as *const u8,
    );
    jit_builder.symbol(
        "div_rt_shared_drop",
        div_rt::concurrency::div_rt_shared_drop as *const u8,
    );
    // Native std.tcp & std.db (CRC32 WAL + Redis RESP2/RESP3)
    jit_builder.symbol("div_rt_tcp_bind", div_rt::net_db::div_rt_tcp_bind as *const u8);
    jit_builder.symbol("div_rt_tcp_listener_port", div_rt::net_db::div_rt_tcp_listener_port as *const u8);
    jit_builder.symbol("div_rt_tcp_accept", div_rt::net_db::div_rt_tcp_accept as *const u8);
    jit_builder.symbol("div_rt_tcp_listener_close", div_rt::net_db::div_rt_tcp_listener_close as *const u8);
    jit_builder.symbol("div_rt_tcp_connect", div_rt::net_db::div_rt_tcp_connect as *const u8);
    jit_builder.symbol("div_rt_tcp_write", div_rt::net_db::div_rt_tcp_write as *const u8);
    jit_builder.symbol("div_rt_tcp_read_line", div_rt::net_db::div_rt_tcp_read_line as *const u8);
    jit_builder.symbol("div_rt_tcp_read_bytes", div_rt::net_db::div_rt_tcp_read_bytes as *const u8);
    jit_builder.symbol("div_rt_tcp_stream_close", div_rt::net_db::div_rt_tcp_stream_close as *const u8);
    jit_builder.symbol("div_rt_db_open", div_rt::net_db::div_rt_db_open as *const u8);
    jit_builder.symbol("div_rt_db_set", div_rt::net_db::div_rt_db_set as *const u8);
    jit_builder.symbol("div_rt_db_set_i64", div_rt::net_db::div_rt_db_set_i64 as *const u8);
    jit_builder.symbol("div_rt_db_get", div_rt::net_db::div_rt_db_get as *const u8);
    jit_builder.symbol("div_rt_db_get_i64", div_rt::net_db::div_rt_db_get_i64 as *const u8);
    jit_builder.symbol("div_rt_db_has", div_rt::net_db::div_rt_db_has as *const u8);
    jit_builder.symbol("div_rt_db_delete", div_rt::net_db::div_rt_db_delete as *const u8);
    jit_builder.symbol("div_rt_db_len", div_rt::net_db::div_rt_db_len as *const u8);
    jit_builder.symbol("div_rt_db_compact", div_rt::net_db::div_rt_db_compact as *const u8);
    jit_builder.symbol("div_rt_db_close", div_rt::net_db::div_rt_db_close as *const u8);
    jit_builder.symbol("div_rt_redis_connect", div_rt::net_db::div_rt_redis_connect as *const u8);
    jit_builder.symbol("div_rt_redis_ping", div_rt::net_db::div_rt_redis_ping as *const u8);
    jit_builder.symbol("div_rt_redis_set", div_rt::net_db::div_rt_redis_set as *const u8);
    jit_builder.symbol("div_rt_redis_get", div_rt::net_db::div_rt_redis_get as *const u8);
    jit_builder.symbol("div_rt_redis_incr", div_rt::net_db::div_rt_redis_incr as *const u8);
    jit_builder.symbol("div_rt_redis_del", div_rt::net_db::div_rt_redis_del as *const u8);
    jit_builder.symbol("div_rt_redis_close", div_rt::net_db::div_rt_redis_close as *const u8);
    jit_builder.symbol("div_rt_pg_connect", div_rt::pg::div_rt_pg_connect as *const u8);
    jit_builder.symbol("div_rt_pg_ping", div_rt::pg::div_rt_pg_ping as *const u8);
    jit_builder.symbol("div_rt_pg_exec", div_rt::pg::div_rt_pg_exec as *const u8);
    jit_builder.symbol("div_rt_pg_exec_param", div_rt::pg::div_rt_pg_exec_param as *const u8);
    jit_builder.symbol("div_rt_pg_query", div_rt::pg::div_rt_pg_query as *const u8);
    jit_builder.symbol("div_rt_pg_query_param", div_rt::pg::div_rt_pg_query_param as *const u8);
    jit_builder.symbol("div_rt_pg_close", div_rt::pg::div_rt_pg_close as *const u8);
    jit_builder.symbol("div_rt_pg_rows_len", div_rt::pg::div_rt_pg_rows_len as *const u8);
    jit_builder.symbol("div_rt_pg_rows_cols", div_rt::pg::div_rt_pg_rows_cols as *const u8);
    jit_builder.symbol("div_rt_pg_rows_col_name", div_rt::pg::div_rt_pg_rows_col_name as *const u8);
    jit_builder.symbol("div_rt_pg_rows_get_str", div_rt::pg::div_rt_pg_rows_get_str as *const u8);
    jit_builder.symbol("div_rt_pg_rows_get_i64", div_rt::pg::div_rt_pg_rows_get_i64 as *const u8);
    jit_builder.symbol("div_rt_pg_rows_is_null", div_rt::pg::div_rt_pg_rows_is_null as *const u8);
    jit_builder.symbol("div_rt_pg_rows_free", div_rt::pg::div_rt_pg_rows_free as *const u8);
    jit_builder.symbol("div_rt_tls_connect", div_rt::tls::div_rt_tls_connect as *const u8);
    jit_builder.symbol("div_rt_tls_connect_insecure", div_rt::tls::div_rt_tls_connect_insecure as *const u8);
    jit_builder.symbol("div_rt_tls_write", div_rt::tls::div_rt_tls_write as *const u8);
    jit_builder.symbol("div_rt_tls_read_line", div_rt::tls::div_rt_tls_read_line as *const u8);
    jit_builder.symbol("div_rt_tls_read_bytes", div_rt::tls::div_rt_tls_read_bytes as *const u8);
    jit_builder.symbol("div_rt_tls_close", div_rt::tls::div_rt_tls_close as *const u8);
    jit_builder.symbol("div_rt_tls_https_get", div_rt::tls::div_rt_tls_https_get as *const u8);
    jit_builder.symbol("div_rt_tls_https_get_insecure", div_rt::tls::div_rt_tls_https_get_insecure as *const u8);
    jit_builder.symbol("div_rt_tls_https_post", div_rt::tls::div_rt_tls_https_post as *const u8);
    jit_builder.symbol("div_rt_black_box_u64", div_rt::bench::div_rt_black_box_u64 as *const u8);
    jit_builder.symbol("div_rt_black_box_f64", div_rt::bench::div_rt_black_box_f64 as *const u8);
}

/// Compiles a verified DIV `Program` + `TypedProgram` directly to native host machine code via Cranelift JIT.
pub fn compile_jit(program: &Program, typed: &TypedProgram) -> Result<CompiledProgram, String> {
    let isa = build_host_isa(false)?;
    let mut jit_builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    register_jit_runtime_symbols(&mut jit_builder);

    let mut module = JITModule::new(jit_builder);
    let (fn_ids, _, _, _) = compile_into_module(&mut module, program, typed, false, false, false)?;

    module
        .finalize_definitions()
        .map_err(|e| format!("failed to finalize JIT module: {e}"))?;

    let main_id = fn_ids.get("main").copied();
    Ok(CompiledProgram {
        module,
        main_id,
        fn_ids,
    })
}

/// Compiles all functions + `test "..."` blocks of a verified DIV program into a native JIT test suite.
pub fn compile_jit_tests(
    program: &Program,
    typed: &TypedProgram,
) -> Result<CompiledTestSuite, String> {
    let isa = build_host_isa(false)?;
    let mut jit_builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    register_jit_runtime_symbols(&mut jit_builder);

    let mut module = JITModule::new(jit_builder);
    let (_fn_ids, _, tests, _) = compile_into_module(&mut module, program, typed, false, true, false)?;

    module
        .finalize_definitions()
        .map_err(|e| format!("failed to finalize JIT test module: {e}"))?;

    Ok(CompiledTestSuite { module, tests })
}

/// Compiles all functions + `bench "..."` blocks of a verified DIV program into a native JIT benchmark suite.
pub fn compile_jit_benches(
    program: &Program,
    typed: &TypedProgram,
) -> Result<CompiledBenchSuite, String> {
    let isa = build_host_isa(false)?;
    let mut jit_builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    register_jit_runtime_symbols(&mut jit_builder);

    let mut module = JITModule::new(jit_builder);
    let (_fn_ids, _, _, benches) =
        compile_into_module(&mut module, program, typed, false, false, true)?;

    module
        .finalize_definitions()
        .map_err(|e| format!("failed to finalize JIT bench module: {e}"))?;

    Ok(CompiledBenchSuite { module, benches })
}

/// Compiles a verified DIV `Program` + `TypedProgram` Ahead-Of-Time (AOT) into a native COFF/ELF `.obj` file!
/// Used by `div build --for python` and `div build --for c` to create zero-dependency native DLLs.
pub fn compile_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
) -> Result<ObjectBuildOutput, String> {
    let isa = build_host_isa(true)?;
    let obj_builder = ObjectBuilder::new(isa, module_name, cranelift_module::default_libcall_names())
        .map_err(|e| format!("failed to initialize Cranelift ObjectBuilder: {e}"))?;
    let mut module = ObjectModule::new(obj_builder);

    let (_fn_ids, exported_fns, _, _) =
        compile_into_module(&mut module, program, typed, true, false, false)?;

    let product = module.finish();
    let obj_bytes = product
        .emit()
        .map_err(|e| format!("failed to emit native object file: {e}"))?;

    Ok(ObjectBuildOutput {
        obj_bytes,
        exported_fns,
    })
}

/// Compiles a complete DIV program Ahead-Of-Time into a standalone COFF/ELF `.obj` with `div_exe_entry`!
/// Used by `div build app.div --exe` to link a standalone native Windows `.exe` executable!
pub fn compile_exe_object(
    program: &Program,
    typed: &TypedProgram,
    module_name: &str,
) -> Result<Vec<u8>, String> {
    let isa = build_host_isa(true)?;
    let obj_builder = ObjectBuilder::new(isa, module_name, cranelift_module::default_libcall_names())
        .map_err(|e| format!("failed to initialize Cranelift ObjectBuilder: {e}"))?;
    let mut module = ObjectModule::new(obj_builder);

    let (fn_ids, _, _, _) = compile_into_module(&mut module, program, typed, false, false, false)?;

    let Some(&main_id) = fn_ids.get("main") else {
        return Err("standalone `--exe` build requires a `fn main()` function".to_string());
    };

    // Emit native OS entry wrapper `div_exe_entry()`: calls `main()`, then `div_rt_exit(0)`!
    let mut exit_sig = module.make_signature();
    exit_sig.params.push(AbiParam::new(cl_types::I32));
    let exit_id = module
        .declare_function("div_rt_exit", Linkage::Import, &exit_sig)
        .map_err(|e| format!("failed to declare div_rt_exit: {e}"))?;

    let entry_sig = module.make_signature();
    let entry_id = module
        .declare_function("div_exe_entry", Linkage::Export, &entry_sig)
        .map_err(|e| format!("failed to declare div_exe_entry: {e}"))?;

    let target_config = module.target_config();
    let mut ctx = module.make_context();
    let mut fb_ctx = FunctionBuilderContext::new();
    ctx.func.signature = entry_sig;
    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let bb = builder.create_block();
        builder.switch_to_block(bb);
        builder.seal_block(bb);

        let main_ref = module.declare_func_in_func(main_id, builder.func);
        builder.ins().call(main_ref, &[]);

        let exit_ref = module.declare_func_in_func(exit_id, builder.func);
        let zero = builder.ins().iconst(cl_types::I32, 0);
        builder.ins().call(exit_ref, &[zero]);
        builder.ins().return_(&[]);
        builder.finalize(target_config);
    }
    module
        .define_function(entry_id, &mut ctx)
        .map_err(|e| format!("failed to define div_exe_entry: {e}"))?;
    module.clear_context(&mut ctx);

    let product = module.finish();
    product
        .emit()
        .map_err(|e| format!("failed to emit standalone executable object: {e}"))
}

fn is_sret_type(ty: &Type) -> bool {
    match ty {
        Type::Struct { .. } | Type::Enum { .. } => true,
        Type::Generic { name, .. } if name == "Result" => true,
        _ => false,
    }
}

fn enum_byte_size(typed: &TypedProgram, name: &str) -> u32 {
    let max_fields = typed
        .enums
        .get(name)
        .map(|e| e.variants.iter().map(|v| v.fields.len()).max().unwrap_or(0))
        .unwrap_or(0);
    ((1 + max_fields) as u32) * 8
}

fn aggregate_byte_size(
    ty: &Type,
    struct_layouts: &HashMap<String, StructLayoutInfo>,
    typed: &TypedProgram,
) -> u32 {
    match ty {
        Type::Struct { name, .. } => struct_layouts.get(name).map(|l| l.size).unwrap_or(8),
        Type::Enum { name } => enum_byte_size(typed, name),
        Type::Generic { name, .. } if name == "Result" => 16,
        _ => 8,
    }
}

fn build_fn_signature<M: Module>(
    module: &M,
    params: &[ParamInfo],
    ret: &Type,
    ptr_ty: ClType,
) -> cranelift_codegen::ir::Signature {
    let mut cl_sig = module.make_signature();
    if is_sret_type(ret) {
        // Hidden caller-allocated `sret` destination pointer as param 0 (zero heap alloc!)
        cl_sig.params.push(AbiParam::new(ptr_ty));
    }
    for p in params {
        if is_slice_type(&p.ty) || p.ty == Type::Str {
            // div_abi_v1: Slice<T> and `str` flatten cleanly to (ptr, len) in two registers!
            cl_sig.params.push(AbiParam::new(ptr_ty));
            cl_sig.params.push(AbiParam::new(cl_types::I64));
        } else {
            cl_sig.params.push(AbiParam::new(div_to_cl_type(&p.ty, ptr_ty)));
        }
    }
    if *ret != Type::Void && !is_sret_type(ret) {
        cl_sig
            .returns
            .push(AbiParam::new(div_to_cl_type(ret, ptr_ty)));
    }
    cl_sig
}

#[allow(clippy::type_complexity)]
fn compile_into_module<M: Module>(
    module: &mut M,
    program: &Program,
    typed: &TypedProgram,
    aot_mode: bool,
    include_tests: bool,
    include_benches: bool,
) -> Result<
    (
        HashMap<String, FuncId>,
        Vec<ExportedFn>,
        Vec<(String, FuncId)>,
        Vec<(String, FuncId)>,
    ),
    String,
> {
    let target_config = module.target_config();
    let ptr_ty = target_config.pointer_type();
    let struct_layouts = compute_struct_layouts(typed);
    let mut rt = LazyRuntimeFns::default();

    // Pass 1: Declare all DIV functions, `@export` metadata, and optional `test`/`bench` functions
    let mut fn_ids = HashMap::new();
    let mut exported_fns = Vec::new();
    let mut test_fns: Vec<(String, FuncId)> = Vec::new();
    let mut bench_fns: Vec<(String, FuncId)> = Vec::new();

    for item in &program.items {
        match item {
            Item::Function(f) => {
                let sig_info = typed
                    .functions
                    .get(&f.name.name)
                    .ok_or_else(|| format!("missing signature for `{}`", f.name.name))?;
                let cl_sig = build_fn_signature(module, &sig_info.params, &sig_info.ret, ptr_ty);

                let export_targets = extract_export_targets(&f.attrs);
                let is_exported = !export_targets.is_empty() || (aot_mode && f.is_pub);
                let linkage = if !aot_mode || is_exported {
                    Linkage::Export
                } else {
                    Linkage::Local
                };

                let id = module
                    .declare_function(&f.name.name, linkage, &cl_sig)
                    .map_err(|e| format!("failed to declare fn `{}`: {e}", f.name.name))?;
                fn_ids.insert(f.name.name.clone(), id);

                if is_exported {
                    exported_fns.push(ExportedFn {
                        name: f.name.name.clone(),
                        targets: if export_targets.is_empty() {
                            vec!["c".to_string()]
                        } else {
                            export_targets
                        },
                        params: sig_info.params.clone(),
                        ret: sig_info.ret.clone(),
                    });
                }
            }
            Item::Test(t) if include_tests => {
                let idx = test_fns.len();
                let sym_name = format!("__div_test_{idx}");
                let cl_sig = module.make_signature();
                let id = module
                    .declare_function(&sym_name, Linkage::Export, &cl_sig)
                    .map_err(|e| format!("failed to declare test `{}`: {e}", t.name))?;
                test_fns.push((t.name.clone(), id));
            }
            Item::Bench(b) if include_benches => {
                let idx = bench_fns.len();
                let sym_name = format!("__div_bench_{idx}");
                let cl_sig = module.make_signature();
                let id = module
                    .declare_function(&sym_name, Linkage::Export, &cl_sig)
                    .map_err(|e| format!("failed to declare bench `{}`: {e}", b.name))?;
                bench_fns.push((b.name.clone(), id));
            }
            _ => {}
        }
    }

    // Pass 2: Compile every DIV function body (and optional test/bench body) to native host machine code
    let mut ctx = module.make_context();
    let mut fb_ctx = FunctionBuilderContext::new();
    let mut test_cursor = 0usize;
    let mut bench_cursor = 0usize;
    let mut next_thunk_id = 0usize;

    for item in &program.items {
        match item {
            Item::Function(f) => {
                let id = fn_ids[&f.name.name];
                let sig_info = &typed.functions[&f.name.name];
                ctx.func.signature =
                    build_fn_signature(module, &sig_info.params, &sig_info.ret, ptr_ty);

                {
                    let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
                    let entry_block = builder.create_block();
                    builder.append_block_params_for_function_params(entry_block);
                    builder.switch_to_block(entry_block);
                    builder.seal_block(entry_block);

                    let mut fc = FnCompiler {
                        builder,
                        module,
                        typed,
                        struct_layouts: &struct_layouts,
                        fn_ids: &fn_ids,
                        rt: &mut rt,
                        target_config,
                        ptr_ty,
                        next_thunk_id: &mut next_thunk_id,
                        vars: Vec::new(),
                        soa_cursors: HashMap::new(),
                        loop_stack: Vec::new(),
                        ret_ty: sig_info.ret.clone(),
                        sret_ptr: None,
                        arena_head_val: None,
                        terminated: false,
                        in_test_fn: false,
                        thunk_return_mode: false,
                        last_str_len: None,
                    };

                    fc.push_scope();
                    let block_params: Vec<ClValue> = fc.builder.block_params(entry_block).to_vec();
                    let mut param_cursor = 0usize;
                    if is_sret_type(&sig_info.ret) {
                        fc.sret_ptr = Some(block_params[0]);
                        param_cursor = 1;
                    }
                    for p in &sig_info.params {
                        if is_slice_type(&p.ty) || p.ty == Type::Str {
                            let ptr_val = block_params[param_cursor];
                            let len_val = block_params[param_cursor + 1];
                            param_cursor += 2;

                            let ptr_var = fc.builder.declare_var(ptr_ty);
                            let len_var = fc.builder.declare_var(cl_types::I64);
                            fc.builder.def_var(ptr_var, ptr_val);
                            fc.builder.def_var(len_var, len_val);
                            fc.define_var(p.name.clone(), ptr_var, Some(len_var), p.ty.clone());
                        } else {
                            let val = block_params[param_cursor];
                            param_cursor += 1;

                            let cl_ty = div_to_cl_type(&p.ty, ptr_ty);
                            let var = fc.builder.declare_var(cl_ty);
                            fc.builder.def_var(var, val);
                            let is_owned =
                                p.mode == ParamMode::Take && type_needs_drop(&p.ty, typed);
                            fc.define_owned_var(p.name.clone(), var, None, p.ty.clone(), is_owned);
                        }
                    }

                    let tail_val = fc.compile_block(&f.body)?;
                    if !fc.terminated {
                        fc.emit_drop_top_scope()?;
                        fc.emit_fn_return(tail_val);
                    }
                    fc.pop_scope();
                    fc.builder.finalize(target_config);
                }

                module
                    .define_function(id, &mut ctx)
                    .map_err(|e| format!("failed to compile fn `{}`: {e}", f.name.name))?;
                module.clear_context(&mut ctx);
            }
            Item::Test(t) if include_tests => {
                let (_, id) = test_fns[test_cursor];
                test_cursor += 1;
                ctx.func.signature = module.make_signature();

                {
                    let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
                    let entry_block = builder.create_block();
                    builder.switch_to_block(entry_block);
                    builder.seal_block(entry_block);

                    let mut fc = FnCompiler {
                        builder,
                        module,
                        typed,
                        struct_layouts: &struct_layouts,
                        fn_ids: &fn_ids,
                        rt: &mut rt,
                        target_config,
                        ptr_ty,
                        next_thunk_id: &mut next_thunk_id,
                        vars: Vec::new(),
                        soa_cursors: HashMap::new(),
                        loop_stack: Vec::new(),
                        ret_ty: Type::Void,
                        sret_ptr: None,
                        arena_head_val: None,
                        terminated: false,
                        in_test_fn: true,
                        thunk_return_mode: false,
                        last_str_len: None,
                    };

                    fc.push_scope();
                    let _ = fc.compile_block(&t.body)?;
                    if !fc.terminated {
                        fc.emit_fn_return(None);
                    }
                    fc.pop_scope();
                    fc.builder.finalize(target_config);
                }

                module
                    .define_function(id, &mut ctx)
                    .map_err(|e| format!("failed to compile test `{}`: {e}", t.name))?;
                module.clear_context(&mut ctx);
            }
            Item::Bench(b) if include_benches => {
                let (_, id) = bench_fns[bench_cursor];
                bench_cursor += 1;
                ctx.func.signature = module.make_signature();

                {
                    let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
                    let entry_block = builder.create_block();
                    builder.switch_to_block(entry_block);
                    builder.seal_block(entry_block);

                    let mut fc = FnCompiler {
                        builder,
                        module,
                        typed,
                        struct_layouts: &struct_layouts,
                        fn_ids: &fn_ids,
                        rt: &mut rt,
                        target_config,
                        ptr_ty,
                        next_thunk_id: &mut next_thunk_id,
                        vars: Vec::new(),
                        soa_cursors: HashMap::new(),
                        loop_stack: Vec::new(),
                        ret_ty: Type::Void,
                        sret_ptr: None,
                        arena_head_val: None,
                        terminated: false,
                        in_test_fn: false,
                        thunk_return_mode: false,
                        last_str_len: None,
                    };

                    fc.push_scope();
                    let _ = fc.compile_block(&b.body)?;
                    if !fc.terminated {
                        fc.emit_drop_top_scope()?;
                        fc.emit_fn_return(None);
                    }
                    fc.pop_scope();
                    fc.builder.finalize(target_config);
                }

                module
                    .define_function(id, &mut ctx)
                    .map_err(|e| format!("failed to compile bench `{}`: {e}", b.name))?;
                module.clear_context(&mut ctx);
            }
            _ => {}
        }
    }

    Ok((fn_ids, exported_fns, test_fns, bench_fns))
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

fn table_struct_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Generic { name, args } if name == "Table" && args.len() == 1 => {
            extract_struct_name(&args[0])
        }
        _ => None,
    }
}

/// Returns `true` if `expr` is a borrowing place (`x`, `u.name`, `arr[i]`) rather than a fresh temporary rvalue.
fn is_place_expr(expr: &Expr) -> bool {
    matches!(
        expr.kind,
        ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. }
    )
}

/// Returns `true` if `expr` borrows a value stored inside a `HashMap` (`map.get(k)`).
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

/// Returns `true` if `expr` is a borrowed view (place or `HashMap.get`) that MUST NOT be dropped as a temporary.
fn is_borrowed_expr(expr: &Expr, typed: &TypedProgram) -> bool {
    is_place_expr(expr) || is_map_get_call(expr, typed)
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

/// Returns `true` if values of type `ty` require deterministic RAII drop (recursively across user structs & enums!).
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

fn elem_byte_size(ty: &Type) -> i64 {
    match ty {
        Type::Bool | Type::U8 => 1,
        Type::U16 => 2,
        Type::I32 | Type::U32 => 4,
        _ => 8, // i64, u64, f64, ptr
    }
}

fn field_size_align(ty: &Type) -> (u32, u32) {
    match ty {
        Type::Bool | Type::U8 => (1, 1),
        Type::U16 => (2, 2),
        Type::I32 | Type::U32 => (4, 4),
        _ => (8, 8),
    }
}

fn compute_struct_layouts(typed: &TypedProgram) -> HashMap<String, StructLayoutInfo> {
    let mut map = HashMap::new();
    for (name, info) in &typed.structs {
        let mut offsets = HashMap::new();
        let mut field_types = HashMap::new();
        let mut cursor: u32 = 0;
        let mut max_align: u32 = 1;
        for (fname, fty) in &info.fields {
            let (sz, al) = field_size_align(fty);
            max_align = max_align.max(al);
            let aligned = (cursor + al - 1) & !(al - 1);
            offsets.insert(fname.clone(), aligned as i32);
            field_types.insert(fname.clone(), fty.clone());
            cursor = aligned + sz;
        }
        let raw_size = cursor.max(1);
        let size = (raw_size + max_align - 1) & !(max_align - 1);
        map.insert(
            name.clone(),
            StructLayoutInfo {
                size,
                field_offsets: offsets,
                field_types,
            },
        );
    }
    map
}

fn div_to_cl_type(ty: &Type, ptr_ty: ClType) -> ClType {
    match ty {
        Type::I64 | Type::U64 => cl_types::I64,
        Type::I32 | Type::U32 => cl_types::I32,
        Type::U16 => cl_types::I16,
        Type::U8 | Type::Bool => cl_types::I8,
        Type::F64 => cl_types::F64,
        Type::Str
        | Type::OwnedString
        | Type::JsonValue
        | Type::Struct { .. }
        | Type::Enum { .. }
        | Type::RegionRef { .. }
        | Type::Generic { .. } => ptr_ty,
        _ => cl_types::I64,
    }
}

fn annotated_int_type(ty_opt: &Option<TypeExpr>) -> Option<Type> {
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

#[derive(Clone)]
struct LocalVar {
    var: Variable,
    len_var: Option<Variable>,
    ty: Type,
    owned: bool,
}

/// Virtual row cursor for `for acc in table` — maps `acc.<field>` straight to hoisted column pointers!
#[derive(Clone)]
struct SoaRowCursor {
    struct_name: String,
    idx_var: Variable,
    col_ptrs: HashMap<String, ClValue>,
}

#[derive(Clone, Copy)]
struct LoopTargets {
    continue_block: ClBlock,
    break_block: ClBlock,
    scope_depth: usize,
}

struct FnCompiler<'a, 'b, M: Module> {
    builder: FunctionBuilder<'a>,
    module: &'b mut M,
    typed: &'b TypedProgram,
    struct_layouts: &'b HashMap<String, StructLayoutInfo>,
    fn_ids: &'b HashMap<String, FuncId>,
    rt: &'b mut LazyRuntimeFns,
    target_config: cranelift_codegen::isa::TargetFrontendConfig,
    ptr_ty: ClType,
    next_thunk_id: &'b mut usize,
    vars: Vec<Vec<(String, LocalVar)>>,
    soa_cursors: HashMap<String, SoaRowCursor>,
    loop_stack: Vec<LoopTargets>,
    ret_ty: Type,
    sret_ptr: Option<ClValue>,
    arena_head_val: Option<ClValue>,
    terminated: bool,
    in_test_fn: bool,
    thunk_return_mode: bool,
    last_str_len: Option<ClValue>,
}

impl<'a, 'b, M: Module> FnCompiler<'a, 'b, M> {
    fn coerce_int(&mut self, val: ClValue, from_ty: &Type, to_ty: &Type) -> ClValue {
        let cur = self.builder.func.dfg.value_type(val);
        let dst = div_to_cl_type(to_ty, self.ptr_ty);
        if cur == dst || !cur.is_int() || !dst.is_int() {
            return val;
        }
        if dst.bits() < cur.bits() {
            self.builder.ins().ireduce(dst, val)
        } else if from_ty.is_signed_int() {
            self.builder.ins().sextend(dst, val)
        } else {
            self.builder.ins().uextend(dst, val)
        }
    }

    fn coerce_to_cl_int(&mut self, val: ClValue, signed: bool, dst: ClType) -> ClValue {
        let cur = self.builder.func.dfg.value_type(val);
        if cur == dst || !cur.is_int() || !dst.is_int() {
            return val;
        }
        if dst.bits() < cur.bits() {
            self.builder.ins().ireduce(dst, val)
        } else if signed {
            self.builder.ins().sextend(dst, val)
        } else {
            self.builder.ins().uextend(dst, val)
        }
    }

    fn emit_fn_return(&mut self, val: Option<ClValue>) {
        if self.thunk_return_mode {
            if self.ret_ty == Type::Void {
                let zero = self.builder.ins().iconst(cl_types::I64, 0);
                self.builder.ins().return_(&[zero]);
            } else if let Some(sret) = self.sret_ptr {
                if let Some(src_ptr) = val {
                    let sz = aggregate_byte_size(&self.ret_ty, self.struct_layouts, self.typed);
                    let flags = MemFlagsData::trusted();
                    let words = sz.div_ceil(8).max(1);
                    for w in 0..words {
                        let off = (w * 8) as i32;
                        let word = self.builder.ins().load(cl_types::I64, flags, src_ptr, off);
                        self.builder.ins().store(flags, word, sret, off);
                    }
                }
                self.builder.ins().return_(&[sret]);
            } else if let Some(v) = val {
                let ret_ty = self.ret_ty.clone();
                let coerced = self.coerce_to_cl_int(
                    v,
                    ret_ty.is_signed_int(),
                    div_to_cl_type(&ret_ty, self.ptr_ty),
                );
                let packed = self.pack_to_u64(coerced, &ret_ty);
                self.builder.ins().return_(&[packed]);
            } else {
                let zero = self.builder.ins().iconst(cl_types::I64, 0);
                self.builder.ins().return_(&[zero]);
            }
            return;
        }
        if self.ret_ty == Type::Void {
            self.builder.ins().return_(&[]);
        } else if let Some(sret) = self.sret_ptr {
            if let Some(src_ptr) = val {
                let sz = aggregate_byte_size(&self.ret_ty, self.struct_layouts, self.typed);
                let flags = MemFlagsData::trusted();
                let words = sz.div_ceil(8).max(1);
                for w in 0..words {
                    let off = (w * 8) as i32;
                    let word = self.builder.ins().load(cl_types::I64, flags, src_ptr, off);
                    self.builder.ins().store(flags, word, sret, off);
                }
            }
            self.builder.ins().return_(&[]);
        } else if let Some(v) = val {
            let ret_ty = self.ret_ty.clone();
            let dst = div_to_cl_type(&ret_ty, self.ptr_ty);
            let coerced = self.coerce_to_cl_int(v, ret_ty.is_signed_int(), dst);
            self.builder.ins().return_(&[coerced]);
        } else {
            let zero = self.default_zero(&self.ret_ty.clone());
            self.builder.ins().return_(&[zero]);
        }
    }

    fn alloc_stack_bytes(&mut self, size: u32) -> ClValue {
        let aligned_size = ((size.max(8) + 7) & !7).max(8);
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            aligned_size,
            3,
        ));
        self.builder.ins().stack_addr(self.ptr_ty, slot, 0)
    }

    /// Emits a read-only `.rdata` anonymous DataObject for a string literal.
    /// Works identically in BOTH Cranelift JIT (`div run`) AND standalone AOT `.exe` (`div build --exe`)!
    fn emit_str_literal_ptr_len(&mut self, raw: &str) -> Result<(ClValue, ClValue), String> {
        let s = unescape_string(raw);
        let len = s.len() as i64;
        let bytes = s.into_bytes().into_boxed_slice();

        let data_id = self
            .module
            .declare_anonymous_data(false, false)
            .map_err(|e| format!("failed to declare string data: {e}"))?;
        let mut desc = DataDescription::new();
        desc.define(bytes);
        self.module
            .define_data(data_id, &desc)
            .map_err(|e| format!("failed to define string data: {e}"))?;

        let gv = self.module.declare_data_in_func(data_id, self.builder.func);
        let ptr_val = self.builder.ins().symbol_value(self.ptr_ty, gv);
        let len_val = self.builder.ins().iconst(self.ptr_ty, len);
        Ok((ptr_val, len_val))
    }

    fn pack_to_u64(&mut self, val: ClValue, ty: &Type) -> ClValue {
        match ty {
            Type::F64 => self
                .builder
                .ins()
                .bitcast(cl_types::I64, MemFlagsData::new(), val),
            Type::Bool | Type::U8 | Type::U16 | Type::U32 => {
                self.coerce_to_cl_int(val, false, cl_types::I64)
            }
            Type::I32 => self.coerce_to_cl_int(val, true, cl_types::I64),
            _ => val,
        }
    }

    fn unpack_from_u64(&mut self, bits: ClValue, ty: &Type) -> ClValue {
        match ty {
            Type::F64 => self
                .builder
                .ins()
                .bitcast(cl_types::F64, MemFlagsData::new(), bits),
            Type::Bool | Type::U8 => self.builder.ins().ireduce(cl_types::I8, bits),
            Type::U16 => self.builder.ins().ireduce(cl_types::I16, bits),
            Type::U32 | Type::I32 => self.builder.ins().ireduce(cl_types::I32, bits),
            _ => bits,
        }
    }
    fn push_scope(&mut self) {
        self.vars.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        self.vars.pop();
    }

    fn define_var(&mut self, name: String, var: Variable, len_var: Option<Variable>, ty: Type) {
        self.define_owned_var(name, var, len_var, ty, false);
    }

    fn define_owned_var(
        &mut self,
        name: String,
        var: Variable,
        len_var: Option<Variable>,
        ty: Type,
        owned: bool,
    ) {
        if let Some(s) = self.vars.last_mut() {
            s.push((
                name,
                LocalVar {
                    var,
                    len_var,
                    ty,
                    owned,
                },
            ));
        }
    }

    fn lookup_var(&self, name: &str) -> Option<LocalVar> {
        for s in self.vars.iter().rev() {
            for (k, v) in s.iter().rev() {
                if k == name {
                    return Some(v.clone());
                }
            }
        }
        None
    }

    /// Nullifies an owned local variable in Cranelift SSA so subsequent scope-exit drops become no-ops.
    /// Gives DIV dynamic zero-overhead drop flags for moves, manual `.free()`, `return`, and `take`!
    fn null_out_owned_var(&mut self, expr: &Expr) {
        if let ExprKind::Ident(name) = &expr.kind {
            if let Some(local) = self.lookup_var(name) {
                if local.owned {
                    let zero = self.builder.ins().iconst(self.ptr_ty, 0);
                    self.builder.def_var(local.var, zero);
                }
            }
        }
    }

    /// Nullifies ownership when an expression's value escapes a block/match-arm/function return.
    /// Also handles moving an owned field out of a local struct (`return user.name`) by zeroing its slot!
    fn null_out_returned_expr(&mut self, expr: &Expr) {
        if matches!(expr.kind, ExprKind::Ident(_)) {
            self.null_out_owned_var(expr);
            return;
        }
        if let ExprKind::Field { target, field } = &expr.kind {
            if let ExprKind::Ident(obj_name) = &target.kind {
                if let Some(obj_local) = self.lookup_var(obj_name) {
                    if obj_local.owned {
                        if let Some(sname) = extract_struct_name(&obj_local.ty) {
                            let fty = self
                                .typed
                                .structs
                                .get(&sname)
                                .and_then(|s| s.field_map.get(&field.name))
                                .cloned();
                            let off = self
                                .struct_layouts
                                .get(&sname)
                                .and_then(|l| l.field_offsets.get(&field.name))
                                .copied();
                            if let (Some(fty), Some(offset)) = (fty, off) {
                                if type_needs_drop(&fty, self.typed) {
                                    let obj_ptr = self.builder.use_var(obj_local.var);
                                    let zero = self.builder.ins().iconst(self.ptr_ty, 0);
                                    self.builder.ins().store(
                                        MemFlagsData::trusted(),
                                        zero,
                                        obj_ptr,
                                        offset,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Emits deterministic RAII cleanup for owned heap handles, `ScopeHandle`, `Task<T>`, `shared<T>`,
    /// `Result<Owned, _>`, AND recursively for heap-owned fields inside user `struct` & `enum`!
    fn emit_drop_val(&mut self, val: ClValue, ty: &Type) -> Result<(), String> {
        match ty {
            Type::OwnedString => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.str_free,
                    self.module,
                    "div_rt_str_free",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::JsonValue => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.json_free,
                    self.module,
                    "div_rt_json_free",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Extern(n) if n == "ScopeHandle" => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.scope_exit,
                    self.module,
                    "div_rt_scope_exit",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Extern(n) if n == "tcp.Listener" => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.tcp_listener_close,
                    self.module,
                    "div_rt_tcp_listener_close",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Extern(n) if n == "tcp.Stream" => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.tcp_stream_close,
                    self.module,
                    "div_rt_tcp_stream_close",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Extern(n) if n == "db.Store" => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.db_close,
                    self.module,
                    "div_rt_db_close",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Extern(n) if n == "db.Redis" => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.redis_close,
                    self.module,
                    "div_rt_redis_close",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Extern(n) if n == "pg.Client" => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.pg_close,
                    self.module,
                    "div_rt_pg_close",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Extern(n) if n == "pg.Rows" => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.pg_rows_free,
                    self.module,
                    "div_rt_pg_rows_free",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Extern(n) if n == "tls.Stream" => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.tls_close,
                    self.module,
                    "div_rt_tls_close",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Generic { name, args } if name == "Task" && args.len() == 1 => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.task_free,
                    self.module,
                    "div_rt_task_free",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Generic { name, args } if name == "shared" && args.len() == 1 => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.shared_drop,
                    self.module,
                    "div_rt_shared_drop",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Generic { name, args } if name == "Vec" && args.len() == 1 => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.vec_free,
                    self.module,
                    "div_rt_vec_free",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Generic { name, args } if name == "HashMap" && args.len() == 2 => {
                let is_str_key = matches!(args[0], Type::Str | Type::OwnedString);
                let id = if is_str_key {
                    LazyRuntimeFns::get_or_decl(
                        &mut self.rt.map_str_free,
                        self.module,
                        "div_rt_map_str_free",
                        &[self.ptr_ty],
                        &[],
                    )?
                } else {
                    LazyRuntimeFns::get_or_decl(
                        &mut self.rt.map_i64_free,
                        self.module,
                        "div_rt_map_i64_free",
                        &[self.ptr_ty],
                        &[],
                    )?
                };
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Generic { name, args } if name == "Table" && args.len() == 1 => {
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.table_free,
                    self.module,
                    "div_rt_table_free",
                    &[self.ptr_ty],
                    &[],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                self.builder.ins().call(cfn, &[val]);
            }
            Type::Generic { name, args } if name == "Result" && args.len() == 2 => {
                let ok_ty = args[0].clone();
                let err_ty = args[1].clone();
                let drop_ok = type_needs_drop(&ok_ty, self.typed);
                let drop_err = type_needs_drop(&err_ty, self.typed);
                if !drop_ok && !drop_err {
                    return Ok(());
                }
                let zero = self.builder.ins().iconst(self.ptr_ty, 0);
                let non_null = self.builder.ins().icmp(IntCC::NotEqual, val, zero);
                let check_bb = self.builder.create_block();
                let done_bb = self.builder.create_block();
                self.builder.ins().brif(non_null, check_bb, &[], done_bb, &[]);

                self.builder.switch_to_block(check_bb);
                self.builder.seal_block(check_bb);
                let flags = MemFlagsData::trusted();
                let tag = self.builder.ins().load(cl_types::I64, flags, val, 0);
                let payload = self.builder.ins().load(self.ptr_ty, flags, val, 8);
                let zero_tag = self.builder.ins().iconst(cl_types::I64, 0);
                let is_ok = self.builder.ins().icmp(IntCC::Equal, tag, zero_tag);

                if drop_ok && drop_err {
                    let ok_bb = self.builder.create_block();
                    let err_bb = self.builder.create_block();
                    self.builder.ins().brif(is_ok, ok_bb, &[], err_bb, &[]);

                    self.builder.switch_to_block(ok_bb);
                    self.builder.seal_block(ok_bb);
                    self.emit_drop_val(payload, &ok_ty)?;
                    self.builder.ins().jump(done_bb, &[]);

                    self.builder.switch_to_block(err_bb);
                    self.builder.seal_block(err_bb);
                    self.emit_drop_val(payload, &err_ty)?;
                    self.builder.ins().jump(done_bb, &[]);
                } else if drop_ok {
                    let ok_bb = self.builder.create_block();
                    self.builder.ins().brif(is_ok, ok_bb, &[], done_bb, &[]);
                    self.builder.switch_to_block(ok_bb);
                    self.builder.seal_block(ok_bb);
                    self.emit_drop_val(payload, &ok_ty)?;
                    self.builder.ins().jump(done_bb, &[]);
                } else {
                    let err_bb = self.builder.create_block();
                    self.builder.ins().brif(is_ok, done_bb, &[], err_bb, &[]);
                    self.builder.switch_to_block(err_bb);
                    self.builder.seal_block(err_bb);
                    self.emit_drop_val(payload, &err_ty)?;
                    self.builder.ins().jump(done_bb, &[]);
                }

                self.builder.switch_to_block(done_bb);
                self.builder.seal_block(done_bb);
            }
            Type::Struct { name, .. } => {
                // Recursive drop glue for heap-owned fields inside user `struct`!
                let drop_fields: Vec<(i32, Type)> = self
                    .typed
                    .structs
                    .get(name)
                    .zip(self.struct_layouts.get(name))
                    .map(|(sinfo, layout)| {
                        sinfo
                            .fields
                            .iter()
                            .rev()
                            .filter(|(_, fty)| type_needs_drop(fty, self.typed))
                            .filter_map(|(fname, fty)| {
                                layout
                                    .field_offsets
                                    .get(fname)
                                    .map(|&off| (off, fty.clone()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if drop_fields.is_empty() {
                    return Ok(());
                }
                let zero = self.builder.ins().iconst(self.ptr_ty, 0);
                let non_null = self.builder.ins().icmp(IntCC::NotEqual, val, zero);
                let drop_bb = self.builder.create_block();
                let done_bb = self.builder.create_block();
                self.builder.ins().brif(non_null, drop_bb, &[], done_bb, &[]);

                self.builder.switch_to_block(drop_bb);
                self.builder.seal_block(drop_bb);
                let flags = MemFlagsData::trusted();
                for (offset, fty) in drop_fields {
                    let fval = self.builder.ins().load(self.ptr_ty, flags, val, offset);
                    self.emit_drop_val(fval, &fty)?;
                }
                self.builder.ins().jump(done_bb, &[]);

                self.builder.switch_to_block(done_bb);
                self.builder.seal_block(done_bb);
            }
            Type::Enum { name } => {
                // Recursive drop glue for heap-owned payloads inside user `enum`!
                let drop_variants: Vec<(i64, Vec<(i32, Type)>)> = self
                    .typed
                    .enums
                    .get(name)
                    .map(|einfo| {
                        einfo
                            .variants
                            .iter()
                            .enumerate()
                            .filter_map(|(v_idx, vinfo)| {
                                let fs: Vec<(i32, Type)> = vinfo
                                    .fields
                                    .iter()
                                    .enumerate()
                                    .rev()
                                    .filter(|(_, fty)| type_needs_drop(fty, self.typed))
                                    .map(|(fi, fty)| (((fi + 1) * 8) as i32, fty.clone()))
                                    .collect();
                                if fs.is_empty() {
                                    None
                                } else {
                                    Some((v_idx as i64, fs))
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if drop_variants.is_empty() {
                    return Ok(());
                }
                let zero = self.builder.ins().iconst(self.ptr_ty, 0);
                let non_null = self.builder.ins().icmp(IntCC::NotEqual, val, zero);
                let check_bb = self.builder.create_block();
                let done_bb = self.builder.create_block();
                self.builder.ins().brif(non_null, check_bb, &[], done_bb, &[]);

                self.builder.switch_to_block(check_bb);
                self.builder.seal_block(check_bb);
                let flags = MemFlagsData::trusted();
                let tag = self.builder.ins().load(cl_types::I64, flags, val, 0);

                for (v_tag, fields) in drop_variants {
                    let v_bb = self.builder.create_block();
                    let next_bb = self.builder.create_block();
                    let c = self.builder.ins().iconst(cl_types::I64, v_tag);
                    let eq = self.builder.ins().icmp(IntCC::Equal, tag, c);
                    self.builder.ins().brif(eq, v_bb, &[], next_bb, &[]);

                    self.builder.switch_to_block(v_bb);
                    self.builder.seal_block(v_bb);
                    for (off, fty) in fields {
                        let fval = self.builder.ins().load(self.ptr_ty, flags, val, off);
                        self.emit_drop_val(fval, &fty)?;
                    }
                    self.builder.ins().jump(done_bb, &[]);

                    self.builder.switch_to_block(next_bb);
                    self.builder.seal_block(next_bb);
                }
                self.builder.ins().jump(done_bb, &[]);

                self.builder.switch_to_block(done_bb);
                self.builder.seal_block(done_bb);
            }
            _ => {}
        }
        Ok(())
    }

    fn emit_drop_scope_at(&mut self, scope_idx: usize) -> Result<(), String> {
        let to_drop: Vec<(Variable, Type)> = self.vars[scope_idx]
            .iter()
            .rev()
            .filter(|(_, v)| v.owned)
            .map(|(_, v)| (v.var, v.ty.clone()))
            .collect();
        for (var, ty) in to_drop {
            let val = self.builder.use_var(var);
            self.emit_drop_val(val, &ty)?;
        }
        Ok(())
    }

    fn emit_drop_top_scope(&mut self) -> Result<(), String> {
        if !self.vars.is_empty() {
            let idx = self.vars.len() - 1;
            self.emit_drop_scope_at(idx)?;
        }
        Ok(())
    }

    fn emit_drop_scopes_above(&mut self, min_depth: usize) -> Result<(), String> {
        for idx in (min_depth..self.vars.len()).rev() {
            self.emit_drop_scope_at(idx)?;
        }
        Ok(())
    }

    fn emit_drop_all_scopes(&mut self) -> Result<(), String> {
        self.emit_drop_scopes_above(0)
    }

    fn expr_type(&self, span: divc_span::Span) -> Type {
        self.typed
            .expr_types
            .get(&span)
            .cloned()
            .unwrap_or(Type::I64)
    }

    fn default_zero(&mut self, ty: &Type) -> ClValue {
        match ty {
            Type::F64 => self.builder.ins().f64const(0.0),
            Type::Bool | Type::U8 => self.builder.ins().iconst(cl_types::I8, 0),
            Type::U16 => self.builder.ins().iconst(cl_types::I16, 0),
            Type::I32 | Type::U32 => self.builder.ins().iconst(cl_types::I32, 0),
            _ => self.builder.ins().iconst(cl_types::I64, 0),
        }
    }

    fn get_arena_head(&mut self) -> Result<ClValue, String> {
        if let Some(v) = self.arena_head_val {
            return Ok(v);
        }
        let id = LazyRuntimeFns::get_or_decl(
            &mut self.rt.arena_head,
            self.module,
            "div_rt_arena_head",
            &[],
            &[self.ptr_ty],
        )?;
        let callee = self.module.declare_func_in_func(id, self.builder.func);
        let call = self.builder.ins().call(callee, &[]);
        let head = self.builder.inst_results(call)[0];
        self.arena_head_val = Some(head);
        Ok(head)
    }

    /// Emits INLINED 4-instruction x86_64 bump-pointer allocation on `ArenaFastHead`!
    fn emit_inlined_arena_alloc(&mut self, size_bytes: u32) -> Result<ClValue, String> {
        let aligned = ((size_bytes.max(8) + 7) & !7) as i64;
        let head = self.get_arena_head()?;
        let flags = MemFlagsData::trusted();

        let cur_ptr = self.builder.ins().load(self.ptr_ty, flags, head, 0);
        let end_ptr = self.builder.ins().load(self.ptr_ty, flags, head, 8);
        let next_ptr = self.builder.ins().iadd_imm_s(cur_ptr, aligned);
        let fits = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, next_ptr, end_ptr);

        let fast_block = self.builder.create_block();
        let slow_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        self.builder.append_block_param(merge_block, self.ptr_ty);

        self.builder
            .ins()
            .brif(fits, fast_block, &[], slow_block, &[]);

        self.builder.switch_to_block(fast_block);
        self.builder.seal_block(fast_block);
        self.builder.ins().store(flags, next_ptr, head, 0);
        self.builder.ins().jump(merge_block, &[cur_ptr.into()]);

        self.builder.switch_to_block(slow_block);
        self.builder.seal_block(slow_block);
        let slow_id = LazyRuntimeFns::get_or_decl(
            &mut self.rt.alloc_slow,
            self.module,
            "div_rt_region_alloc_slow",
            &[self.ptr_ty],
            &[self.ptr_ty],
        )?;
        let slow_callee = self.module.declare_func_in_func(slow_id, self.builder.func);
        let size_val = self.builder.ins().iconst(self.ptr_ty, aligned);
        let call = self.builder.ins().call(slow_callee, &[size_val]);
        let slow_ptr = self.builder.inst_results(call)[0];
        self.builder.ins().jump(merge_block, &[slow_ptr.into()]);

        self.builder.switch_to_block(merge_block);
        self.builder.seal_block(merge_block);
        Ok(self.builder.block_params(merge_block)[0])
    }

    fn compute_slice_elem_addr(
        &mut self,
        slice_ptr: ClValue,
        idx_val: ClValue,
        elem_ty: &Type,
    ) -> ClValue {
        let idx64 = self.coerce_to_cl_int(idx_val, false, self.ptr_ty);
        let size = elem_byte_size(elem_ty);
        let scale = self.builder.ins().iconst(self.ptr_ty, size);
        let byte_offset = self.builder.ins().imul(idx64, scale);
        self.builder.ins().iadd(slice_ptr, byte_offset)
    }

    fn compile_block(&mut self, block: &Block) -> Result<Option<ClValue>, String> {
        self.push_scope();
        for stmt in &block.stmts {
            if self.terminated {
                break;
            }
            self.compile_stmt(stmt)?;
        }
        let result = if !self.terminated {
            if let Some(tail) = &block.tail_expr {
                let res = self.compile_expr(tail)?;
                if !self.terminated {
                    self.null_out_returned_expr(tail);
                }
                res
            } else {
                None
            }
        } else {
            None
        };
        if !self.terminated {
            self.emit_drop_top_scope()?;
        }
        self.pop_scope();
        Ok(result)
    }

    fn compile_stmt(&mut self, stmt: &Stmt) -> Result<(), String> {
        match &stmt.kind {
            StmtKind::Let { pattern, ty, value } => {
                let expr_ty = self.expr_type(value.span);
                let val_ty = annotated_int_type(ty).unwrap_or_else(|| expr_ty.clone());
                let raw_val = self
                    .compile_expr(value)?
                    .unwrap_or_else(|| self.default_zero(&val_ty));
                let val = self.coerce_int(raw_val, &expr_ty, &val_ty);
                if let Pattern::Ident { name, .. } = pattern {
                    if name.name == "_" {
                        if !is_borrowed_expr(value, self.typed) && type_needs_drop(&val_ty, self.typed) {
                            self.emit_drop_val(val, &val_ty)?;
                        } else if matches!(value.kind, ExprKind::Ident(_))
                            && type_needs_drop(&val_ty, self.typed)
                        {
                            self.null_out_owned_var(value);
                            self.emit_drop_val(val, &val_ty)?;
                        }
                    } else {
                        let cl_ty = div_to_cl_type(&val_ty, self.ptr_ty);
                        let var = self.builder.declare_var(cl_ty);
                        self.builder.def_var(var, val);

                        // Preserve fat-pointer `(ptr, len)` for `str` and `Slice<T>`
                        let len_var = if val_ty == Type::Str {
                            let lv = self.builder.declare_var(cl_types::I64);
                            let lval = self
                                .last_str_len
                                .take()
                                .unwrap_or_else(|| self.builder.ins().iconst(cl_types::I64, 0));
                            self.builder.def_var(lv, lval);
                            Some(lv)
                        } else if is_slice_type(&val_ty) {
                            if let ExprKind::Ident(src_name) = &value.kind {
                                self.lookup_var(src_name).and_then(|v| v.len_var)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let is_field_borrow = matches!(
                            value.kind,
                            ExprKind::Field { .. } | ExprKind::Index { .. }
                        ) || is_map_get_call(value, self.typed);
                        let owned = !is_field_borrow && type_needs_drop(&val_ty, self.typed);
                        if owned {
                            self.null_out_owned_var(value);
                        }
                        self.define_owned_var(name.name.clone(), var, len_var, val_ty, owned);
                    }
                } else if type_needs_drop(&val_ty, self.typed) {
                    if matches!(value.kind, ExprKind::Ident(_)) {
                        self.null_out_owned_var(value);
                        self.emit_drop_val(val, &val_ty)?;
                    } else if !is_borrowed_expr(value, self.typed) {
                        self.emit_drop_val(val, &val_ty)?;
                    }
                }
            }
            StmtKind::Assign { target, op, value } => {
                let rhs_ty = self.expr_type(value.span);
                let rhs_raw = self
                    .compile_expr(value)?
                    .ok_or_else(|| "assignment RHS produced no value".to_string())?;
                match &target.kind {
                    ExprKind::Ident(name) => {
                        let local = self
                            .lookup_var(name)
                            .ok_or_else(|| format!("unknown local `{name}` in codegen"))?;
                        let rhs = self.coerce_int(rhs_raw, &rhs_ty, &local.ty);
                        let new_val = if *op == AssignOp::Assign {
                            if local.owned {
                                let is_self_assign =
                                    matches!(&value.kind, ExprKind::Ident(src) if src == name);
                                if !is_self_assign {
                                    self.null_out_owned_var(value);
                                    let old_val = self.builder.use_var(local.var);
                                    self.emit_drop_val(old_val, &local.ty)?;
                                }
                            }
                            rhs
                        } else {
                            let cur = self.builder.use_var(local.var);
                            self.emit_compound_op(*op, cur, rhs, &local.ty)
                        };
                        self.builder.def_var(local.var, new_val);
                        if local.ty == Type::Str {
                            if let Some(lv) = local.len_var {
                                if let Some(new_len) = self.last_str_len.take() {
                                    self.builder.def_var(lv, new_len);
                                }
                            }
                        }
                    }
                    ExprKind::Field {
                        target: obj_expr,
                        field,
                    } => {
                        let obj_ty = self.expr_type(obj_expr.span);
                        let struct_name = extract_struct_name(&obj_ty)
                            .ok_or_else(|| format!("field assign on non-struct `{obj_ty}`"))?;
                        let offset = self.struct_layouts[&struct_name].field_offsets[&field.name];
                        let field_ty =
                            self.typed.structs[&struct_name].field_map[&field.name].clone();
                        let obj_ptr = self
                            .compile_expr(obj_expr)?
                            .ok_or_else(|| "missing struct pointer".to_string())?;
                        let cl_fty = div_to_cl_type(&field_ty, self.ptr_ty);
                        let rhs = self.coerce_int(rhs_raw, &rhs_ty, &field_ty);
                        let flags = MemFlagsData::trusted();
                        let new_val = if *op == AssignOp::Assign {
                            if type_needs_drop(&field_ty, self.typed) {
                                let cur = self.builder.ins().load(cl_fty, flags, obj_ptr, offset);
                                self.emit_drop_val(cur, &field_ty)?;
                                self.null_out_owned_var(value);
                            }
                            rhs
                        } else {
                            let cur = self.builder.ins().load(cl_fty, flags, obj_ptr, offset);
                            self.emit_compound_op(*op, cur, rhs, &field_ty)
                        };
                        self.builder.ins().store(flags, new_val, obj_ptr, offset);
                    }
                    ExprKind::Index {
                        target: container_expr,
                        index: idx_expr,
                    } => {
                        let container_ty = self.expr_type(container_expr.span);
                        let flags = MemFlagsData::trusted();
                        if let Some(elem_ty) = slice_elem_type(&container_ty).cloned() {
                            // Zero-copy in-place mutation into Slice<T> memory buffer!
                            let slice_ptr = self
                                .compile_expr(container_expr)?
                                .ok_or_else(|| "missing slice pointer".to_string())?;
                            let idx_val = self
                                .compile_expr(idx_expr)?
                                .ok_or_else(|| "missing index value".to_string())?;
                            let addr = self.compute_slice_elem_addr(slice_ptr, idx_val, &elem_ty);
                            let cl_ety = div_to_cl_type(&elem_ty, self.ptr_ty);
                            let rhs = self.coerce_int(rhs_raw, &rhs_ty, &elem_ty);
                            let new_val = if *op == AssignOp::Assign {
                                rhs
                            } else {
                                let cur = self.builder.ins().load(cl_ety, flags, addr, 0);
                                self.emit_compound_op(*op, cur, rhs, &elem_ty)
                            };
                            self.builder.ins().store(flags, new_val, addr, 0);
                        } else if let Some(elem_ty) = vec_elem_type(&container_ty).cloned() {
                            // Dynamic Vec<T> indexed assignment (`vec.data` @ offset 16, 8-byte slots)
                            let vec_ptr = self
                                .compile_expr(container_expr)?
                                .ok_or_else(|| "missing Vec pointer".to_string())?;
                            let idx_val = self
                                .compile_expr(idx_expr)?
                                .ok_or_else(|| "missing index value".to_string())?;
                            let idx64 = self.coerce_to_cl_int(idx_val, false, self.ptr_ty);
                            let rhs = self.coerce_int(rhs_raw, &rhs_ty, &elem_ty);
                            if *op == AssignOp::Assign && type_needs_drop(&elem_ty, self.typed) {
                                let packed = self.pack_to_u64(rhs, &elem_ty);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.vec_set,
                                    self.module,
                                    "div_rt_vec_set",
                                    &[self.ptr_ty, cl_types::I64, cl_types::I64],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[vec_ptr, idx64, packed]);
                                self.null_out_owned_var(value);
                            } else {
                                let data_ptr =
                                    self.builder.ins().load(self.ptr_ty, flags, vec_ptr, 16);
                                let scale = self.builder.ins().iconst(self.ptr_ty, 8);
                                let off = self.builder.ins().imul(idx64, scale);
                                let addr = self.builder.ins().iadd(data_ptr, off);
                                let new_val = if *op == AssignOp::Assign {
                                    rhs
                                } else {
                                    let raw =
                                        self.builder.ins().load(cl_types::I64, flags, addr, 0);
                                    let cur = self.unpack_from_u64(raw, &elem_ty);
                                    self.emit_compound_op(*op, cur, rhs, &elem_ty)
                                };
                                let packed = self.pack_to_u64(new_val, &elem_ty);
                                self.builder.ins().store(flags, packed, addr, 0);
                            }
                        } else {
                            return Err(format!(
                                "index assign on unsupported type `{container_ty}`"
                            ));
                        }
                    }
                    _ => return Err("unsupported assignment target in v0.1 codegen".to_string()),
                }
            }
            StmtKind::Return(expr_opt) => {
                let val = match expr_opt {
                    Some(expr) => {
                        let v = self.compile_expr(expr)?;
                        if !self.terminated {
                            self.null_out_returned_expr(expr);
                        }
                        v
                    }
                    None => None,
                };
                if !self.terminated {
                    self.emit_drop_all_scopes()?;
                    self.emit_fn_return(val);
                    self.terminated = true;
                }
            }
            StmtKind::While { cond, body } => {
                let header = self.builder.create_block();
                let body_block = self.builder.create_block();
                let exit_block = self.builder.create_block();

                self.builder.ins().jump(header, &[]);
                self.builder.switch_to_block(header);

                let cond_val = self
                    .compile_expr(cond)?
                    .ok_or_else(|| "while condition missing value".to_string())?;
                self.builder
                    .ins()
                    .brif(cond_val, body_block, &[], exit_block, &[]);

                self.builder.switch_to_block(body_block);
                self.builder.seal_block(body_block);
                let scope_depth = self.vars.len();
                self.loop_stack.push(LoopTargets {
                    continue_block: header,
                    break_block: exit_block,
                    scope_depth,
                });
                self.compile_block(body)?;
                self.loop_stack.pop();

                if !self.terminated {
                    self.builder.ins().jump(header, &[]);
                }
                self.terminated = false;

                self.builder.seal_block(header);
                self.builder.switch_to_block(exit_block);
                self.builder.seal_block(exit_block);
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
                    // Tight native range loop: `for i in start..end`
                    let start_val = self
                        .compile_expr(left)?
                        .ok_or_else(|| "range start missing".to_string())?;
                    let end_val = self
                        .compile_expr(right)?
                        .ok_or_else(|| "range end missing".to_string())?;

                    let idx_var = self.builder.declare_var(cl_types::I64);
                    self.builder.def_var(idx_var, start_val);

                    let header = self.builder.create_block();
                    let body_block = self.builder.create_block();
                    let step_block = self.builder.create_block();
                    let exit_block = self.builder.create_block();

                    self.builder.ins().jump(header, &[]);
                    self.builder.switch_to_block(header);

                    let cur_idx = self.builder.use_var(idx_var);
                    let cmp = self
                        .builder
                        .ins()
                        .icmp(IntCC::SignedLessThan, cur_idx, end_val);
                    self.builder
                        .ins()
                        .brif(cmp, body_block, &[], exit_block, &[]);

                    self.builder.switch_to_block(body_block);
                    self.builder.seal_block(body_block);

                    self.push_scope();
                    self.define_var(binding.name.clone(), idx_var, None, Type::I64);
                    let scope_depth = self.vars.len();
                    self.loop_stack.push(LoopTargets {
                        continue_block: step_block,
                        break_block: exit_block,
                        scope_depth,
                    });
                    self.compile_block(body)?;
                    self.loop_stack.pop();
                    self.pop_scope();

                    if !self.terminated {
                        self.builder.ins().jump(step_block, &[]);
                    }
                    self.terminated = false;

                    self.builder.switch_to_block(step_block);
                    self.builder.seal_block(step_block);
                    let prev = self.builder.use_var(idx_var);
                    let next = self.builder.ins().iadd_imm_s(prev, 1);
                    self.builder.def_var(idx_var, next);
                    self.builder.ins().jump(header, &[]);

                    self.builder.seal_block(header);
                    self.builder.switch_to_block(exit_block);
                    self.builder.seal_block(exit_block);
                } else if let Some(elem_ty) = slice_elem_type(&iter_ty).cloned() {
                    // Tight ZERO-COPY native Slice<T> loop: `for p in prices { ... }`!
                    let ExprKind::Ident(slice_name) = &iter.kind else {
                        return Err("slice iteration requires a slice variable".to_string());
                    };
                    let slice_var = self
                        .lookup_var(slice_name)
                        .ok_or_else(|| format!("unknown slice `{slice_name}`"))?;
                    let len_var = slice_var
                        .len_var
                        .ok_or_else(|| format!("slice `{slice_name}` missing length register"))?;

                    let slice_ptr = self.builder.use_var(slice_var.var);
                    let slice_len = self.builder.use_var(len_var);
                    let cl_ety = div_to_cl_type(&elem_ty, self.ptr_ty);

                    let idx_var = self.builder.declare_var(cl_types::I64);
                    let zero = self.builder.ins().iconst(cl_types::I64, 0);
                    self.builder.def_var(idx_var, zero);

                    let item_var = self.builder.declare_var(cl_ety);

                    let header = self.builder.create_block();
                    let body_block = self.builder.create_block();
                    let step_block = self.builder.create_block();
                    let exit_block = self.builder.create_block();

                    self.builder.ins().jump(header, &[]);
                    self.builder.switch_to_block(header);

                    let cur_idx = self.builder.use_var(idx_var);
                    let cmp = self
                        .builder
                        .ins()
                        .icmp(IntCC::SignedLessThan, cur_idx, slice_len);
                    self.builder
                        .ins()
                        .brif(cmp, body_block, &[], exit_block, &[]);

                    self.builder.switch_to_block(body_block);
                    self.builder.seal_block(body_block);

                    let addr = self.compute_slice_elem_addr(slice_ptr, cur_idx, &elem_ty);
                    let loaded = self
                        .builder
                        .ins()
                        .load(cl_ety, MemFlagsData::trusted(), addr, 0);
                    self.builder.def_var(item_var, loaded);

                    self.push_scope();
                    self.define_var(binding.name.clone(), item_var, None, elem_ty);
                    let scope_depth = self.vars.len();
                    self.loop_stack.push(LoopTargets {
                        continue_block: step_block,
                        break_block: exit_block,
                        scope_depth,
                    });
                    self.compile_block(body)?;
                    self.loop_stack.pop();
                    self.pop_scope();

                    if !self.terminated {
                        self.builder.ins().jump(step_block, &[]);
                    }
                    self.terminated = false;

                    self.builder.switch_to_block(step_block);
                    self.builder.seal_block(step_block);
                    let prev = self.builder.use_var(idx_var);
                    let next = self.builder.ins().iadd_imm_s(prev, 1);
                    self.builder.def_var(idx_var, next);
                    self.builder.ins().jump(header, &[]);

                    self.builder.seal_block(header);
                    self.builder.switch_to_block(exit_block);
                    self.builder.seal_block(exit_block);
                } else if let Some(elem_ty) = vec_elem_type(&iter_ty).cloned() {
                    // Tight native `Vec<T>` loop: hoists `vec.len` (@0) & `vec.data` (@16) before loop!
                    let vec_ptr = self
                        .compile_expr(iter)?
                        .ok_or_else(|| "missing Vec pointer".to_string())?;
                    let temp_iter = !is_borrowed_expr(iter, self.typed);
                    self.push_scope();
                    if temp_iter {
                        let ivar = self.builder.declare_var(self.ptr_ty);
                        self.builder.def_var(ivar, vec_ptr);
                        self.define_owned_var(
                            "__div_for_vec_iter".to_string(),
                            ivar,
                            None,
                            iter_ty.clone(),
                            true,
                        );
                    }
                    let flags = MemFlagsData::trusted();
                    let vec_len = self.builder.ins().load(cl_types::I64, flags, vec_ptr, 0);
                    let data_ptr = self.builder.ins().load(self.ptr_ty, flags, vec_ptr, 16);
                    let cl_ety = div_to_cl_type(&elem_ty, self.ptr_ty);

                    let idx_var = self.builder.declare_var(cl_types::I64);
                    let zero = self.builder.ins().iconst(cl_types::I64, 0);
                    self.builder.def_var(idx_var, zero);
                    let item_var = self.builder.declare_var(cl_ety);

                    let header = self.builder.create_block();
                    let body_block = self.builder.create_block();
                    let step_block = self.builder.create_block();
                    let exit_block = self.builder.create_block();

                    self.builder.ins().jump(header, &[]);
                    self.builder.switch_to_block(header);

                    let cur_idx = self.builder.use_var(idx_var);
                    let cmp = self
                        .builder
                        .ins()
                        .icmp(IntCC::SignedLessThan, cur_idx, vec_len);
                    self.builder
                        .ins()
                        .brif(cmp, body_block, &[], exit_block, &[]);

                    self.builder.switch_to_block(body_block);
                    self.builder.seal_block(body_block);

                    let scale = self.builder.ins().iconst(self.ptr_ty, 8);
                    let off = self.builder.ins().imul(cur_idx, scale);
                    let addr = self.builder.ins().iadd(data_ptr, off);
                    let raw = self.builder.ins().load(cl_types::I64, flags, addr, 0);
                    let unpacked = self.unpack_from_u64(raw, &elem_ty);
                    self.builder.def_var(item_var, unpacked);

                    self.push_scope();
                    self.define_var(binding.name.clone(), item_var, None, elem_ty);
                    let scope_depth = self.vars.len();
                    self.loop_stack.push(LoopTargets {
                        continue_block: step_block,
                        break_block: exit_block,
                        scope_depth,
                    });
                    self.compile_block(body)?;
                    self.loop_stack.pop();
                    self.pop_scope();

                    if !self.terminated {
                        self.builder.ins().jump(step_block, &[]);
                    }
                    self.terminated = false;

                    self.builder.switch_to_block(step_block);
                    self.builder.seal_block(step_block);
                    let prev = self.builder.use_var(idx_var);
                    let next = self.builder.ins().iadd_imm_s(prev, 1);
                    self.builder.def_var(idx_var, next);
                    self.builder.ins().jump(header, &[]);

                    self.builder.seal_block(header);
                    self.builder.switch_to_block(exit_block);
                    self.builder.seal_block(exit_block);
                    if temp_iter {
                        self.emit_drop_top_scope()?;
                    }
                    self.pop_scope();
                } else if let Some(struct_name) = table_struct_name(&iter_ty) {
                    // FIRST-CLASS DATA-ORIENTED SoA LOOP: `for acc in accounts { ... }`!
                    // Hoists column pointers OUTSIDE the loop so CPU only touches accessed columns!
                    let table_ptr = self
                        .compile_expr(iter)?
                        .ok_or_else(|| "missing Table pointer".to_string())?;
                    let temp_iter = !is_borrowed_expr(iter, self.typed);
                    self.push_scope();
                    if temp_iter {
                        let ivar = self.builder.declare_var(self.ptr_ty);
                        self.builder.def_var(ivar, table_ptr);
                        self.define_owned_var(
                            "__div_for_table_iter".to_string(),
                            ivar,
                            None,
                            iter_ty.clone(),
                            true,
                        );
                    }
                    let flags = MemFlagsData::trusted();

                    // Load `table.len` (offset 0) & `table.cols` (offset 24) ONCE before loop
                    let table_len = self.builder.ins().load(cl_types::I64, flags, table_ptr, 0);
                    let cols_ptr = self.builder.ins().load(self.ptr_ty, flags, table_ptr, 24);

                    // Hoist every column buffer pointer into SSA registers (Cranelift DCE drops unused ones!)
                    let sinfo = self
                        .typed
                        .structs
                        .get(&struct_name)
                        .ok_or_else(|| format!("unknown SoA struct `{struct_name}`"))?;
                    let mut col_ptrs = HashMap::with_capacity(sinfo.fields.len());
                    for (col_idx, (fname, _)) in sinfo.fields.iter().enumerate() {
                        let col_ptr = self.builder.ins().load(
                            self.ptr_ty,
                            flags,
                            cols_ptr,
                            (col_idx as i32) * 8,
                        );
                        col_ptrs.insert(fname.clone(), col_ptr);
                    }

                    let idx_var = self.builder.declare_var(cl_types::I64);
                    let zero = self.builder.ins().iconst(cl_types::I64, 0);
                    self.builder.def_var(idx_var, zero);

                    let header = self.builder.create_block();
                    let body_block = self.builder.create_block();
                    let step_block = self.builder.create_block();
                    let exit_block = self.builder.create_block();

                    self.builder.ins().jump(header, &[]);
                    self.builder.switch_to_block(header);

                    let cur_idx = self.builder.use_var(idx_var);
                    let cmp = self
                        .builder
                        .ins()
                        .icmp(IntCC::SignedLessThan, cur_idx, table_len);
                    self.builder
                        .ins()
                        .brif(cmp, body_block, &[], exit_block, &[]);

                    self.builder.switch_to_block(body_block);
                    self.builder.seal_block(body_block);

                    let prev_cursor = self.soa_cursors.insert(
                        binding.name.clone(),
                        SoaRowCursor {
                            struct_name,
                            idx_var,
                            col_ptrs,
                        },
                    );
                    let scope_depth = self.vars.len();
                    self.loop_stack.push(LoopTargets {
                        continue_block: step_block,
                        break_block: exit_block,
                        scope_depth,
                    });
                    self.compile_block(body)?;
                    self.loop_stack.pop();
                    if let Some(old) = prev_cursor {
                        self.soa_cursors.insert(binding.name.clone(), old);
                    } else {
                        self.soa_cursors.remove(&binding.name);
                    }

                    if !self.terminated {
                        self.builder.ins().jump(step_block, &[]);
                    }
                    self.terminated = false;

                    self.builder.switch_to_block(step_block);
                    self.builder.seal_block(step_block);
                    let prev = self.builder.use_var(idx_var);
                    let next = self.builder.ins().iadd_imm_s(prev, 1);
                    self.builder.def_var(idx_var, next);
                    self.builder.ins().jump(header, &[]);

                    self.builder.seal_block(header);
                    self.builder.switch_to_block(exit_block);
                    self.builder.seal_block(exit_block);
                    if temp_iter {
                        self.emit_drop_top_scope()?;
                    }
                    self.pop_scope();
                } else {
                    return Err(format!(
                        "unsupported `for` iterator type `{iter_ty}` in v0.1 codegen"
                    ));
                }
            }
            StmtKind::Break => {
                let target = *self
                    .loop_stack
                    .last()
                    .ok_or_else(|| "break outside loop".to_string())?;
                self.emit_drop_scopes_above(target.scope_depth)?;
                self.builder.ins().jump(target.break_block, &[]);
                self.terminated = true;
            }
            StmtKind::Continue => {
                let target = *self
                    .loop_stack
                    .last()
                    .ok_or_else(|| "continue outside loop".to_string())?;
                self.emit_drop_scopes_above(target.scope_depth)?;
                self.builder.ins().jump(target.continue_block, &[]);
                self.terminated = true;
            }
            StmtKind::Expr(e) => {
                let ty = self.expr_type(e.span);
                let val = self.compile_expr(e)?;
                if !self.terminated && !is_borrowed_expr(e, self.typed) && type_needs_drop(&ty, self.typed) {
                    if let Some(v) = val {
                        self.emit_drop_val(v, &ty)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_compound_op(
        &mut self,
        op: AssignOp,
        lhs: ClValue,
        rhs: ClValue,
        ty: &Type,
    ) -> ClValue {
        if *ty == Type::F64 {
            match op {
                AssignOp::AddAssign => self.builder.ins().fadd(lhs, rhs),
                AssignOp::SubAssign => self.builder.ins().fsub(lhs, rhs),
                AssignOp::MulAssign => self.builder.ins().fmul(lhs, rhs),
                AssignOp::DivAssign => self.builder.ins().fdiv(lhs, rhs),
                AssignOp::Assign => rhs,
            }
        } else {
            match op {
                AssignOp::AddAssign => self.builder.ins().iadd(lhs, rhs),
                AssignOp::SubAssign => self.builder.ins().isub(lhs, rhs),
                AssignOp::MulAssign => self.builder.ins().imul(lhs, rhs),
                AssignOp::DivAssign => {
                    if ty.is_unsigned_int() {
                        self.builder.ins().udiv(lhs, rhs)
                    } else {
                        self.builder.ins().sdiv(lhs, rhs)
                    }
                }
                AssignOp::Assign => rhs,
            }
        }
    }

    fn compile_expr(&mut self, expr: &Expr) -> Result<Option<ClValue>, String> {
        match &expr.kind {
            ExprKind::Int(raw) => {
                let v = parse_int_literal(raw)?;
                Ok(Some(self.builder.ins().iconst(cl_types::I64, v)))
            }
            ExprKind::Float(raw) => {
                let clean = raw.replace('_', "");
                let v: f64 = clean
                    .parse()
                    .map_err(|e| format!("invalid float literal `{raw}`: {e}"))?;
                Ok(Some(self.builder.ins().f64const(v)))
            }
            ExprKind::Bool(b) => Ok(Some(
                self.builder
                    .ins()
                    .iconst(cl_types::I8, if *b { 1 } else { 0 }),
            )),
            ExprKind::String(raw) => {
                let (ptr_val, len_val) = self.emit_str_literal_ptr_len(raw)?;
                self.last_str_len = Some(len_val);
                Ok(Some(ptr_val))
            }
            ExprKind::Ident(name) => {
                if let Some(local) = self.lookup_var(name) {
                    if local.ty == Type::Str {
                        self.last_str_len = local.len_var.map(|lv| self.builder.use_var(lv));
                    }
                    Ok(Some(self.builder.use_var(local.var)))
                } else if let Some(&func_id) = self.fn_ids.get(name) {
                    // First-class native function pointer!
                    let fref = self.module.declare_func_in_func(func_id, self.builder.func);
                    Ok(Some(self.builder.ins().func_addr(self.ptr_ty, fref)))
                } else {
                    Err(format!("unknown variable `{name}` in codegen"))
                }
            }
            ExprKind::Unary { op, expr: inner } => {
                let ty = self.expr_type(inner.span);
                let v = self
                    .compile_expr(inner)?
                    .ok_or_else(|| "unary operand missing".to_string())?;
                let res = match op {
                    UnaryOp::Neg => {
                        if ty == Type::F64 {
                            self.builder.ins().fneg(v)
                        } else {
                            self.builder.ins().ineg(v)
                        }
                    }
                    UnaryOp::Not => self.builder.ins().bxor_imm_s(v, 1),
                };
                Ok(Some(res))
            }
            ExprKind::Binary { left, op, right } => {
                if matches!(op, BinaryOp::And | BinaryOp::Or) {
                    return self.compile_short_circuit(*op, left, right).map(Some);
                }
                let lty = self.expr_type(left.span);
                let rty = self.expr_type(right.span);
                let lv_raw = self
                    .compile_expr(left)?
                    .ok_or_else(|| "binary LHS missing".to_string())?;
                let rv_raw = self
                    .compile_expr(right)?
                    .ok_or_else(|| "binary RHS missing".to_string())?;
                let res = if lty == Type::F64 {
                    match op {
                        BinaryOp::Add => self.builder.ins().fadd(lv_raw, rv_raw),
                        BinaryOp::Sub => self.builder.ins().fsub(lv_raw, rv_raw),
                        BinaryOp::Mul => self.builder.ins().fmul(lv_raw, rv_raw),
                        BinaryOp::Div => self.builder.ins().fdiv(lv_raw, rv_raw),
                        BinaryOp::Eq => self.builder.ins().fcmp(FloatCC::Equal, lv_raw, rv_raw),
                        BinaryOp::Neq => self.builder.ins().fcmp(FloatCC::NotEqual, lv_raw, rv_raw),
                        BinaryOp::Lt => self.builder.ins().fcmp(FloatCC::LessThan, lv_raw, rv_raw),
                        BinaryOp::Lte => {
                            self.builder
                                .ins()
                                .fcmp(FloatCC::LessThanOrEqual, lv_raw, rv_raw)
                        }
                        BinaryOp::Gt => {
                            self.builder.ins().fcmp(FloatCC::GreaterThan, lv_raw, rv_raw)
                        }
                        BinaryOp::Gte => {
                            self.builder
                                .ins()
                                .fcmp(FloatCC::GreaterThanOrEqual, lv_raw, rv_raw)
                        }
                        _ => return Err(format!("unsupported f64 binary op `{op:?}`")),
                    }
                } else {
                    let is_cmp = matches!(
                        op,
                        BinaryOp::Eq
                            | BinaryOp::Neq
                            | BinaryOp::Lt
                            | BinaryOp::Lte
                            | BinaryOp::Gt
                            | BinaryOp::Gte
                    );
                    let lcl = self.builder.func.dfg.value_type(lv_raw);
                    let rcl = self.builder.func.dfg.value_type(rv_raw);
                    let (lv, rv, is_unsigned) = if is_cmp {
                        let cmp_cl = if lcl.bits() >= rcl.bits() { lcl } else { rcl };
                        let l = self.coerce_to_cl_int(lv_raw, lty.is_signed_int(), cmp_cl);
                        let r = self.coerce_to_cl_int(rv_raw, rty.is_signed_int(), cmp_cl);
                        let uns = lty.is_unsigned_int() && !rty.is_signed_int()
                            || (lty.is_unsigned_int() && rty == Type::I64 && cmp_cl == cl_types::I64 && matches!(right.kind, ExprKind::Int(_)));
                        (l, r, uns)
                    } else {
                        let res_ty = self.expr_type(expr.span);
                        let dst_cl = div_to_cl_type(&res_ty, self.ptr_ty);
                        let l = self.coerce_to_cl_int(lv_raw, lty.is_signed_int(), dst_cl);
                        let r = self.coerce_to_cl_int(rv_raw, rty.is_signed_int(), dst_cl);
                        (l, r, res_ty.is_unsigned_int())
                    };
                    match op {
                        BinaryOp::Add => self.builder.ins().iadd(lv, rv),
                        BinaryOp::Sub => self.builder.ins().isub(lv, rv),
                        BinaryOp::Mul => self.builder.ins().imul(lv, rv),
                        BinaryOp::Div => {
                            if is_unsigned {
                                self.builder.ins().udiv(lv, rv)
                            } else {
                                self.builder.ins().sdiv(lv, rv)
                            }
                        }
                        BinaryOp::Rem => {
                            if is_unsigned {
                                self.builder.ins().urem(lv, rv)
                            } else {
                                self.builder.ins().srem(lv, rv)
                            }
                        }
                        BinaryOp::Eq => self.builder.ins().icmp(IntCC::Equal, lv, rv),
                        BinaryOp::Neq => self.builder.ins().icmp(IntCC::NotEqual, lv, rv),
                        BinaryOp::Lt => self.builder.ins().icmp(
                            if is_unsigned {
                                IntCC::UnsignedLessThan
                            } else {
                                IntCC::SignedLessThan
                            },
                            lv,
                            rv,
                        ),
                        BinaryOp::Lte => self.builder.ins().icmp(
                            if is_unsigned {
                                IntCC::UnsignedLessThanOrEqual
                            } else {
                                IntCC::SignedLessThanOrEqual
                            },
                            lv,
                            rv,
                        ),
                        BinaryOp::Gt => self.builder.ins().icmp(
                            if is_unsigned {
                                IntCC::UnsignedGreaterThan
                            } else {
                                IntCC::SignedGreaterThan
                            },
                            lv,
                            rv,
                        ),
                        BinaryOp::Gte => self.builder.ins().icmp(
                            if is_unsigned {
                                IntCC::UnsignedGreaterThanOrEqual
                            } else {
                                IntCC::SignedGreaterThanOrEqual
                            },
                            lv,
                            rv,
                        ),
                        _ => return Err(format!("unsupported int binary op `{op:?}`")),
                    }
                };
                Ok(Some(res))
            }
            ExprKind::Try(inner) => {
                // Native zero-overhead `?` operator on `Result<T, E>`!
                // Result layout: `[offset 0: tag (0=Ok, 1=Err), offset 8: payload]`
                let res_ptr = self
                    .compile_expr(inner)?
                    .ok_or_else(|| "`?` operand missing Result pointer".to_string())?;
                // Ownership of either the Ok or Err payload transfers out of `inner`!
                self.null_out_owned_var(inner);
                let ok_ty = self.expr_type(expr.span);
                let flags = MemFlagsData::trusted();
                let tag = self.builder.ins().load(cl_types::I64, flags, res_ptr, 0);
                let zero = self.builder.ins().iconst(cl_types::I64, 0);
                let is_ok = self.builder.ins().icmp(IntCC::Equal, tag, zero);

                let ok_bb = self.builder.create_block();
                let err_bb = self.builder.create_block();
                self.builder.ins().brif(is_ok, ok_bb, &[], err_bb, &[]);

                // Error path: propagate Err payload into caller's sret, drop all active scopes, and return!
                self.builder.switch_to_block(err_bb);
                self.builder.seal_block(err_bb);
                if let Some(sret) = self.sret_ptr {
                    let err_tag = self.builder.ins().iconst(cl_types::I64, 1);
                    let err_val = self.builder.ins().load(cl_types::I64, flags, res_ptr, 8);
                    self.builder.ins().store(flags, err_tag, sret, 0);
                    self.builder.ins().store(flags, err_val, sret, 8);
                }
                self.emit_drop_all_scopes()?;
                if self.thunk_return_mode {
                    let ret_v = self
                        .sret_ptr
                        .unwrap_or_else(|| self.builder.ins().iconst(cl_types::I64, 0));
                    self.builder.ins().return_(&[ret_v]);
                } else {
                    self.builder.ins().return_(&[]);
                }

                // Happy path: unwrap Ok value into register!
                self.builder.switch_to_block(ok_bb);
                self.builder.seal_block(ok_bb);
                if ok_ty == Type::Void {
                    Ok(None)
                } else {
                    let cl_ok = div_to_cl_type(&ok_ty, self.ptr_ty);
                    let ok_val = self.builder.ins().load(cl_ok, flags, res_ptr, 8);
                    Ok(Some(ok_val))
                }
            }
            ExprKind::StructLit { path, fields, .. } => {
                let name = path
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                let layout = self
                    .struct_layouts
                    .get(&name)
                    .ok_or_else(|| format!("missing struct layout `{name}`"))?
                    .clone();
                let slot_size = ((layout.size.max(8) + 7) & !7).max(8);
                let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    slot_size,
                    3,
                ));
                let ptr = self.builder.ins().stack_addr(self.ptr_ty, slot, 0);
                self.init_struct_fields(ptr, &layout, fields)?;
                Ok(Some(ptr))
            }
            ExprKind::Region { body, .. } => {
                let head = self.get_arena_head()?;
                let flags = MemFlagsData::trusted();
                let saved_ptr = self.builder.ins().load(self.ptr_ty, flags, head, 0);
                let saved_chunk = self.builder.ins().load(self.ptr_ty, flags, head, 16);

                let result = self.compile_block(body)?;

                if !self.terminated {
                    let cur_chunk = self.builder.ins().load(self.ptr_ty, flags, head, 16);
                    let same_chunk = self.builder.ins().icmp(IntCC::Equal, cur_chunk, saved_chunk);

                    let fast_exit = self.builder.create_block();
                    let slow_exit = self.builder.create_block();
                    let done_exit = self.builder.create_block();

                    self.builder
                        .ins()
                        .brif(same_chunk, fast_exit, &[], slow_exit, &[]);

                    self.builder.switch_to_block(fast_exit);
                    self.builder.seal_block(fast_exit);
                    self.builder.ins().store(flags, saved_ptr, head, 0);
                    self.builder.ins().jump(done_exit, &[]);

                    self.builder.switch_to_block(slow_exit);
                    self.builder.seal_block(slow_exit);
                    let slow_id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.exit_slow,
                        self.module,
                        "div_rt_region_exit_slow",
                        &[self.ptr_ty, self.ptr_ty],
                        &[],
                    )?;
                    let slow_fn = self.module.declare_func_in_func(slow_id, self.builder.func);
                    self.builder
                        .ins()
                        .call(slow_fn, &[saved_ptr, saved_chunk]);
                    self.builder.ins().jump(done_exit, &[]);

                    self.builder.switch_to_block(done_exit);
                    self.builder.seal_block(done_exit);
                }
                Ok(result)
            }
            ExprKind::RegionAlloc { expr: inner, .. } => {
                let ExprKind::StructLit { path, fields, .. } = &inner.kind else {
                    return self.compile_expr(inner);
                };
                let name = path
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                let layout = self
                    .struct_layouts
                    .get(&name)
                    .ok_or_else(|| format!("missing struct layout `{name}`"))?
                    .clone();
                let ptr = self.emit_inlined_arena_alloc(layout.size)?;
                self.init_struct_fields(ptr, &layout, fields)?;
                Ok(Some(ptr))
            }
            ExprKind::Field { target, field } => {
                // Unit enum variant constructor: `Shape.Point` -> stack slot `[tag]`
                if let ExprKind::Ident(ename) = &target.kind {
                    if let Some(einfo) = self.typed.enums.get(ename) {
                        let tag = einfo.variant_map[&field.name] as i64;
                        let sz = enum_byte_size(self.typed, ename);
                        let slot_ptr = self.alloc_stack_bytes(sz);
                        let tag_val = self.builder.ins().iconst(cl_types::I64, tag);
                        self.builder
                            .ins()
                            .store(MemFlagsData::trusted(), tag_val, slot_ptr, 0);
                        return Ok(Some(slot_ptr));
                    }
                }

                // Fast path 1: SoA row cursor field access (`acc.balance`) -> direct hoisted column load!
                if let ExprKind::Ident(cursor_name) = &target.kind {
                    if let Some(cursor) = self.soa_cursors.get(cursor_name).cloned() {
                        let col_ptr = cursor.col_ptrs[&field.name];
                        let field_ty =
                            self.typed.structs[&cursor.struct_name].field_map[&field.name].clone();
                        let cl_fty = div_to_cl_type(&field_ty, self.ptr_ty);
                        let idx_val = self.builder.use_var(cursor.idx_var);
                        let scale = self.builder.ins().iconst(self.ptr_ty, 8);
                        let offset = self.builder.ins().imul(idx_val, scale);
                        let addr = self.builder.ins().iadd(col_ptr, offset);
                        let val =
                            self.builder
                                .ins()
                                .load(cl_fty, MemFlagsData::trusted(), addr, 0);
                        return Ok(Some(val));
                    }
                }

                let target_ty = self.expr_type(target.span);
                // Fast path 2: `slice.len` / `str.len` -> 1-register read!
                if (is_slice_type(&target_ty) || target_ty == Type::Str) && field.name == "len" {
                    if let ExprKind::Ident(sname) = &target.kind {
                        if let Some(lv) = self.lookup_var(sname).and_then(|v| v.len_var) {
                            return Ok(Some(self.builder.use_var(lv)));
                        }
                    }
                    return Err("cannot read `.len` on non-variable slice/str expression".to_string());
                }

                // Fast path 3: `table.len`, `string.len`, `vec.len` -> load [ptr + 0]
                if (is_table_type(&target_ty)
                    || target_ty == Type::OwnedString
                    || vec_elem_type(&target_ty).is_some())
                    && field.name == "len"
                {
                    let ptr = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing collection pointer".to_string())?;
                    let len_val = self
                        .builder
                        .ins()
                        .load(cl_types::I64, MemFlagsData::trusted(), ptr, 0);
                    if !is_borrowed_expr(target, self.typed) {
                        self.emit_drop_val(ptr, &target_ty)?;
                    }
                    return Ok(Some(len_val));
                }

                // Fast path 4: `map.len` -> `div_rt_map_*_len(map)`
                if let Some((kty, _)) = hashmap_kv_types(&target_ty) {
                    if field.name == "len" {
                        let mptr = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing HashMap pointer".to_string())?;
                        let is_str_key = matches!(kty, Type::Str | Type::OwnedString);
                        let id = if is_str_key {
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_str_len,
                                self.module,
                                "div_rt_map_str_len",
                                &[self.ptr_ty],
                                &[cl_types::I64],
                            )?
                        } else {
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_i64_len,
                                self.module,
                                "div_rt_map_i64_len",
                                &[self.ptr_ty],
                                &[cl_types::I64],
                            )?
                        };
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[mptr]);
                        let len_val = self.builder.inst_results(call)[0];
                        if !is_borrowed_expr(target, self.typed) {
                            self.emit_drop_val(mptr, &target_ty)?;
                        }
                        return Ok(Some(len_val));
                    }
                }

                // Fast path 4b: `json_val.len` -> `div_rt_json_len(val)`
                if target_ty == Type::JsonValue && field.name == "len" {
                    let jptr = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing json.Value pointer".to_string())?;
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.json_len,
                        self.module,
                        "div_rt_json_len",
                        &[self.ptr_ty],
                        &[cl_types::I64],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[jptr]);
                    let len_val = self.builder.inst_results(call)[0];
                    if !is_borrowed_expr(target, self.typed) {
                        self.emit_drop_val(jptr, &Type::JsonValue)?;
                    }
                    return Ok(Some(len_val));
                }

                let struct_name = extract_struct_name(&target_ty)
                    .ok_or_else(|| format!("field read on non-struct `{target_ty}`"))?;
                let offset = self.struct_layouts[&struct_name].field_offsets[&field.name];
                let field_ty = self.typed.structs[&struct_name].field_map[&field.name].clone();
                let obj_ptr = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing struct pointer".to_string())?;
                let cl_fty = div_to_cl_type(&field_ty, self.ptr_ty);
                let val = self
                    .builder
                    .ins()
                    .load(cl_fty, MemFlagsData::trusted(), obj_ptr, offset);
                Ok(Some(val))
            }
            ExprKind::Index { target, index } => {
                let target_ty = self.expr_type(target.span);
                let flags = MemFlagsData::trusted();
                if let Some(elem_ty) = slice_elem_type(&target_ty).cloned() {
                    let slice_ptr = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing slice pointer".to_string())?;
                    let idx_val = self
                        .compile_expr(index)?
                        .ok_or_else(|| "missing index value".to_string())?;
                    let addr = self.compute_slice_elem_addr(slice_ptr, idx_val, &elem_ty);
                    let cl_ety = div_to_cl_type(&elem_ty, self.ptr_ty);
                    let val = self.builder.ins().load(cl_ety, flags, addr, 0);
                    Ok(Some(val))
                } else if let Some(elem_ty) = vec_elem_type(&target_ty).cloned() {
                    let vec_ptr = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing Vec pointer".to_string())?;
                    let data_ptr = self.builder.ins().load(self.ptr_ty, flags, vec_ptr, 16);
                    let idx_val = self
                        .compile_expr(index)?
                        .ok_or_else(|| "missing index value".to_string())?;
                    let idx64 = self.coerce_to_cl_int(idx_val, false, self.ptr_ty);
                    let scale = self.builder.ins().iconst(self.ptr_ty, 8);
                    let off = self.builder.ins().imul(idx64, scale);
                    let addr = self.builder.ins().iadd(data_ptr, off);
                    let raw = self.builder.ins().load(cl_types::I64, flags, addr, 0);
                    Ok(Some(self.unpack_from_u64(raw, &elem_ty)))
                } else {
                    Err(format!("indexing unsupported type `{target_ty}`"))
                }
            }
            ExprKind::Call { callee, args, .. } => self.compile_call(callee, args, expr.span),
            ExprKind::If {
                cond,
                then_block,
                else_branch,
            } => {
                let res_ty = self.expr_type(expr.span);
                let has_val = res_ty != Type::Void && res_ty != Type::Never && else_branch.is_some();
                let is_str_val = has_val && res_ty == Type::Str;
                let cond_val = self
                    .compile_expr(cond)?
                    .ok_or_else(|| "if condition missing".to_string())?;

                let then_bb = self.builder.create_block();
                let else_bb = self.builder.create_block();
                let merge_bb = self.builder.create_block();
                if has_val {
                    self.builder
                        .append_block_param(merge_bb, div_to_cl_type(&res_ty, self.ptr_ty));
                    if is_str_val {
                        self.builder.append_block_param(merge_bb, cl_types::I64);
                    }
                }

                self.builder
                    .ins()
                    .brif(cond_val, then_bb, &[], else_bb, &[]);

                self.builder.switch_to_block(then_bb);
                self.builder.seal_block(then_bb);
                let then_val = self.compile_block(then_block)?;
                let then_terminated = self.terminated;
                if !then_terminated {
                    if has_val {
                        let v_raw = then_val.unwrap_or_else(|| self.default_zero(&res_ty));
                        let v = self.coerce_to_cl_int(
                            v_raw,
                            res_ty.is_signed_int(),
                            div_to_cl_type(&res_ty, self.ptr_ty),
                        );
                        if is_str_val {
                            let l = self
                                .last_str_len
                                .take()
                                .unwrap_or_else(|| self.builder.ins().iconst(cl_types::I64, 0));
                            self.builder.ins().jump(merge_bb, &[v.into(), l.into()]);
                        } else {
                            self.builder.ins().jump(merge_bb, &[v.into()]);
                        }
                    } else {
                        self.builder.ins().jump(merge_bb, &[]);
                    }
                }

                self.terminated = false;
                self.builder.switch_to_block(else_bb);
                self.builder.seal_block(else_bb);
                let else_val = if let Some(el) = else_branch {
                    self.compile_expr(el)?
                } else {
                    None
                };
                let else_terminated = self.terminated;
                if !else_terminated {
                    if has_val {
                        let v_raw = else_val.unwrap_or_else(|| self.default_zero(&res_ty));
                        let v = self.coerce_to_cl_int(
                            v_raw,
                            res_ty.is_signed_int(),
                            div_to_cl_type(&res_ty, self.ptr_ty),
                        );
                        if is_str_val {
                            let l = self
                                .last_str_len
                                .take()
                                .unwrap_or_else(|| self.builder.ins().iconst(cl_types::I64, 0));
                            self.builder.ins().jump(merge_bb, &[v.into(), l.into()]);
                        } else {
                            self.builder.ins().jump(merge_bb, &[v.into()]);
                        }
                    } else {
                        self.builder.ins().jump(merge_bb, &[]);
                    }
                }

                if then_terminated && else_terminated {
                    self.terminated = true;
                    return Ok(None);
                }

                self.terminated = false;
                self.builder.switch_to_block(merge_bb);
                self.builder.seal_block(merge_bb);
                if has_val {
                    if is_str_val {
                        self.last_str_len = Some(self.builder.block_params(merge_bb)[1]);
                    }
                    Ok(Some(self.builder.block_params(merge_bb)[0]))
                } else {
                    Ok(None)
                }
            }
            ExprKind::Scope { handle, body } => {
                // Native Structured Concurrency: enters scope, binds `handle` with RAII drop (`div_rt_scope_exit`),
                // guaranteeing ALL spawned child tasks complete before exiting on normal return, `?`, or early `return`!
                let enter_id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.scope_enter,
                    self.module,
                    "div_rt_scope_enter",
                    &[],
                    &[self.ptr_ty],
                )?;
                let enter_fn = self.module.declare_func_in_func(enter_id, self.builder.func);
                let call = self.builder.ins().call(enter_fn, &[]);
                let scope_ptr = self.builder.inst_results(call)[0];

                self.push_scope();
                let svar = self.builder.declare_var(self.ptr_ty);
                self.builder.def_var(svar, scope_ptr);
                self.define_owned_var(
                    handle.name.clone(),
                    svar,
                    None,
                    Type::Extern("ScopeHandle".to_string()),
                    true,
                );

                let result = self.compile_block(body)?;
                if !self.terminated {
                    // Wait for all spawned child tasks before leaving scope!
                    self.emit_drop_top_scope()?;
                }
                self.pop_scope();
                Ok(result)
            }
            ExprKind::Match { scrutinee, arms } => self.compile_match(scrutinee, arms, expr.span),
            ExprKind::Block(b) | ExprKind::Unsafe(b) => self.compile_block(b),
            ExprKind::InlineAsm { template } => {
                let norm = template.trim().to_ascii_lowercase();
                match norm.as_str() {
                    "" | "nop" | "pause" | "yield" | "hint #1" => Ok(None),
                    "mfence" | "lfence" | "sfence" | "fence" | "dmb sy" | "dmb ish" | "dsb sy"
                    | "isb" => {
                        self.builder.ins().fence();
                        Ok(None)
                    }
                    _ => Err(format!(
                        "inline asm `{template}` requires an AOT LLVM/freestanding build (`div build --no-std --target x86_64-none` or `--release`), not host userspace JIT"
                    )),
                }
            }
            other => Err(format!(
                "expression `{other:?}` not yet supported in v0.4 Cranelift backend"
            )),
        }
    }

    /// Synthesizes a native C-ABI worker thunk `fn(env_ptr: ptr) -> i64` for `s.spawn(|| body)`,
    /// captures outer variables safely (auto-cloning atomic `shared<T>` handles!), and schedules it on the worker pool!
    fn compile_spawn_thunk(
        &mut self,
        scope_ptr: ClValue,
        closure_expr: &Expr,
    ) -> Result<Option<ClValue>, String> {
        let ExprKind::Closure { body, .. } = &closure_expr.kind else {
            return Err("`scope.spawn` expects a closure argument".to_string());
        };
        let closure_ret_ty = match self.expr_type(closure_expr.span) {
            Type::Closure { ret, .. } => *ret,
            _ => Type::Void,
        };

        // 1. Discover free variables in the closure body that exist in enclosing scopes
        let mut free_names: Vec<String> = Vec::new();
        let mut free_seen: HashSet<String> = HashSet::new();
        let mut bound: HashSet<String> = HashSet::new();
        collect_free_vars_expr(body, &mut bound, &mut free_seen, &mut free_names);

        struct CaptureSlot {
            name: String,
            ty: Type,
            offset: i32,
            is_fat: bool,
            is_shared: bool,
            var: Variable,
            len_var: Option<Variable>,
        }

        let mut captures: Vec<CaptureSlot> = Vec::new();
        let mut env_size: i32 = 0;
        for name in free_names {
            if let Some(local) = self.lookup_var(&name) {
                if local.ty == Type::Extern("ScopeHandle".to_string()) {
                    continue;
                }
                let is_fat = local.ty == Type::Str || is_slice_type(&local.ty);
                let is_shared = shared_inner_type(&local.ty).is_some();
                captures.push(CaptureSlot {
                    name,
                    ty: local.ty,
                    offset: env_size,
                    is_fat,
                    is_shared,
                    var: local.var,
                    len_var: local.len_var,
                });
                env_size += if is_fat { 16 } else { 8 };
            }
        }

        // 2. Pack captured values into a stack buffer (copied to heap by `div_rt_scope_spawn`)
        let flags = MemFlagsData::trusted();
        let env_buf = if env_size > 0 {
            let buf = self.alloc_stack_bytes(env_size as u32);
            for cap in &captures {
                if cap.is_fat {
                    let p = self.builder.use_var(cap.var);
                    let l = cap
                        .len_var
                        .map(|lv| self.builder.use_var(lv))
                        .unwrap_or_else(|| self.builder.ins().iconst(cl_types::I64, 0));
                    self.builder.ins().store(flags, p, buf, cap.offset);
                    self.builder.ins().store(flags, l, buf, cap.offset + 8);
                } else if cap.is_shared {
                    // Auto-clone atomic refcount so child worker owns its ref safely!
                    let raw_ptr = self.builder.use_var(cap.var);
                    let clone_id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.shared_clone,
                        self.module,
                        "div_rt_shared_clone",
                        &[self.ptr_ty],
                        &[self.ptr_ty],
                    )?;
                    let cfn = self.module.declare_func_in_func(clone_id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[raw_ptr]);
                    let cloned = self.builder.inst_results(call)[0];
                    self.builder.ins().store(flags, cloned, buf, cap.offset);
                } else {
                    let val = self.builder.use_var(cap.var);
                    let packed = self.pack_to_u64(val, &cap.ty);
                    self.builder.ins().store(flags, packed, buf, cap.offset);
                }
            }
            buf
        } else {
            self.builder.ins().iconst(self.ptr_ty, 0)
        };

        // 3. Declare & compile independent native thunk `fn(env_ptr: ptr) -> i64`
        let thunk_idx = *self.next_thunk_id;
        *self.next_thunk_id += 1;
        let thunk_name = format!("__div_spawn_thunk_{thunk_idx}");

        let mut thunk_sig = self.module.make_signature();
        thunk_sig.params.push(AbiParam::new(self.ptr_ty));
        thunk_sig.returns.push(AbiParam::new(cl_types::I64));
        let thunk_id = self
            .module
            .declare_function(&thunk_name, Linkage::Local, &thunk_sig)
            .map_err(|e| format!("failed to declare spawn thunk `{thunk_name}`: {e}"))?;

        let mut thunk_ctx = self.module.make_context();
        let mut thunk_fb_ctx = FunctionBuilderContext::new();
        thunk_ctx.func.signature = thunk_sig;
        {
            let mut t_builder = FunctionBuilder::new(&mut thunk_ctx.func, &mut thunk_fb_ctx);
            let entry_bb = t_builder.create_block();
            t_builder.append_block_params_for_function_params(entry_bb);
            t_builder.switch_to_block(entry_bb);
            t_builder.seal_block(entry_bb);

            let env_param = t_builder.block_params(entry_bb)[0];
            let mut tfc = FnCompiler {
                builder: t_builder,
                module: self.module,
                typed: self.typed,
                struct_layouts: self.struct_layouts,
                fn_ids: self.fn_ids,
                rt: self.rt,
                target_config: self.target_config,
                ptr_ty: self.ptr_ty,
                next_thunk_id: self.next_thunk_id,
                vars: Vec::new(),
                soa_cursors: HashMap::new(),
                loop_stack: Vec::new(),
                ret_ty: closure_ret_ty.clone(),
                sret_ptr: None,
                arena_head_val: None,
                terminated: false,
                in_test_fn: false,
                thunk_return_mode: true,
                last_str_len: None,
            };

            if is_sret_type(&closure_ret_ty) {
                let sz = aggregate_byte_size(&closure_ret_ty, tfc.struct_layouts, tfc.typed);
                let alloc_id = LazyRuntimeFns::get_or_decl(
                    &mut tfc.rt.sret_box_alloc,
                    tfc.module,
                    "div_rt_sret_box_alloc",
                    &[tfc.ptr_ty],
                    &[tfc.ptr_ty],
                )?;
                let afn = tfc.module.declare_func_in_func(alloc_id, tfc.builder.func);
                let sz_val = tfc.builder.ins().iconst(tfc.ptr_ty, sz as i64);
                let call = tfc.builder.ins().call(afn, &[sz_val]);
                tfc.sret_ptr = Some(tfc.builder.inst_results(call)[0]);
            }

            tfc.push_scope();
            for cap in &captures {
                if cap.is_fat {
                    let p = tfc
                        .builder
                        .ins()
                        .load(tfc.ptr_ty, flags, env_param, cap.offset);
                    let l = tfc
                        .builder
                        .ins()
                        .load(cl_types::I64, flags, env_param, cap.offset + 8);
                    let pvar = tfc.builder.declare_var(tfc.ptr_ty);
                    let lvar = tfc.builder.declare_var(cl_types::I64);
                    tfc.builder.def_var(pvar, p);
                    tfc.builder.def_var(lvar, l);
                    tfc.define_var(cap.name.clone(), pvar, Some(lvar), cap.ty.clone());
                } else {
                    let raw = tfc
                        .builder
                        .ins()
                        .load(cl_types::I64, flags, env_param, cap.offset);
                    let unpacked = tfc.unpack_from_u64(raw, &cap.ty);
                    let cl_ty = div_to_cl_type(&cap.ty, tfc.ptr_ty);
                    let var = tfc.builder.declare_var(cl_ty);
                    tfc.builder.def_var(var, unpacked);
                    // Captured `shared<T>` is owned by thunk (its clone gets dropped on exit);
                    // other captured handles are read-only borrows guaranteed alive by structured scope!
                    tfc.define_owned_var(cap.name.clone(), var, None, cap.ty.clone(), cap.is_shared);
                }
            }

            let val = tfc.compile_expr(body)?;
            if !tfc.terminated {
                tfc.null_out_returned_expr(body);
                tfc.emit_drop_top_scope()?;
                tfc.emit_fn_return(val);
            }
            tfc.pop_scope();
            tfc.builder.finalize(tfc.target_config);
        }

        self.module
            .define_function(thunk_id, &mut thunk_ctx)
            .map_err(|e| format!("failed to define spawn thunk `{thunk_name}`: {e}"))?;
        self.module.clear_context(&mut thunk_ctx);

        // 4. Schedule thunk onto the multi-core worker pool!
        let thunk_ref = self.module.declare_func_in_func(thunk_id, self.builder.func);
        let thunk_addr = self.builder.ins().func_addr(self.ptr_ty, thunk_ref);
        let env_size_val = self.builder.ins().iconst(self.ptr_ty, env_size as i64);
        let spawn_id = LazyRuntimeFns::get_or_decl(
            &mut self.rt.scope_spawn,
            self.module,
            "div_rt_scope_spawn",
            &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
            &[self.ptr_ty],
        )?;
        let sfn = self.module.declare_func_in_func(spawn_id, self.builder.func);
        let call = self
            .builder
            .ins()
            .call(sfn, &[scope_ptr, thunk_addr, env_buf, env_size_val]);
        Ok(Some(self.builder.inst_results(call)[0]))
    }

    /// Returns a C-ABI destructor function pointer (`*const u8`) for heap payloads stored inside `shared<T>`.
    fn shared_payload_drop_fn(&mut self, inner_ty: &Type) -> Result<ClValue, String> {
        let maybe_id = match inner_ty {
            Type::OwnedString => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.str_free,
                self.module,
                "div_rt_str_free",
                &[self.ptr_ty],
                &[],
            )?),
            Type::JsonValue => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.json_free,
                self.module,
                "div_rt_json_free",
                &[self.ptr_ty],
                &[],
            )?),
            Type::Extern(n) if n == "tcp.Listener" => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.tcp_listener_close,
                self.module,
                "div_rt_tcp_listener_close",
                &[self.ptr_ty],
                &[],
            )?),
            Type::Extern(n) if n == "tcp.Stream" => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.tcp_stream_close,
                self.module,
                "div_rt_tcp_stream_close",
                &[self.ptr_ty],
                &[],
            )?),
            Type::Extern(n) if n == "db.Store" => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.db_close,
                self.module,
                "div_rt_db_close",
                &[self.ptr_ty],
                &[],
            )?),
            Type::Extern(n) if n == "db.Redis" => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.redis_close,
                self.module,
                "div_rt_redis_close",
                &[self.ptr_ty],
                &[],
            )?),
            Type::Extern(n) if n == "pg.Client" => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.pg_close,
                self.module,
                "div_rt_pg_close",
                &[self.ptr_ty],
                &[],
            )?),
            Type::Extern(n) if n == "pg.Rows" => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.pg_rows_free,
                self.module,
                "div_rt_pg_rows_free",
                &[self.ptr_ty],
                &[],
            )?),
            Type::Extern(n) if n == "tls.Stream" => Some(LazyRuntimeFns::get_or_decl(
                &mut self.rt.tls_close,
                self.module,
                "div_rt_tls_close",
                &[self.ptr_ty],
                &[],
            )?),
            Type::Generic { name, args } if name == "Vec" && args.len() == 1 => {
                Some(LazyRuntimeFns::get_or_decl(
                    &mut self.rt.vec_free,
                    self.module,
                    "div_rt_vec_free",
                    &[self.ptr_ty],
                    &[],
                )?)
            }
            Type::Generic { name, args } if name == "HashMap" && args.len() == 2 => {
                let is_str = matches!(args[0], Type::Str | Type::OwnedString);
                if is_str {
                    Some(LazyRuntimeFns::get_or_decl(
                        &mut self.rt.map_str_free,
                        self.module,
                        "div_rt_map_str_free",
                        &[self.ptr_ty],
                        &[],
                    )?)
                } else {
                    Some(LazyRuntimeFns::get_or_decl(
                        &mut self.rt.map_i64_free,
                        self.module,
                        "div_rt_map_i64_free",
                        &[self.ptr_ty],
                        &[],
                    )?)
                }
            }
            Type::Generic { name, args } if name == "Table" && args.len() == 1 => {
                Some(LazyRuntimeFns::get_or_decl(
                    &mut self.rt.table_free,
                    self.module,
                    "div_rt_table_free",
                    &[self.ptr_ty],
                    &[],
                )?)
            }
            Type::Generic { name, args } if name == "shared" && args.len() == 1 => {
                Some(LazyRuntimeFns::get_or_decl(
                    &mut self.rt.shared_drop,
                    self.module,
                    "div_rt_shared_drop",
                    &[self.ptr_ty],
                    &[],
                )?)
            }
            _ => None,
        };
        if let Some(id) = maybe_id {
            let fref = self.module.declare_func_in_func(id, self.builder.func);
            Ok(self.builder.ins().func_addr(self.ptr_ty, fref))
        } else {
            Ok(self.builder.ins().iconst(self.ptr_ty, 0))
        }
    }

    fn init_struct_fields(
        &mut self,
        ptr: ClValue,
        layout: &StructLayoutInfo,
        fields: &[FieldInit],
    ) -> Result<(), String> {
        let flags = MemFlagsData::trusted();
        for f in fields {
            let offset = layout.field_offsets[&f.name.name];
            let fty = layout.field_types[&f.name.name].clone();
            let vty = self.expr_type(f.value.span);
            let val_raw = self
                .compile_expr(&f.value)?
                .ok_or_else(|| format!("field `{}` init missing value", f.name.name))?;
            let val = self.coerce_int(val_raw, &vty, &fty);
            self.builder.ins().store(flags, val, ptr, offset);
            self.null_out_owned_var(&f.value);
        }
        Ok(())
    }

    fn compile_short_circuit(
        &mut self,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
    ) -> Result<ClValue, String> {
        let lv = self
            .compile_expr(left)?
            .ok_or_else(|| "logical LHS missing".to_string())?;
        let rhs_bb = self.builder.create_block();
        let merge_bb = self.builder.create_block();
        self.builder.append_block_param(merge_bb, cl_types::I8);

        if op == BinaryOp::And {
            let false_val = self.builder.ins().iconst(cl_types::I8, 0);
            self.builder
                .ins()
                .brif(lv, rhs_bb, &[], merge_bb, &[false_val.into()]);
        } else {
            let true_val = self.builder.ins().iconst(cl_types::I8, 1);
            self.builder
                .ins()
                .brif(lv, merge_bb, &[true_val.into()], rhs_bb, &[]);
        }

        self.builder.switch_to_block(rhs_bb);
        self.builder.seal_block(rhs_bb);
        let rv = self
            .compile_expr(right)?
            .ok_or_else(|| "logical RHS missing".to_string())?;
        self.builder.ins().jump(merge_bb, &[rv.into()]);

        self.builder.switch_to_block(merge_bb);
        self.builder.seal_block(merge_bb);
        Ok(self.builder.block_params(merge_bb)[0])
    }

    fn compile_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        match_span: divc_span::Span,
    ) -> Result<Option<ClValue>, String> {
        let scrut_ty = self.expr_type(scrutinee.span);
        let scrut_val = self
            .compile_expr(scrutinee)?
            .ok_or_else(|| "match scrutinee missing value".to_string())?;
        let scrut_owned = type_needs_drop(&scrut_ty, self.typed);
        if scrut_owned {
            self.null_out_owned_var(scrutinee);
        }

        let is_tagged = matches!(scrut_ty, Type::Enum { .. })
            || matches!(&scrut_ty, Type::Generic { name, .. } if name == "Result");
        let flags = MemFlagsData::trusted();
        let discrim = if is_tagged {
            self.builder.ins().load(cl_types::I64, flags, scrut_val, 0)
        } else {
            scrut_val
        };

        let res_ty = self.expr_type(match_span);
        let has_val = res_ty != Type::Void && res_ty != Type::Never;
        let is_str_val = has_val && res_ty == Type::Str;
        let merge_bb = self.builder.create_block();
        if has_val {
            self.builder
                .append_block_param(merge_bb, div_to_cl_type(&res_ty, self.ptr_ty));
            if is_str_val {
                self.builder.append_block_param(merge_bb, cl_types::I64);
            }
        }

        let mut any_reaches_merge = false;

        for (arm_idx, arm) in arms.iter().enumerate() {
            let is_last = arm_idx + 1 == arms.len();
            let arm_bb = self.builder.create_block();
            let next_bb = self.builder.create_block();

            match &arm.pattern {
                MatchPattern::Wildcard(_) => {
                    self.builder.ins().jump(arm_bb, &[]);
                }
                MatchPattern::Int(raw, _) => {
                    let v = parse_int_literal(raw)?;
                    let dty = self.builder.func.dfg.value_type(discrim);
                    let c = self.builder.ins().iconst(dty, v);
                    let eq = self.builder.ins().icmp(IntCC::Equal, discrim, c);
                    self.builder.ins().brif(eq, arm_bb, &[], next_bb, &[]);
                }
                MatchPattern::Bool(b, _) => {
                    let c = self
                        .builder
                        .ins()
                        .iconst(cl_types::I8, if *b { 1 } else { 0 });
                    let eq = self.builder.ins().icmp(IntCC::Equal, discrim, c);
                    self.builder.ins().brif(eq, arm_bb, &[], next_bb, &[]);
                }
                MatchPattern::Variant { path, .. } => {
                    let vname = path.last().map(|p| p.name.as_str()).unwrap_or("");
                    let tag_i64 = match &scrut_ty {
                        Type::Enum { name: ename } => {
                            self.typed.enums[ename].variant_map[vname] as i64
                        }
                        Type::Generic { name, .. } if name == "Result" => {
                            if vname == "Ok" { 0 } else { 1 }
                        }
                        _ => 0,
                    };
                    let c = self.builder.ins().iconst(cl_types::I64, tag_i64);
                    let eq = self.builder.ins().icmp(IntCC::Equal, discrim, c);
                    self.builder.ins().brif(eq, arm_bb, &[], next_bb, &[]);
                }
            }

            // Compile arm body
            self.builder.switch_to_block(arm_bb);
            self.builder.seal_block(arm_bb);
            self.terminated = false;
            self.push_scope();

            // Unpack variant payload bindings from `[scrut_val + (i + 1) * 8]`!
            if let MatchPattern::Variant { path, bindings, .. } = &arm.pattern {
                if !bindings.is_empty() {
                    let vname = path.last().map(|p| p.name.as_str()).unwrap_or("");
                    let field_tys: Vec<Type> = match &scrut_ty {
                        Type::Enum { name: ename } => {
                            let einfo = &self.typed.enums[ename];
                            let tag = einfo.variant_map[vname];
                            einfo.variants[tag].fields.clone()
                        }
                        Type::Generic { name, args } if name == "Result" && args.len() == 2 => {
                            if vname == "Ok" {
                                vec![args[0].clone()]
                            } else {
                                vec![args[1].clone()]
                            }
                        }
                        _ => Vec::new(),
                    };

                    for (i, (binding, fty)) in bindings.iter().zip(field_tys.iter()).enumerate() {
                        let cl_fty = div_to_cl_type(fty, self.ptr_ty);
                        let off = ((i + 1) * 8) as i32;
                        let loaded = self.builder.ins().load(cl_fty, flags, scrut_val, off);
                        let var = self.builder.declare_var(cl_fty);
                        self.builder.def_var(var, loaded);
                        let owned = type_needs_drop(fty, self.typed);
                        let bname = if binding.name == "_" && owned {
                            format!("__div_match_drop_{i}")
                        } else {
                            binding.name.clone()
                        };
                        self.define_owned_var(bname, var, None, fty.clone(), owned);
                    }
                }
            } else if matches!(arm.pattern, MatchPattern::Wildcard(_)) && scrut_owned {
                let sv = self.builder.declare_var(self.ptr_ty);
                self.builder.def_var(sv, scrut_val);
                self.define_owned_var(
                    "__div_match_scrut".to_string(),
                    sv,
                    None,
                    scrut_ty.clone(),
                    true,
                );
            }

            let arm_val = self.compile_expr(&arm.body)?;
            if !self.terminated {
                if has_val {
                    self.null_out_returned_expr(&arm.body);
                } else if !is_borrowed_expr(&arm.body, self.typed) && !matches!(arm.body.kind, ExprKind::Block(_)) {
                    let arm_body_ty = self.expr_type(arm.body.span);
                    if type_needs_drop(&arm_body_ty, self.typed) {
                        if let Some(v) = arm_val {
                            self.emit_drop_val(v, &arm_body_ty)?;
                        }
                    }
                }
                self.emit_drop_top_scope()?;
            }
            self.pop_scope();

            if !self.terminated {
                any_reaches_merge = true;
                if has_val {
                    let v = arm_val.unwrap_or_else(|| self.default_zero(&res_ty));
                    if is_str_val {
                        let l = self
                            .last_str_len
                            .take()
                            .unwrap_or_else(|| self.builder.ins().iconst(cl_types::I64, 0));
                        self.builder.ins().jump(merge_bb, &[v.into(), l.into()]);
                    } else {
                        self.builder.ins().jump(merge_bb, &[v.into()]);
                    }
                } else {
                    self.builder.ins().jump(merge_bb, &[]);
                }
            }

            // Move to next arm's test block (or unreachable trap after last arm)
            self.builder.switch_to_block(next_bb);
            self.builder.seal_block(next_bb);
            if matches!(arm.pattern, MatchPattern::Wildcard(_)) {
                self.builder.ins().trap(TrapCode::unwrap_user(1));
                break;
            } else if is_last {
                // Exhaustive match proven by `divc_sema` — unreachable fallback trap
                self.builder.ins().trap(TrapCode::unwrap_user(1));
            }
        }

        if !any_reaches_merge {
            self.terminated = true;
            return Ok(None);
        }

        self.terminated = false;
        self.builder.switch_to_block(merge_bb);
        self.builder.seal_block(merge_bb);
        if has_val {
            if is_str_val {
                self.last_str_len = Some(self.builder.block_params(merge_bb)[1]);
            }
            Ok(Some(self.builder.block_params(merge_bb)[0]))
        } else {
            Ok(None)
        }
    }

    fn compile_str_ptr_len(&mut self, expr: &Expr) -> Result<(ClValue, ClValue), String> {
        let (p, l, _) = self.compile_str_ptr_len_with_temp(expr)?;
        Ok((p, l))
    }

    fn compile_str_ptr_len_with_temp(
        &mut self,
        expr: &Expr,
    ) -> Result<(ClValue, ClValue, Option<ClValue>), String> {
        if let ExprKind::String(raw) = &expr.kind {
            let (p, l) = self.emit_str_literal_ptr_len(raw)?;
            return Ok((p, l, None));
        }
        // Fat-pointer `str` variable `(ptr, len)`
        if let ExprKind::Ident(name) = &expr.kind {
            if let Some(local) = self.lookup_var(name) {
                if local.ty == Type::Str {
                    if let Some(lv) = local.len_var {
                        return Ok((
                            self.builder.use_var(local.var),
                            self.builder.use_var(lv),
                            None,
                        ));
                    }
                }
            }
        }
        // Dynamic `String` (`DivString`: len @ 0, ptr @ 16)!
        if self.expr_type(expr.span) == Type::OwnedString {
            let sptr = self
                .compile_expr(expr)?
                .ok_or_else(|| "missing String pointer".to_string())?;
            let flags = MemFlagsData::trusted();
            let len = self.builder.ins().load(cl_types::I64, flags, sptr, 0);
            let data = self.builder.ins().load(self.ptr_ty, flags, sptr, 16);
            let temp = if !is_borrowed_expr(expr, self.typed) {
                Some(sptr)
            } else {
                None
            };
            return Ok((data, len, temp));
        }
        // Any `str`-producing expression (`match`, `if/else`, block)
        if self.expr_type(expr.span) == Type::Str {
            let ptr = self
                .compile_expr(expr)?
                .ok_or_else(|| "missing str pointer".to_string())?;
            let len = self
                .last_str_len
                .take()
                .unwrap_or_else(|| self.builder.ins().iconst(cl_types::I64, 0));
            return Ok((ptr, len, None));
        }
        Err("expected string literal, `str`, or `String` argument".to_string())
    }

    fn compile_call(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        call_span: divc_span::Span,
    ) -> Result<Option<ClValue>, String> {
        // Handle `enum` constructors, `std.http` methods & `Table<T>` methods
        if let ExprKind::Field { target, field } = &callee.kind {
            // Enum payload variant constructor: `Shape.Circle(10.0)` / `Shape.Rect(w, h)`
            if let ExprKind::Ident(ename) = &target.kind {
                if let Some(einfo) = self.typed.enums.get(ename) {
                    let tag = einfo.variant_map[&field.name] as i64;
                    let sz = enum_byte_size(self.typed, ename);
                    let slot_ptr = self.alloc_stack_bytes(sz);
                    let flags = MemFlagsData::trusted();
                    let tag_val = self.builder.ins().iconst(cl_types::I64, tag);
                    self.builder.ins().store(flags, tag_val, slot_ptr, 0);
                    for (i, a) in args.iter().enumerate() {
                        let v = self
                            .compile_expr(&a.expr)?
                            .ok_or_else(|| "enum variant arg missing value".to_string())?;
                        let off = ((i + 1) * 8) as i32;
                        self.builder.ins().store(flags, v, slot_ptr, off);
                        self.null_out_owned_var(&a.expr);
                    }
                    return Ok(Some(slot_ptr));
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
                    let (aptr, alen, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.http_server_new,
                        self.module,
                        "div_rt_http_server_new",
                        &[self.ptr_ty, self.ptr_ty],
                        &[self.ptr_ty],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[aptr, alen]);
                    let res = self.builder.inst_results(call)[0];
                    if let Some(t) = tp {
                        self.emit_drop_val(t, &Type::OwnedString)?;
                    }
                    return Ok(Some(res));
                }
            }

            // `std.fs`, `std.env`, `String.new()`, `String.from("...")`, `Vec.new()`, `HashMap.new()`
            if let ExprKind::Ident(cls_name) = &target.kind {
                if cls_name == "fs" {
                    match field.name.as_str() {
                        "read_to_string" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.fs_read_to_string,
                                self.module,
                                "div_rt_fs_read_to_string",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "write_string" => {
                            let (pp, pl, tp1) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let (dp, dl, tp2) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.fs_write_string,
                                self.module,
                                "div_rt_fs_write_string",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, pp, pl, dp, dl]);
                            if let Some(t) = tp2 {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            if let Some(t) = tp1 {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "append_string" => {
                            let (pp, pl, tp1) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let (dp, dl, tp2) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.fs_append_string,
                                self.module,
                                "div_rt_fs_append_string",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, pp, pl, dp, dl]);
                            if let Some(t) = tp2 {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            if let Some(t) = tp1 {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "exists" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.fs_exists,
                                self.module,
                                "div_rt_fs_exists",
                                &[self.ptr_ty, self.ptr_ty],
                                &[cl_types::I8],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[p, l]);
                            let res = self.builder.inst_results(call)[0];
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(res));
                        }
                        "remove" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.fs_remove,
                                self.module,
                                "div_rt_fs_remove",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        _ => {}
                    }
                }
                if cls_name == "env" {
                    match field.name.as_str() {
                        "get" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.env_get,
                                self.module,
                                "div_rt_env_get",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "set" => {
                            let (kp, kl, tp1) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let (vp, vl, tp2) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.env_set,
                                self.module,
                                "div_rt_env_set",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[kp, kl, vp, vl]);
                            if let Some(t) = tp2 {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            if let Some(t) = tp1 {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(None);
                        }
                        "args_count" => {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.env_args_count,
                                self.module,
                                "div_rt_env_args_count",
                                &[],
                                &[cl_types::I64],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[]);
                            return Ok(Some(self.builder.inst_results(call)[0]));
                        }
                        "arg" => {
                            let idx = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing `env.arg` index".to_string())?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.env_arg,
                                self.module,
                                "div_rt_env_arg",
                                &[self.ptr_ty, cl_types::I64],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, idx]);
                            return Ok(Some(out_res));
                        }
                        "cwd" => {
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.env_cwd,
                                self.module,
                                "div_rt_env_cwd",
                                &[self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res]);
                            return Ok(Some(out_res));
                        }
                        _ => {}
                    }
                }
                if cls_name == "json" {
                    match field.name.as_str() {
                        "parse" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.json_parse,
                                self.module,
                                "div_rt_json_parse",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "object" => {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.json_object,
                                self.module,
                                "div_rt_json_object",
                                &[],
                                &[self.ptr_ty],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[]);
                            return Ok(Some(self.builder.inst_results(call)[0]));
                        }
                        "array" => {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.json_array,
                                self.module,
                                "div_rt_json_array",
                                &[],
                                &[self.ptr_ty],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[]);
                            return Ok(Some(self.builder.inst_results(call)[0]));
                        }
                        _ => {}
                    }
                }
                if cls_name == "tcp" {
                    match field.name.as_str() {
                        "bind" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.tcp_bind,
                                self.module,
                                "div_rt_tcp_bind",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "connect" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.tcp_connect,
                                self.module,
                                "div_rt_tcp_connect",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        _ => {}
                    }
                }
                if cls_name == "db" {
                    match field.name.as_str() {
                        "open" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.db_open,
                                self.module,
                                "div_rt_db_open",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "redis_connect" => {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.redis_connect,
                                self.module,
                                "div_rt_redis_connect",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        _ => {}
                    }
                }
                if cls_name == "pg" && field.name == "connect" {
                    let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                    let out_res = self.alloc_stack_bytes(16);
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.pg_connect,
                        self.module,
                        "div_rt_pg_connect",
                        &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                        &[],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    self.builder.ins().call(cfn, &[out_res, p, l]);
                    if let Some(t) = tp {
                        self.emit_drop_val(t, &Type::OwnedString)?;
                    }
                    return Ok(Some(out_res));
                }
                if cls_name == "tls" {
                    match field.name.as_str() {
                        "connect" | "connect_insecure" => {
                            let (hp, hl, th) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let port = self
                                .compile_expr(&args[1].expr)?
                                .ok_or_else(|| "missing tls port".to_string())?;
                            let out_res = self.alloc_stack_bytes(16);
                            let (slot, sym) = if field.name == "connect" {
                                (&mut self.rt.tls_connect, "div_rt_tls_connect")
                            } else {
                                (&mut self.rt.tls_connect_insecure, "div_rt_tls_connect_insecure")
                            };
                            let id = LazyRuntimeFns::get_or_decl(
                                slot,
                                self.module,
                                sym,
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, cl_types::I64],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, hp, hl, port]);
                            if let Some(t) = th {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "https_get" | "https_get_insecure" => {
                            let (up, ul, tu) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let (slot, sym) = if field.name == "https_get" {
                                (&mut self.rt.tls_https_get, "div_rt_tls_https_get")
                            } else {
                                (&mut self.rt.tls_https_get_insecure, "div_rt_tls_https_get_insecure")
                            };
                            let id = LazyRuntimeFns::get_or_decl(
                                slot,
                                self.module,
                                sym,
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, up, ul]);
                            if let Some(t) = tu {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "https_post" => {
                            let (up, ul, tu) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let (bp, bl, tb) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                            let (cp, cl, tc) = self.compile_str_ptr_len_with_temp(&args[2].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.tls_https_post,
                                self.module,
                                "div_rt_tls_https_post",
                                &[
                                    self.ptr_ty,
                                    self.ptr_ty,
                                    self.ptr_ty,
                                    self.ptr_ty,
                                    self.ptr_ty,
                                    self.ptr_ty,
                                    self.ptr_ty,
                                ],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, up, ul, bp, bl, cp, cl]);
                            if let Some(t) = tc {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            if let Some(t) = tb {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            if let Some(t) = tu {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        _ => {}
                    }
                }
                if cls_name == "shared" && field.name == "new" {
                    let inner_ty = self.expr_type(args[0].expr.span);
                    let val = self
                        .compile_expr(&args[0].expr)?
                        .ok_or_else(|| "missing `shared.new` value".to_string())?;
                    let packed = self.pack_to_u64(val, &inner_ty);
                    let drop_ptr = self.shared_payload_drop_fn(&inner_ty)?;
                    self.null_out_owned_var(&args[0].expr);
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.shared_new,
                        self.module,
                        "div_rt_shared_new",
                        &[cl_types::I64, self.ptr_ty],
                        &[self.ptr_ty],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[packed, drop_ptr]);
                    return Ok(Some(self.builder.inst_results(call)[0]));
                }
                if cls_name == "String" && field.name == "new" {
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.str_new,
                        self.module,
                        "div_rt_str_new",
                        &[],
                        &[self.ptr_ty],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[]);
                    return Ok(Some(self.builder.inst_results(call)[0]));
                }
                if cls_name == "String" && field.name == "from" {
                    let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.str_from,
                        self.module,
                        "div_rt_str_from",
                        &[self.ptr_ty, self.ptr_ty],
                        &[self.ptr_ty],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[p, l]);
                    let res = self.builder.inst_results(call)[0];
                    if let Some(t) = tp {
                        self.emit_drop_val(t, &Type::OwnedString)?;
                    }
                    return Ok(Some(res));
                }
                if cls_name == "Vec" && field.name == "new" {
                    let call_ty = self.expr_type(call_span);
                    let elem_ty = vec_elem_type(&call_ty).cloned().unwrap_or(Type::I64);
                    if type_needs_drop(&elem_ty, self.typed) {
                        let drop_ptr = self.shared_payload_drop_fn(&elem_ty)?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.vec_new_with_drop,
                            self.module,
                            "div_rt_vec_new_with_drop",
                            &[self.ptr_ty],
                            &[self.ptr_ty],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[drop_ptr]);
                        return Ok(Some(self.builder.inst_results(call)[0]));
                    }
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.vec_new,
                        self.module,
                        "div_rt_vec_new",
                        &[],
                        &[self.ptr_ty],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[]);
                    return Ok(Some(self.builder.inst_results(call)[0]));
                }
                if cls_name == "HashMap" && field.name == "new" {
                    let call_ty = self.expr_type(call_span);
                    let (is_str_key, val_ty) = hashmap_kv_types(&call_ty)
                        .map(|(k, v)| (matches!(k, Type::Str | Type::OwnedString), v.clone()))
                        .unwrap_or((true, Type::I64));
                    if type_needs_drop(&val_ty, self.typed) {
                        let drop_ptr = self.shared_payload_drop_fn(&val_ty)?;
                        let id = if is_str_key {
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_str_new_with_drop,
                                self.module,
                                "div_rt_map_str_new_with_drop",
                                &[self.ptr_ty],
                                &[self.ptr_ty],
                            )?
                        } else {
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_i64_new_with_drop,
                                self.module,
                                "div_rt_map_i64_new_with_drop",
                                &[self.ptr_ty],
                                &[self.ptr_ty],
                            )?
                        };
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[drop_ptr]);
                        return Ok(Some(self.builder.inst_results(call)[0]));
                    }
                    let id = if is_str_key {
                        LazyRuntimeFns::get_or_decl(
                            &mut self.rt.map_str_new,
                            self.module,
                            "div_rt_map_str_new",
                            &[],
                            &[self.ptr_ty],
                        )?
                    } else {
                        LazyRuntimeFns::get_or_decl(
                            &mut self.rt.map_i64_new,
                            self.module,
                            "div_rt_map_i64_new",
                            &[],
                            &[self.ptr_ty],
                        )?
                    };
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[]);
                    return Ok(Some(self.builder.inst_results(call)[0]));
                }
            }

            // `Table.new(cap)`
            if matches!(&target.kind, ExprKind::Ident(n) if n == "Table") && field.name == "new" {
                let call_ty = self.expr_type(call_span);
                let struct_name = table_struct_name(&call_ty)
                    .ok_or_else(|| format!("`Table.new` missing `Table<T>` type annotation (got `{call_ty}`)"))?;
                let num_cols = self.typed.structs[&struct_name].fields.len() as i64;
                let cap_val = self
                    .compile_expr(&args[0].expr)?
                    .ok_or_else(|| "`Table.new` missing capacity".to_string())?;
                let cols_val = self.builder.ins().iconst(cl_types::I64, num_cols);
                let id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.table_new,
                    self.module,
                    "div_rt_table_new",
                    &[cl_types::I64, cl_types::I64],
                    &[self.ptr_ty],
                )?;
                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                let call = self.builder.ins().call(cfn, &[cols_val, cap_val]);
                return Ok(Some(self.builder.inst_results(call)[0]));
            }

            // `accounts.push(FastAccount { ... })` / `accounts.free()`
            let recv_ty = self.expr_type(target.span);

            // Structured Concurrency `ScopeHandle.spawn(|| ...)`
            if recv_ty == Type::Extern("ScopeHandle".to_string()) && field.name == "spawn" {
                let scope_ptr = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing ScopeHandle pointer".to_string())?;
                return self.compile_spawn_thunk(scope_ptr, &args[0].expr);
            }

            // Instance method `Task<T>.join() -> T`
            if let Some(inner_ty) = task_inner_type(&recv_ty).cloned() {
                if field.name == "join" {
                    let tptr = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing Task pointer".to_string())?;
                    let temp_recv = !is_borrowed_expr(target, self.typed);
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.task_join,
                        self.module,
                        "div_rt_task_join",
                        &[self.ptr_ty],
                        &[cl_types::I64],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[tptr]);
                    let raw_u64 = self.builder.inst_results(call)[0];
                    if temp_recv {
                        self.emit_drop_val(tptr, &recv_ty)?;
                    }
                    if inner_ty == Type::Void {
                        return Ok(None);
                    }
                    if is_sret_type(&inner_ty) {
                        let sz = aggregate_byte_size(&inner_ty, self.struct_layouts, self.typed);
                        let slot_ptr = self.alloc_stack_bytes(sz);
                        let flags = MemFlagsData::trusted();
                        let words = (sz / 8).max(1);
                        for w in 0..words {
                            let off = (w * 8) as i32;
                            let word = self.builder.ins().load(cl_types::I64, flags, raw_u64, off);
                            self.builder.ins().store(flags, word, slot_ptr, off);
                        }
                        let free_id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.sret_box_free,
                            self.module,
                            "div_rt_sret_box_free",
                            &[self.ptr_ty, self.ptr_ty],
                            &[],
                        )?;
                        let ffn = self.module.declare_func_in_func(free_id, self.builder.func);
                        let sz_val = self.builder.ins().iconst(self.ptr_ty, sz as i64);
                        self.builder.ins().call(ffn, &[raw_u64, sz_val]);
                        return Ok(Some(slot_ptr));
                    }
                    return Ok(Some(self.unpack_from_u64(raw_u64, &inner_ty)));
                }
            }

            // Instance methods on Perceus CTRC `shared<T>`
            if let Some(inner_ty) = shared_inner_type(&recv_ty).cloned() {
                let sptr = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing shared pointer".to_string())?;
                let temp_recv = !is_borrowed_expr(target, self.typed);
                match field.name.as_str() {
                    "clone" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.shared_clone,
                            self.module,
                            "div_rt_shared_clone",
                            &[self.ptr_ty],
                            &[self.ptr_ty],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[sptr]);
                        let res = self.builder.inst_results(call)[0];
                        if temp_recv {
                            self.emit_drop_val(sptr, &recv_ty)?;
                        }
                        return Ok(Some(res));
                    }
                    "get" => {
                        let res = if inner_ty == Type::OwnedString {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.shared_get_string,
                                self.module,
                                "div_rt_shared_get_string",
                                &[self.ptr_ty],
                                &[self.ptr_ty],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[sptr]);
                            self.builder.inst_results(call)[0]
                        } else {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.shared_get,
                                self.module,
                                "div_rt_shared_get",
                                &[self.ptr_ty],
                                &[cl_types::I64],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[sptr]);
                            let raw = self.builder.inst_results(call)[0];
                            self.unpack_from_u64(raw, &inner_ty)
                        };
                        if temp_recv {
                            self.emit_drop_val(sptr, &recv_ty)?;
                        }
                        return Ok(Some(res));
                    }
                    "set" => {
                        let val = self
                            .compile_expr(&args[0].expr)?
                            .ok_or_else(|| "missing shared.set value".to_string())?;
                        let packed = self.pack_to_u64(val, &inner_ty);
                        self.null_out_owned_var(&args[0].expr);
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.shared_set,
                            self.module,
                            "div_rt_shared_set",
                            &[self.ptr_ty, cl_types::I64],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[sptr, packed]);
                        if temp_recv {
                            self.emit_drop_val(sptr, &recv_ty)?;
                        }
                        return Ok(None);
                    }
                    "ref_count" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.shared_ref_count,
                            self.module,
                            "div_rt_shared_ref_count",
                            &[self.ptr_ty],
                            &[cl_types::I64],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[sptr]);
                        let res = self.builder.inst_results(call)[0];
                        if temp_recv {
                            self.emit_drop_val(sptr, &recv_ty)?;
                        }
                        return Ok(Some(res));
                    }
                    "is_unique" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.shared_is_unique,
                            self.module,
                            "div_rt_shared_is_unique",
                            &[self.ptr_ty],
                            &[cl_types::I8],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[sptr]);
                        let res = self.builder.inst_results(call)[0];
                        if temp_recv {
                            self.emit_drop_val(sptr, &recv_ty)?;
                        }
                        return Ok(Some(res));
                    }
                    _ => {}
                }
            }

            // Instance methods on `json.Value` (deterministic RAII + temp drops!)
            if recv_ty == Type::JsonValue {
                let jptr = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing json.Value pointer".to_string())?;
                let temp_recv = !is_borrowed_expr(target, self.typed);
                match field.name.as_str() {
                    "get" | "get_str" | "get_i64" | "get_f64" | "get_bool" => {
                        let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let out_res = self.alloc_stack_bytes(16);
                        let (slot, sym) = match field.name.as_str() {
                            "get" => (&mut self.rt.json_get, "div_rt_json_get"),
                            "get_str" => (&mut self.rt.json_get_str, "div_rt_json_get_str"),
                            "get_i64" => (&mut self.rt.json_get_i64, "div_rt_json_get_i64"),
                            "get_f64" => (&mut self.rt.json_get_f64, "div_rt_json_get_f64"),
                            _ => (&mut self.rt.json_get_bool, "div_rt_json_get_bool"),
                        };
                        let id = LazyRuntimeFns::get_or_decl(
                            slot,
                            self.module,
                            sym,
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[out_res, jptr, kp, kl]);
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        if temp_recv {
                            self.emit_drop_val(jptr, &Type::JsonValue)?;
                        }
                        return Ok(Some(out_res));
                    }
                    "at" | "at_i64" | "at_str" => {
                        let idx = self
                            .compile_expr(&args[0].expr)?
                            .ok_or_else(|| "missing json index".to_string())?;
                        let out_res = self.alloc_stack_bytes(16);
                        let (slot, sym) = match field.name.as_str() {
                            "at" => (&mut self.rt.json_at, "div_rt_json_at"),
                            "at_i64" => (&mut self.rt.json_at_i64, "div_rt_json_at_i64"),
                            _ => (&mut self.rt.json_at_str, "div_rt_json_at_str"),
                        };
                        let id = LazyRuntimeFns::get_or_decl(
                            slot,
                            self.module,
                            sym,
                            &[self.ptr_ty, self.ptr_ty, cl_types::I64],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[out_res, jptr, idx]);
                        if temp_recv {
                            self.emit_drop_val(jptr, &Type::JsonValue)?;
                        }
                        return Ok(Some(out_res));
                    }
                    "as_str" | "as_i64" | "as_f64" | "as_bool" => {
                        let out_res = self.alloc_stack_bytes(16);
                        let (slot, sym) = match field.name.as_str() {
                            "as_str" => (&mut self.rt.json_as_str, "div_rt_json_as_str"),
                            "as_i64" => (&mut self.rt.json_as_i64, "div_rt_json_as_i64"),
                            "as_f64" => (&mut self.rt.json_as_f64, "div_rt_json_as_f64"),
                            _ => (&mut self.rt.json_as_bool, "div_rt_json_as_bool"),
                        };
                        let id = LazyRuntimeFns::get_or_decl(
                            slot,
                            self.module,
                            sym,
                            &[self.ptr_ty, self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[out_res, jptr]);
                        if temp_recv {
                            self.emit_drop_val(jptr, &Type::JsonValue)?;
                        }
                        return Ok(Some(out_res));
                    }
                    "has" => {
                        let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_has,
                            self.module,
                            "div_rt_json_has",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                            &[cl_types::I8],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[jptr, kp, kl]);
                        let res = self.builder.inst_results(call)[0];
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        if temp_recv {
                            self.emit_drop_val(jptr, &Type::JsonValue)?;
                        }
                        return Ok(Some(res));
                    }
                    "is_null" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_is_null,
                            self.module,
                            "div_rt_json_is_null",
                            &[self.ptr_ty],
                            &[cl_types::I8],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[jptr]);
                        let res = self.builder.inst_results(call)[0];
                        if temp_recv {
                            self.emit_drop_val(jptr, &Type::JsonValue)?;
                        }
                        return Ok(Some(res));
                    }
                    "stringify" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_stringify,
                            self.module,
                            "div_rt_json_stringify",
                            &[self.ptr_ty],
                            &[self.ptr_ty],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[jptr]);
                        let res = self.builder.inst_results(call)[0];
                        if temp_recv {
                            self.emit_drop_val(jptr, &Type::JsonValue)?;
                        }
                        return Ok(Some(res));
                    }
                    "set_str" => {
                        let (kp, kl, tp1) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let (vp, vl, tp2) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_set_str,
                            self.module,
                            "div_rt_json_set_str",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, kp, kl, vp, vl]);
                        if let Some(t) = tp2 {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        if let Some(t) = tp1 {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "set_i64" => {
                        let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let v = self
                            .compile_expr(&args[1].expr)?
                            .ok_or_else(|| "missing i64 value".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_set_i64,
                            self.module,
                            "div_rt_json_set_i64",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty, cl_types::I64],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, kp, kl, v]);
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "set_f64" => {
                        let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let v = self
                            .compile_expr(&args[1].expr)?
                            .ok_or_else(|| "missing f64 value".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_set_f64,
                            self.module,
                            "div_rt_json_set_f64",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty, cl_types::F64],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, kp, kl, v]);
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "set_bool" => {
                        let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let v = self
                            .compile_expr(&args[1].expr)?
                            .ok_or_else(|| "missing bool value".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_set_bool,
                            self.module,
                            "div_rt_json_set_bool",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty, cl_types::I8],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, kp, kl, v]);
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "set_null" => {
                        let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_set_null,
                            self.module,
                            "div_rt_json_set_null",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, kp, kl]);
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "set" => {
                        let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let child = self
                            .compile_expr(&args[1].expr)?
                            .ok_or_else(|| "missing json.Value child".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_set_val,
                            self.module,
                            "div_rt_json_set_val",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, kp, kl, child]);
                        if !is_borrowed_expr(&args[1].expr, self.typed) {
                            self.emit_drop_val(child, &Type::JsonValue)?;
                        }
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "push_str" => {
                        let (vp, vl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_push_str,
                            self.module,
                            "div_rt_json_push_str",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, vp, vl]);
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "push_i64" => {
                        let v = self
                            .compile_expr(&args[0].expr)?
                            .ok_or_else(|| "missing i64 value".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_push_i64,
                            self.module,
                            "div_rt_json_push_i64",
                            &[self.ptr_ty, cl_types::I64],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, v]);
                        return Ok(None);
                    }
                    "push_f64" => {
                        let v = self
                            .compile_expr(&args[0].expr)?
                            .ok_or_else(|| "missing f64 value".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_push_f64,
                            self.module,
                            "div_rt_json_push_f64",
                            &[self.ptr_ty, cl_types::F64],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, v]);
                        return Ok(None);
                    }
                    "push_bool" => {
                        let v = self
                            .compile_expr(&args[0].expr)?
                            .ok_or_else(|| "missing bool value".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_push_bool,
                            self.module,
                            "div_rt_json_push_bool",
                            &[self.ptr_ty, cl_types::I8],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, v]);
                        return Ok(None);
                    }
                    "push" => {
                        let child = self
                            .compile_expr(&args[0].expr)?
                            .ok_or_else(|| "missing json.Value child".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_push_val,
                            self.module,
                            "div_rt_json_push_val",
                            &[self.ptr_ty, self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr, child]);
                        if !is_borrowed_expr(&args[0].expr, self.typed) {
                            self.emit_drop_val(child, &Type::JsonValue)?;
                        }
                        return Ok(None);
                    }
                    "free" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.json_free,
                            self.module,
                            "div_rt_json_free",
                            &[self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[jptr]);
                        self.null_out_owned_var(target);
                        return Ok(None);
                    }
                    _ => {}
                }
            }

            // Instance methods on `tcp.Listener`, `tcp.Stream`, `db.Store`, `db.Redis`
            if let Type::Extern(ref ename) = recv_ty {
                match ename.as_str() {
                    "tcp.Listener" => {
                        let lptr = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing tcp.Listener pointer".to_string())?;
                        match field.name.as_str() {
                            "local_port" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tcp_listener_port,
                                    self.module,
                                    "div_rt_tcp_listener_port",
                                    &[self.ptr_ty],
                                    &[cl_types::I64],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                let call = self.builder.ins().call(cfn, &[lptr]);
                                return Ok(Some(self.builder.inst_results(call)[0]));
                            }
                            "accept" => {
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tcp_accept,
                                    self.module,
                                    "div_rt_tcp_accept",
                                    &[self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, lptr]);
                                return Ok(Some(out_res));
                            }
                            "close" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tcp_listener_close,
                                    self.module,
                                    "div_rt_tcp_listener_close",
                                    &[self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[lptr]);
                                self.null_out_owned_var(target);
                                return Ok(None);
                            }
                            _ => {}
                        }
                    }
                    "tcp.Stream" => {
                        let sptr = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing tcp.Stream pointer".to_string())?;
                        match field.name.as_str() {
                            "write" => {
                                let (dp, dl, td) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tcp_write,
                                    self.module,
                                    "div_rt_tcp_write",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, sptr, dp, dl]);
                                if let Some(t) = td {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "read_line" => {
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tcp_read_line,
                                    self.module,
                                    "div_rt_tcp_read_line",
                                    &[self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, sptr]);
                                return Ok(Some(out_res));
                            }
                            "read_bytes" => {
                                let max_len = self
                                    .compile_expr(&args[0].expr)?
                                    .ok_or_else(|| "missing read_bytes max_len".to_string())?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tcp_read_bytes,
                                    self.module,
                                    "div_rt_tcp_read_bytes",
                                    &[self.ptr_ty, self.ptr_ty, cl_types::I64],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, sptr, max_len]);
                                return Ok(Some(out_res));
                            }
                            "close" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tcp_stream_close,
                                    self.module,
                                    "div_rt_tcp_stream_close",
                                    &[self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[sptr]);
                                self.null_out_owned_var(target);
                                return Ok(None);
                            }
                            _ => {}
                        }
                    }
                    "db.Store" => {
                        let dptr = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing db.Store pointer".to_string())?;
                        match field.name.as_str() {
                            "set" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let (vp, vl, tv) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_set,
                                    self.module,
                                    "div_rt_db_set",
                                    &[
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                    ],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, dptr, kp, kl, vp, vl]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                if let Some(t) = tv {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "set_i64" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let v = self
                                    .compile_expr(&args[1].expr)?
                                    .ok_or_else(|| "missing db.set_i64 value".to_string())?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_set_i64,
                                    self.module,
                                    "div_rt_db_set_i64",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty, cl_types::I64],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, dptr, kp, kl, v]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "get" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_get,
                                    self.module,
                                    "div_rt_db_get",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, dptr, kp, kl]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "get_i64" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_get_i64,
                                    self.module,
                                    "div_rt_db_get_i64",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, dptr, kp, kl]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "has" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_has,
                                    self.module,
                                    "div_rt_db_has",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[cl_types::I8],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                let call = self.builder.ins().call(cfn, &[dptr, kp, kl]);
                                let res = self.builder.inst_results(call)[0];
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(res));
                            }
                            "delete" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_delete,
                                    self.module,
                                    "div_rt_db_delete",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, dptr, kp, kl]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "len" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_len,
                                    self.module,
                                    "div_rt_db_len",
                                    &[self.ptr_ty],
                                    &[cl_types::I64],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                let call = self.builder.ins().call(cfn, &[dptr]);
                                return Ok(Some(self.builder.inst_results(call)[0]));
                            }
                            "compact" => {
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_compact,
                                    self.module,
                                    "div_rt_db_compact",
                                    &[self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, dptr]);
                                return Ok(Some(out_res));
                            }
                            "close" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.db_close,
                                    self.module,
                                    "div_rt_db_close",
                                    &[self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[dptr]);
                                self.null_out_owned_var(target);
                                return Ok(None);
                            }
                            _ => {}
                        }
                    }
                    "db.Redis" => {
                        let rptr = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing db.Redis pointer".to_string())?;
                        match field.name.as_str() {
                            "ping" => {
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.redis_ping,
                                    self.module,
                                    "div_rt_redis_ping",
                                    &[self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, rptr]);
                                return Ok(Some(out_res));
                            }
                            "set" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let (vp, vl, tv) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.redis_set,
                                    self.module,
                                    "div_rt_redis_set",
                                    &[
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                    ],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, rptr, kp, kl, vp, vl]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                if let Some(t) = tv {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "get" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.redis_get,
                                    self.module,
                                    "div_rt_redis_get",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, rptr, kp, kl]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "incr" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.redis_incr,
                                    self.module,
                                    "div_rt_redis_incr",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, rptr, kp, kl]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "del" => {
                                let (kp, kl, tk) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.redis_del,
                                    self.module,
                                    "div_rt_redis_del",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, rptr, kp, kl]);
                                if let Some(t) = tk {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "close" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.redis_close,
                                    self.module,
                                    "div_rt_redis_close",
                                    &[self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[rptr]);
                                self.null_out_owned_var(target);
                                return Ok(None);
                            }
                            _ => {}
                        }
                    }
                    "pg.Client" => {
                        let cptr = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing pg.Client pointer".to_string())?;
                        match field.name.as_str() {
                            "ping" => {
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_ping,
                                    self.module,
                                    "div_rt_pg_ping",
                                    &[self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, cptr]);
                                return Ok(Some(out_res));
                            }
                            "exec" => {
                                let (sp, sl, ts) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_exec,
                                    self.module,
                                    "div_rt_pg_exec",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, cptr, sp, sl]);
                                if let Some(t) = ts {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "exec_param" => {
                                let (sp, sl, ts) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let (pp, pl, tp) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_exec_param,
                                    self.module,
                                    "div_rt_pg_exec_param",
                                    &[
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                    ],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, cptr, sp, sl, pp, pl]);
                                if let Some(t) = tp {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                if let Some(t) = ts {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "query" => {
                                let (sp, sl, ts) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_query,
                                    self.module,
                                    "div_rt_pg_query",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, cptr, sp, sl]);
                                if let Some(t) = ts {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "query_param" => {
                                let (sp, sl, ts) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let (pp, pl, tp) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_query_param,
                                    self.module,
                                    "div_rt_pg_query_param",
                                    &[
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                        self.ptr_ty,
                                    ],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, cptr, sp, sl, pp, pl]);
                                if let Some(t) = tp {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                if let Some(t) = ts {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "close" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_close,
                                    self.module,
                                    "div_rt_pg_close",
                                    &[self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[cptr]);
                                self.null_out_owned_var(target);
                                return Ok(None);
                            }
                            _ => {}
                        }
                    }
                    "pg.Rows" => {
                        let rptr = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing pg.Rows pointer".to_string())?;
                        match field.name.as_str() {
                            "len" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_rows_len,
                                    self.module,
                                    "div_rt_pg_rows_len",
                                    &[self.ptr_ty],
                                    &[cl_types::I64],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                let call = self.builder.ins().call(cfn, &[rptr]);
                                return Ok(Some(self.builder.inst_results(call)[0]));
                            }
                            "cols" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_rows_cols,
                                    self.module,
                                    "div_rt_pg_rows_cols",
                                    &[self.ptr_ty],
                                    &[cl_types::I64],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                let call = self.builder.ins().call(cfn, &[rptr]);
                                return Ok(Some(self.builder.inst_results(call)[0]));
                            }
                            "col_name" => {
                                let col = self
                                    .compile_expr(&args[0].expr)?
                                    .ok_or_else(|| "missing col index".to_string())?;
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_rows_col_name,
                                    self.module,
                                    "div_rt_pg_rows_col_name",
                                    &[self.ptr_ty, cl_types::I64],
                                    &[self.ptr_ty],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                let call = self.builder.ins().call(cfn, &[rptr, col]);
                                return Ok(Some(self.builder.inst_results(call)[0]));
                            }
                            "get_str" => {
                                let row = self
                                    .compile_expr(&args[0].expr)?
                                    .ok_or_else(|| "missing row index".to_string())?;
                                let col = self
                                    .compile_expr(&args[1].expr)?
                                    .ok_or_else(|| "missing col index".to_string())?;
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_rows_get_str,
                                    self.module,
                                    "div_rt_pg_rows_get_str",
                                    &[self.ptr_ty, cl_types::I64, cl_types::I64],
                                    &[self.ptr_ty],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                let call = self.builder.ins().call(cfn, &[rptr, row, col]);
                                return Ok(Some(self.builder.inst_results(call)[0]));
                            }
                            "get_i64" => {
                                let row = self
                                    .compile_expr(&args[0].expr)?
                                    .ok_or_else(|| "missing row index".to_string())?;
                                let col = self
                                    .compile_expr(&args[1].expr)?
                                    .ok_or_else(|| "missing col index".to_string())?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_rows_get_i64,
                                    self.module,
                                    "div_rt_pg_rows_get_i64",
                                    &[self.ptr_ty, self.ptr_ty, cl_types::I64, cl_types::I64],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, rptr, row, col]);
                                return Ok(Some(out_res));
                            }
                            "is_null" => {
                                let row = self
                                    .compile_expr(&args[0].expr)?
                                    .ok_or_else(|| "missing row index".to_string())?;
                                let col = self
                                    .compile_expr(&args[1].expr)?
                                    .ok_or_else(|| "missing col index".to_string())?;
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_rows_is_null,
                                    self.module,
                                    "div_rt_pg_rows_is_null",
                                    &[self.ptr_ty, cl_types::I64, cl_types::I64],
                                    &[cl_types::I8],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                let call = self.builder.ins().call(cfn, &[rptr, row, col]);
                                return Ok(Some(self.builder.inst_results(call)[0]));
                            }
                            "free" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.pg_rows_free,
                                    self.module,
                                    "div_rt_pg_rows_free",
                                    &[self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[rptr]);
                                self.null_out_owned_var(target);
                                return Ok(None);
                            }
                            _ => {}
                        }
                    }
                    "tls.Stream" => {
                        let tptr = self
                            .compile_expr(target)?
                            .ok_or_else(|| "missing tls.Stream pointer".to_string())?;
                        match field.name.as_str() {
                            "write" => {
                                let (dp, dl, td) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tls_write,
                                    self.module,
                                    "div_rt_tls_write",
                                    &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, tptr, dp, dl]);
                                if let Some(t) = td {
                                    self.emit_drop_val(t, &Type::OwnedString)?;
                                }
                                return Ok(Some(out_res));
                            }
                            "read_line" => {
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tls_read_line,
                                    self.module,
                                    "div_rt_tls_read_line",
                                    &[self.ptr_ty, self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, tptr]);
                                return Ok(Some(out_res));
                            }
                            "read_bytes" => {
                                let max_len = self
                                    .compile_expr(&args[0].expr)?
                                    .ok_or_else(|| "missing tls.Stream.read_bytes max_len".to_string())?;
                                let out_res = self.alloc_stack_bytes(16);
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tls_read_bytes,
                                    self.module,
                                    "div_rt_tls_read_bytes",
                                    &[self.ptr_ty, self.ptr_ty, cl_types::I64],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[out_res, tptr, max_len]);
                                return Ok(Some(out_res));
                            }
                            "close" => {
                                let id = LazyRuntimeFns::get_or_decl(
                                    &mut self.rt.tls_close,
                                    self.module,
                                    "div_rt_tls_close",
                                    &[self.ptr_ty],
                                    &[],
                                )?;
                                let cfn = self.module.declare_func_in_func(id, self.builder.func);
                                self.builder.ins().call(cfn, &[tptr]);
                                self.null_out_owned_var(target);
                                return Ok(None);
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }

            // Instance methods on `String`
            if recv_ty == Type::OwnedString {
                let sptr = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing String pointer".to_string())?;
                let temp_recv = !is_borrowed_expr(target, self.typed);
                match field.name.as_str() {
                    "push_str" => {
                        if self.expr_type(args[0].expr.span) == Type::OwnedString {
                            let other = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing String arg".to_string())?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.str_push_string,
                                self.module,
                                "div_rt_str_push_string",
                                &[self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[sptr, other]);
                            if !is_borrowed_expr(&args[0].expr, self.typed) {
                                self.emit_drop_val(other, &Type::OwnedString)?;
                            }
                        } else {
                            let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.str_push_str,
                                self.module,
                                "div_rt_str_push_str",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[sptr, p, l]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                        }
                        if temp_recv {
                            self.emit_drop_val(sptr, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "push_i64" => {
                        let v = self
                            .compile_expr(&args[0].expr)?
                            .ok_or_else(|| "missing i64 arg".to_string())?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.str_push_i64,
                            self.module,
                            "div_rt_str_push_i64",
                            &[self.ptr_ty, cl_types::I64],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[sptr, v]);
                        if temp_recv {
                            self.emit_drop_val(sptr, &Type::OwnedString)?;
                        }
                        return Ok(None);
                    }
                    "equals" => {
                        let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.str_equals,
                            self.module,
                            "div_rt_str_equals",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                            &[cl_types::I8],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[sptr, p, l]);
                        let res = self.builder.inst_results(call)[0];
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        if temp_recv {
                            self.emit_drop_val(sptr, &Type::OwnedString)?;
                        }
                        return Ok(Some(res));
                    }
                    "contains" => {
                        let (p, l, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.str_contains,
                            self.module,
                            "div_rt_str_contains",
                            &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                            &[cl_types::I8],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[sptr, p, l]);
                        let res = self.builder.inst_results(call)[0];
                        if let Some(t) = tp {
                            self.emit_drop_val(t, &Type::OwnedString)?;
                        }
                        if temp_recv {
                            self.emit_drop_val(sptr, &Type::OwnedString)?;
                        }
                        return Ok(Some(res));
                    }
                    "free" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.str_free,
                            self.module,
                            "div_rt_str_free",
                            &[self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[sptr]);
                        self.null_out_owned_var(target);
                        return Ok(None);
                    }
                    _ => {}
                }
            }

            // Instance methods on `Vec<T>`
            if let Some(elem_ty) = vec_elem_type(&recv_ty).cloned() {
                let vptr = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing Vec pointer".to_string())?;
                match field.name.as_str() {
                    "push" => {
                        let val = self
                            .compile_expr(&args[0].expr)?
                            .ok_or_else(|| "missing Vec.push value".to_string())?;
                        let packed = self.pack_to_u64(val, &elem_ty);
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.vec_push,
                            self.module,
                            "div_rt_vec_push",
                            &[self.ptr_ty, cl_types::I64],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[vptr, packed]);
                        if type_needs_drop(&elem_ty, self.typed) {
                            self.null_out_owned_var(&args[0].expr);
                        }
                        return Ok(None);
                    }
                    "pop" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.vec_pop,
                            self.module,
                            "div_rt_vec_pop",
                            &[self.ptr_ty],
                            &[cl_types::I64],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        let call = self.builder.ins().call(cfn, &[vptr]);
                        let raw = self.builder.inst_results(call)[0];
                        return Ok(Some(self.unpack_from_u64(raw, &elem_ty)));
                    }
                    "free" => {
                        let id = LazyRuntimeFns::get_or_decl(
                            &mut self.rt.vec_free,
                            self.module,
                            "div_rt_vec_free",
                            &[self.ptr_ty],
                            &[],
                        )?;
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[vptr]);
                        self.null_out_owned_var(target);
                        return Ok(None);
                    }
                    _ => {}
                }
            }

            // Instance methods on `HashMap<K, V>`
            if let Some((kty, vty)) = hashmap_kv_types(&recv_ty) {
                let kty = kty.clone();
                let vty = vty.clone();
                let is_str_key = matches!(kty, Type::Str | Type::OwnedString);
                let mptr = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing HashMap pointer".to_string())?;

                match field.name.as_str() {
                    "set" => {
                        let val = self
                            .compile_expr(&args[1].expr)?
                            .ok_or_else(|| "missing HashMap.set value".to_string())?;
                        let packed = self.pack_to_u64(val, &vty);
                        if is_str_key {
                            let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_str_set,
                                self.module,
                                "div_rt_map_str_set",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, cl_types::I64],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[mptr, kp, kl, packed]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                        } else {
                            let k = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing HashMap.set key".to_string())?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_i64_set,
                                self.module,
                                "div_rt_map_i64_set",
                                &[self.ptr_ty, cl_types::I64, cl_types::I64],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[mptr, k, packed]);
                        }
                        if type_needs_drop(&vty, self.typed) {
                            self.null_out_owned_var(&args[1].expr);
                        }
                        return Ok(None);
                    }
                    "get" => {
                        let raw = if is_str_key {
                            let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_str_get,
                                self.module,
                                "div_rt_map_str_get",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[cl_types::I64],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[mptr, kp, kl]);
                            let r = self.builder.inst_results(call)[0];
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            r
                        } else {
                            let k = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing HashMap.get key".to_string())?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_i64_get,
                                self.module,
                                "div_rt_map_i64_get",
                                &[self.ptr_ty, cl_types::I64],
                                &[cl_types::I64],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[mptr, k]);
                            self.builder.inst_results(call)[0]
                        };
                        return Ok(Some(self.unpack_from_u64(raw, &vty)));
                    }
                    "has" => {
                        let res = if is_str_key {
                            let (kp, kl, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_str_has,
                                self.module,
                                "div_rt_map_str_has",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[cl_types::I8],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[mptr, kp, kl]);
                            let r = self.builder.inst_results(call)[0];
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            r
                        } else {
                            let k = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing HashMap.has key".to_string())?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_i64_has,
                                self.module,
                                "div_rt_map_i64_has",
                                &[self.ptr_ty, cl_types::I64],
                                &[cl_types::I8],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[mptr, k]);
                            self.builder.inst_results(call)[0]
                        };
                        return Ok(Some(res));
                    }
                    "free" => {
                        let id = if is_str_key {
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_str_free,
                                self.module,
                                "div_rt_map_str_free",
                                &[self.ptr_ty],
                                &[],
                            )?
                        } else {
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.map_i64_free,
                                self.module,
                                "div_rt_map_i64_free",
                                &[self.ptr_ty],
                                &[],
                            )?
                        };
                        let cfn = self.module.declare_func_in_func(id, self.builder.func);
                        self.builder.ins().call(cfn, &[mptr]);
                        self.null_out_owned_var(target);
                        return Ok(None);
                    }
                    _ => {}
                }
            }

            // `std.http` Server / Request / Response native methods!
            if let Type::Extern(ref ename) = recv_ty {
                if ename == "http.Server" {
                    let srv_ptr = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing http.Server pointer".to_string())?;
                    match field.name.as_str() {
                        "get" | "post" | "put" | "delete" => {
                            let (pptr, plen, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let handler_ptr = self
                                .compile_expr(&args[1].expr)?
                                .ok_or_else(|| "missing route handler fn ptr".to_string())?;
                            let (slot, sym) = match field.name.as_str() {
                                "get" => (&mut self.rt.http_server_get, "div_rt_http_server_get"),
                                "post" => (&mut self.rt.http_server_post, "div_rt_http_server_post"),
                                "put" => (&mut self.rt.http_server_put, "div_rt_http_server_put"),
                                _ => (&mut self.rt.http_server_delete, "div_rt_http_server_delete"),
                            };
                            let id = LazyRuntimeFns::get_or_decl(
                                slot,
                                self.module,
                                sym,
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[self.ptr_ty],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self
                                .builder
                                .ins()
                                .call(cfn, &[srv_ptr, pptr, plen, handler_ptr]);
                            let res = self.builder.inst_results(call)[0];
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(res));
                        }
                        "listen" => {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_server_listen,
                                self.module,
                                "div_rt_http_server_listen",
                                &[self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[srv_ptr]);
                            return Ok(None);
                        }
                        "serve_n" => {
                            let count = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing serve_n count".to_string())?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_server_serve_n,
                                self.module,
                                "div_rt_http_server_serve_n",
                                &[self.ptr_ty, cl_types::I64],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[srv_ptr, count]);
                            return Ok(None);
                        }
                        _ => {}
                    }
                } else if ename == "http.Request" {
                    let req_ptr = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing http.Request pointer".to_string())?;
                    match field.name.as_str() {
                        "method" => {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_req_method,
                                self.module,
                                "div_rt_http_req_method",
                                &[self.ptr_ty],
                                &[self.ptr_ty],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[req_ptr]);
                            return Ok(Some(self.builder.inst_results(call)[0]));
                        }
                        "path" => {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_req_path,
                                self.module,
                                "div_rt_http_req_path",
                                &[self.ptr_ty],
                                &[self.ptr_ty],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[req_ptr]);
                            return Ok(Some(self.builder.inst_results(call)[0]));
                        }
                        "body" => {
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_req_body,
                                self.module,
                                "div_rt_http_req_body",
                                &[self.ptr_ty],
                                &[self.ptr_ty],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[req_ptr]);
                            return Ok(Some(self.builder.inst_results(call)[0]));
                        }
                        "query_i64" => {
                            let (kptr, klen, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_req_query_i64,
                                self.module,
                                "div_rt_http_req_query_i64",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[cl_types::I64],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            let call = self.builder.ins().call(cfn, &[req_ptr, kptr, klen]);
                            let res = self.builder.inst_results(call)[0];
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(res));
                        }
                        "query" => {
                            let (kptr, klen, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_req_query,
                                self.module,
                                "div_rt_http_req_query",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, req_ptr, kptr, klen]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "header" => {
                            let (nptr, nlen, tp) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_req_header,
                                self.module,
                                "div_rt_http_req_header",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, req_ptr, nptr, nlen]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(Some(out_res));
                        }
                        "json" => {
                            let out_res = self.alloc_stack_bytes(16);
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_req_json,
                                self.module,
                                "div_rt_http_req_json",
                                &[self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[out_res, req_ptr]);
                            return Ok(Some(out_res));
                        }
                        _ => {}
                    }
                } else if ename == "http.Response" {
                    let res_ptr = self
                        .compile_expr(target)?
                        .ok_or_else(|| "missing http.Response pointer".to_string())?;
                    match field.name.as_str() {
                        "header" => {
                            let (nptr, nlen, tp1) = self.compile_str_ptr_len_with_temp(&args[0].expr)?;
                            let (vptr, vlen, tp2) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_res_header,
                                self.module,
                                "div_rt_http_res_header",
                                &[self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[res_ptr, nptr, nlen, vptr, vlen]);
                            if let Some(t) = tp2 {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            if let Some(t) = tp1 {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(None);
                        }
                        "json" => {
                            let status = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing status".to_string())?;
                            let (bptr, blen, tp) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_res_json,
                                self.module,
                                "div_rt_http_res_json",
                                &[self.ptr_ty, cl_types::I64, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[res_ptr, status, bptr, blen]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(None);
                        }
                        "send_json" => {
                            let status = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing status".to_string())?;
                            let jval = self
                                .compile_expr(&args[1].expr)?
                                .ok_or_else(|| "missing json.Value".to_string())?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_res_send_json,
                                self.module,
                                "div_rt_http_res_send_json",
                                &[self.ptr_ty, cl_types::I64, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[res_ptr, status, jval]);
                            if !is_borrowed_expr(&args[1].expr, self.typed) {
                                self.emit_drop_val(jval, &Type::JsonValue)?;
                            }
                            return Ok(None);
                        }
                        "text" => {
                            let status = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing status".to_string())?;
                            let (bptr, blen, tp) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_res_text,
                                self.module,
                                "div_rt_http_res_text",
                                &[self.ptr_ty, cl_types::I64, self.ptr_ty, self.ptr_ty],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder.ins().call(cfn, &[res_ptr, status, bptr, blen]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(None);
                        }
                        "json_i64" => {
                            let status = self
                                .compile_expr(&args[0].expr)?
                                .ok_or_else(|| "missing status".to_string())?;
                            let (kptr, klen, tp) = self.compile_str_ptr_len_with_temp(&args[1].expr)?;
                            let val = self
                                .compile_expr(&args[2].expr)?
                                .ok_or_else(|| "missing value".to_string())?;
                            let id = LazyRuntimeFns::get_or_decl(
                                &mut self.rt.http_res_json_i64,
                                self.module,
                                "div_rt_http_res_json_i64",
                                &[
                                    self.ptr_ty,
                                    cl_types::I64,
                                    self.ptr_ty,
                                    self.ptr_ty,
                                    cl_types::I64,
                                ],
                                &[],
                            )?;
                            let cfn = self.module.declare_func_in_func(id, self.builder.func);
                            self.builder
                                .ins()
                                .call(cfn, &[res_ptr, status, kptr, klen, val]);
                            if let Some(t) = tp {
                                self.emit_drop_val(t, &Type::OwnedString)?;
                            }
                            return Ok(None);
                        }
                        _ => {}
                    }
                }
            }

            if let Some(struct_name) = table_struct_name(&recv_ty) {
                let table_ptr = self
                    .compile_expr(target)?
                    .ok_or_else(|| "missing table pointer".to_string())?;

                if field.name == "free" {
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.table_free,
                        self.module,
                        "div_rt_table_free",
                        &[self.ptr_ty],
                        &[],
                    )?;
                    let ffn = self.module.declare_func_in_func(id, self.builder.func);
                    self.builder.ins().call(ffn, &[table_ptr]);
                    self.null_out_owned_var(target);
                    return Ok(None);
                }

                if field.name == "push" {
                    let ExprKind::StructLit {
                        fields: init_fields,
                        ..
                    } = &args[0].expr.kind
                    else {
                        return Err("`Table.push` expects a struct literal in v0.1".to_string());
                    };
                    let flags = MemFlagsData::trusted();
                    let cur_len = self.builder.ins().load(cl_types::I64, flags, table_ptr, 0);
                    let cur_cap = self.builder.ins().load(cl_types::I64, flags, table_ptr, 8);
                    let need_grow =
                        self.builder
                            .ins()
                            .icmp(IntCC::SignedGreaterThanOrEqual, cur_len, cur_cap);

                    let grow_bb = self.builder.create_block();
                    let write_bb = self.builder.create_block();
                    self.builder
                        .ins()
                        .brif(need_grow, grow_bb, &[], write_bb, &[]);

                    self.builder.switch_to_block(grow_bb);
                    self.builder.seal_block(grow_bb);
                    let grow_id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.table_grow,
                        self.module,
                        "div_rt_table_grow",
                        &[self.ptr_ty],
                        &[],
                    )?;
                    let gfn = self.module.declare_func_in_func(grow_id, self.builder.func);
                    self.builder.ins().call(gfn, &[table_ptr]);
                    self.builder.ins().jump(write_bb, &[]);

                    self.builder.switch_to_block(write_bb);
                    self.builder.seal_block(write_bb);

                    let cols_ptr = self.builder.ins().load(self.ptr_ty, flags, table_ptr, 24);
                    let scale = self.builder.ins().iconst(self.ptr_ty, 8);
                    let byte_off = self.builder.ins().imul(cur_len, scale);

                    // Direct SoA column writes — ZERO intermediate struct allocation!
                    let field_positions: HashMap<String, i32> = self.typed.structs[&struct_name]
                        .fields
                        .iter()
                        .enumerate()
                        .map(|(i, (n, _))| (n.clone(), (i as i32) * 8))
                        .collect();

                    for finit in init_fields {
                        let col_off = field_positions[&finit.name.name];
                        let col_ptr =
                            self.builder
                                .ins()
                                .load(self.ptr_ty, flags, cols_ptr, col_off);
                        let cell_addr = self.builder.ins().iadd(col_ptr, byte_off);
                        let val = self
                            .compile_expr(&finit.value)?
                            .ok_or_else(|| format!("missing field `{}` value", finit.name.name))?;
                        self.builder.ins().store(flags, val, cell_addr, 0);
                    }

                    let new_len = self.builder.ins().iadd_imm_s(cur_len, 1);
                    self.builder.ins().store(flags, new_len, table_ptr, 0);
                    return Ok(None);
                }
            }
        }

        let ExprKind::Ident(fn_name) = &callee.kind else {
            return Err("indirect/method calls not yet supported in v0.1 codegen".to_string());
        };

        // Native `Ok(val)` / `Err(err)` constructors for `Result<T, E>` (16-byte stack slot)!
        if fn_name == "Ok" || fn_name == "Err" {
            let slot_ptr = self.alloc_stack_bytes(16);
            let flags = MemFlagsData::trusted();
            let tag_val = self
                .builder
                .ins()
                .iconst(cl_types::I64, if fn_name == "Ok" { 0 } else { 1 });
            self.builder.ins().store(flags, tag_val, slot_ptr, 0);
            if let Some(v) = self.compile_expr(&args[0].expr)? {
                self.builder.ins().store(flags, v, slot_ptr, 8);
                // Ownership of the wrapped payload transfers into the `Result` value!
                self.null_out_owned_var(&args[0].expr);
            }
            return Ok(Some(slot_ptr));
        }

        if fn_name == "live_allocs" {
            let id = LazyRuntimeFns::get_or_decl(
                &mut self.rt.live_allocs,
                self.module,
                "div_rt_live_allocs",
                &[],
                &[cl_types::I64],
            )?;
            let lfn = self.module.declare_func_in_func(id, self.builder.func);
            let call = self.builder.ins().call(lfn, &[]);
            return Ok(Some(self.builder.inst_results(call)[0]));
        }

        if fn_name == "black_box" {
            let arg_ty = self.expr_type(args[0].expr.span);
            let val = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `black_box` argument".to_string())?;
            if type_needs_drop(&arg_ty, self.typed) {
                self.null_out_owned_var(&args[0].expr);
            }
            match arg_ty {
                Type::F64 => {
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.black_box_f64,
                        self.module,
                        "div_rt_black_box_f64",
                        &[cl_types::F64],
                        &[cl_types::F64],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[val]);
                    return Ok(Some(self.builder.inst_results(call)[0]));
                }
                Type::I64 | Type::U64 => {
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.black_box_u64,
                        self.module,
                        "div_rt_black_box_u64",
                        &[cl_types::I64],
                        &[cl_types::I64],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[val]);
                    return Ok(Some(self.builder.inst_results(call)[0]));
                }
                Type::I32 | Type::U32 | Type::U16 | Type::U8 => {
                    let cl_ty = div_to_cl_type(&arg_ty, self.ptr_ty);
                    let ext = self.coerce_to_cl_int(val, arg_ty.is_signed_int(), cl_types::I64);
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.black_box_u64,
                        self.module,
                        "div_rt_black_box_u64",
                        &[cl_types::I64],
                        &[cl_types::I64],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[ext]);
                    let res = self.builder.inst_results(call)[0];
                    return Ok(Some(self.builder.ins().ireduce(cl_ty, res)));
                }
                Type::Bool => {
                    let ext = self.builder.ins().uextend(cl_types::I64, val);
                    let id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.black_box_u64,
                        self.module,
                        "div_rt_black_box_u64",
                        &[cl_types::I64],
                        &[cl_types::I64],
                    )?;
                    let cfn = self.module.declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(cfn, &[ext]);
                    let res = self.builder.inst_results(call)[0];
                    return Ok(Some(self.builder.ins().ireduce(cl_types::I8, res)));
                }
                _ => return Ok(Some(val)),
            }
        }

        // Controlled `unsafe` raw-memory & MMIO hardware intrinsics (zero runtime deps!)
        if fn_name == "addr_of" || fn_name == "slice_ptr" {
            let ptr = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| format!("missing `{fn_name}` argument"))?;
            return Ok(Some(ptr));
        }
        if fn_name == "ptr_read_u8" {
            let addr_raw = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_read_u8` address".to_string())?;
            let addr = self.coerce_to_cl_int(addr_raw, false, self.ptr_ty);
            let byte = self
                .builder
                .ins()
                .load(cl_types::I8, MemFlagsData::new(), addr, 0);
            let wide = self.builder.ins().uextend(cl_types::I64, byte);
            return Ok(Some(wide));
        }
        if fn_name == "ptr_write_u8" {
            let addr_raw = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_write_u8` address".to_string())?;
            let addr = self.coerce_to_cl_int(addr_raw, false, self.ptr_ty);
            let val_raw = self
                .compile_expr(&args[1].expr)?
                .ok_or_else(|| "missing `ptr_write_u8` value".to_string())?;
            let byte = self.coerce_to_cl_int(val_raw, false, cl_types::I8);
            self.builder
                .ins()
                .store(MemFlagsData::new(), byte, addr, 0);
            return Ok(None);
        }
        if fn_name == "ptr_read_u16" {
            let addr_raw = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_read_u16` address".to_string())?;
            let addr = self.coerce_to_cl_int(addr_raw, false, self.ptr_ty);
            let val = self
                .builder
                .ins()
                .load(cl_types::I16, MemFlagsData::new(), addr, 0);
            return Ok(Some(val));
        }
        if fn_name == "ptr_write_u16" {
            let addr_raw = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_write_u16` address".to_string())?;
            let addr = self.coerce_to_cl_int(addr_raw, false, self.ptr_ty);
            let val_raw = self
                .compile_expr(&args[1].expr)?
                .ok_or_else(|| "missing `ptr_write_u16` value".to_string())?;
            let val = self.coerce_to_cl_int(val_raw, false, cl_types::I16);
            self.builder
                .ins()
                .store(MemFlagsData::new(), val, addr, 0);
            return Ok(None);
        }
        if fn_name == "ptr_read_u32" {
            let addr_raw = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_read_u32` address".to_string())?;
            let addr = self.coerce_to_cl_int(addr_raw, false, self.ptr_ty);
            let val = self
                .builder
                .ins()
                .load(cl_types::I32, MemFlagsData::new(), addr, 0);
            return Ok(Some(val));
        }
        if fn_name == "ptr_write_u32" {
            let addr_raw = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_write_u32` address".to_string())?;
            let addr = self.coerce_to_cl_int(addr_raw, false, self.ptr_ty);
            let val_raw = self
                .compile_expr(&args[1].expr)?
                .ok_or_else(|| "missing `ptr_write_u32` value".to_string())?;
            let val = self.coerce_to_cl_int(val_raw, false, cl_types::I32);
            self.builder
                .ins()
                .store(MemFlagsData::new(), val, addr, 0);
            return Ok(None);
        }
        if fn_name == "ptr_read_u64" {
            let addr_raw = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_read_u64` address".to_string())?;
            let addr = self.coerce_to_cl_int(addr_raw, false, self.ptr_ty);
            let val = self
                .builder
                .ins()
                .load(cl_types::I64, MemFlagsData::new(), addr, 0);
            return Ok(Some(val));
        }
        if fn_name == "ptr_write_u64" {
            let addr_raw = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing `ptr_write_u64` address".to_string())?;
            let addr = self.coerce_to_cl_int(addr_raw, false, self.ptr_ty);
            let val_raw = self
                .compile_expr(&args[1].expr)?
                .ok_or_else(|| "missing `ptr_write_u64` value".to_string())?;
            let vty = self.expr_type(args[1].expr.span);
            let val = self.coerce_to_cl_int(val_raw, vty.is_signed_int(), cl_types::I64);
            self.builder
                .ins()
                .store(MemFlagsData::new(), val, addr, 0);
            return Ok(None);
        }

        if fn_name == "thread_id" {
            let id = LazyRuntimeFns::get_or_decl(
                &mut self.rt.thread_id,
                self.module,
                "div_rt_thread_id",
                &[],
                &[cl_types::I64],
            )?;
            let tfn = self.module.declare_func_in_func(id, self.builder.func);
            let call = self.builder.ins().call(tfn, &[]);
            return Ok(Some(self.builder.inst_results(call)[0]));
        }

        if fn_name == "sleep_ms" {
            let ms = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "missing sleep_ms argument".to_string())?;
            let id = LazyRuntimeFns::get_or_decl(
                &mut self.rt.sleep_ms,
                self.module,
                "div_rt_sleep_ms",
                &[cl_types::I64],
                &[],
            )?;
            let sfn = self.module.declare_func_in_func(id, self.builder.func);
            self.builder.ins().call(sfn, &[ms]);
            return Ok(None);
        }

        if fn_name == "now_ms" {
            let id = LazyRuntimeFns::get_or_decl(
                &mut self.rt.now_ms,
                self.module,
                "div_rt_now_ms",
                &[],
                &[cl_types::F64],
            )?;
            let tfn = self.module.declare_func_in_func(id, self.builder.func);
            let call = self.builder.ins().call(tfn, &[]);
            return Ok(Some(self.builder.inst_results(call)[0]));
        }

        if fn_name == "print" {
            for (idx, arg) in args.iter().enumerate() {
                if idx > 0 {
                    let sp_id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.print_space,
                        self.module,
                        "div_rt_print_space",
                        &[],
                        &[],
                    )?;
                    let sp = self.module.declare_func_in_func(sp_id, self.builder.func);
                    self.builder.ins().call(sp, &[]);
                }
                if matches!(arg.expr.kind, ExprKind::String(_))
                    || self.expr_type(arg.expr.span) == Type::Str
                {
                    let (ptr_val, len_val) = self.compile_str_ptr_len(&arg.expr)?;
                    let ps_id = LazyRuntimeFns::get_or_decl(
                        &mut self.rt.print_str,
                        self.module,
                        "div_rt_print_str",
                        &[self.ptr_ty, self.ptr_ty],
                        &[],
                    )?;
                    let pfn = self.module.declare_func_in_func(ps_id, self.builder.func);
                    self.builder.ins().call(pfn, &[ptr_val, len_val]);
                } else {
                    let ty = self.expr_type(arg.expr.span);
                    let raw_val = self
                        .compile_expr(&arg.expr)?
                        .ok_or_else(|| "print arg missing value".to_string())?;
                    let (val, rt_id) = match ty {
                        Type::OwnedString => (
                            raw_val,
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.print_string,
                                self.module,
                                "div_rt_print_string",
                                &[self.ptr_ty],
                                &[],
                            )?,
                        ),
                        Type::I64 | Type::I32 => (
                            self.coerce_to_cl_int(raw_val, true, cl_types::I64),
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.print_i64,
                                self.module,
                                "div_rt_print_i64",
                                &[cl_types::I64],
                                &[],
                            )?,
                        ),
                        Type::U64 | Type::U32 | Type::U16 | Type::U8 => (
                            self.coerce_to_cl_int(raw_val, false, cl_types::I64),
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.print_u64,
                                self.module,
                                "div_rt_print_u64",
                                &[cl_types::I64],
                                &[],
                            )?,
                        ),
                        Type::F64 => (
                            raw_val,
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.print_f64,
                                self.module,
                                "div_rt_print_f64",
                                &[cl_types::F64],
                                &[],
                            )?,
                        ),
                        Type::Bool => (
                            raw_val,
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.print_bool,
                                self.module,
                                "div_rt_print_bool",
                                &[cl_types::I8],
                                &[],
                            )?,
                        ),
                        _ => (
                            self.coerce_to_cl_int(raw_val, true, cl_types::I64),
                            LazyRuntimeFns::get_or_decl(
                                &mut self.rt.print_i64,
                                self.module,
                                "div_rt_print_i64",
                                &[cl_types::I64],
                                &[],
                            )?,
                        ),
                    };
                    let pfn = self.module.declare_func_in_func(rt_id, self.builder.func);
                    self.builder.ins().call(pfn, &[val]);
                    if !is_borrowed_expr(&arg.expr, self.typed) && type_needs_drop(&ty, self.typed) {
                        self.emit_drop_val(val, &ty)?;
                    }
                }
            }
            let nl_id = LazyRuntimeFns::get_or_decl(
                &mut self.rt.print_newline,
                self.module,
                "div_rt_print_newline",
                &[],
                &[],
            )?;
            let nl = self.module.declare_func_in_func(nl_id, self.builder.func);
            self.builder.ins().call(nl, &[]);
            return Ok(None);
        }

        if fn_name == "assert" {
            let cond = self
                .compile_expr(&args[0].expr)?
                .ok_or_else(|| "assert arg missing".to_string())?;
            let failed = if args.len() == 2 {
                let (mptr, mlen) = self.compile_str_ptr_len(&args[1].expr)?;
                let a_id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.assert_msg_fn,
                    self.module,
                    "div_rt_assert_msg",
                    &[cl_types::I8, self.ptr_ty, cl_types::I64],
                    &[cl_types::I8],
                )?;
                let afn = self.module.declare_func_in_func(a_id, self.builder.func);
                let call = self.builder.ins().call(afn, &[cond, mptr, mlen]);
                self.builder.inst_results(call)[0]
            } else {
                let a_id = LazyRuntimeFns::get_or_decl(
                    &mut self.rt.assert_fn,
                    self.module,
                    "div_rt_assert",
                    &[cl_types::I8],
                    &[cl_types::I8],
                )?;
                let afn = self.module.declare_func_in_func(a_id, self.builder.func);
                let call = self.builder.ins().call(afn, &[cond]);
                self.builder.inst_results(call)[0]
            };

            if self.in_test_fn {
                // Early-return cleanly from failing `test "..."` block without aborting the runner!
                let fail_bb = self.builder.create_block();
                let cont_bb = self.builder.create_block();
                self.builder.ins().brif(failed, fail_bb, &[], cont_bb, &[]);
                self.builder.switch_to_block(fail_bb);
                self.builder.seal_block(fail_bb);
                self.emit_drop_all_scopes()?;
                if self.thunk_return_mode {
                    let ret_v = self
                        .sret_ptr
                        .unwrap_or_else(|| self.builder.ins().iconst(cl_types::I64, 0));
                    self.builder.ins().return_(&[ret_v]);
                } else {
                    self.builder.ins().return_(&[]);
                }
                self.builder.switch_to_block(cont_bb);
                self.builder.seal_block(cont_bb);
            }
            return Ok(None);
        }

        let func_id = *self
            .fn_ids
            .get(fn_name)
            .ok_or_else(|| format!("unknown function `{fn_name}` in codegen"))?;
        let callee_params: Vec<ParamInfo> = self
            .typed
            .functions
            .get(fn_name)
            .map(|s| s.params.clone())
            .unwrap_or_default();
        let ret_ty = self
            .typed
            .functions
            .get(fn_name)
            .map(|s| s.ret.clone())
            .unwrap_or(Type::Void);

        let mut arg_vals = Vec::with_capacity(args.len() + 1);
        let mut temp_drops: Vec<(ClValue, Type)> = Vec::new();
        let sret_slot_ptr = if is_sret_type(&ret_ty) {
            let sz = aggregate_byte_size(&ret_ty, self.struct_layouts, self.typed);
            let ptr = self.alloc_stack_bytes(sz);
            arg_vals.push(ptr);
            Some(ptr)
        } else {
            None
        };

        for (idx, a) in args.iter().enumerate() {
            let arg_ty = self.expr_type(a.expr.span);
            let callee_is_take = callee_params
                .get(idx)
                .map(|p| p.mode == ParamMode::Take)
                .unwrap_or(false);
            if arg_ty == Type::Str {
                let (p, l, tp) = self.compile_str_ptr_len_with_temp(&a.expr)?;
                arg_vals.push(p);
                arg_vals.push(l);
                if let Some(t) = tp {
                    temp_drops.push((t, Type::OwnedString));
                }
            } else if is_slice_type(&arg_ty) {
                let ExprKind::Ident(sname) = &a.expr.kind else {
                    return Err("passing non-variable slice not yet supported".to_string());
                };
                let sv = self
                    .lookup_var(sname)
                    .ok_or_else(|| format!("unknown slice `{sname}`"))?;
                let lv = sv.len_var.ok_or_else(|| format!("slice `{sname}` missing len"))?;
                arg_vals.push(self.builder.use_var(sv.var));
                arg_vals.push(self.builder.use_var(lv));
            } else {
                let v_raw = self
                    .compile_expr(&a.expr)?
                    .ok_or_else(|| format!("missing arg value in call to `{fn_name}`"))?;
                let v = if let Some(param_info) = callee_params.get(idx) {
                    self.coerce_int(v_raw, &arg_ty, &param_info.ty)
                } else {
                    v_raw
                };
                arg_vals.push(v);
                if a.mode == ParamMode::Take || callee_is_take {
                    self.null_out_owned_var(&a.expr);
                } else if !is_borrowed_expr(&a.expr, self.typed) && type_needs_drop(&arg_ty, self.typed) {
                    temp_drops.push((v, arg_ty));
                }
            }
        }
        let local_callee = self.module.declare_func_in_func(func_id, self.builder.func);
        let call = self.builder.ins().call(local_callee, &arg_vals);
        let ret_res = if let Some(ptr) = sret_slot_ptr {
            Some(ptr)
        } else {
            self.builder.inst_results(call).first().copied()
        };
        for (tv, tty) in temp_drops {
            self.emit_drop_val(tv, &tty)?;
        }
        Ok(ret_res)
    }
}

fn parse_int_literal(raw: &str) -> Result<i64, String> {
    let clean = raw.replace('_', "");
    if let Some(neg) = clean.strip_prefix('-') {
        let mag = parse_unsigned_int_literal(neg)?;
        return Ok((mag as i64).wrapping_neg());
    }
    Ok(parse_unsigned_int_literal(&clean)? as i64)
}

fn parse_unsigned_int_literal(clean: &str) -> Result<u64, String> {
    if let Some(hex) = clean.strip_prefix("0x").or_else(|| clean.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| format!("invalid hex literal `{clean}`: {e}"))
    } else if let Some(bin) = clean.strip_prefix("0b").or_else(|| clean.strip_prefix("0B")) {
        u64::from_str_radix(bin, 2).map_err(|e| format!("invalid binary literal `{clean}`: {e}"))
    } else {
        clean
            .parse::<u64>()
            .map_err(|e| format!("invalid int literal `{clean}`: {e}"))
    }
}

fn extract_struct_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Struct { name, .. } => Some(name.clone()),
        Type::RegionRef { inner, .. } => extract_struct_name(inner),
        _ => None,
    }
}

fn collect_free_vars_block(
    block: &Block,
    bound: &mut HashSet<String>,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    let mut local_bound = bound.clone();
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Let { pattern, value, .. } => {
                collect_free_vars_expr(value, &mut local_bound, seen, out);
                if let Pattern::Ident { name, .. } = pattern {
                    local_bound.insert(name.name.clone());
                }
            }
            StmtKind::Assign { target, value, .. } => {
                collect_free_vars_expr(target, &mut local_bound, seen, out);
                collect_free_vars_expr(value, &mut local_bound, seen, out);
            }
            StmtKind::Return(Some(e)) => collect_free_vars_expr(e, &mut local_bound, seen, out),
            StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue => {}
            StmtKind::While { cond, body } => {
                collect_free_vars_expr(cond, &mut local_bound, seen, out);
                collect_free_vars_block(body, &mut local_bound, seen, out);
            }
            StmtKind::For {
                binding,
                iter,
                body,
            } => {
                collect_free_vars_expr(iter, &mut local_bound, seen, out);
                let mut fb = local_bound.clone();
                fb.insert(binding.name.clone());
                collect_free_vars_block(body, &mut fb, seen, out);
            }
            StmtKind::Expr(e) => collect_free_vars_expr(e, &mut local_bound, seen, out),
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_free_vars_expr(tail, &mut local_bound, seen, out);
    }
}

fn collect_free_vars_expr(
    expr: &Expr,
    bound: &mut HashSet<String>,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    match &expr.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::String(_)
        | ExprKind::InlineAsm { .. } => {}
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
        ExprKind::Region { body, .. }
        | ExprKind::Unsafe(body)
        | ExprKind::Block(body) => {
            collect_free_vars_block(body, bound, seen, out);
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use divc_lexer::lex;
    use divc_parser::parse;
    use divc_sema::check;
    use divc_vra::verify;
    use std::sync::Mutex;

    /// Serializes JIT tests that inspect global `div_rt_live_allocs()` so parallel
    /// test threads cannot create spurious +/-1 delta noise.
    static ALLOC_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn compile_test_jit(src: &str) -> CompiledProgram {
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);
        compile_jit(&checked.program, &checked.typed).expect("jit compile failed")
    }

    #[test]
    fn jit_executes_recursive_fib_natively() {
        let src = r#"
            fn fib(n: i64) -> i64 {
                if n <= 1 {
                    return n
                }
                return fib(n - 1) + fib(n - 2)
            }

            fn answer() -> i64 {
                let mut sum = 0
                for i in 0..10 {
                    sum += fib(i)
                }
                return sum
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("answer").unwrap(), 88);
    }

    #[test]
    fn jit_executes_inlined_o1_region_arena_allocations() {
        let src = r#"
            struct Point {
                x: i64,
                y: i64,
            }

            fn bench_arena() -> i64 {
                let mut total = 0
                for batch in 0..100 {
                    let batch_sum = region req {
                        let mut acc = 0
                        for i in 0..1000 {
                            let p = @req Point { x: i, y: i * 2 }
                            acc += p.x + p.y
                        }
                        acc
                    }
                    total += batch_sum
                }
                return total
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("bench_arena").unwrap(), 149_850_000);
    }

    #[test]
    fn jit_executes_zero_copy_slice_f64_loop_and_inplace_mutation() {
        let src = r#"
            @export(python, c)
            pub fn sum_discounted(prices: Slice<f64>, discount: f64) -> f64 {
                let factor = 1.0 - discount
                let mut total = 0.0
                for p in prices {
                    total += p * factor
                }
                return total
            }

            @export(python, c)
            pub fn apply_discount_inplace(mut prices: Slice<f64>, discount: f64) {
                let factor = 1.0 - discount
                for i in 0..prices.len {
                    prices[i] *= factor
                }
            }
        "#;
        let prog = compile_test_jit(src);
        let mut data = vec![100.0, 200.0, 300.0, 400.0];
        let total = prog
            .call_slice_f64_f64("sum_discounted", &data, 0.25)
            .unwrap();
        assert!((total - 750.0).abs() < 1e-9);

        prog.call_mut_slice_f64_f64("apply_discount_inplace", &mut data, 0.25)
            .unwrap();
        assert!((data[0] - 75.0).abs() < 1e-9);
        assert!((data[3] - 300.0).abs() < 1e-9);
    }

    #[test]
    fn aot_object_emits_valid_native_obj_for_exports() {
        let src = r#"
            @export(python, c)
            pub fn sum_discounted(prices: Slice<f64>, discount: f64) -> f64 {
                let factor = 1.0 - discount
                let mut total = 0.0
                for p in prices {
                    total += p * factor
                }
                return total
            }
        "#;
        let lexed = lex(src);
        let parsed = parse(src, &lexed.tokens);
        let checked = check(&parsed.program);
        let vra = verify(&parsed.program, &checked.typed);
        assert!(vra.diagnostics.is_empty());

        let out = compile_object(&parsed.program, &checked.typed, "pricing").unwrap();
        assert!(out.obj_bytes.len() > 100);
        assert_eq!(out.exported_fns.len(), 1);
        assert_eq!(out.exported_fns[0].name, "sum_discounted");
    }

    #[test]
    fn jit_executes_soa_table_columnar_scan() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            soa struct Account {
                id: i64,
                tier: i64,
                balance: f64,
                active: i64,
            }

            fn run_soa() -> i64 {
                let mut accounts: Table<Account> = Table.new(1000)
                for i in 0..1000 {
                    accounts.push(Account {
                        id: i,
                        tier: i % 3,
                        balance: 10.0,
                        active: i % 2,
                    })
                }
                let mut sum = 0.0
                for acc in accounts {
                    if acc.active != 0 {
                        sum += acc.balance
                    }
                }
                let count = accounts.len
                accounts.free()
                // 500 active accounts * 10.0 = 5000.0; verify count == 1000
                if sum > 4999.0 && sum < 5001.0 {
                    return count
                }
                return -1
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("run_soa").unwrap(), 1000);
    }

    #[test]
    fn jit_executes_enum_payloads_match_and_result_try_operator() {
        let src = r#"
            enum Shape {
                Point,
                Circle(f64),
                Rect(f64, f64),
            }

            fn make_rect(w: f64, h: f64) -> Shape {
                return Shape.Rect(w, h)
            }

            fn area(s: Shape) -> f64 {
                match s {
                    Shape.Point => 0.0,
                    Shape.Circle(r) => 3.0 * r * r,
                    Shape.Rect(w, h) => w * h,
                }
            }

            fn safe_div(a: i64, b: i64) -> Result<i64, i64> {
                if b == 0 {
                    return Err(400)
                }
                return Ok(a / b)
            }

            fn pipeline(x: i64, y: i64) -> Result<i64, i64> {
                let q = safe_div(x, y)?
                return Ok(q * 10)
            }

            fn run_all() -> i64 {
                let r = make_rect(6.0, 7.0)
                let a = area(r)
                assert(a > 41.9 && a < 42.1)

                let ok_val = match pipeline(100, 5) {
                    Ok(v) => v,
                    Err(code) => -code,
                }
                let err_val = match pipeline(100, 0) {
                    Ok(v) => v,
                    Err(code) => code,
                }
                // ok_val = 200, err_val = 400 -> 600
                return ok_val + err_val
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("run_all").unwrap(), 600);
    }

    #[test]
    fn jit_executes_string_vec_and_hashmap() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            fn test_collections() -> i64 {
                let mut s = String.from("DIV")
                s.push_str(" v0.2-")
                s.push_i64(2)
                assert(s.contains("v0.2"))
                assert(s.equals("DIV v0.2-2"))
                let slen = s.len
                s.free()

                let mut nums: Vec<i64> = Vec.new()
                for i in 0..10 {
                    nums.push(i * 2)
                }
                nums[0] = 100
                let popped = nums.pop()
                let mut sum = 0
                for x in nums {
                    sum += x
                }
                nums.free()

                let mut scores: HashMap<str, i64> = HashMap.new()
                scores.set("divo", 500)
                scores.set("rust", 200)
                scores.set("divo", 600)
                assert(scores.has("divo"))
                assert(!scores.has("java"))
                let d = scores.get("divo")
                let mlen = scores.len
                scores.free()

                // slen=10, popped=18, sum=(100+2+4+6+8+10+12+14+16)=172, d=600, mlen=2 -> 802
                return slen + popped + sum + d + mlen
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("test_collections").unwrap(), 802);
    }

    #[test]
    fn jit_executes_builtin_test_suite_and_recovers_from_failure() {
        let src = r#"
            fn square(n: i64) -> i64 { return n * n }

            test "square works for positive and negative" {
                assert(square(5) == 25)
                assert(square(-4) == 16)
            }

            test "intentional failure with custom message" {
                region scratch {
                    let _ = @scratch 123
                    assert(square(3) == 999, "3 squared is 9, not 999")
                    // Must exit early and never reach below:
                    assert(false, "unreachable")
                }
            }

            test "subsequent test still runs cleanly" {
                assert(square(10) == 100)
            }
        "#;
        let lexed = divc_lexer::lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = divc_parser::parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = divc_sema::check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = divc_vra::verify(&parsed.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let suite = compile_jit_tests(&parsed.program, &checked.typed).unwrap();
        assert_eq!(suite.test_count(), 3);
        let results = suite.run_all(None);
        assert_eq!(results.len(), 3);
        assert!(results[0].passed);
        assert!(!results[1].passed);
        assert_eq!(results[1].error.as_deref(), Some("3 squared is 9, not 999"));
        assert!(results[2].passed);
    }

    #[test]
    fn jit_executes_generics_interfaces_and_mut_self_methods() {
        let src = r#"
            interface Measurable {
                fn score(self) -> f64
            }

            struct Pair<A, B> {
                first: A,
                second: B,
            }

            enum Maybe<T> {
                None,
                Some(T),
            }

            struct Circle {
                radius: f64,
            }

            struct Rect {
                w: f64,
                h: f64,
            }

            impl<A, B> Pair<A, B> {
                fn get_first(self) -> A { return self.first }
                fn get_second(self) -> B { return self.second }
            }

            impl Circle {
                fn scale(mut self, factor: f64) {
                    self.radius = self.radius * factor
                }
            }

            impl Measurable for Circle {
                fn score(self) -> f64 { return self.radius * self.radius * 3.0 }
            }

            impl Measurable for Rect {
                fn score(self) -> f64 { return self.w * self.h }
            }

            fn identity<T>(x: T) -> T {
                return x
            }

            fn swap<A, B>(p: Pair<A, B>) -> Pair<B, A> {
                return Pair<B, A> { first: p.second, second: p.first }
            }

            fn unwrap_or<T>(m: Maybe<T>, fallback: T) -> T {
                return match m {
                    Maybe.Some(v) => v,
                    Maybe.None => fallback,
                }
            }

            fn higher_score<T: Measurable>(a: T, b: T) -> f64 {
                let sa = a.score()
                let sb = b.score()
                if sa > sb { return sa }
                return sb
            }

            fn run_generics() -> i64 {
                // Multi-type instantiation of `identity<T>` (tests zero span collisions!)
                let i = identity(40)
                let f = identity(2.0)
                assert(f > 1.9 && f < 2.1)

                // Generic struct + generic impl methods + generic swap
                let p = Pair<i64, f64> { first: 10, second: 5.0 }
                let q = swap(p)
                assert(q.get_first() > 4.9 && q.get_first() < 5.1)
                let swapped_second = q.get_second() // 10

                // Generic enum `Maybe<i64>` with inferred & explicit variants
                let m1 = Maybe.Some(25)
                let m2: Maybe<i64> = Maybe.None
                let v1 = unwrap_or(m1, 0)   // 25
                let v2 = unwrap_or(m2, 7)   // 7

                // In-place `mut self` method + interface bound `T: Measurable`
                let mut c1 = Circle { radius: 2.0 }
                c1.scale(2.0) // radius becomes 4.0 -> score = 48.0
                let c2 = Circle { radius: 3.0 } // score = 27.0
                let best_c = higher_score(c1, c2)
                assert(best_c > 47.9 && best_c < 48.1)

                let r1 = Rect { w: 4.0, h: 5.0 } // 20.0
                let r2 = Rect { w: 6.0, h: 7.0 } // 42.0
                let best_r = higher_score(r1, r2)
                assert(best_r > 41.9 && best_r < 42.1)

                // 40 + 10 + 25 + 7 = 82
                return i + swapped_second + v1 + v2
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("run_generics").unwrap(), 82);
    }

    #[test]
    fn jit_raii_auto_drop_zero_leaks_and_zero_double_free() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            soa struct Metric {
                id: i64,
                val: i64,
            }

            fn inspect_str(s: String) -> i64 {
                return s.len
            }

            fn consume_str(take s: String) -> i64 {
                return s.len
            }

            fn forward_str(take s: String) -> String {
                return s
            }

            fn pick_branch(flag: bool) -> String {
                let a = String.from("alpha")
                let b = String.from("beta_longer")
                if flag {
                    a
                } else {
                    b
                }
            }

            fn make_result_str(ok: bool) -> Result<String, i64> {
                if ok {
                    let mut s = String.from("payload")
                    s.push_str("_ok")
                    return Ok(s)
                }
                return Err(503)
            }

            fn try_propagation_with_locals(succeed: bool) -> Result<i64, i64> {
                let guard_str = String.from("must_drop_even_on_try_err")
                let mut guard_vec: Vec<i64> = Vec.new()
                guard_vec.push(42)
                let txt = make_result_str(succeed)?
                return Ok(txt.len + guard_str.len + guard_vec[0])
            }

            fn early_return_with_locals(stop: bool) -> i64 {
                let s = String.from("early_ret_string")
                let mut v: Vec<i64> = Vec.new()
                v.push(10)
                if stop {
                    let inner = String.from("inner_early")
                    return inner.len + s.len
                }
                return v[0]
            }

            fn torture_raii() -> i64 {
                let before = live_allocs()
                let mut acc = 0

                // 1. 200-iteration loop allocating String + Vec + HashMap(str) + HashMap(i64) + Table<SoA>
                //    with ZERO `.free()` calls, plus shadowing, reassignment, temporary drops, break & continue!
                for i in 0..200 {
                    let mut s = String.from("iter_")
                    s.push_i64(i)
                    // Shadowing in same scope (first allocation MUST still be dropped!)
                    let dup = String.from("shadow_1")
                    let dup = String.from("shadow_2")
                    acc += dup.len

                    // Reassignment overwrite (old string MUST be dropped!)
                    s = String.from("reassigned")
                    // Temporary arg & temporary receiver method/field drops!
                    s.push_str(String.from("_rhs_temp"))
                    assert(String.from("temp_recv").equals(String.from("temp_recv")))
                    acc += String.from("temp_len").len

                    // Temporary ignored expression (MUST be dropped!)
                    String.from("ignored_temp")

                    // Temporary passed to borrowed `in` param (caller MUST drop!)
                    acc += inspect_str(String.from("borrowed_temp"))

                    let mut v: Vec<i64> = Vec.new()
                    v.push(i)
                    let mut m1: HashMap<str, i64> = HashMap.new()
                    m1.set(String.from("temp_key"), i)
                    assert(m1.has(String.from("temp_key")))
                    acc += m1.get(String.from("temp_key"))
                    let mut m2: HashMap<i64, i64> = HashMap.new()
                    m2.set(i, i * 2)
                    let mut t: Table<Metric> = Table.new(4)
                    t.push(Metric { id: i, val: 1 })

                    // Positive-control assertion: counter MUST genuinely be >= before + 6 while alive!
                    if i == 0 {
                        assert(live_allocs() >= before + 6)
                    }

                    if i == 10 {
                        let c_temp = String.from("continue_drop")
                        acc += c_temp.len
                        continue
                    }
                    if i == 150 {
                        let b_temp = String.from("break_drop")
                        acc += b_temp.len
                        break
                    }
                    acc += s.len + v.len + m1.len + m2.len + t.len
                }

                // 2. Ownership transfers: `take`, forwarding, dynamic branch return
                let moved = String.from("consumed")
                acc += consume_str(take moved)
                let fwd = forward_str(take String.from("forwarded"))
                acc += fwd.len
                let p1 = pick_branch(true)
                let p2 = pick_branch(false)
                acc += p1.len + p2.len

                // 3. Early return + `?` early error propagation + `match` variants & wildcards
                acc += early_return_with_locals(true)
                acc += early_return_with_locals(false)
                let r_ok = match try_propagation_with_locals(true) {
                    Ok(n) => n,
                    Err(e) => -e,
                }
                let r_err = match try_propagation_with_locals(false) {
                    Ok(n) => n,
                    Err(e) => e,
                }
                acc += r_ok + r_err

                // 4. Match returning owned String, wildcard Ok(_), wildcard _, and unmatched Result<String, i64>
                let extracted = match make_result_str(true) {
                    Ok(s) => s,
                    Err(_) => String.from("fallback"),
                }
                acc += extracted.len
                let _ = match make_result_str(true) {
                    Ok(_) => 1,
                    Err(_) => 0,
                }
                let _ = match make_result_str(true) {
                    Err(_) => 0,
                    _ => 1,
                }
                let unused_res = make_result_str(true)

                // 5. Backwards compatibility: manual `.free()` MUST NOT double-free at scope exit!
                let manual_s = String.from("manual")
                let mut manual_v: Vec<i64> = Vec.new()
                manual_v.push(1)
                let mut manual_m: HashMap<str, i64> = HashMap.new()
                manual_m.set("a", 1)
                let mut manual_t: Table<Metric> = Table.new(2)
                manual_t.push(Metric { id: 1, val: 2 })
                manual_s.free()
                manual_v.free()
                manual_m.free()
                manual_t.free()

                // Return the delta INSIDE this block before `fwd`, `p1`, `p2`, `extracted`, `unused_res` drop;
                // use a helper block so ALL locals drop BEFORE reading `after`!
                return acc - acc + (before - before)
            }

            fn measure_leak_delta() -> i64 {
                let before = live_allocs()
                let _ = torture_raii()
                let after = live_allocs()
                return after - before
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(
            prog.call_i64("measure_leak_delta").unwrap(),
            0,
            "RAII auto-drop leaked heap allocations!"
        );

        // Also verify failing `test "..."` block drops owned locals before early-returning!
        let test_src = r#"
            test "failing test cleans up heap allocations" {
                let s = String.from("allocated_before_fail")
                let mut v: Vec<i64> = Vec.new()
                v.push(99)
                assert(s.len == 99999, "intentional failure")
            }
        "#;
        let lexed = divc_lexer::lex(test_src);
        let parsed = divc_parser::parse(test_src, &lexed.tokens);
        let checked = divc_sema::check(&parsed.program);
        let vra = divc_vra::verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);
        let suite = compile_jit_tests(&checked.program, &checked.typed).unwrap();
        let before = div_rt::div_rt_live_allocs();
        let results = suite.run_all(None);
        let after = div_rt::div_rt_live_allocs();
        assert_eq!(results.len(), 1);
        assert!(!results[0].passed);
        assert_eq!(
            after - before,
            0,
            "failing test leaked owned heap allocations!"
        );
    }

    #[test]
    fn jit_executes_std_fs_and_std_env_with_zero_leaks() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp_path = std::env::temp_dir()
            .join(format!("div_jit_fs_test_{}.txt", std::process::id()))
            .to_string_lossy()
            .replace('\\', "/");

        let src = format!(
            r#"
            import std.fs
            import std.env

            fn run_io_pipeline() -> Result<i64, i64> {{
                let path = "{tmp_path}"
                let written = fs.write_string(path, "Hello DIV ")?
                assert(fs.exists(path))
                let appended = fs.append_string(path, String.from("v0.4.1"))?
                let content = fs.read_to_string(path)?
                assert(content.equals("Hello DIV v0.4.1"))
                assert(content.contains("v0.4.1"))
                let removed = fs.remove(path)?
                assert(!fs.exists(path))

                // Reading missing file returns Err(404)
                let err_code = match fs.read_to_string(path) {{
                    Ok(_) => 0,
                    Err(code) => code,
                }}
                assert(err_code == 404)

                // Environment variables + CWD + args
                env.set("DIV_JIT_TEST_VAR", String.from("raii_rocks"))
                let env_val = env.get("DIV_JIT_TEST_VAR")?
                assert(env_val.equals("raii_rocks"))

                let missing_env = match env.get("DIV_DEFINITELY_MISSING_KEY_XYZ") {{
                    Ok(_) => 0,
                    Err(code) => code,
                }}
                assert(missing_env == 404)

                let cwd = env.cwd()?
                assert(cwd.len > 0)
                let argc = env.args_count()
                assert(argc >= 1)
                let arg0 = env.arg(0)?
                assert(arg0.len > 0)

                // written=10, appended=6, content.len=16, removed=1 -> 33
                return Ok(written + appended + content.len + removed)
            }}

            fn run_and_check_leaks() -> i64 {{
                let before = live_allocs()
                let total = match run_io_pipeline() {{
                    Ok(v) => v,
                    Err(e) => -e,
                }}
                let after = live_allocs()
                assert(after == before)
                return total
            }}
        "#
        );

        let prog = compile_test_jit(&src);
        assert_eq!(prog.call_i64("run_and_check_leaks").unwrap(), 33);
    }

    #[test]
    fn jit_executes_std_json_parse_build_nested_and_zero_leaks() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            import std.json

            fn run_json_iteration(iter: i64) -> Result<i64, i64> {
                let before_iter = live_allocs()
                let raw = "{\"user\":\"Divo\",\"age\":28,\"rating\":4.75,\"active\":true,\"meta\":{\"scores\":[10,20,30],\"tags\":[\"fast\",\"safe\"]},\"empty\":null}"
                let doc = json.parse(raw)?
                assert(doc.len == 6)
                assert(doc.has("user"))
                assert(!doc.has("ghost"))

                let user = doc.get_str("user")?
                assert(user.equals("Divo"))
                let age = doc.get_i64("age")?
                let rating = doc.get_f64("rating")?
                assert(rating > 4.74 && rating < 4.76)
                let active = doc.get_bool("active")?
                assert(active)

                // Nested object & array indexing
                let meta = doc.get("meta")?
                let scores = meta.get("scores")?
                assert(scores.len == 3)
                let s1 = scores.at_i64(1)?
                let s2_val = scores.at(2)?
                let s2 = s2_val.as_i64()?
                let tags = meta.get("tags")?
                let t0 = tags.at_str(0)?
                assert(t0.equals("fast"))

                // Null & error codes (404 missing, 400 type mismatch & invalid syntax)
                let nil_v = doc.get("empty")?
                assert(nil_v.is_null())
                let missing_code = match doc.get_i64("nope") {
                    Ok(_) => 0,
                    Err(c) => c,
                }
                assert(missing_code == 404)
                let wrong_type = match doc.get_i64("user") {
                    Ok(_) => 0,
                    Err(c) => c,
                }
                assert(wrong_type == 400)
                let bad_syntax = match json.parse("{invalid") {
                    Ok(_) => 0,
                    Err(c) => c,
                }
                assert(bad_syntax == 400)

                // Chained temporary receiver + temporary arg drops
                let chained = json.parse("{\"k\":\"chained_ok\"}")?.get_str(String.from("k"))?
                assert(chained.equals("chained_ok"))

                // Positive control: multiple json.Value & String allocations MUST be live right now!
                if iter == 0 {
                    assert(live_allocs() >= before_iter + 6)
                }

                // Builder & deterministic stringify roundtrip
                let mut out = json.object()
                out.set_str("owner", user)
                out.set_i64("sum", age + s1 + s2)
                out.set_f64("rating", rating)
                out.set_bool("ok", true)
                out.set_null("opt")

                let mut arr = json.array()
                arr.push_str("div")
                arr.push_i64(iter)
                arr.push_f64(1.5)
                arr.push_bool(false)
                out.set("items", arr)
                // Also test temporary json.Value child dropped cleanly!
                out.set("empty_obj", json.object())

                let text = out.stringify()
                assert(text.contains("\"owner\":\"Divo\""))
                assert(text.contains("\"sum\":78"))

                // Re-parse our own serialized JSON!
                let roundtrip = json.parse(text)?
                let rt_sum = roundtrip.get_i64("sum")?
                return Ok(rt_sum)
            }

            fn stress_json() -> i64 {
                let before = live_allocs()
                let mut acc = 0
                for i in 0..50 {
                    let v = match run_json_iteration(i) {
                        Ok(n) => n,
                        Err(e) => -e,
                    }
                    acc += v
                }
                let after = live_allocs()
                assert(after == before)
                return acc
            }
        "#;
        let prog = compile_test_jit(src);
        // 50 * 78 = 3900, and 0 leaked allocations across 50 iterations!
        assert_eq!(prog.call_i64("stress_json").unwrap(), 3900);
    }

    #[test]
    fn jit_executes_live_tcp_rest_api_get_post_headers_json_and_zero_leaks() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::thread;
        use std::time::Duration;

        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Pick an ephemeral free localhost port dynamically
        let port = {
            let probe = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
            probe.local_addr().unwrap().port()
        };
        let addr = format!("127.0.0.1:{port}");

        let src = format!(
            r#"
            import std.http
            import std.json

            fn handle_health(req: http.Request, mut res: http.Response) {{
                let tag = match req.query("tag") {{
                    Ok(v) => v,
                    Err(_) => String.from("default"),
                }}
                let method = req.method()
                let path = req.path()

                let mut out = json.object()
                out.set_bool("ok", true)
                out.set_str("method", method)
                out.set_str("path", path)
                res.header("X-Mode", tag)
                res.send_json(200, out)
            }}

            fn handle_create_order(req: http.Request, mut res: http.Response) {{
                let api_key = match req.header("x-api-key") {{
                    Ok(k) => k,
                    Err(_) => {{
                        res.json(401, "{{\"error\":\"unauthorized\"}}")
                        return
                    }}
                }}

                let body_json = match req.json() {{
                    Ok(v) => v,
                    Err(_) => {{
                        res.json(400, "{{\"error\":\"bad_json\"}}")
                        return
                    }}
                }}

                let item = match body_json.get_str("item") {{
                    Ok(s) => s,
                    Err(_) => String.from("unknown"),
                }}
                let qty = match body_json.get_i64("qty") {{
                    Ok(n) => n,
                    Err(_) => 0,
                }}
                let price = match body_json.get_f64("price") {{
                    Ok(p) => p,
                    Err(_) => 0.0,
                }}

                let mut out = json.object()
                out.set_str("status", "created")
                out.set_str("item", item)
                out.set_i64("qty", qty)
                out.set_f64("unit_price", price)
                out.set_str("auth", api_key)

                res.header("X-Powered-By", "DIV-v0.4.2")
                res.send_json(201, out)
            }}

            fn run_rest_server() -> i64 {{
                http.Server.new("{addr}")
                    .get("/health", handle_health)
                    .post("/api/orders", handle_create_order)
                    .serve_n(5)
                return 1
            }}
        "#
        );

        let prog = compile_test_jit(&src);
        let before = div_rt::div_rt_live_allocs();

        // Spawn real compiled DIV REST server on background thread (serves 5 real TCP requests!)
        let server_thread = thread::spawn(move || {
            assert_eq!(prog.call_i64("run_rest_server").unwrap(), 1);
        });

        // Connect with tiny retry loop until server binds
        let mut stream = loop {
            match TcpStream::connect(&addr) {
                Ok(s) => break s,
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

        fn read_http_response(stream: &mut TcpStream) -> String {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).expect("read http response");
                assert!(n > 0, "unexpected EOF before complete HTTP response");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let hdrs = std::str::from_utf8(&buf[..split]).unwrap();
                    let cl: usize = hdrs
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                v.trim().parse().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    if buf.len() >= split + 4 + cl {
                        return String::from_utf8(buf[..split + 4 + cl].to_vec()).unwrap();
                    }
                }
            }
        }

        // 1. GET /health?tag=prod (same Keep-Alive TCP socket!)
        stream
            .write_all(b"GET /health?tag=prod HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let r1 = read_http_response(&mut stream);
        assert!(r1.starts_with("HTTP/1.1 200 OK\r\n"), "r1={r1}");
        assert!(r1.contains("X-Mode: prod\r\n"), "r1={r1}");
        assert!(
            r1.ends_with(r#"{"ok":true,"method":"GET","path":"/health"}"#),
            "r1={r1}"
        );

        // 2. POST /api/orders with split TCP writes + JSON body + custom X-Api-Key header!
        let post_body = r#"{"item":"keyboard","qty":3,"price":150.5}"#;
        let post_hdr = format!(
            "POST /api/orders HTTP/1.1\r\nHost: localhost\r\nX-Api-Key: div-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            post_body.len()
        );
        stream.write_all(post_hdr.as_bytes()).unwrap();
        stream.flush().unwrap();
        thread::sleep(Duration::from_millis(5));
        stream.write_all(post_body.as_bytes()).unwrap();
        let r2 = read_http_response(&mut stream);
        assert!(r2.starts_with("HTTP/1.1 201 Created\r\n"), "r2={r2}");
        assert!(r2.contains("X-Powered-By: DIV-v0.4.2\r\n"), "r2={r2}");
        assert!(
            r2.ends_with(
                r#"{"status":"created","item":"keyboard","qty":3,"unit_price":150.5,"auth":"div-secret"}"#
            ),
            "r2={r2}"
        );

        // 3. POST /api/orders WITHOUT X-Api-Key -> 401 Unauthorized
        let req3 = "POST /api/orders HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}";
        stream.write_all(req3.as_bytes()).unwrap();
        let r3 = read_http_response(&mut stream);
        assert!(r3.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "r3={r3}");

        // 4. POST /api/orders WITH invalid JSON -> 400 Bad Request
        let bad_body = "{broken";
        let req4 = format!(
            "POST /api/orders HTTP/1.1\r\nHost: localhost\r\nX-Api-Key: k\r\nContent-Length: {}\r\n\r\n{}",
            bad_body.len(),
            bad_body
        );
        stream.write_all(req4.as_bytes()).unwrap();
        let r4 = read_http_response(&mut stream);
        assert!(r4.starts_with("HTTP/1.1 400 Bad Request\r\n"), "r4={r4}");

        // 5. DELETE /health (wrong method for existing path!) -> 405 Method Not Allowed
        stream
            .write_all(b"DELETE /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let r5 = read_http_response(&mut stream);
        assert!(
            r5.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "r5={r5}"
        );

        drop(stream);
        server_thread.join().expect("server thread cleanly exited");

        let after = div_rt::div_rt_live_allocs();
        assert_eq!(
            after - before,
            0,
            "live TCP REST API server leaked heap allocations!"
        );
    }

    #[test]
    fn jit_executes_parallel_structured_scope_nested_sret_and_zero_leaks() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            struct PairResult {
                label: String,
                value: i64,
            }

            fn make_greeting(prefix: str, id: i64) -> Result<String, i64> {
                let mut s = String.from(prefix)
                s.push_i64(id)
                return Ok(s)
            }

            fn early_return_inside_scope() -> i64 {
                scope |s| {
                    let t = s.spawn(|| {
                        sleep_ms(10)
                        return 77
                    })
                    if true {
                        // Must STILL run `div_rt_scope_exit` & free `t` before returning!
                        return t.join()
                    }
                    0
                }
            }

            fn run_concurrency_torture() -> i64 {
                let before = live_allocs()
                let base = 100
                let tag = "worker_"
                let cfg = shared.new(String.from("DIV_CONCUR"))

                // 1. Real multi-core parallel execution: 4 tasks x 50ms sleep = ~55ms (NOT 200ms!)
                let t0 = now_ms()
                let par_sum = scope |s| {
                    let a = s.spawn(|| {
                        sleep_ms(50)
                        return base + 1 + cfg.get().len
                    })
                    let b = s.spawn(|| {
                        sleep_ms(50)
                        return base + 2 + cfg.get().len
                    })
                    let c = s.spawn(|| {
                        sleep_ms(50)
                        return base + 3 + cfg.get().len
                    })
                    let d = s.spawn(|| {
                        sleep_ms(50)
                        return base + 4 + cfg.get().len
                    })
                    // Also test fire-and-forget unjoined task (scope MUST wait & drop Task handle!)
                    s.spawn(|| {
                        let tmp = String.from("unjoined_worker_alloc")
                        assert(tmp.len == 21)
                    })
                    a.join() + b.join() + c.join() + d.join()
                }
                let elapsed = now_ms() - t0
                assert(elapsed < 175.0, "expected real parallel execution (<175ms for 4x50ms)")
                // Each task returns 100 + k + 10 -> 111 + 112 + 113 + 114 = 450
                assert(par_sum == 450)
                // All child `shared<String>` clones MUST have dropped back to ref_count == 1!
                assert(cfg.ref_count() == 1)

                // 2. Nested `scope |inner|` (proves work-stealing deadlock-freedom!) + sret Struct & Result returns!
                let nested_sum = scope |outer| {
                    let t1 = outer.spawn(|| {
                        return scope |inner| {
                            let sub1 = inner.spawn(|| PairResult {
                                label: String.from("nested_struct"),
                                value: 30,
                            })
                            let sub2 = inner.spawn(|| make_greeting(tag, 9))
                            let pr = sub1.join()
                            let gr = match sub2.join() {
                                Ok(txt) => txt.len,
                                Err(_) => 0,
                            }
                            // pr.label.len = 13, pr.value = 30, gr ("worker_9") = 8 -> 51
                            pr.label.len + pr.value + gr
                        }
                    })
                    let t2 = outer.spawn(|| sret_helper_val())
                    t1.join() + t2.join()
                }
                // nested_sum = 51 + 49 = 100
                assert(nested_sum == 100)

                // 3. Early return inside `scope |s|`
                let er = early_return_inside_scope()
                assert(er == 77)

                return par_sum + nested_sum + er + (before - before)
            }

            fn sret_helper_val() -> i64 {
                return 49
            }

            fn measure_concur_leaks() -> i64 {
                let before = live_allocs()
                let total = run_concurrency_torture()
                let after = live_allocs()
                assert(after == before, "concurrency torture leaked heap allocations!")
                return total
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("measure_concur_leaks").unwrap(), 627);
    }

    #[test]
    fn jit_executes_perceus_shared_rc_and_recursive_struct_enum_drop_zero_leaks() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            import std.json

            struct Profile {
                name: String,
                meta: json.Value,
                scores: Vec<i64>,
            }

            struct Account {
                owner: Profile,
                note: String,
            }

            enum Event {
                Ping,
                Message(String),
                Snapshot(Profile),
            }

            fn build_profile(label: str, score: i64) -> Profile {
                let mut m = json.object()
                m.set_str("tier", "pro")
                let mut v: Vec<i64> = Vec.new()
                v.push(score)
                return Profile {
                    name: String.from(label),
                    meta: m,
                    scores: v,
                }
            }

            fn inspect_account(acc: Account) -> i64 {
                // Borrowed `in` param: reading nested fields multiple times MUST NOT free them!
                assert(acc.note.equals("updated_note"))
                return acc.note.len + acc.owner.name.len
            }

            fn extract_note_out() -> String {
                let acc = Account {
                    owner: build_profile("temp_owner", 7),
                    note: String.from("escaped_note"),
                }
                // Must move `acc.note` out (zeroing its slot) and drop `acc.owner` cleanly!
                return acc.note
            }

            fn consume_account(take acc: Account) -> i64 {
                return acc.note.len
            }

            fn run_rc_and_drop_torture() -> i64 {
                let before = live_allocs()
                let mut total = 0

                // 1. Perceus `shared<String>` refcount lifecycle & in-place `.set()` reuse
                let mut sh = shared.new(String.from("initial_val"))
                assert(sh.ref_count() == 1)
                assert(sh.is_unique())
                assert(sh.get().equals("initial_val"))
                {
                    let c1 = sh.clone()
                    let c2 = sh.clone()
                    assert(sh.ref_count() == 3)
                    assert(!sh.is_unique())
                    assert(c1.get().equals("initial_val"))
                    assert(c2.get().equals("initial_val"))
                }
                // After inner block exits, c1 & c2 dropped -> unique again!
                assert(sh.ref_count() == 1)
                assert(sh.is_unique())
                sh.set(String.from("mutated_val"))
                assert(sh.get().equals("mutated_val"))
                total += sh.get().len

                // Also test `shared<i64>` scalar refcount
                let mut counter = shared.new(10)
                let c_alias = counter.clone()
                assert(counter.ref_count() == 2)
                counter.set(25)
                assert(c_alias.get() == 25)
                total += c_alias.get()

                // 2. Recursive drop glue for nested user `struct` & `enum` (50 iterations!)
                for i in 0..50 {
                    let mut acc = Account {
                        owner: build_profile("divo", i),
                        note: String.from("first_note"),
                    }
                    // Overwriting owned field MUST drop "first_note"!
                    acc.note = String.from("updated_note")
                    // Multiple field reads MUST borrow without double-free!
                    assert(acc.note.equals("updated_note"))
                    assert(acc.owner.name.equals("divo"))
                    let borrowed_note = acc.note
                    assert(borrowed_note.equals("updated_note"))

                    // Positive-control: shared(2) + acc(owner: str+json+vec + note = 4) >= 6 live!
                    if i == 0 {
                        assert(live_allocs() >= before + 6)
                    }

                    total += inspect_account(acc)

                    // Field return escape from local struct
                    let escaped = extract_note_out()
                    assert(escaped.equals("escaped_note"))
                    total += escaped.len

                    // Move entire struct via `take`
                    let acc2 = Account {
                        owner: build_profile("taken", i),
                        note: String.from("bye"),
                    }
                    total += consume_account(take acc2)

                    // Unmatched & wildcard-matched enums holding owned heap payloads!
                    let ev1 = Event.Message(String.from("unmatched_enum_str"))
                    let ev2 = Event.Snapshot(build_profile("enum_prof", i))
                    let ev_len = match ev2 {
                        Event.Ping => 0,
                        Event.Message(m) => m.len,
                        Event.Snapshot(p) => p.name.len,
                    }
                    total += ev_len
                    let _ = ev1
                }

                return total
            }

            fn measure_rc_struct_leaks() -> i64 {
                let before = live_allocs()
                let res = run_rc_and_drop_torture()
                let after = live_allocs()
                assert(after == before, "shared<T> or recursive struct/enum drop leaked allocations!")
                return res
            }
        "#;
        let prog = compile_test_jit(src);
        assert!(prog.call_i64("measure_rc_struct_leaks").unwrap() > 0);
    }

    #[test]
    fn jit_executes_recursive_vec_and_hashmap_element_drop_zero_leaks() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            fn run_recursive_collections() -> i64 {
                let mut total = 0
                for i in 0..50 {
                    // 1. Vec<String> with local move, rvalue push, overwrite, pop, & borrow loop
                    let mut names: Vec<String> = Vec.new()
                    let first = String.from("alpha")
                    names.push(first)
                    names.push(String.from("beta"))
                    names.push(String.from("gamma"))

                    // Indexed overwrite MUST free old "alpha"!
                    names[0] = String.from("ALPHA_UPDATED")
                    assert(names[0].equals("ALPHA_UPDATED"))

                    // Borrowing loop MUST NOT double-free elements!
                    for s in names {
                        total += s.len
                    }

                    // Pop transfers ownership out cleanly!
                    let popped = names.pop()
                    assert(popped.equals("gamma"))
                    total += popped.len

                    // 2. Nested Vec<Vec<String>> (arbitrary depth!)
                    let mut matrix: Vec<Vec<String>> = Vec.new()
                    let mut row1: Vec<String> = Vec.new()
                    row1.push(String.from("r1c1"))
                    row1.push(String.from("r1c2"))
                    matrix.push(row1)

                    let mut row2: Vec<String> = Vec.new()
                    row2.push(String.from("r2c1"))
                    matrix.push(row2)
                    total += matrix.len

                    // 3. HashMap<str, String> with overwrite + borrowed .get()
                    let mut labels: HashMap<str, String> = HashMap.new()
                    labels.set("env", String.from("dev"))
                    // Overwrite existing key MUST free old "dev"!
                    labels.set("env", String.from("production"))
                    let borrowed = labels.get("env")
                    assert(borrowed.equals("production"))
                    assert(labels.get("env").equals("production"))
                    total += borrowed.len

                    // 4. HashMap<i64, Vec<String>> nested container + borrowed iteration!
                    let mut groups: HashMap<i64, Vec<String>> = HashMap.new()
                    let mut g1: Vec<String> = Vec.new()
                    g1.push(String.from("worker-a"))
                    g1.push(String.from("worker-b"))
                    groups.set(1, g1)
                    for w in groups.get(1) {
                        total += w.len
                    }

                    // Positive-control check: inside loop, >10 heap allocs MUST be live!
                    if i == 0 {
                        assert(live_allocs() >= 10)
                    }
                }
                return total
            }

            fn measure_collection_leaks() -> i64 {
                let before = live_allocs()
                let res = run_recursive_collections()
                let after = live_allocs()
                assert(after == before, "recursive Vec/HashMap element drop leaked allocations!")
                return res
            }
        "#;
        let prog = compile_test_jit(src);
        assert!(prog.call_i64("measure_collection_leaks").unwrap() > 0);
    }

    #[test]
    fn jit_executes_live_tcp_wal_db_and_redis_resp_zero_leaks() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            import std.fs
            import std.tcp
            import std.db

            fn serve_mini_redis(listener: tcp.Listener) -> Result<i64, i64> {
                let mut conn = listener.accept()?
                // 1. Expect PING (*1 / $4 / PING)
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let cmd1 = conn.read_line()?
                assert(cmd1.equals("PING"))
                let _ = conn.write("+PONG\r\n")?

                // 2. Expect SET user:1 Divo (*3 / $3 / SET / $6 / user:1 / $4 / Divo)
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let cmd2 = conn.read_line()?
                assert(cmd2.equals("SET"))
                let _ = conn.read_line()?
                let k2 = conn.read_line()?
                assert(k2.equals("user:1"))
                let _ = conn.read_line()?
                let v2 = conn.read_line()?
                assert(v2.equals("Divo"))
                let _ = conn.write("+OK\r\n")?

                // 3. Expect GET user:1 (*2 / $3 / GET / $6 / user:1)
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.write("$4\r\nDivo\r\n")?

                // 4. Expect INCR hits (*2 / $4 / INCR / $4 / hits)
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.write(":42\r\n")?

                // 5. Expect DEL user:1 (*2 / $3 / DEL / $6 / user:1)
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.read_line()?
                let _ = conn.write(":1\r\n")?
                return Ok(5)
            }

            fn run_net_db_scenario() -> Result<i64, i64> {
                // Part A: Crash-safe CRC32 WAL Embedded Persistent Store
                let path = "div_jit_wal_v082_test.db"
                if fs.exists(path) {
                    let _ = fs.remove(path)
                }
                {
                    let mut store = db.open(path)?
                    let _ = store.set("lang", "DIV")?
                    let _ = store.set_i64("stars", 9001)?
                    let _ = store.set("temp", "gone")?
                    let removed = store.delete("temp")?
                    assert(removed)
                    assert(store.len() == 2)
                    let kept = store.compact()?
                    assert(kept == 2)
                }
                // Reopen from disk to prove WAL durability!
                {
                    let store2 = db.open(path)?
                    assert(store2.len() == 2)
                    assert(!store2.has("temp"))
                    let lang = store2.get("lang")?
                    assert(lang.equals("DIV"))
                    let stars = store2.get_i64("stars")?
                    assert(stars == 9001)
                }
                let _ = fs.remove(path)?

                // Part B: Live Loopback TCP + Native Redis RESP Client via Structured Concurrency
                let listener = tcp.bind("127.0.0.1:0")?
                let port = listener.local_port()
                assert(port > 0)

                let mut addr = String.from("127.0.0.1:")
                addr.push_i64(port)

                let mut redis_hits = 0
                scope |s| {
                    let srv = s.spawn(|| {
                        match serve_mini_redis(listener) {
                            Ok(n) => n,
                            Err(_) => -1,
                        }
                    })

                    let mut r = db.redis_connect(addr)?
                    let pong = r.ping()?
                    assert(pong.equals("PONG"))
                    let set_ok = r.set("user:1", "Divo")?
                    assert(set_ok.equals("OK"))
                    let got = r.get("user:1")?
                    assert(got.equals("Divo"))
                    redis_hits = r.incr("hits")?
                    assert(redis_hits == 42)
                    let deleted = r.del("user:1")?
                    assert(deleted == 1)

                    let handled = srv.join()
                    assert(handled == 5)
                }
                return Ok(redis_hits)
            }

            fn measure_net_db_leaks() -> i64 {
                let before = live_allocs()
                let score = match run_net_db_scenario() {
                    Ok(v) => v,
                    Err(code) => -code,
                }
                let after = live_allocs()
                assert(after == before, "std.tcp / std.db RAII leaked allocations!")
                return score
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("measure_net_db_leaks").unwrap(), 42);
    }

    #[test]
    fn jit_compiles_and_measures_bench_suite_with_black_box() {
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            fn sum_sq(n: i64) -> i64 {
                let mut acc = 0
                for i in 0..n {
                    acc += i * i
                }
                return acc
            }

            bench "sum of squares 200" {
                let res = black_box(sum_sq(200))
                assert(res == 2646700)
            }

            bench "owned string concat zero leak" {
                let mut s = String.from("div-")
                s.push_i64(83)
                assert(s.equals("div-83"))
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

        let suite = compile_jit_benches(&checked.program, &checked.typed).unwrap();
        assert_eq!(suite.bench_count(), 2);
        let reports = suite.run_all(None, 10, 5, 3);
        assert_eq!(reports.len(), 2);
        assert!(reports[0].median_ns > 0.0);
        assert_eq!(reports[0].alloc_delta, 0);
        assert_eq!(reports[1].alloc_delta, 0);
    }

    #[test]
    fn jit_borrowed_map_get_len_and_loop_break_continue_never_double_free() {
        // Regression lock for real double-free caught by divc_fuzz Campaign 4 (`m.get("k").len`)!
        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"
            fn check_borrowed_get_len() -> i64 {
                let mut m: HashMap<str, String> = HashMap.new()
                m.set("k", String.from("hello-world"))
                let mut total = 0
                for i in 0..5 {
                    let tmp = String.from("iter")
                    total += m.get("k").len + tmp.len
                    if i == 1 {
                        continue
                    }
                    if i == 3 {
                        break
                    }
                }
                return total + m.get("k").len
            }

            fn verify_zero_leak() -> i64 {
                let before = live_allocs()
                let res = check_borrowed_get_len()
                let after = live_allocs()
                assert(after == before, "borrowed map.get().len leaked or corrupted heap!")
                return res
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("verify_zero_leak").unwrap(), 4 * 15 + 11);
    }

    #[test]
    fn jit_executes_unsafe_mmio_raw_memory_and_hex_literals() {
        let src = r#"
            abi struct MmioFrame {
                ctrl: u64,
                status: u64,
            }

            @no_std
            pub fn probe_raw_mmio() -> u64 {
                let mut frame = MmioFrame { ctrl: 0, status: 0 }
                let mut sum: u64 = 0
                unsafe {
                    let base = addr_of(frame)
                    ptr_write_u64(base, 0xCAFE_BABE)
                    ptr_write_u64(base + 8, 0b1010_0101)
                    let c = ptr_read_u64(base)
                    let s = ptr_read_u64(base + 8)
                    assert(c == 0xCAFE_BABE)
                    assert(s == 165)
                    // Byte-level volatile read/write check (low byte of 0xCAFE_BABE is 0xBE = 190)
                    let lo = ptr_read_u8(base)
                    assert(lo == 0xBE)
                    ptr_write_u8(base + 8, 0x42)
                    assert(ptr_read_u8(base + 8) == 66)
                    sum = lo + ptr_read_u8(base + 8)
                }
                assert(frame.ctrl == 0xCAFE_BABE)
                assert(frame.status == 0x42)
                return sum
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("probe_raw_mmio").unwrap(), 190 + 66);
    }

    #[test]
    fn abi_v1_struct_offsets_and_result_sret_conformance() {
        let src = r#"
            abi struct PacketHeader {
                magic: u64,
                seq: i64,
                flags: u64,
                payload: i64,
            }

            fn bump_seq(mut hdr: PacketHeader, delta: i64) {
                hdr.seq = hdr.seq + delta
            }

            fn maybe_double(x: i64) -> Result<i64, i64> {
                if x < 0 {
                    return Err(400)
                }
                return Ok(x * 2)
            }

            pub fn verify_abi_v1() -> i64 {
                let mut pkt = PacketHeader {
                    magic: 0x4449_5631,
                    seq: 10,
                    flags: 0b0000_1111,
                    payload: 99,
                }
                bump_seq(mut pkt, 5)
                unsafe {
                    let base = addr_of(pkt)
                    // div_abi_v1 frozen offsets: 0, 8, 16, 24
                    assert(ptr_read_u64(base) == 0x4449_5631)
                    assert(ptr_read_u64(base + 8) == 15)
                    assert(ptr_read_u64(base + 16) == 15)
                    assert(ptr_read_u64(base + 24) == 99)
                }
                let ok_v = match maybe_double(21) {
                    Ok(v) => v,
                    Err(e) => e,
                }
                let err_v = match maybe_double(-1) {
                    Ok(v) => v,
                    Err(e) => e,
                }
                assert(ok_v == 42)
                assert(err_v == 400)
                return ok_v + err_v + pkt.seq
            }
        "#;
        let prog = compile_test_jit(src);
        assert_eq!(prog.call_i64("verify_abi_v1").unwrap(), 42 + 400 + 15);
    }

    #[test]
    fn jit_executes_live_pg_wire_v3_and_extended_query_zero_leaks() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = std::thread::spawn(move || {
            let write_frame = |s: &mut std::net::TcpStream, tag: u8, body: &[u8]| {
                let len = (4 + body.len()) as i32;
                s.write_all(&[tag]).unwrap();
                s.write_all(&len.to_be_bytes()).unwrap();
                s.write_all(body).unwrap();
            };
            let (mut s, _) = listener.accept().unwrap();
            let mut lbuf = [0u8; 4];
            s.read_exact(&mut lbuf).unwrap();
            let slen = i32::from_be_bytes(lbuf) as usize - 4;
            let mut sbody = vec![0u8; slen];
            s.read_exact(&mut sbody).unwrap();
            // Cleartext password auth ('R' 3) -> verify password -> AuthOk ('R' 0) + ReadyForQuery ('Z' 'I')
            write_frame(&mut s, b'R', &3i32.to_be_bytes());
            let mut hdr = [0u8; 5];
            s.read_exact(&mut hdr).unwrap();
            assert_eq!(hdr[0], b'p');
            let plen = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
            let mut pw = vec![0u8; plen];
            s.read_exact(&mut pw).unwrap();
            assert_eq!(pw, b"divpass\0");
            write_frame(&mut s, b'R', &0i32.to_be_bytes());
            write_frame(&mut s, b'Z', b"I");

            let mut last_param = String::new();
            loop {
                if s.read_exact(&mut hdr).is_err() {
                    break;
                }
                let blen = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut body = vec![0u8; blen];
                if blen > 0 {
                    s.read_exact(&mut body).unwrap();
                }
                match hdr[0] {
                    b'X' => break,
                    b'Q' => {
                        let sql = std::str::from_utf8(&body[..body.len().saturating_sub(1)]).unwrap();
                        if sql.contains("SELECT 1") {
                            let mut td = Vec::new();
                            td.extend_from_slice(&1i16.to_be_bytes());
                            td.extend_from_slice(b"ok\0");
                            td.extend_from_slice(&[0u8; 18]);
                            write_frame(&mut s, b'T', &td);
                            let mut dr = Vec::new();
                            dr.extend_from_slice(&1i16.to_be_bytes());
                            dr.extend_from_slice(&1i32.to_be_bytes());
                            dr.extend_from_slice(b"1");
                            write_frame(&mut s, b'D', &dr);
                            write_frame(&mut s, b'C', b"SELECT 1\0");
                        } else if sql.starts_with("INSERT") {
                            write_frame(&mut s, b'C', b"INSERT 0 3\0");
                        } else {
                            let mut td = Vec::new();
                            td.extend_from_slice(&3i16.to_be_bytes());
                            for name in ["id", "email", "deleted_at"] {
                                td.extend_from_slice(name.as_bytes());
                                td.push(0);
                                td.extend_from_slice(&[0u8; 18]);
                            }
                            write_frame(&mut s, b'T', &td);
                            let mut dr = Vec::new();
                            dr.extend_from_slice(&3i16.to_be_bytes());
                            dr.extend_from_slice(&2i32.to_be_bytes());
                            dr.extend_from_slice(b"42");
                            dr.extend_from_slice(&12i32.to_be_bytes());
                            dr.extend_from_slice(b"cto@acme.dev");
                            dr.extend_from_slice(&(-1i32).to_be_bytes()); // SQL NULL
                            write_frame(&mut s, b'D', &dr);
                            write_frame(&mut s, b'C', b"SELECT 1\0");
                        }
                        write_frame(&mut s, b'Z', b"I");
                    }
                    b'P' => write_frame(&mut s, b'1', &[]),
                    b'B' => {
                        let p0 = body.iter().position(|&b| b == 0).unwrap();
                        let r1 = &body[p0 + 1..];
                        let p1 = r1.iter().position(|&b| b == 0).unwrap();
                        let r2 = &r1[p1 + 1..];
                        let pl = i32::from_be_bytes([r2[4], r2[5], r2[6], r2[7]]) as usize;
                        last_param = String::from_utf8_lossy(&r2[8..8 + pl]).into_owned();
                        write_frame(&mut s, b'2', &[]);
                    }
                    b'D' => {
                        let mut td = Vec::new();
                        td.extend_from_slice(&1i16.to_be_bytes());
                        td.extend_from_slice(b"echo\0");
                        td.extend_from_slice(&[0u8; 18]);
                        write_frame(&mut s, b'T', &td);
                    }
                    b'E' => {
                        let mut dr = Vec::new();
                        dr.extend_from_slice(&1i16.to_be_bytes());
                        dr.extend_from_slice(&(last_param.len() as i32).to_be_bytes());
                        dr.extend_from_slice(last_param.as_bytes());
                        write_frame(&mut s, b'D', &dr);
                        write_frame(&mut s, b'C', b"SELECT 1\0");
                    }
                    b'S' => write_frame(&mut s, b'Z', b"I"),
                    _ => {}
                }
            }
        });

        let src = format!(
            r#"
            import std.pg

            fn run_pg_session() -> Result<i64, i64> {{
                let mut conn = pg.connect("postgres://div:divpass@127.0.0.1:{port}/prod")?
                let p = conn.ping()?
                let inserted = conn.exec("INSERT INTO accounts VALUES (1)")?
                let rows = conn.query("SELECT id, email, deleted_at FROM accounts")?
                assert(rows.len() == 1)
                assert(rows.cols() == 3)
                assert(rows.col_name(1).equals("email"))
                assert(rows.get_str(0, 1).equals("cto@acme.dev"))
                assert(rows.is_null(0, 2))
                let uid = rows.get_i64(0, 0)?

                let param_rows = conn.query_param("SELECT $1", "safe'; DROP TABLE users;--")?
                assert(param_rows.len() == 1)
                assert(param_rows.get_str(0, 0).equals("safe'; DROP TABLE users;--"))

                // Both `conn`, `rows`, `param_rows`, and temp Strings auto-drop via RAII!
                return Ok(p + inserted + uid)
            }}

            pub fn verify_pg_zero_leak() -> i64 {{
                let before = live_allocs()
                let res = match run_pg_session() {{
                    Ok(v) => v,
                    Err(e) => -e,
                }}
                let after = live_allocs()
                assert(after == before, "std.pg leaked heap handles!")
                return res
            }}
        "#
        );

        let prog = compile_test_jit(&src);
        let out = prog.call_i64("verify_pg_zero_leak").unwrap();
        srv.join().unwrap();
        assert_eq!(out, 1 + 3 + 42);
    }

    #[test]
    fn verifies_c11_narrow_abi_struct_layout_and_inline_asm_in_jit() {
        let src = r#"
            abi struct VgaCell {
                ascii: u8,
                attr: u8,
            }

            abi struct PciConfig {
                vendor: u16,
                device: u16,
                cmd: u16,
                status: u16,
                class_rev: u32,
                bar0: u32,
            }

            fn add_i32(a: i32, b: i32) -> i32 {
                return a + b
            }

            pub fn run_kernel_layout_test() -> i64 {
                let mut cell = VgaCell { ascii: 0x44, attr: 0x0F }
                let mut pci = PciConfig {
                    vendor: 0x8086,
                    device: 0x100E,
                    cmd: 0x0007,
                    status: 0x0210,
                    class_rev: 0x02000001,
                    bar0: 0xFEBC0000,
                }
                let mut total: u64 = 0
                unsafe {
                    asm!("mfence")
                    asm!("pause")
                    // Verify true C11 1-byte offsets in VgaCell: ascii @ 0, attr @ 1
                    let cbase = addr_of(cell)
                    assert(ptr_read_u8(cbase) == 0x44)
                    assert(ptr_read_u8(cbase + 1) == 0x0F)
                    ptr_write_u8(cbase + 1, 0x1F)
                    assert(cell.attr == 0x1F)

                    // Verify true C11 2-byte & 4-byte offsets in PciConfig:
                    // vendor @ 0, device @ 2, cmd @ 4, status @ 6, class_rev @ 8, bar0 @ 12
                    let pbase = addr_of(pci)
                    assert(ptr_read_u16(pbase) == 0x8086)
                    assert(ptr_read_u16(pbase + 2) == 0x100E)
                    assert(ptr_read_u16(pbase + 4) == 0x0007)
                    assert(ptr_read_u16(pbase + 6) == 0x0210)
                    assert(ptr_read_u32(pbase + 8) == 0x02000001)
                    assert(ptr_read_u32(pbase + 12) == 0xFEBC0000)

                    // Mutate via volatile MMIO writes and read back through DIV typed fields
                    ptr_write_u16(pbase + 4, 0x0107)
                    ptr_write_u32(pbase + 12, 0xCAFEBABE)
                    assert(pci.cmd == 0x0107)
                    assert(pci.bar0 == 0xCAFEBABE)

                    let v_wide: u64 = pci.vendor
                    let d_wide: u64 = pci.device
                    total = v_wide + d_wide
                }
                assert(total == 0x8086 + 0x100E)
                let signed_res: i32 = add_i32(-10, 52)
                assert(signed_res == 42)
                let res_i64: i64 = signed_res
                return res_i64
            }
        "#;
        let prog = compile_test_jit(src);
        let out = prog.call_i64("run_kernel_layout_test").unwrap();
        assert_eq!(out, 42);
    }
}
