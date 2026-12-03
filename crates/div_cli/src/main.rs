mod trojan;

use div_rt::bench::{format_duration_ns, format_ops, parse_machine_line, BenchReport};
use divc_codegen_c::{
    compile_bench_release_object, compile_freestanding_object, compile_napi_shim_object,
    compile_node_release_object, compile_release_object, compile_target_node_object,
    compile_target_object, compile_wasm_object, emit_c_source, ReleaseExportedFn,
    NAPI_IMPORT_SYMBOLS,
};
use trojan::TargetPlatform;
use divc_codegen_cranelift::{
    compile_exe_object, compile_jit, compile_jit_benches, compile_jit_tests, compile_object,
    ExportedFn,
};
use divc_lexer::lex;
use divc_modules::load_program;
use divc_parser::{
    ast::{pretty_print, Item},
    parse,
};
use divc_sema::{check, check_with_options, CheckOptions};
use divc_span::SourceFile;
use divc_vra::verify;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::time::Instant;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_usage();
        process::exit(1);
    }

    match args[1].as_str() {
        "version" | "--version" | "-V" => {
            println!("div 1.1.0 (divc — Production Backend & Bare-Metal Release: std.pg + std.tls + WSAPoll/poll Reactor + u8/u16/u32/i32 + asm! | Stable ABI div_abi_v1 — MIT License)");
        }
        "doctor" => {
            cmd_doctor();
        }
        "help" | "--help" | "-h" => {
            print_usage();
        }
        "lex" => {
            let path = require_file(&args);
            cmd_lex(&path);
        }
        "ast" => {
            let path = require_file(&args);
            cmd_ast(&path);
        }
        "check" => {
            cmd_check(&args[2..]);
        }
        "run" => {
            let path = require_file(&args);
            cmd_run(&path);
        }
        "test" => {
            cmd_test(&args[2..]);
        }
        "bench" => {
            cmd_bench(&args[2..]);
        }
        "build" => {
            cmd_build(&args[2..]);
        }
        "fmt" => {
            cmd_fmt(&args[2..]);
        }
        "pkg" => {
            cmd_pkg(&args[2..]);
        }
        "lsp" => {
            if let Err(err) = divc_lsp::run_stdio() {
                eprintln!("error (lsp): {}", err);
                process::exit(1);
            }
        }
        "init" => {
            let name = args.get(2).cloned().unwrap_or_else(|| "hello_div".to_string());
            cmd_init(&name);
        }
        other => {
            eprintln!("error: unknown command `{}`\n", other);
            print_usage();
            process::exit(1);
        }
    }
}

fn require_file(args: &[String]) -> String {
    if args.len() < 3 {
        eprintln!("error: missing <file.div> argument\n");
        print_usage();
        process::exit(1);
    }
    args[2].clone()
}

fn load_source(path: &str) -> SourceFile {
    match fs::read_to_string(path) {
        Ok(src) => SourceFile::new(path, src),
        Err(err) => {
            eprintln!("error: failed to read `{}`: {}", path, err);
            process::exit(1);
        }
    }
}

fn cmd_lex(path: &str) {
    let file = load_source(path);
    let t0 = Instant::now();
    let lexed = lex(&file.src);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    for tok in &lexed.tokens {
        let (line, col) = file.line_col(tok.span.start);
        let text = file.slice(tok.span);
        println!("{:>3}:{:<3}  {:<12?}  {}", line, col, tok.kind, text);
    }

    if !lexed.diagnostics.is_empty() {
        eprintln!();
        for d in &lexed.diagnostics {
            eprint!("{}", d.render(&file));
        }
        process::exit(1);
    }

    println!(
        "\nOK: {} tokens lexed in {:.3} ms",
        lexed.tokens.len(),
        elapsed_ms
    );
}

fn cmd_ast(path: &str) {
    let file = load_source(path);

    let t0 = Instant::now();
    let lexed = lex(&file.src);
    let t1 = Instant::now();

    let parsed = parse(&file.src, &lexed.tokens);
    let t2 = Instant::now();

    let total_errors = lexed.diagnostics.len() + parsed.diagnostics.len();
    if total_errors > 0 {
        for d in &lexed.diagnostics {
            eprint!("{}", d.render(&file));
        }
        for d in &parsed.diagnostics {
            eprint!("{}", d.render(&file));
        }
        eprintln!(
            "\nFAILED: {} error(s) found in {:.3} ms",
            total_errors,
            t2.duration_since(t0).as_secs_f64() * 1000.0
        );
        process::exit(1);
    }

    print!("{}", pretty_print(&parsed.program));
    println!(
        "\nOK: Lexed in {:.3} ms | Parsed in {:.3} ms | Total: {:.3} ms",
        t1.duration_since(t0).as_secs_f64() * 1000.0,
        t2.duration_since(t1).as_secs_f64() * 1000.0,
        t2.duration_since(t0).as_secs_f64() * 1000.0,
    );
}

fn cmd_check(args: &[String]) {
    let mut file_path: Option<String> = None;
    let mut no_std = false;
    for arg in args {
        match arg.as_str() {
            "--no-std" => no_std = true,
            other => file_path = Some(other.to_string()),
        }
    }
    let Some(path) = file_path else {
        eprintln!("error: missing <file.div> argument\n");
        print_usage();
        process::exit(1);
    };

    let t0 = Instant::now();
    let loaded = load_program(Path::new(&path));
    let t_load = Instant::now();

    if !loaded.diagnostics.is_empty() {
        for d in &loaded.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        eprintln!(
            "\nFAILED (syntax/module): {} error(s) in {:.3} ms",
            loaded.diagnostics.len(),
            t_load.duration_since(t0).as_secs_f64() * 1000.0
        );
        process::exit(1);
    }

    let checked = check_with_options(&loaded.program, CheckOptions { no_std });
    let t_sema = Instant::now();

    if !checked.diagnostics.is_empty() {
        for d in &checked.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        eprintln!(
            "\nFAILED (type check{}): {} error(s) found in {:.3} ms",
            if no_std { " / no_std" } else { "" },
            checked.diagnostics.len(),
            t_sema.duration_since(t0).as_secs_f64() * 1000.0
        );
        process::exit(1);
    }

    let vra = verify(&checked.program, &checked.typed);
    let t_vra = Instant::now();

    if !vra.diagnostics.is_empty() {
        for d in &vra.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        eprintln!(
            "\nFAILED (VRA memory safety): {} error(s) found in {:.3} ms",
            vra.diagnostics.len(),
            t_vra.duration_since(t0).as_secs_f64() * 1000.0
        );
        process::exit(1);
    }

    let test_count = checked
        .program
        .items
        .iter()
        .filter(|it| matches!(it, Item::Test(_)))
        .count();

    println!(
        "OK `{}` ({} module(s)): {} struct(s), {} enum(s), {} fn(s), {} test(s) | VRA SAFE ({} region(s), {} call(s), {} move(s)){}",
        path,
        loaded.modules_loaded,
        checked.typed.structs.len(),
        checked.typed.enums.len(),
        checked.typed.functions.len(),
        test_count,
        vra.stats.regions_verified,
        vra.stats.calls_checked,
        vra.stats.moves_tracked,
        if no_std { " | NO_STD SAFE" } else { "" },
    );
    println!(
        "   Load+Parse {:.3} ms (Lex {:.3} | Parse {:.3}) | TypeCheck {:.3} ms | VRA {:.3} ms | Total: {:.3} ms",
        t_load.duration_since(t0).as_secs_f64() * 1000.0,
        loaded.lex_ms,
        loaded.parse_ms,
        t_sema.duration_since(t_load).as_secs_f64() * 1000.0,
        t_vra.duration_since(t_sema).as_secs_f64() * 1000.0,
        t_vra.duration_since(t0).as_secs_f64() * 1000.0,
    );
}

fn cmd_run(path: &str) {
    let t0 = Instant::now();
    let loaded = load_program(Path::new(path));
    let t_load = Instant::now();

    if !loaded.diagnostics.is_empty() {
        for d in &loaded.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        process::exit(1);
    }

    let checked = check(&loaded.program);
    let t_sema = Instant::now();
    if !checked.diagnostics.is_empty() {
        for d in &checked.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        process::exit(1);
    }

    let vra = verify(&checked.program, &checked.typed);
    let t_vra = Instant::now();
    if !vra.diagnostics.is_empty() {
        for d in &vra.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        process::exit(1);
    }

    let compiled = match compile_jit(&checked.program, &checked.typed) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error (codegen): {}", err);
            process::exit(1);
        }
    };
    let t_jit = Instant::now();

    if let Err(err) = compiled.run_main() {
        eprintln!("error (runtime): {}", err);
        process::exit(1);
    }
    let t_exec = Instant::now();

    println!();
    if loaded.modules_loaded > 1 {
        println!(
            "[DIV] Modules: {} | Compile: {:.2} ms (Load {:.2} | Type {:.2} | VRA {:.2} | Cranelift {:.2}) | Exec: {:.2} ms",
            loaded.modules_loaded,
            t_jit.duration_since(t0).as_secs_f64() * 1000.0,
            t_load.duration_since(t0).as_secs_f64() * 1000.0,
            t_sema.duration_since(t_load).as_secs_f64() * 1000.0,
            t_vra.duration_since(t_sema).as_secs_f64() * 1000.0,
            t_jit.duration_since(t_vra).as_secs_f64() * 1000.0,
            t_exec.duration_since(t_jit).as_secs_f64() * 1000.0,
        );
    } else {
        println!(
            "[DIV] Compile: {:.2} ms (Lex {:.2} | Parse {:.2} | Type {:.2} | VRA {:.2} | Cranelift {:.2}) | Exec: {:.2} ms",
            t_jit.duration_since(t0).as_secs_f64() * 1000.0,
            loaded.lex_ms,
            loaded.parse_ms,
            t_sema.duration_since(t_load).as_secs_f64() * 1000.0,
            t_vra.duration_since(t_sema).as_secs_f64() * 1000.0,
            t_jit.duration_since(t_vra).as_secs_f64() * 1000.0,
            t_exec.duration_since(t_jit).as_secs_f64() * 1000.0,
        );
    }
}

