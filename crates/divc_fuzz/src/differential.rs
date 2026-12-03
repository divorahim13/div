use crate::rng::Rng;
use divc_codegen_c::compile_release_object;
use divc_codegen_cranelift::compile_jit;
use divc_lexer::lex;
use divc_parser::parse;
use divc_sema::check;
use divc_vra::verify;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Default)]
pub struct DiffFuzzStats {
    pub batches: usize,
    pub total_kernels: usize,
    pub matched_exact: usize,
    pub failures: Vec<String>,
}

fn gen_arith_expr(rng: &mut Rng, vars: &[String], depth: usize) -> String {
    if depth == 0 || rng.chance(35) {
        if !vars.is_empty() && rng.chance(65) {
            return rng.pick(vars).clone();
        }
        return format!("{}", rng.range_i64(-15, 25));
    }
    match rng.usize(4) {
        0 => {
            let op = *rng.pick(&["+", "-", "*"]);
            format!(
                "({} {} {})",
                gen_arith_expr(rng, vars, depth - 1),
                op,
                gen_arith_expr(rng, vars, depth - 1)
            )
        }
        1 => format!("(-({}))", gen_arith_expr(rng, vars, depth - 1)),
        2 => {
            let cmp = *rng.pick(&["<", "<=", ">", ">=", "==", "!="]);
            format!(
                "(if {} {} {} {{ {} }} else {{ {} }})",
                gen_arith_expr(rng, vars, depth - 1),
                cmp,
                gen_arith_expr(rng, vars, depth - 1),
                gen_arith_expr(rng, vars, depth - 1),
                gen_arith_expr(rng, vars, depth - 1)
            )
        }
        _ => {
            let d = rng.range_i64(2, 9);
            let op = *rng.pick(&["/", "%"]);
            format!("(({}) {} {})", gen_arith_expr(rng, vars, depth - 1), op, d)
        }
    }
}

fn gen_diff_batch_source(rng: &mut Rng, batch_id: usize, kernels_per_batch: usize) -> String {
    let mut src = String::from(
        r#"import std.json

struct Vec2 {
    x: i64,
    y: i64,
}

enum Op {
    Add(i64),
    Sub(i64),
    Pair(i64, i64),
}

fn safe_step(a: i64, b: i64) -> Result<i64, i64> {
    if b == 0 {
        return Err(7)
    }
    return Ok((a * 3 + b) / b)
}

"#,
    );

    for k in 0..kernels_per_batch {
        let init_a = rng.range_i64(-20, 40);
        let init_b = rng.range_i64(1, 15);
        let loop_lim = rng.range_i64(3, 12);
        let break_k = rng.range_i64(2, loop_lim);
        let cont_k = rng.range_i64(0, loop_lim - 1);
        let div_arg = if rng.chance(30) { 0 } else { rng.range_i64(1, 7) };

        let vars_init = vec!["a".to_string(), "b".to_string()];
        let vars = vec!["a".to_string(), "b".to_string(), "acc".to_string()];
        let expr1 = gen_arith_expr(rng, &vars_init, 2);
        let expr2 = gen_arith_expr(rng, &vars, 2);

        let op_choice = match rng.usize(3) {
            0 => format!("Op.Add({init_a})"),
            1 => format!("Op.Sub({init_b})"),
            _ => format!("Op.Pair({init_a}, {init_b})"),
        };

        src.push_str(&format!(
            r#"fn case_{k}() -> i64 {{
    let a = {init_a}
    let b = {init_b}
    let mut acc = {expr1}
    let mut v: Vec<String> = Vec.new()
    v.push(String.from("k{batch_id}_{k}"))
    let mut m: HashMap<str, String> = HashMap.new()
    m.set("tag", String.from("init"))

    let mut i = 0
    while i < {loop_lim} {{
        let tmp_s = String.from("step")
        acc = acc + tmp_s.len + i
        if i == {cont_k} {{
            i += 1
            continue
        }}
        if i == {break_k} {{
            break
        }}
        m.set("tag", String.from("looped"))
        i += 1
    }}

    region r {{
        let p = @r Vec2 {{ x: a + i, y: b * 2 }}
        acc += p.x - p.y
    }}

    let op = {op_choice}
    let op_val = match op {{
        Op.Add(n) => n + 11,
        Op.Sub(n) => 100 - n,
        Op.Pair(x, y) => x * 2 + y,
    }}

    let step_val = match safe_step(a, {div_arg}) {{
        Ok(q) => q,
        Err(e) => -e,
    }}

    let mut j = json.object()
    j.set_i64("v", acc)
    let js = j.stringify()
    let sh = shared.new(String.from("sh"))
    let sh2 = sh.clone()

    let extra = {expr2}
    return acc + op_val + step_val + v.len + m.get("tag").len + js.len + sh2.get().len + extra
}}

"#
        ));
    }

    src.push_str("fn main() {\n");
    for k in 0..kernels_per_batch {
        src.push_str(&format!(
            "    let b_{k} = live_allocs()\n    let r_{k} = case_{k}()\n    let a_{k} = live_allocs()\n    print(\"DIFF\", {k}, r_{k}, a_{k} - b_{k})\n"
        ));
    }
    src.push_str("}\n");
    src
}

