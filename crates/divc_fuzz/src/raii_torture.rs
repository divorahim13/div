use crate::rng::Rng;
use divc_codegen_cranelift::compile_jit;
use divc_lexer::lex;
use divc_parser::parse;
use divc_sema::check;
use divc_vra::verify;

#[derive(Debug, Default)]
pub struct RaiiTortureStats {
    pub total_programs: usize,
    pub executed_zero_leak: usize,
    pub failures: Vec<String>,
}

fn gen_raii_torture_program(rng: &mut Rng, id: usize) -> String {
    let early_ret_at = rng.range_i64(0, 6);
    let break_at = rng.range_i64(1, 5);
    let cont_at = rng.range_i64(0, 4);
    let fail_try = rng.chance(50);
    let try_flag = if fail_try { 0 } else { 1 };
    let iters = rng.range_i64(4, 9);

    format!(
        r#"
import std.json

struct Packet {{
    title: String,
    items: Vec<String>,
}}

fn maybe_label(ok: i64, tag: i64) -> Result<String, i64> {{
    let mut s = String.from("lbl-")
    s.push_i64(tag)
    if ok == 0 {{
        // Owned `s` MUST be dropped on early Err return!
        return Err(404)
    }}
    return Ok(s)
}}

fn try_chain(ok: i64, seed: i64) -> Result<i64, i64> {{
    let pre = String.from("before-try")
    let mut vec_pre: Vec<String> = Vec.new()
    vec_pre.push(String.from("v0"))
    vec_pre.push(String.from("v1"))
    let mut obj = json.object()
    obj.set_str("stage", "pre")
    let lbl = maybe_label(ok, seed)?
    let post = String.from("after-try")
    return Ok(pre.len + vec_pre.len + lbl.len + post.len + obj.len)
}}

fn control_flow_stress(trigger: i64) -> i64 {{
    let mut acc = 0
    let outer_s = String.from("outer-{id}")
    let sh = shared.new(String.from("shared-{id}"))
    let mut m: HashMap<str, String> = HashMap.new()
    m.set("k1", String.from("init"))

    // 1. Loop with owned locals + continue + break + overwrites
    let mut i = 0
    while i < {iters} {{
        let iter_s = String.from("iter")
        let mut v: Vec<String> = Vec.new()
        v.push(String.from("a"))
        v.push(String.from("b"))
        v[0] = String.from("a_replaced")
        let mut j = json.object()
        j.set_i64("i", i)
        let cloned_sh = sh.clone()
        acc += iter_s.len + v.len + j.len + cloned_sh.get().len

        if i == {cont_at} {{
            i += 1
            continue
        }}
        if i == {break_at} {{
            break
        }}
        m.set("k1", String.from("updated"))
        if trigger == i {{
            // Early return from nested loop with multiple active owned scopes!
            return acc + outer_s.len + m.get("k1").len
        }}
        i += 1
    }}

    // 2. Struct containing owned String + Vec<String> + region mix
    region r {{
        let mut tags: Vec<String> = Vec.new()
        tags.push(String.from("t1"))
        tags.push(String.from("t2"))
        let pkt = Packet {{ title: String.from("pkt"), items: tags }}
        acc += pkt.title.len + pkt.items.len
    }}

    // 3. Nested Vec<Vec<String>> & Result `?` propagation (both Ok and Err paths!)
    let mut grid: Vec<Vec<String>> = Vec.new()
    let mut row: Vec<String> = Vec.new()
    row.push(String.from("cell0"))
    grid.push(row)
    acc += grid.len

    let r1 = match try_chain({try_flag}, {id}) {{
        Ok(n) => n,
        Err(e) => e,
    }}
    let r2 = match try_chain(1 - {try_flag}, {id} + 1) {{
        Ok(n) => n,
        Err(e) => e,
    }}
    return acc + r1 + r2 + outer_s.len
}}

fn entry() -> i64 {{
    let before = live_allocs()
    let a = control_flow_stress({early_ret_at})
    let b = control_flow_stress(99)
    let after = live_allocs()
    if after != before {{
        return -(100000 + (after - before))
    }}
    return a + b
}}
"#
    )
}

/// Campaign 4: Live Cranelift JIT randomized RAII zero-leak stress test.
/// Caller should hold any global `live_allocs` test mutex when running alongside parallel tests.
pub fn run_raii_torture_campaign(seed: u64, count: usize) -> RaiiTortureStats {
    let mut rng = Rng::seeded(seed);
    let mut stats = RaiiTortureStats::default();

    for i in 0..count {
        stats.total_programs += 1;
        let src = gen_raii_torture_program(&mut rng, i);
        let lexed = lex(&src);
        if !lexed.diagnostics.is_empty() {
            stats
                .failures
                .push(format!("[raii#{i}] lex error: {:?}", lexed.diagnostics));
            break;
        }
        let parsed = parse(&src, &lexed.tokens);
        if !parsed.diagnostics.is_empty() {
            stats
                .failures
                .push(format!("[raii#{i}] parse error: {:?}", parsed.diagnostics));
            break;
        }
        let checked = check(&parsed.program);
        if !checked.diagnostics.is_empty() {
            stats
                .failures
                .push(format!("[raii#{i}] sema error: {:?}", checked.diagnostics));
            break;
        }
        let vra = verify(&checked.program, &checked.typed);
        if !vra.diagnostics.is_empty() {
            stats
                .failures
                .push(format!("[raii#{i}] VRA error: {:?}", vra.diagnostics));
            break;
        }
        let jit = match compile_jit(&checked.program, &checked.typed) {
            Ok(p) => p,
            Err(e) => {
                stats.failures.push(format!("[raii#{i}] JIT compile error: {e}"));
                break;
            }
        };
        match jit.call_i64("entry") {
            Ok(v) if v < 0 => {
                let leaked = -(v + 100000);
                stats.failures.push(format!(
                    "[raii#{i}] RAII HEAP LEAK DETECTED! delta={leaked} (raw={v})\n{src}"
                ));
                break;
            }
            Ok(_) => {
                stats.executed_zero_leak += 1;
            }
            Err(e) => {
                stats.failures.push(format!("[raii#{i}] JIT exec error: {e}"));
                break;
            }
        }
    }

    stats
}