fn discover_div_files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        if path.extension().and_then(|e| e.to_str()) == Some("div") {
            out.push(path.to_path_buf());
        }
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            let skip = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| matches!(n, "target" | "dist" | ".git" | "node_modules"));
            if !skip {
                discover_div_files(&p, out);
            }
        } else if p.extension().and_then(|e| e.to_str()) == Some("div") {
            out.push(p);
        }
    }
}

fn cmd_test(args: &[String]) {
    let mut target_path: Option<PathBuf> = None;
    let mut filter: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--filter" | "-f" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--filter` expects a test name substring");
                    process::exit(1);
                }
                filter = Some(args[i + 1].clone());
                i += 2;
            }
            other => {
                target_path = Some(PathBuf::from(other));
                i += 1;
            }
        }
    }

    let root = target_path.unwrap_or_else(|| PathBuf::from("."));
    if !root.exists() {
        eprintln!("error: test path `{}` does not exist", root.display());
        process::exit(1);
    }

    let is_single_file = root.is_file();
    let mut files = Vec::new();
    discover_div_files(&root, &mut files);

    if files.is_empty() {
        eprintln!("error: no `.div` files found under `{}`", root.display());
        process::exit(1);
    }

    let suite_t0 = Instant::now();
    let mut total_passed = 0usize;
    let mut total_failed = 0usize;
    let mut files_with_tests = 0usize;
    let mut compile_errors = 0usize;

    for file_path in &files {
        // Quick scan when walking a directory: skip files that have no `test "` blocks
        if !is_single_file {
            if let Ok(raw) = fs::read_to_string(file_path) {
                if !raw.contains("test \"") {
                    continue;
                }
            }
        }

        let t0 = Instant::now();
        let loaded = load_program(file_path);

        let test_items = loaded
            .program
            .items
            .iter()
            .filter(|it| matches!(it, Item::Test(_)))
            .count();

        if !loaded.diagnostics.is_empty() {
            eprintln!("FAIL (compile) `{}`:", file_path.display());
            for d in &loaded.diagnostics {
                eprint!("{}", loaded.source_map.render(d));
            }
            compile_errors += 1;
            continue;
        }

        if test_items == 0 {
            if is_single_file {
                println!("No `test \"...\"` blocks found in `{}`.", file_path.display());
            }
            continue;
        }

        let checked = check(&loaded.program);
        if !checked.diagnostics.is_empty() {
            eprintln!("FAIL (type check) `{}`:", file_path.display());
            for d in &checked.diagnostics {
                eprint!("{}", loaded.source_map.render(d));
            }
            compile_errors += 1;
            continue;
        }

        let vra = verify(&checked.program, &checked.typed);
        if !vra.diagnostics.is_empty() {
            eprintln!("FAIL (VRA safety) `{}`:", file_path.display());
            for d in &vra.diagnostics {
                eprint!("{}", loaded.source_map.render(d));
            }
            compile_errors += 1;
            continue;
        }

        let suite = match compile_jit_tests(&checked.program, &checked.typed) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("FAIL (codegen) `{}`: {}", file_path.display(), err);
                compile_errors += 1;
                continue;
            }
        };
        let compile_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let results = suite.run_all(filter.as_deref());
        if results.is_empty() {
            continue;
        }

        files_with_tests += 1;
        println!(
            "Running {} test(s) in `{}` ({} module(s), compiled in {:.2} ms):",
            results.len(),
            file_path.display(),
            loaded.modules_loaded,
            compile_ms
        );

        for r in &results {
            if r.passed {
                total_passed += 1;
                println!("  [PASS] {} ({:.3} ms)", r.name, r.duration_ms);
            } else {
                total_failed += 1;
                println!("  [FAIL] {} ({:.3} ms)", r.name, r.duration_ms);
                if let Some(err) = &r.error {
                    println!("         reason: {}", err);
                }
            }
        }
        println!();
    }

    let total_ms = suite_t0.elapsed().as_secs_f64() * 1000.0;
    if total_failed == 0 && compile_errors == 0 {
        println!(
            "TEST RESULT: ok. {} passed; 0 failed ({} file(s)) in {:.2} ms",
            total_passed, files_with_tests, total_ms
        );
    } else {
        println!(
            "TEST RESULT: FAILED. {} passed; {} failed; {} compile error(s) ({} file(s)) in {:.2} ms",
            total_passed, total_failed, compile_errors, files_with_tests, total_ms
        );
        process::exit(1);
    }
}

fn to_exported_fns(list: Vec<ReleaseExportedFn>) -> Vec<ExportedFn> {
    list.into_iter()
        .map(|f| ExportedFn {
            name: f.name,
            targets: f.targets,
            params: f.params,
            ret: f.ret,
        })
        .collect()
}