fn find_rust_lld() -> Result<PathBuf, String> {
    let sysroot_out = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| format!("failed to run rustc --print sysroot: {e}"))?;
    let sysroot = String::from_utf8_lossy(&sysroot_out.stdout).trim().to_string();
    let rustlib = PathBuf::from(&sysroot).join("lib/rustlib");
    if let Ok(entries) = fs::read_dir(&rustlib) {
        for entry in entries.flatten() {
            let cand = entry.path().join("bin").join(if cfg!(windows) {
                "rust-lld.exe"
            } else {
                "rust-lld"
            });
            if cand.exists() {
                return Ok(cand);
            }
        }
    }
    Err(format!("rust-lld not found under {}", rustlib.display()))
}

fn find_div_rt_dir() -> Result<(PathBuf, PathBuf), String> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target_root = manifest_dir.join("../../target");
    for profile in ["debug", "release"] {
        let dir = target_root.join(profile);
        let dll = dir.join(if cfg!(windows) {
            "div_rt.dll"
        } else if cfg!(target_os = "macos") {
            "libdiv_rt.dylib"
        } else {
            "libdiv_rt.so"
        });
        let lib = dir.join(if cfg!(windows) {
            "div_rt.dll.lib"
        } else {
            "libdiv_rt.so"
        });
        if dll.exists() && (lib.exists() || !cfg!(windows)) {
            return Ok((dll, lib));
        }
    }
    Err(format!(
        "div_rt shared library not found in {}/{{debug,release}}",
        target_root.display()
    ))
}

fn link_and_run_llvm_exe(
    obj_bytes: &[u8],
    batch_name: &str,
) -> Result<Vec<(usize, i64, i64)>, String> {
    let (rt_dll, rt_lib) = find_div_rt_dir()?;
    let tmp_dir = std::env::temp_dir().join(format!(
        "div_diff_fuzz_{}_{}",
        std::process::id(),
        batch_name
    ));
    let _ = fs::create_dir_all(&tmp_dir);
    let obj_path = tmp_dir.join(format!("{batch_name}.obj"));
    let exe_path = tmp_dir.join(if cfg!(windows) {
        format!("{batch_name}.exe")
    } else {
        batch_name.to_string()
    });
    fs::write(&obj_path, obj_bytes).map_err(|e| format!("write obj: {e}"))?;

    let rt_dst = tmp_dir.join(rt_dll.file_name().unwrap());
    fs::copy(&rt_dll, &rt_dst).map_err(|e| format!("copy div_rt: {e}"))?;

    let status = if cfg!(windows) {
        let lld = find_rust_lld()?;
        Command::new(lld)
            .args([
                "-flavor",
                "link",
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:div_exe_entry",
                "/MACHINE:X64",
            ])
            .arg(format!("/OUT:{}", exe_path.display()))
            .arg(&obj_path)
            .arg(&rt_lib)
            .output()
            .map_err(|e| format!("lld link failed: {e}"))?
    } else {
        Command::new("cc")
            .arg(&obj_path)
            .arg(format!("-L{}", rt_dll.parent().unwrap().display()))
            .arg("-ldiv_rt")
            .arg("-Wl,-rpath,$ORIGIN")
            .arg("-o")
            .arg(&exe_path)
            .output()
            .map_err(|e| format!("cc link failed: {e}"))?
    };

    if !status.status.success() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(format!(
            "linker failed:\n{}{}",
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        ));
    }

    let run = Command::new(&exe_path)
        .output()
        .map_err(|e| format!("exec llvm exe failed: {e}"))?;
    let _ = fs::remove_dir_all(&tmp_dir);

    if !run.status.success() {
        return Err(format!(
            "llvm exe exited {:?}:\n{}{}",
            run.status.code(),
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        ));
    }

    let stdout = String::from_utf8_lossy(&run.stdout);
    let mut out = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 4 && parts[0] == "DIFF" {
            if let (Ok(idx), Ok(val), Ok(delta)) = (
                parts[1].parse::<usize>(),
                parts[2].parse::<i64>(),
                parts[3].parse::<i64>(),
            ) {
                out.push((idx, val, delta));
            }
        }
    }
    Ok(out)
}