fn cmd_build(args: &[String]) {
    let mut file_path: Option<String> = None;
    let mut target = "c".to_string();
    let mut explicit_for = false;
    let mut build_exe = false;
    let mut no_std = false;
    let mut release_mode = false;
    let mut emit_c = false;
    let mut platform = TargetPlatform::host();
    let mut explicit_target = false;
    let mut out_dir = PathBuf::from("dist");

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--exe" => {
                build_exe = true;
                i += 1;
            }
            "--no-std" => {
                no_std = true;
                i += 1;
            }
            "--release" => {
                release_mode = true;
                i += 1;
            }
            "--emit-c" => {
                emit_c = true;
                i += 1;
            }
            "--target" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--target` expects a platform (`windows-x64`, `linux-x64`, `linux-arm64`, `macos-x64`, `macos-arm64`, `x86_64-none`, `aarch64-none`)");
                    process::exit(1);
                }
                platform = match TargetPlatform::parse(&args[i + 1]) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!("error: {err}");
                        process::exit(1);
                    }
                };
                explicit_target = true;
                if platform.is_bare_metal() {
                    no_std = true;
                }
                i += 2;
            }
            "--for" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--for` expects a target (`python`, `node`, `wasm`, or `c`)");
                    process::exit(1);
                }
                target = args[i + 1].clone();
                explicit_for = true;
                i += 2;
            }
            "--out" | "-o" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--out` expects a directory path");
                    process::exit(1);
                }
                out_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            other => {
                file_path = Some(other.to_string());
                i += 1;
            }
        }
    }

    if no_std && !explicit_target {
        platform = TargetPlatform::BareX64;
    }

    let Some(path) = file_path else {
        eprintln!("error: missing <file.div> for `div build`\n");
        print_usage();
        process::exit(1);
    };

    if !build_exe
        && !no_std
        && !(emit_c && !explicit_for)
        && !matches!(target.as_str(), "python" | "node" | "wasm" | "c")
    {
        eprintln!(
            "error: unsupported `--for {}` target (supported: `python`, `node`, `wasm`, `c`, or pass `--exe` / `--no-std`)",
            target
        );
        process::exit(1);
    }

    let t0 = Instant::now();
    let loaded = load_program(Path::new(&path));
    if !loaded.diagnostics.is_empty() {
        for d in &loaded.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        process::exit(1);
    }

    let checked = check_with_options(&loaded.program, CheckOptions { no_std });
    if !checked.diagnostics.is_empty() {
        for d in &checked.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        process::exit(1);
    }

    let vra = verify(&checked.program, &checked.typed);
    if !vra.diagnostics.is_empty() {
        for d in &vra.diagnostics {
            eprint!("{}", loaded.source_map.render(d));
        }
        process::exit(1);
    }
    let t_frontend = Instant::now();

    let stem = Path::new(&path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("div_module")
        .to_string();

    if let Err(err) = fs::create_dir_all(&out_dir) {
        eprintln!("error: failed to create `{}`: {}", out_dir.display(), err);
        process::exit(1);
    }

    // === TRUE FREESTANDING `no_std` BARE-METAL BUILD (`div build kernel.div --no-std [--target x86_64-none|aarch64-none] [--emit-c]`) ===
    if no_std {
        let keep_c = if emit_c {
            Some(out_dir.join(format!("{stem}.nostd.c")))
        } else {
            None
        };
        let out = match compile_freestanding_object(
            &checked.program,
            &checked.typed,
            &stem,
            platform.llvm_triple(),
            keep_c.as_deref(),
        ) {
            Ok(o) => o,
            Err(err) => {
                eprintln!("error (freestanding no_std codegen): {}", err);
                process::exit(1);
            }
        };
        let t_codegen = Instant::now();

        let obj_path = out_dir.join(format!("{stem}.{}", platform.obj_ext()));
        if let Err(err) = fs::write(&obj_path, &out.obj_bytes) {
            eprintln!("error: failed to write `{}`: {}", obj_path.display(), err);
            process::exit(1);
        }

        let exported_fns = to_exported_fns(out.exported_fns);
        let header_path = if !exported_fns.is_empty() {
            let hp = out_dir.join(format!("{stem}.h"));
            let header_code = trojan::generate_c_header(&stem, &exported_fns);
            if let Err(err) = fs::write(&hp, header_code) {
                eprintln!("error: failed to write `{}`: {}", hp.display(), err);
                process::exit(1);
            }
            Some(hp)
        } else {
            None
        };

        let div_rt_refs = out.obj_bytes.windows(7).filter(|w| *w == b"div_rt_").count();
        let format_desc = if out.obj_bytes.len() >= 20 && &out.obj_bytes[0..4] == b"\x7fELF" {
            let mach = u16::from_le_bytes([out.obj_bytes[18], out.obj_bytes[19]]);
            let arch = match mach {
                62 => "EM_X86_64 (62)".to_string(),
                183 => "EM_AARCH64 (183)".to_string(),
                other => format!("e_machine={other}"),
            };
            format!("ELF64 relocatable object [{arch}]")
        } else if out.obj_bytes.len() >= 2 && out.obj_bytes[0] == 0x64 && out.obj_bytes[1] == 0x86 {
            "COFF x86_64 relocatable object".to_string()
        } else {
            "Native freestanding object".to_string()
        };

        let t_done = Instant::now();
        let exported_names: Vec<&str> = exported_fns.iter().map(|f| f.name.as_str()).collect();
        println!(
            "BUILT `{}` -> FREESTANDING `no_std` ({}, triple `{}`, {} module(s), {} exported fn: {})",
            path,
            platform.display_name(),
            platform.llvm_triple(),
            loaded.modules_loaded,
            exported_names.len(),
            if exported_names.is_empty() {
                "(none)".to_string()
            } else {
                exported_names.join(", ")
            }
        );
        println!(
            "   Object File : {} ({} bytes — {})",
            obj_path.display(),
            out.obj_bytes.len(),
            format_desc
        );
        println!(
            "   Runtime Audit: {} `div_rt_*` symbol references (0 libc, -ffreestanding -fno-builtin -fno-stack-protector{})",
            div_rt_refs,
            if platform.llvm_triple().starts_with("x86_64") && !platform.is_windows() {
                " -mno-red-zone"
            } else {
                ""
            }
        );
        if let Some(hp) = header_path {
            println!("   C Header    : {}", hp.display());
        }
        if let Some(cp) = keep_c {
            println!("   C11 Source  : {}", cp.display());
        }
        println!(
            "   Optimizer   : {} ({})",
            out.compiler.version,
            out.compiler.path.display()
        );
        println!(
            "   Total: {:.2} ms (Front+VRA+no_std {:.2} | LLVM Freestanding -O3 {:.2} | Write {:.2})",
            t_done.duration_since(t0).as_secs_f64() * 1000.0,
            t_frontend.duration_since(t0).as_secs_f64() * 1000.0,
            t_codegen.duration_since(t_frontend).as_secs_f64() * 1000.0,
            t_done.duration_since(t_codegen).as_secs_f64() * 1000.0,
        );
        return;
    }

    // === STANDALONE `--emit-c` (inspect freestanding C11 output without linking) ===
    if emit_c && !build_exe && !explicit_for {
        let has_main = checked.typed.functions.contains_key("main");
        let (c_src, exported) =
            match emit_c_source(&checked.program, &checked.typed, !has_main, has_main) {
                Ok(out) => out,
                Err(err) => {
                    eprintln!("error (C11 codegen): {}", err);
                    process::exit(1);
                }
            };
        let c_path = out_dir.join(format!("{stem}.c"));
        if let Err(err) = fs::write(&c_path, &c_src) {
            eprintln!("error: failed to write `{}`: {}", c_path.display(), err);
            process::exit(1);
        }
        let t_done = Instant::now();
        println!(
            "EMITTED freestanding C11 `{}` ({} bytes, {} module(s), {} exported fn)",
            c_path.display(),
            c_src.len(),
            loaded.modules_loaded,
            exported.len()
        );
        println!(
            "   Total: {:.2} ms (Front+VRA {:.2} | C11 Emit {:.2})",
            t_done.duration_since(t0).as_secs_f64() * 1000.0,
            t_frontend.duration_since(t0).as_secs_f64() * 1000.0,
            t_done.duration_since(t_frontend).as_secs_f64() * 1000.0,
        );
        return;
    }

    // === STANDALONE NATIVE EXECUTABLE (`div build app.div --exe [--release] [--emit-c]`) ===
    if build_exe {
        let mut backend_label = "Cranelift AOT".to_string();
        let mut compiler_banner: Option<String> = None;
        let mut emitted_c_path: Option<PathBuf> = None;

        let obj_bytes = if release_mode {
            let keep_c = if emit_c {
                Some(out_dir.join(format!("{stem}.c")))
            } else {
                None
            };
            let rel = match compile_release_object(
                &checked.program,
                &checked.typed,
                &stem,
                false,
                true,
                keep_c.as_deref(),
            ) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error (LLVM release exe codegen): {}", err);
                    process::exit(1);
                }
            };
            emitted_c_path = keep_c;
            backend_label = format!("{} -O3 -march=native", rel.compiler.kind.display_name());
            compiler_banner = Some(format!(
                "{} ({})",
                rel.compiler.version,
                rel.compiler.path.display()
            ));
            rel.obj_bytes
        } else {
            if emit_c {
                if let Ok((c_src, _)) = emit_c_source(&checked.program, &checked.typed, false, true)
                {
                    let c_path = out_dir.join(format!("{stem}.c"));
                    if fs::write(&c_path, &c_src).is_ok() {
                        emitted_c_path = Some(c_path);
                    }
                }
            }
            match compile_exe_object(&checked.program, &checked.typed, &stem) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("error (AOT exe codegen): {}", err);
                    process::exit(1);
                }
            }
        };
        let t_codegen = Instant::now();

        let obj_path = out_dir.join(format!("{stem}.{}", platform.obj_ext()));
        let exe_path = out_dir.join(platform.exe_filename(&stem));
        if let Err(err) = fs::write(&obj_path, &obj_bytes) {
            eprintln!("error: failed to write `{}`: {}", obj_path.display(), err);
            process::exit(1);
        }

        let rt_dll = match trojan::link_standalone_exe(platform, &obj_path, &exe_path) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("error (link): {}", err);
                process::exit(1);
            }
        };
        let t_done = Instant::now();
        let exe_size = fs::metadata(&exe_path).map(|m| m.len()).unwrap_or(0);

        println!(
            "BUILT standalone executable `{}` ({}, {} module(s), {})!",
            exe_path.display(),
            platform.display_name(),
            loaded.modules_loaded,
            if release_mode { "RELEASE" } else { "DEV" }
        );
        println!("   Executable : {} ({} bytes)", exe_path.display(), exe_size);
        println!("   Runtime    : {}", rt_dll.display());
        if let Some(banner) = compiler_banner {
            println!("   Optimizer  : {}", banner);
        }
        if let Some(c_path) = emitted_c_path {
            println!("   C11 Source : {}", c_path.display());
        }
        println!(
            "   Total: {:.2} ms (Front+VRA {:.2} | {} {:.2} | Link {:.2})",
            t_done.duration_since(t0).as_secs_f64() * 1000.0,
            t_frontend.duration_since(t0).as_secs_f64() * 1000.0,
            backend_label,
            t_codegen.duration_since(t_frontend).as_secs_f64() * 1000.0,
            t_done.duration_since(t_codegen).as_secs_f64() * 1000.0,
        );
        return;
    }

    // === TROJAN HORSE WEBASSEMBLY (`div build lib.div --for wasm [--emit-c]`) ===
    if target == "wasm" {
        let keep_c = if emit_c {
            Some(out_dir.join(format!("{stem}.wasm.c")))
        } else {
            None
        };
        let wasm_out = match compile_wasm_object(
            &checked.program,
            &checked.typed,
            &stem,
            keep_c.as_deref(),
        ) {
            Ok(w) => w,
            Err(err) => {
                eprintln!("error (WASM32 codegen): {}", err);
                process::exit(1);
            }
        };
        let t_codegen = Instant::now();

        let exported_fns = to_exported_fns(wasm_out.exported_fns);
        if exported_fns.is_empty() {
            eprintln!(
                "error: no exported functions found in `{}` (mark functions with `@export(wasm) pub fn ...`)",
                path
            );
            process::exit(1);
        }

        let obj_path = out_dir.join(format!("{stem}.wasm.o"));
        let wasm_filename = format!("{stem}.wasm");
        let wasm_path = out_dir.join(&wasm_filename);
        let js_path = out_dir.join(format!("{stem}.wasm.mjs"));
        let dts_path = out_dir.join(format!("{stem}.wasm.d.ts"));

        if let Err(err) = fs::write(&obj_path, &wasm_out.obj_bytes) {
            eprintln!("error: failed to write `{}`: {}", obj_path.display(), err);
            process::exit(1);
        }
        if let Err(err) = trojan::link_wasm_module(&obj_path, &wasm_path) {
            let _ = fs::remove_file(&obj_path);
            eprintln!("error (wasm link): {}", err);
            process::exit(1);
        }
        let _ = fs::remove_file(&obj_path);
        let t_link = Instant::now();

        let js_code = trojan::generate_wasm_js_wrapper(&stem, &wasm_filename, &exported_fns);
        if let Err(err) = fs::write(&js_path, js_code) {
            eprintln!("error: failed to write `{}`: {}", js_path.display(), err);
            process::exit(1);
        }
        let dts_code = trojan::generate_typescript_dts(&stem, &exported_fns, true);
        if let Err(err) = fs::write(&dts_path, dts_code) {
            eprintln!("error: failed to write `{}`: {}", dts_path.display(), err);
            process::exit(1);
        }

        let t_done = Instant::now();
        let wasm_size = fs::metadata(&wasm_path).map(|m| m.len()).unwrap_or(0);
        let exported_names: Vec<&str> = exported_fns.iter().map(|f| f.name.as_str()).collect();

        println!(
            "BUILT `{}` -> target `wasm` (WASM32 SIMD128, {} module(s), {} exported fn: {})",
            path,
            loaded.modules_loaded,
            exported_names.len(),
            exported_names.join(", ")
        );
        println!("   WASM Binary : {} ({} bytes)", wasm_path.display(), wasm_size);
        println!("   JS Wrapper  : {}", js_path.display());
        println!("   TS Types    : {}", dts_path.display());
        println!(
            "   Optimizer   : {} ({})",
            wasm_out.compiler.version,
            wasm_out.compiler.path.display()
        );
        if let Some(c_path) = keep_c {
            println!("   C11 Source  : {}", c_path.display());
        }
        println!(
            "   Total: {:.2} ms (Front+VRA {:.2} | LLVM wasm32 SIMD128 {:.2} | Link {:.2} | Bindings {:.2})",
            t_done.duration_since(t0).as_secs_f64() * 1000.0,
            t_frontend.duration_since(t0).as_secs_f64() * 1000.0,
            t_codegen.duration_since(t_frontend).as_secs_f64() * 1000.0,
            t_link.duration_since(t_codegen).as_secs_f64() * 1000.0,
            t_done.duration_since(t_link).as_secs_f64() * 1000.0,
        );
        return;
    }

    // === TROJAN HORSE NODE.JS NATIVE N-API v8 ADDON (`div build lib.div --for node [--release] [--target ...] [--emit-c]`) ===
    if target == "node" {
        let is_cross = platform != TargetPlatform::host();
        let mut backend_label = "Cranelift AOT + N-API shim".to_string();
        let compiler_banner: Option<String>;
        let mut emitted_c_path: Option<PathBuf> = None;

        let obj_path = out_dir.join(format!("{stem}.{}", platform.obj_ext()));
        let shim_obj_path = out_dir.join(format!("{stem}_napi.{}", platform.obj_ext()));
        let node_filename = format!("{stem}.node");
        let node_path = out_dir.join(&node_filename);
        let mjs_path = out_dir.join(format!("{stem}.mjs"));
        let dts_path = out_dir.join(format!("{stem}.d.ts"));
        let header_path = out_dir.join(format!("{stem}.h"));

        let (exported_fns, obj_list): (Vec<ExportedFn>, Vec<PathBuf>) = if release_mode || is_cross {
            let keep_c = if emit_c {
                Some(out_dir.join(format!("{stem}.node.c")))
            } else {
                None
            };
            let rel = if is_cross {
                compile_target_node_object(
                    &checked.program,
                    &checked.typed,
                    &stem,
                    platform.llvm_triple(),
                    keep_c.as_deref(),
                )
            } else {
                compile_node_release_object(
                    &checked.program,
                    &checked.typed,
                    &stem,
                    keep_c.as_deref(),
                )
            };
            let rel = match rel {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error (LLVM release Node N-API codegen): {}", err);
                    process::exit(1);
                }
            };
            emitted_c_path = keep_c;
            backend_label = if is_cross {
                format!(
                    "{} --target={} -O3 (fused N-API)",
                    rel.compiler.kind.display_name(),
                    platform.llvm_triple()
                )
            } else {
                format!(
                    "{} -O3 -march=native (fused N-API)",
                    rel.compiler.kind.display_name()
                )
            };
            compiler_banner = Some(format!(
                "{} ({})",
                rel.compiler.version,
                rel.compiler.path.display()
            ));
            if let Err(err) = fs::write(&obj_path, &rel.obj_bytes) {
                eprintln!("error: failed to write `{}`: {}", obj_path.display(), err);
                process::exit(1);
            }
            (to_exported_fns(rel.exported_fns), vec![obj_path.clone()])
        } else {
            let obj_out = match compile_object(&checked.program, &checked.typed, &stem) {
                Ok(o) => o,
                Err(err) => {
                    eprintln!("error (AOT codegen): {}", err);
                    process::exit(1);
                }
            };
            if obj_out.exported_fns.is_empty() {
                eprintln!(
                    "error: no exported functions found in `{}` (mark functions with `@export(node) pub fn ...`)",
                    path
                );
                process::exit(1);
            }
            let rel_exports: Vec<ReleaseExportedFn> = obj_out
                .exported_fns
                .iter()
                .map(|f| ReleaseExportedFn {
                    name: f.name.clone(),
                    targets: f.targets.clone(),
                    params: f.params.clone(),
                    ret: f.ret.clone(),
                })
                .collect();
            let (shim_bytes, shim_cc) = match compile_napi_shim_object(&rel_exports, &stem) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error (Node N-API shim codegen): {}", err);
                    process::exit(1);
                }
            };
            compiler_banner = Some(format!(
                "Cranelift AOT + {} N-API shim ({})",
                shim_cc.kind.display_name(),
                shim_cc.version
            ));
            if let Err(err) = fs::write(&obj_path, &obj_out.obj_bytes) {
                eprintln!("error: failed to write `{}`: {}", obj_path.display(), err);
                process::exit(1);
            }
            if let Err(err) = fs::write(&shim_obj_path, &shim_bytes) {
                eprintln!("error: failed to write `{}`: {}", shim_obj_path.display(), err);
                process::exit(1);
            }
            (
                obj_out.exported_fns,
                vec![obj_path.clone(), shim_obj_path.clone()],
            )
        };
        let t_codegen = Instant::now();

        let obj_refs: Vec<&Path> = obj_list.iter().map(|p| p.as_path()).collect();
        if let Err(err) = trojan::link_node_addon(platform, &obj_refs, &node_path, NAPI_IMPORT_SYMBOLS)
        {
            eprintln!("error (node addon link): {}", err);
            process::exit(1);
        }
        let _ = fs::remove_file(&shim_obj_path);
        let t_link = Instant::now();

        let mjs_code = trojan::generate_node_esm_wrapper(&stem, &node_filename, &exported_fns);
        if let Err(err) = fs::write(&mjs_path, mjs_code) {
            eprintln!("error: failed to write `{}`: {}", mjs_path.display(), err);
            process::exit(1);
        }
        let dts_code = trojan::generate_typescript_dts(&stem, &exported_fns, false);
        if let Err(err) = fs::write(&dts_path, dts_code) {
            eprintln!("error: failed to write `{}`: {}", dts_path.display(), err);
            process::exit(1);
        }
        let header_code = trojan::generate_c_header(&stem, &exported_fns);
        if let Err(err) = fs::write(&header_path, header_code) {
            eprintln!("error: failed to write `{}`: {}", header_path.display(), err);
            process::exit(1);
        }

        let t_done = Instant::now();
        let node_size = fs::metadata(&node_path).map(|m| m.len()).unwrap_or(0);
        let exported_names: Vec<&str> = exported_fns.iter().map(|f| f.name.as_str()).collect();

        println!(
            "BUILT `{}` -> target `node` ({}, {}, N-API v8 zero-copy, {} module(s), {} exported fn: {})",
            path,
            platform.display_name(),
            if release_mode || is_cross { "RELEASE" } else { "DEV" },
            loaded.modules_loaded,
            exported_names.len(),
            exported_names.join(", ")
        );
        println!("   Node Addon : {} ({} bytes)", node_path.display(), node_size);
        println!("   ESM Module : {}", mjs_path.display());
        println!("   TS Types   : {}", dts_path.display());
        println!("   C Header   : {}", header_path.display());
        if let Some(banner) = compiler_banner {
            println!("   Optimizer  : {}", banner);
        }
        if let Some(c_path) = emitted_c_path {
            println!("   C11 Source : {}", c_path.display());
        }
        println!(
            "   Total: {:.2} ms (Front+VRA {:.2} | {} {:.2} | Link {:.2} | Bindings {:.2})",
            t_done.duration_since(t0).as_secs_f64() * 1000.0,
            t_frontend.duration_since(t0).as_secs_f64() * 1000.0,
            backend_label,
            t_codegen.duration_since(t_frontend).as_secs_f64() * 1000.0,
            t_link.duration_since(t_codegen).as_secs_f64() * 1000.0,
            t_done.duration_since(t_link).as_secs_f64() * 1000.0,
        );
        return;
    }

    // === TROJAN HORSE SHARED LIBRARY (`div build lib.div --for python|c [--release] [--target ...] [--emit-c]`) ===
    let is_cross = platform != TargetPlatform::host();
    let mut backend_label = "Cranelift AOT".to_string();
    let mut compiler_banner: Option<String> = None;
    let mut emitted_c_path: Option<PathBuf> = None;

    let (obj_bytes, exported_fns) = if release_mode || is_cross {
        let keep_c = if emit_c {
            Some(out_dir.join(format!("{stem}.c")))
        } else {
            None
        };
        let rel = if is_cross {
            compile_target_object(
                &checked.program,
                &checked.typed,
                &stem,
                platform.llvm_triple(),
                keep_c.as_deref(),
            )
        } else {
            compile_release_object(
                &checked.program,
                &checked.typed,
                &stem,
                true,
                false,
                keep_c.as_deref(),
            )
        };
        let rel = match rel {
            Ok(r) => r,
            Err(err) => {
                eprintln!("error (LLVM release shared-lib codegen): {}", err);
                process::exit(1);
            }
        };
        emitted_c_path = keep_c;
        backend_label = if is_cross {
            format!(
                "{} --target={} -O3 -fPIC",
                rel.compiler.kind.display_name(),
                platform.llvm_triple()
            )
        } else {
            format!("{} -O3 -march=native", rel.compiler.kind.display_name())
        };
        compiler_banner = Some(format!(
            "{} ({})",
            rel.compiler.version,
            rel.compiler.path.display()
        ));
        (rel.obj_bytes, to_exported_fns(rel.exported_fns))
    } else {
        if emit_c {
            if let Ok((c_src, _)) = emit_c_source(&checked.program, &checked.typed, true, false) {
                let c_path = out_dir.join(format!("{stem}.c"));
                if fs::write(&c_path, &c_src).is_ok() {
                    emitted_c_path = Some(c_path);
                }
            }
        }
        let obj_out = match compile_object(&checked.program, &checked.typed, &stem) {
            Ok(o) => o,
            Err(err) => {
                eprintln!("error (AOT codegen): {}", err);
                process::exit(1);
            }
        };
        (obj_out.obj_bytes, obj_out.exported_fns)
    };
    let t_codegen = Instant::now();

    if exported_fns.is_empty() {
        eprintln!(
            "error: no exported functions found in `{}` (mark functions with `@export({}) pub fn ...`)",
            path, target
        );
        process::exit(1);
    }

    let obj_path = out_dir.join(format!("{stem}.{}", platform.obj_ext()));
    let lib_filename = platform.shared_lib_filename(&stem);
    let lib_path = out_dir.join(&lib_filename);
    let header_path = out_dir.join(format!("{stem}.h"));

    if let Err(err) = fs::write(&obj_path, &obj_bytes) {
        eprintln!("error: failed to write `{}`: {}", obj_path.display(), err);
        process::exit(1);
    }

    if let Err(err) = trojan::link_shared_library(platform, &obj_path, &lib_path, &exported_fns) {
        eprintln!("error (link): {}", err);
        process::exit(1);
    }
    let t_link = Instant::now();

    // Always emit C99 ABI header (`div_abi_v1`)
    let header_code = trojan::generate_c_header(&stem, &exported_fns);
    if let Err(err) = fs::write(&header_path, header_code) {
        eprintln!("error: failed to write `{}`: {}", header_path.display(), err);
        process::exit(1);
    }

    // Emit zero-copy Python wrapper if `--for python`
    let mut py_path_opt = None;
    if target == "python" {
        let py_path = out_dir.join(format!("{stem}.py"));
        let py_code = trojan::generate_python_wrapper(&stem, &lib_filename, &exported_fns);
        if let Err(err) = fs::write(&py_path, py_code) {
            eprintln!("error: failed to write `{}`: {}", py_path.display(), err);
            process::exit(1);
        }
        py_path_opt = Some(py_path);
    }

    let t_done = Instant::now();
    let lib_size = fs::metadata(&lib_path).map(|m| m.len()).unwrap_or(0);
    let exported_names: Vec<&str> = exported_fns.iter().map(|f| f.name.as_str()).collect();

    println!(
        "BUILT `{}` -> target `{}` ({}, {}, {} module(s), {} exported fn: {})",
        path,
        target,
        platform.display_name(),
        if release_mode || is_cross { "RELEASE" } else { "DEV" },
        loaded.modules_loaded,
        exported_names.len(),
        exported_names.join(", ")
    );
    println!("   Native Lib : {} ({} bytes)", lib_path.display(), lib_size);
    println!("   C Header   : {}", header_path.display());
    if let Some(py_path) = py_path_opt {
        println!("   Python Mod : {}", py_path.display());
    }
    if let Some(banner) = compiler_banner {
        println!("   Optimizer  : {}", banner);
    }
    if let Some(c_path) = emitted_c_path {
        println!("   C11 Source : {}", c_path.display());
    }
    println!(
        "   Total: {:.2} ms (Front+VRA {:.2} | {} {:.2} | Link {:.2} | Bindings {:.2})",
        t_done.duration_since(t0).as_secs_f64() * 1000.0,
        t_frontend.duration_since(t0).as_secs_f64() * 1000.0,
        backend_label,
        t_codegen.duration_since(t_frontend).as_secs_f64() * 1000.0,
        t_link.duration_since(t_codegen).as_secs_f64() * 1000.0,
        t_done.duration_since(t_link).as_secs_f64() * 1000.0,
    );
}

fn cmd_init(name: &str) {
    let root = PathBuf::from(name);
    let src_dir = root.join("src");
    if let Err(err) = fs::create_dir_all(&src_dir) {
        eprintln!("error: failed to create `{}`: {}", src_dir.display(), err);
        process::exit(1);
    }

    let manifest = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n"
    );
    let main_div = format!(
        r#"// Welcome to DIV!
// Run:  `div run src/main.div`
// Test: `div test src/main.div`

struct Item {{
    qty: i64,
    price: i64,
}}

fn line_total(qty: i64, price: i64) -> i64 {{
    return region req {{
        let item = @req Item {{ qty: qty, price: price }}
        item.qty * item.price
    }}
}}

fn main() {{
    let total = line_total(12, 2500)
    print("Hello from `{name}`! Arena-computed total =", total)
}}

test "arena line_total computes accurately" {{
    assert(line_total(12, 2500) == 30000, "12 * 2500 should equal 30000")
}}
"#
    );
    let accel_div = r#"// Export this DIV module straight to Python & C with:
//   `div build src/accel.div --for python --out dist`

@export(python, c)
pub fn sum_scaled(values: Slice<f64>, scale: f64) -> f64 {
    let mut total = 0.0
    for v in values {
        total += v * scale
    }
    return total
}
"#;
    let gitignore = "/dist\n*.obj\n*.dll\n*.exe\n";

    let files = [
        (root.join("div.toml"), manifest),
        (src_dir.join("main.div"), main_div),
        (src_dir.join("accel.div"), accel_div.to_string()),
        (root.join(".gitignore"), gitignore.to_string()),
    ];
    for (p, content) in files {
        if let Err(err) = fs::write(&p, content) {
            eprintln!("error: failed to write `{}`: {}", p.display(), err);
            process::exit(1);
        }
    }

    println!("CREATED new DIV project `{}`!", name);
    println!("   {}/div.toml", name);
    println!("   {}/src/main.div    (run: `div run {}/src/main.div` | test: `div test {}/src`)", name, name, name);
    println!(
        "   {}/src/accel.div   (export to Python: `div build {}/src/accel.div --for python`)",
        name, name
    );
}

fn cmd_fmt(args: &[String]) {
    let mut target_path: Option<PathBuf> = None;
    let mut check_only = false;

    for arg in args {
        match arg.as_str() {
            "--check" | "-c" => check_only = true,
            other => target_path = Some(PathBuf::from(other)),
        }
    }

    let root = target_path.unwrap_or_else(|| PathBuf::from("."));
    if !root.exists() {
        eprintln!("error: path `{}` does not exist", root.display());
        process::exit(1);
    }

    let mut files = Vec::new();
    discover_div_files(&root, &mut files);
    if files.is_empty() {
        eprintln!("error: no `.div` files found under `{}`", root.display());
        process::exit(1);
    }

    let t0 = Instant::now();
    let mut formatted_count = 0usize;
    let mut unchanged_count = 0usize;
    let mut error_count = 0usize;

    for path in &files {
        let src = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: failed to read `{}`: {}", path.display(), err);
                error_count += 1;
                continue;
            }
        };
        let sf = SourceFile::new(path.display().to_string(), src.clone());
        match divc_fmt::format_source(&src) {
            Ok(out) => {
                if out.changed {
                    formatted_count += 1;
                    if check_only {
                        println!("NEEDS FORMAT: {}", path.display());
                    } else if let Err(err) = fs::write(path, &out.formatted) {
                        eprintln!("error: failed to write `{}`: {}", path.display(), err);
                        error_count += 1;
                    } else {
                        println!("FORMATTED: {}", path.display());
                    }
                } else {
                    unchanged_count += 1;
                }
            }
            Err(err) => {
                error_count += 1;
                eprintln!("SKIPPED (syntax error) `{}`:", path.display());
                for d in &err.diagnostics {
                    eprint!("{}", d.render(&sf));
                }
            }
        }
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if check_only {
        if formatted_count == 0 && error_count == 0 {
            println!(
                "OK: {} file(s) already formatted cleanly in {:.2} ms",
                unchanged_count, elapsed_ms
            );
        } else {
            println!(
                "CHECK FAILED: {} file(s) need formatting, {} unchanged, {} syntax error(s) ({:.2} ms)",
                formatted_count, unchanged_count, error_count, elapsed_ms
            );
            process::exit(1);
        }
    } else {
        println!(
            "FMT DONE: {} formatted, {} unchanged, {} skipped in {:.2} ms",
            formatted_count, unchanged_count, error_count, elapsed_ms
        );
        if error_count > 0 {
            process::exit(1);
        }
    }
}

fn cmd_pkg(args: &[String]) {
    if args.is_empty() {
        print_pkg_usage();
        process::exit(1);
    }

    let sub = args[0].as_str();
    let rest = &args[1..];
    let t0 = Instant::now();

    match sub {
        "help" | "--help" | "-h" => {
            print_pkg_usage();
        }
        "new-lib" => {
            let name = rest.first().cloned().unwrap_or_else(|| {
                eprintln!("error: `div pkg new-lib <name>` requires a library name");
                process::exit(1);
            });
            if let Err(err) = divc_pkg::manifest::validate_package_name(&name) {
                eprintln!("error: {err}");
                process::exit(1);
            }
            let root = PathBuf::from(&name);
            let src_dir = root.join("src");
            if let Err(err) = fs::create_dir_all(&src_dir) {
                eprintln!("error: failed to create `{}`: {}", src_dir.display(), err);
                process::exit(1);
            }
            let manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n"
            );
            let lib_div = format!(
                "// DIV Library Package `{name}`\n\npub fn add(a: i64, b: i64) -> i64 {{\n    return a + b\n}}\n\ntest \"{name} add works\" {{\n    assert(add(20, 22) == 42)\n}}\n"
            );
            if let Err(err) = fs::write(root.join("div.toml"), manifest) {
                eprintln!("error: {err}");
                process::exit(1);
            }
            if let Err(err) = fs::write(src_dir.join("lib.div"), lib_div) {
                eprintln!("error: {err}");
                process::exit(1);
            }
            println!("CREATED DIV library package `{name}` (v0.1.0)!");
            println!("   {name}/div.toml");
            println!("   {name}/src/lib.div");
        }
        "add" => {
            if rest.is_empty() {
                eprintln!("error: `div pkg add <name> --path <dir> | --version <ver> | --git <url>`");
                process::exit(1);
            }
            let pkg_name = rest[0].clone();
            let mut dep_path: Option<String> = None;
            let mut dep_ver: Option<String> = None;
            let mut dep_git: Option<String> = None;
            let mut dep_rev: Option<String> = None;
            let mut dep_tag: Option<String> = None;
            let mut dep_branch: Option<String> = None;
            let mut proj_dir = PathBuf::from(".");

            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--path" if i + 1 < rest.len() => {
                        dep_path = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    "--version" | "-v" if i + 1 < rest.len() => {
                        dep_ver = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    "--git" if i + 1 < rest.len() => {
                        dep_git = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    "--rev" if i + 1 < rest.len() => {
                        dep_rev = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    "--tag" if i + 1 < rest.len() => {
                        dep_tag = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    "--branch" if i + 1 < rest.len() => {
                        dep_branch = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    "--dir" | "-C" if i + 1 < rest.len() => {
                        proj_dir = PathBuf::from(&rest[i + 1]);
                        i += 2;
                    }
                    other => {
                        eprintln!("error: unexpected flag `{other}` in `div pkg add`");
                        process::exit(1);
                    }
                }
            }

            let spec = if let Some(path) = dep_path {
                divc_pkg::manifest::DepSpec::Path {
                    path,
                    version: dep_ver,
                }
            } else if let Some(git) = dep_git {
                divc_pkg::manifest::DepSpec::Git {
                    git,
                    rev: dep_rev,
                    tag: dep_tag,
                    branch: dep_branch,
                }
            } else if let Some(version) = dep_ver {
                divc_pkg::manifest::DepSpec::Registry { version }
            } else {
                eprintln!("error: specify `--path <dir>`, `--version <ver>`, or `--git <url>`");
                process::exit(1);
            };

            match divc_pkg::add_dependency(&proj_dir, &pkg_name, spec) {
                Ok((graph, lock_path)) => {
                    let pkg = &graph.packages[&pkg_name];
                    println!(
                        "ADDED `{}` v{} ({}) | sha256:{}",
                        pkg.name,
                        pkg.version,
                        pkg.source,
                        &pkg.sha256[..12]
                    );
                    println!(
                        "   Updated `div.toml` & `{}` ({} total package(s)) in {:.2} ms",
                        lock_path.display(),
                        graph.packages.len(),
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                Err(err) => {
                    eprintln!("error (div pkg add): {err}");
                    process::exit(1);
                }
            }
        }
        "remove" | "rm" => {
            if rest.is_empty() {
                eprintln!("error: `div pkg remove <name> [--dir <proj>]`");
                process::exit(1);
            }
            let pkg_name = &rest[0];
            let proj_dir = parse_pkg_dir_flag(&rest[1..]);
            match divc_pkg::remove_dependency(&proj_dir, pkg_name) {
                Ok((graph, lock_path)) => {
                    println!(
                        "REMOVED `{pkg_name}` | updated `div.toml` & `{}` ({} package(s) remaining) in {:.2} ms",
                        lock_path.display(),
                        graph.packages.len(),
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                Err(err) => {
                    eprintln!("error (div pkg remove): {err}");
                    process::exit(1);
                }
            }
        }
        "install" | "lock" => {
            let proj_dir = parse_pkg_dir_flag(rest);
            match divc_pkg::sync_lockfile(&proj_dir) {
                Ok((graph, lock_path)) => {
                    println!(
                        "LOCKED `{}` v{} -> `{}` ({} package(s)) in {:.2} ms",
                        graph.root_manifest.package.name,
                        graph.root_manifest.package.version,
                        lock_path.display(),
                        graph.packages.len(),
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                    for pkg in graph.packages.values() {
                        println!(
                            "   - {} v{} [{}] sha256:{}",
                            pkg.name,
                            pkg.version,
                            pkg.source,
                            &pkg.sha256[..12]
                        );
                    }
                }
                Err(err) => {
                    eprintln!("error (div pkg install): {err}");
                    process::exit(1);
                }
            }
        }
        "tree" | "list" => {
            let proj_dir = parse_pkg_dir_flag(rest);
            match divc_pkg::resolve_project(&proj_dir) {
                Ok(graph) => {
                    print!("{}", graph.format_tree());
                    println!(
                        "\nResolved {} package(s) in {:.2} ms",
                        graph.packages.len(),
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                Err(err) => {
                    eprintln!("error (div pkg tree): {err}");
                    process::exit(1);
                }
            }
        }
        "verify" => {
            let proj_dir = parse_pkg_dir_flag(rest);
            match divc_pkg::verify_lockfile(&proj_dir) {
                Ok(verified) => {
                    println!(
                        "VERIFIED `div.lock`: {} package(s) match exact SHA-256 digests in {:.2} ms!",
                        verified.len(),
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                    for line in verified {
                        println!("   [OK] {line}");
                    }
                }
                Err(err) => {
                    eprintln!("error (div pkg verify): {err}");
                    process::exit(1);
                }
            }
        }
        other => {
            eprintln!("error: unknown `div pkg` subcommand `{other}`\n");
            print_pkg_usage();
            process::exit(1);
        }
    }
}

fn parse_pkg_dir_flag(args: &[String]) -> PathBuf {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" | "-C" if i + 1 < args.len() => return PathBuf::from(&args[i + 1]),
            other if !other.starts_with('-') => return PathBuf::from(other),
            _ => i += 1,
        }
    }
    PathBuf::from(".")
}

fn print_pkg_usage() {
    println!("DIV Native Package Manager (`div pkg` — zero-dep SHA-256 lockfile)");
    println!();
    println!("USAGE:");
    println!("  div pkg new-lib <name>                               Create a reusable DIV library package");
    println!("  div pkg add <name> --path <dir> [--version <ver>]    Add a local path dependency & lock");
    println!("  div pkg add <name> --version <ver>                   Add a local registry dependency & lock");
    println!("  div pkg add <name> --git <url> [--rev|--tag|--branch] Add a git dependency & lock");
    println!("  div pkg remove <name> [--dir <proj>]                 Remove a dependency & update div.lock");
    println!("  div pkg install [--dir <proj>]                       Resolve div.toml & write div.lock");
    println!("  div pkg tree [--dir <proj>]                          Display resolved transitive dependency tree");
    println!("  div pkg verify [--dir <proj>]                        Verify exact SHA-256 integrity of div.lock");
}

fn print_usage() {
    println!("DIV Programming Language Compiler (divc v1.1.0 — div_abi_v1 — MIT License)");
    println!();
    println!("USAGE:");
    println!("  div init [name]                                      Create a new DIV starter project");
    println!("  div doctor                                           Diagnose toolchain, ABI v1, LLVM, linker & live JIT");
    println!("  div pkg <add|remove|install|tree|verify|new-lib>     Manage DIV packages & SHA-256 div.lock");
    println!("  div lex <file.div>                                   Tokenize a DIV source file (Station 1)");
    println!("  div ast <file.div>                                   Parse and print the AST (Station 2)");
    println!("  div check <file.div> [--no-std]                      Type-check & VRA verify (multi-file, packages, or bare-metal!)");
    println!("  div run <file.div>                                   Compile & run native x86_64 JIT");
    println!("  div test [file|dir] [--filter <name>]                Run built-in `test \"...\"` suite natively!");
    println!("  div bench [file|dir] [--release|--compare] [--json]  Profile `bench \"...\"` (median/P95/P99 + leak audit!)");
    println!("  div fmt [file|dir] [--check]                         Format DIV source code canonically");
    println!("  div build <file.div> --exe [--release] [--emit-c]    Build standalone binary (Cranelift dev / LLVM -O3 release)");
    println!("  div build <file.div> --no-std [--target x86_64-none] Build freestanding bare-metal .o (0 libc, 0 div_rt_*)");
    println!("  div build <file.div> --for python|node|wasm|c        Build native lib / .node / .wasm [--target linux-x64|...]");
    println!("  div build <file.div> --emit-c                        Emit freestanding C11 source to dist/<name>.c");
    println!("  div lsp                                              Start Language Server Protocol (stdio)");
    println!("  div version                                          Show compiler version");
}

fn cmd_doctor() {
    let host = TargetPlatform::host();
    let abi_ver = div_rt::div_rt_abi_version();
    let rt_ver = unsafe {
        std::ffi::CStr::from_ptr(div_rt::div_rt_version_cstr() as *const i8)
            .to_string_lossy()
            .into_owned()
    };

    println!("DIV Toolchain Doctor (div {} — div_abi_v{})", env!("CARGO_PKG_VERSION"), abi_ver);
    println!("============================================================");
    println!(
        "  [OK]   Compiler Binary : {}",
        env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "div".to_string())
    );
    println!(
        "  [OK]   Host Platform   : {} ({})",
        host.display_name(),
        host.llvm_triple()
    );
    println!(
        "  [OK]   Stable ABI      : div_abi_v{} (div_rt runtime v{})",
        abi_ver, rt_ver
    );

    let mut warnings = 0usize;

    match trojan::find_div_rt_artifacts(host) {
        Ok((shared, _)) => {
            println!("  [OK]   Runtime Library : {}", shared.display());
        }
        Err(err) => {
            warnings += 1;
            println!("  [WARN] Runtime Library : {}", err);
        }
    }

    match divc_codegen_c::compiler::discover_release_compiler() {
        Ok(cc) => {
            println!(
                "  [OK]   LLVM/--release  : {} ({})",
                cc.version,
                cc.path.display()
            );
        }
        Err(err) => {
            warnings += 1;
            println!("  [WARN] LLVM/--release  : {}", err);
        }
    }

    match trojan::find_rust_lld_path() {
        Some(lld) => {
            println!("  [OK]   Native Linker   : {}", lld.display());
        }
        None => {
            warnings += 1;
            println!("  [WARN] Native Linker   : `rust-lld` not found (fallback to system linker)");
        }
    }

    for (label, bin) in [("Python Interop ", "python"), ("Node.js Interop", "node")] {
        match process::Command::new(bin).arg("--version").output() {
            Ok(out) if out.status.success() => {
                let raw = String::from_utf8_lossy(&out.stdout);
                let line = raw
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let line = if line.is_empty() {
                    String::from_utf8_lossy(&out.stderr).trim().to_string()
                } else {
                    line
                };
                println!("  [OK]   {label} : {line}");
            }
            _ => {
                println!("  [INFO] {label} : not on PATH (optional)");
            }
        }
    }

    // Live Cranelift JIT + VRA + RAII zero-leak self-test!
    let t0 = Instant::now();
    let probe_src = r#"
        fn main() {
            let s = String.from("div_abi_v1")
            assert(s.len == 10)
        }
    "#;
    let before_allocs = div_rt::div_rt_live_allocs();
    let lexed = lex(probe_src);
    let parsed = parse(probe_src, &lexed.tokens);
    let checked = check(&parsed.program);
    let vra = verify(&checked.program, &checked.typed);
    let jit_ok = lexed.diagnostics.is_empty()
        && parsed.diagnostics.is_empty()
        && checked.diagnostics.is_empty()
        && vra.diagnostics.is_empty()
        && compile_jit(&checked.program, &checked.typed)
            .and_then(|c| c.run_main())
            .is_ok();
    let after_allocs = div_rt::div_rt_live_allocs();
    let delta = after_allocs - before_allocs;
    let probe_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if jit_ok && delta == 0 {
        println!(
            "  [OK]   Live JIT + RAII : PASS in {:.2} ms (VRA safe, {} heap leaks)",
            probe_ms, delta
        );
    } else {
        println!(
            "  [FAIL] Live JIT + RAII : jit_ok={} alloc_delta={}",
            jit_ok, delta
        );
        process::exit(1);
    }

    println!("============================================================");
    if warnings == 0 {
        println!(
            "STATUS: READY — DIV v{} toolchain is 100% healthy!",
            env!("CARGO_PKG_VERSION")
        );
    } else {
        println!("STATUS: READY WITH {} WARNING(S) (JIT works; check warnings above for AOT/--release).", warnings);
    }
}