/// Campaign 5: Differential fuzzer comparing Cranelift JIT vs LLVM Clang 20 -O3 bit-for-bit + 0 leaks.
pub fn run_differential_campaign(
    seed: u64,
    batches: usize,
    kernels_per_batch: usize,
) -> DiffFuzzStats {
    let mut rng = Rng::seeded(seed);
    let mut stats = DiffFuzzStats::default();

    for b in 0..batches {
        stats.batches += 1;
        let src = gen_diff_batch_source(&mut rng, b, kernels_per_batch);
        let lexed = lex(&src);
        if !lexed.diagnostics.is_empty() {
            stats
                .failures
                .push(format!("[diff batch {b}] lex error: {:?}", lexed.diagnostics));
            break;
        }
        let parsed = parse(&src, &lexed.tokens);
        if !parsed.diagnostics.is_empty() {
            stats
                .failures
                .push(format!("[diff batch {b}] parse error: {:?}", parsed.diagnostics));
            break;
        }
        let checked = check(&parsed.program);
        if !checked.diagnostics.is_empty() {
            stats
                .failures
                .push(format!("[diff batch {b}] sema error: {:?}", checked.diagnostics));
            break;
        }
        let vra = verify(&checked.program, &checked.typed);
        if !vra.diagnostics.is_empty() {
            stats
                .failures
                .push(format!("[diff batch {b}] vra error: {:?}", vra.diagnostics));
            break;
        }

        // 1. Run all kernels via Cranelift JIT
        let jit = match compile_jit(&checked.program, &checked.typed) {
            Ok(p) => p,
            Err(e) => {
                stats.failures.push(format!("[diff batch {b}] JIT compile: {e}"));
                break;
            }
        };
        let mut jit_vals = Vec::with_capacity(kernels_per_batch);
        for k in 0..kernels_per_batch {
            let before = div_rt::div_rt_live_allocs();
            let v = match jit.call_i64(&format!("case_{k}")) {
                Ok(v) => v,
                Err(e) => {
                    stats
                        .failures
                        .push(format!("[diff batch {b} case_{k}] JIT exec: {e}"));
                    return stats;
                }
            };
            let after = div_rt::div_rt_live_allocs();
            jit_vals.push((v, after - before));
        }

        // 2. Compile & run the EXACT SAME program via LLVM Clang 20 `-O3 -march=native`
        let llvm_obj = match compile_release_object(
            &checked.program,
            &checked.typed,
            &format!("diff_b{b}"),
            false,
            true,
            None,
        ) {
            Ok(o) => o,
            Err(e) => {
                stats
                    .failures
                    .push(format!("[diff batch {b}] LLVM compile: {e}"));
                break;
            }
        };

        let llvm_vals = match link_and_run_llvm_exe(&llvm_obj.obj_bytes, &format!("diff_b{b}")) {
            Ok(v) => v,
            Err(e) => {
                stats
                    .failures
                    .push(format!("[diff batch {b}] LLVM run: {e}"));
                break;
            }
        };

        if llvm_vals.len() != kernels_per_batch {
            stats.failures.push(format!(
                "[diff batch {b}] expected {kernels_per_batch} LLVM outputs, got {}",
                llvm_vals.len()
            ));
            break;
        }

        // 3. Bit-for-bit differential oracle + zero-leak check on BOTH backends!
        for k in 0..kernels_per_batch {
            stats.total_kernels += 1;
            let (jit_v, jit_delta) = jit_vals[k];
            let (idx, llvm_v, llvm_delta) = llvm_vals[k];
            if idx != k || jit_v != llvm_v || jit_delta != 0 || llvm_delta != 0 {
                stats.failures.push(format!(
                    "[diff batch {b} case_{k}] MISMATCH! Cranelift=(val={jit_v}, delta={jit_delta}) vs LLVM-O3=(val={llvm_v}, delta={llvm_delta})\n{src}"
                ));
                return stats;
            }
            stats.matched_exact += 1;
        }
    }

    stats
}