fn cmd_bench(args: &[String]) {
    let mut target_path: Option<PathBuf> = None;
    let mut release = false;
    let mut compare = false;
    let mut filter: Option<String> = None;
    let mut samples: usize = 15;
    let mut warmup_ms: u64 = 40;
    let mut sample_ms: u64 = 8;
    let mut json_out: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--release" | "-r" => {
                release = true;
                i += 1;
            }
            "--compare" => {
                compare = true;
                i += 1;
            }
            "--filter" | "-f" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--filter` expects a benchmark name substring");
                    process::exit(1);
                }
                filter = Some(args[i + 1].clone());
                i += 2;
            }
            "--samples" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--samples` expects a positive integer");
                    process::exit(1);
                }
                samples = args[i + 1].parse::<usize>().unwrap_or_else(|_| {
                    eprintln!("error: invalid `--samples` value `{}`", args[i + 1]);
                    process::exit(1);
                });
                i += 2;
            }
            "--warmup" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--warmup` expects milliseconds");
                    process::exit(1);
                }
                warmup_ms = args[i + 1].parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("error: invalid `--warmup` value `{}`", args[i + 1]);
                    process::exit(1);
                });
                i += 2;
            }
            "--sample-ms" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--sample-ms` expects milliseconds");
                    process::exit(1);
                }
                sample_ms = args[i + 1].parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("error: invalid `--sample-ms` value `{}`", args[i + 1]);
                    process::exit(1);
                });
                i += 2;
            }
            "--json" => {
                if i + 1 >= args.len() {
                    eprintln!("error: `--json` expects an output file path");
                    process::exit(1);
                }
                json_out = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--help" | "-h" => {
                println!("DIV Built-in Microbenchmark Profiler (`div bench`)");
                println!();
                println!("USAGE:");
                println!("  div bench [file|dir] [OPTIONS]");
                println!();
                println!("OPTIONS:");
                println!("  --release, -r          Compile with LLVM Clang -O3 -march=native before profiling");
                println!("  --compare              Run BOTH Cranelift JIT and LLVM -O3 and print speedup table");
                println!("  --filter, -f <substr>  Run only benchmarks matching <substr>");
                println!("  --samples <N>          Independent timing samples per benchmark (default: 15)");
                println!("  --warmup <ms>          Warmup duration in ms (default: 40)");
                println!("  --sample-ms <ms>       Adaptive batch target duration per sample in ms (default: 8)");
                println!("  --json <out.json>      Export structured statistical results to JSON");
                return;
            }
            other => {
                target_path = Some(PathBuf::from(other));
                i += 1;
            }
        }
    }

    let root = target_path.unwrap_or_else(|| PathBuf::from("."));
    if !root.exists() {
        eprintln!("error: bench path `{}` does not exist", root.display());
        process::exit(1);
    }

    let is_single_file = root.is_file();
    let mut files = Vec::new();
    discover_div_files(&root, &mut files);
    if files.is_empty() {
        eprintln!("error: no `.div` files found under `{}`", root.display());
        process::exit(1);
    }

    let mode_label = if compare {
        "COMPARE (Cranelift DEV vs LLVM -O3 RELEASE)"
    } else if release {
        "LLVM -O3 RELEASE"
    } else {
        "Cranelift JIT DEV"
    };

    let mut total_benches = 0usize;
    let mut leaked_benches = 0usize;
    let mut json_records: Vec<String> = Vec::new();
    let suite_t0 = Instant::now();

    for file_path in &files {
        if !is_single_file {
            if let Ok(raw) = fs::read_to_string(file_path) {
                if !raw.contains("bench \"") {
                    continue;
                }
            }
        }

        let t_front = Instant::now();
        let loaded = load_program(file_path);
        let bench_items = loaded
            .program
            .items
            .iter()
            .filter(|it| matches!(it, Item::Bench(_)))
            .count();

        if !loaded.diagnostics.is_empty() {
            eprintln!("FAIL (compile) `{}`:", file_path.display());
            for d in &loaded.diagnostics {
                eprint!("{}", loaded.source_map.render(d));
            }
            process::exit(1);
        }
        if bench_items == 0 {
            if is_single_file {
                println!("No `bench \"...\"` blocks found in `{}`.", file_path.display());
            }
            continue;
        }

        let checked = check(&loaded.program);
        if !checked.diagnostics.is_empty() {
            eprintln!("FAIL (type check) `{}`:", file_path.display());
            for d in &checked.diagnostics {
                eprint!("{}", loaded.source_map.render(d));
            }
            process::exit(1);
        }

        let vra = verify(&checked.program, &checked.typed);
        if !vra.diagnostics.is_empty() {
            eprintln!("FAIL (VRA safety) `{}`:", file_path.display());
            for d in &vra.diagnostics {
                eprint!("{}", loaded.source_map.render(d));
            }
            process::exit(1);
        }
        let front_ms = t_front.elapsed().as_secs_f64() * 1000.0;

        if compare {
            let t_dev = Instant::now();
            let dev_suite = compile_jit_benches(&checked.program, &checked.typed)
                .unwrap_or_else(|e| {
                    eprintln!("FAIL (cranelift codegen): {}", e);
                    process::exit(1);
                });
            let dev_compile_ms = t_dev.elapsed().as_secs_f64() * 1000.0;
            let dev_reports = dev_suite.run_all(filter.as_deref(), warmup_ms, samples, sample_ms);

            let (rel_reports, rel_compile_ms, rel_compiler) = run_llvm_release_benches(
                file_path,
                &checked.program,
                &checked.typed,
                filter.as_deref(),
                warmup_ms,
                samples,
                sample_ms,
            );

            if dev_reports.is_empty() {
                continue;
            }
            total_benches += dev_reports.len();

            println!(
                "\nBenchmarking {} case(s) in `{}` [{}] (Front+VRA {:.2} ms | Cranelift {:.2} ms | LLVM {:.2} ms via {})",
                dev_reports.len(),
                file_path.display(),
                mode_label,
                front_ms,
                dev_compile_ms,
                rel_compile_ms,
                rel_compiler
            );
            println!(
                "{:<38} | {:>13} | {:>13} | {:>8} | {:>12} | {:>6}",
                "Benchmark", "Cranelift P50", "LLVM -O3 P50", "Speedup", "LLVM ops/s", "Leaks"
            );
            println!("{}", "-".repeat(104));
            for (d, r) in dev_reports.iter().zip(rel_reports.iter()) {
                let speedup = if r.median_ns > 0.0 {
                    d.median_ns / r.median_ns
                } else {
                    1.0
                };
                let leak_sum = d.alloc_delta.abs() + r.alloc_delta.abs();
                if leak_sum != 0 {
                    leaked_benches += 1;
                }
                let leak_str = if leak_sum == 0 {
                    "0".to_string()
                } else {
                    format!("LEAK {}", r.alloc_delta)
                };
                println!(
                    "{:<38} | {:>13} | {:>13} | {:>7.2}x | {:>12} | {:>6}",
                    truncate_label(&d.name, 38),
                    format_duration_ns(d.median_ns),
                    format_duration_ns(r.median_ns),
                    speedup,
                    format_ops(r.ops_per_sec),
                    leak_str
                );
                json_records.push(format!(
                    "    {{\"file\": \"{}\", \"name\": \"{}\", \"cranelift_median_ns\": {:.3}, \"llvm_median_ns\": {:.3}, \"speedup\": {:.3}, \"llvm_p95_ns\": {:.3}, \"llvm_p99_ns\": {:.3}, \"llvm_ops_per_sec\": {:.3}, \"alloc_delta\": {}}}",
                    escape_json_str(&file_path.display().to_string()),
                    escape_json_str(&d.name),
                    d.median_ns,
                    r.median_ns,
                    speedup,
                    r.p95_ns,
                    r.p99_ns,
                    r.ops_per_sec,
                    r.alloc_delta
                ));
            }
        } else {
            let (reports, compile_ms, backend_note) = if release {
                let (reps, ms, comp) = run_llvm_release_benches(
                    file_path,
                    &checked.program,
                    &checked.typed,
                    filter.as_deref(),
                    warmup_ms,
                    samples,
                    sample_ms,
                );
                (reps, ms, format!("LLVM -O3 via {comp}"))
            } else {
                let t_jit = Instant::now();
                let suite = compile_jit_benches(&checked.program, &checked.typed)
                    .unwrap_or_else(|e| {
                        eprintln!("FAIL (cranelift codegen): {}", e);
                        process::exit(1);
                    });
                let ms = t_jit.elapsed().as_secs_f64() * 1000.0;
                let reps = suite.run_all(filter.as_deref(), warmup_ms, samples, sample_ms);
                (reps, ms, "Cranelift JIT".to_string())
            };

            if reports.is_empty() {
                continue;
            }
            total_benches += reports.len();

            println!(
                "\nBenchmarking {} case(s) in `{}` [{}] (Front+VRA {:.2} ms | Build {:.2} ms)",
                reports.len(),
                file_path.display(),
                backend_note,
                front_ms,
                compile_ms
            );
            println!(
                "{:<34} | {:>11} | {:>11} | {:>11} | {:>11} | {:>11} | {:>6}",
                "Benchmark", "Min", "Median", "P95", "P99", "Throughput", "Leaks"
            );
            println!("{}", "-".repeat(111));
            for r in &reports {
                if r.alloc_delta != 0 {
                    leaked_benches += 1;
                }
                let leak_str = if r.alloc_delta == 0 {
                    "0".to_string()
                } else {
                    format!("+{}", r.alloc_delta)
                };
                println!(
                    "{:<34} | {:>11} | {:>11} | {:>11} | {:>11} | {:>11} | {:>6}",
                    truncate_label(&r.name, 34),
                    format_duration_ns(r.min_ns),
                    format_duration_ns(r.median_ns),
                    format_duration_ns(r.p95_ns),
                    format_duration_ns(r.p99_ns),
                    format_ops(r.ops_per_sec),
                    leak_str
                );
                json_records.push(format!(
                    "    {{\"file\": \"{}\", \"name\": \"{}\", \"samples\": {}, \"iters_per_sample\": {}, \"min_ns\": {:.3}, \"median_ns\": {:.3}, \"mean_ns\": {:.3}, \"p95_ns\": {:.3}, \"p99_ns\": {:.3}, \"stddev_ns\": {:.3}, \"ops_per_sec\": {:.3}, \"alloc_delta\": {}}}",
                    escape_json_str(&file_path.display().to_string()),
                    escape_json_str(&r.name),
                    r.samples,
                    r.iters_per_sample,
                    r.min_ns,
                    r.median_ns,
                    r.mean_ns,
                    r.p95_ns,
                    r.p99_ns,
                    r.stddev_ns,
                    r.ops_per_sec,
                    r.alloc_delta
                ));
            }
        }
    }

    if let Some(ref jp) = json_out {
        let mode_json = if compare {
            "compare"
        } else if release {
            "llvm-release"
        } else {
            "cranelift-dev"
        };
        let payload = format!(
            "{{\n  \"compiler\": \"div 1.1.0\",\n  \"mode\": \"{}\",\n  \"samples\": {},\n  \"results\": [\n{}\n  ]\n}}\n",
            mode_json,
            samples,
            json_records.join(",\n")
        );
        if let Err(err) = fs::write(jp, payload) {
            eprintln!("error: failed to write benchmark JSON `{}`: {}", jp.display(), err);
            process::exit(1);
        }
        println!("\nExported benchmark report JSON to `{}`.", jp.display());
    }

    let total_ms = suite_t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "\nBENCH DONE: {} benchmark(s), {} leak violation(s) in {:.2} ms",
        total_benches, leaked_benches, total_ms
    );
    if leaked_benches > 0 {
        eprintln!("FAIL: {} benchmark(s) leaked heap allocations!", leaked_benches);
        process::exit(2);
    }
}

fn run_llvm_release_benches(
    file_path: &Path,
    program: &divc_parser::ast::Program,
    typed: &divc_sema::types::TypedProgram,
    filter: Option<&str>,
    warmup_ms: u64,
    samples: usize,
    sample_ms: u64,
) -> (Vec<BenchReport>, f64, String) {
    let t0 = Instant::now();
    let stem = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("div_bench");
    let platform = TargetPlatform::host();

    let rel_out = compile_bench_release_object(program, typed, stem, None).unwrap_or_else(|e| {
        eprintln!("FAIL (LLVM --release bench build): {}", e);
        process::exit(1);
    });

    let tmp_dir = std::env::temp_dir().join(format!(
        "div_bench_rel_{}_{}",
        process::id(),
        stem
    ));
    let _ = fs::create_dir_all(&tmp_dir);
    let obj_path = tmp_dir.join(format!("{}.{}", stem, platform.obj_ext()));
    let exe_path = tmp_dir.join(platform.exe_filename(&format!("{stem}_bench")));

    if let Err(err) = fs::write(&obj_path, &rel_out.obj_bytes) {
        eprintln!("error: failed to write temp bench obj: {}", err);
        process::exit(1);
    }
    if let Err(err) = trojan::link_standalone_exe(platform, &obj_path, &exe_path) {
        let _ = fs::remove_dir_all(&tmp_dir);
        eprintln!("FAIL (link bench runner): {}", err);
        process::exit(1);
    }
    let compile_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut cmd = process::Command::new(&exe_path);
    cmd.env("DIV_BENCH_SAMPLES", samples.to_string())
        .env("DIV_BENCH_WARMUP_MS", warmup_ms.to_string())
        .env("DIV_BENCH_SAMPLE_MS", sample_ms.to_string());
    if let Some(f) = filter {
        cmd.env("DIV_BENCH_FILTER", f);
    }

    let output = cmd.output().unwrap_or_else(|err| {
        let _ = fs::remove_dir_all(&tmp_dir);
        eprintln!("FAIL (exec bench runner): {}", err);
        process::exit(1);
    });
    let _ = fs::remove_dir_all(&tmp_dir);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && output.status.code() != Some(2) {
        eprintln!("FAIL (bench runner crashed):\n{}{}", stdout, stderr);
        process::exit(1);
    }

    let mut reports = Vec::new();
    for line in stdout.lines() {
        if let Some(rep) = parse_machine_line(line) {
            reports.push(rep);
        }
    }
    (reports, compile_ms, rel_out.compiler.version)
}

fn truncate_label(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

fn escape_json_str(s: &str) -> String {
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
