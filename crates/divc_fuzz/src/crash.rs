use crate::rng::Rng;
use divc_codegen_c::emit_c_source;
use divc_fmt::format_source;
use divc_lexer::lex;
use divc_parser::parse;
use divc_sema::check;
use divc_vra::verify;
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

#[derive(Debug, Default)]
pub struct CrashFuzzStats {
    pub total_cases: usize,
    pub parsed_clean: usize,
    pub checked_clean: usize,
    pub fmt_idempotent_checked: usize,
    pub c_emitted: usize,
    pub failures: Vec<String>,
}

const ADVERSARIAL_SEEDS: &[&str] = &[
    "",
    "   \n\t\r\n  ",
    "\u{FEFF}fn main() { let x = 1 }",
    "\u{FEFF}\u{FEFF}///",
    "/* unclosed /* nested /* comment",
    "\"unterminated string \\\"",
    "\"emoji 🚀🔥🇮🇩 \\n \\t \\\"\"",
    "fn main() { let x = &y; let z = &mut a }",
    "((((((((((((((((((((((((((((((((((",
    "{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{",
    "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[",
    "<<<<<<<<<<<<<<<<<<<<<<<<<<<<<<<<<<",
    "fn a<T<U<V<W>>>>(x: T<U>) -> Result<Vec<HashMap<str, i64>>, i64> {}",
    "fn f() { let x = 999999999999999999999999999999999999999 }",
    "fn f() { let x = 1.2.3.4.5e9999999 }",
    "match { => => => }",
    "enum E { A(, B(C<>, D) }",
    "struct S { a: , b: }",
    "soa struct Bad { x: i64, x: f64 }",
    "impl<T> Foo<T> for { fn () }",
    "region { @ { let = } }",
    "scope |s| { s.spawn(|| || || ) }",
    "bench \"\" { test \"\" { } }",
    "import ..a..b..",
    "@export() @() pub fn 123() {}",
    "fn f() { let x = - - - ! ! ! 1 + * / % && || == != <= >= -> => .. }",
    "fn f() { let s = \"\0\x01\x02\x7f\"; }",
    "fn f(mut a: i64, take b: i64, in c: i64) { a += -= *= /= 1 }",
];

const TOKEN_SOUP: &[&str] = &[
    "fn", "pub", "let", "mut", "take", "in", "struct", "soa", "abi", "enum", "interface", "impl",
    "for", "while", "if", "else", "match", "return", "break", "continue", "region", "scope",
    "import", "test", "bench", "shared", "true", "false", "Ok", "Err", "Result", "Vec", "HashMap",
    "String", "Table", "Slice", "i64", "u64", "f64", "bool", "str", "void", "(", ")", "{", "}",
    "[", "]", "<", ">", ",", ":", ";", ".", "..", "@", "?", "->", "=>", "+", "-", "*", "/", "%",
    "=", "+=", "-=", "*=", "/=", "==", "!=", "<=", ">=", "&&", "||", "!", "|", "||", "\"hi\"",
    "\"🚀\"", "0", "42", "3.14", "/* c */", "// ln\n", "\n", " ", "x", "y", "r", "T", "&",
];

fn load_example_corpus() -> Vec<String> {
    let mut corpus: Vec<String> = ADVERSARIAL_SEEDS.iter().map(|s| (*s).to_string()).collect();
    let examples_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    if let Ok(entries) = fs::read_dir(&examples_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("div") {
                if let Ok(txt) = fs::read_to_string(&p) {
                    corpus.push(txt);
                }
            }
        }
    }
    corpus
}

fn mutate_string(rng: &mut Rng, base: &str, corpus: &[String]) -> String {
    let mut chars: Vec<char> = base.chars().collect();
    let ops = 1 + rng.usize(6);
    for _ in 0..ops {
        match rng.usize(7) {
            0 if !chars.is_empty() => {
                // Delete a random char slice
                let a = rng.usize(chars.len());
                let len = 1 + rng.usize(chars.len().saturating_sub(a).min(24).max(1));
                let b = (a + len).min(chars.len());
                chars.drain(a..b);
            }
            1 => {
                // Insert a random token/symbol
                let pos = rng.usize(chars.len() + 1);
                let tok = *rng.pick(TOKEN_SOUP);
                let ins: Vec<char> = tok.chars().collect();
                chars.splice(pos..pos, ins);
            }
            2 if !chars.is_empty() => {
                // Truncate randomly (simulates half-typed file in IDE!)
                let cut = rng.usize(chars.len() + 1);
                chars.truncate(cut);
            }
            3 if !chars.is_empty() => {
                // Replace random character with weird UTF-8 / ASCII symbol
                let pos = rng.usize(chars.len());
                let weird = ['\0', '\u{FEFF}', '🚀', '"', '\\', '/', '*', '{', '}', '(', ')', '<', '>', '&', '@', '?', '\n'];
                chars[pos] = *rng.pick(&weird);
            }
            4 if !chars.is_empty() => {
                // Duplicate a random chunk
                let a = rng.usize(chars.len());
                let len = 1 + rng.usize(chars.len().saturating_sub(a).min(16).max(1));
                let b = (a + len).min(chars.len());
                let chunk: Vec<char> = chars[a..b].to_vec();
                let dst = rng.usize(chars.len() + 1);
                chars.splice(dst..dst, chunk);
            }
            5 => {
                // Splice a slice from another corpus file
                let other = rng.pick(corpus);
                let ochars: Vec<char> = other.chars().collect();
                if !ochars.is_empty() {
                    let a = rng.usize(ochars.len());
                    let b = (a + 1 + rng.usize(ochars.len().saturating_sub(a).min(32).max(1)))
                        .min(ochars.len());
                    let dst = rng.usize(chars.len() + 1);
                    chars.splice(dst..dst, ochars[a..b].iter().copied());
                }
            }
            _ => {
                // Synthesize pure token soup snippet
                let n = 4 + rng.usize(30);
                chars.clear();
                for _ in 0..n {
                    chars.extend(rng.pick(TOKEN_SOUP).chars());
                    if rng.chance(60) {
                        chars.push(' ');
                    }
                }
            }
        }
        // Keep case size bounded so fuzzing stays blazing fast (<1s for thousands of cases)
        if chars.len() > 2048 {
            chars.truncate(2048);
        }
    }
    chars.into_iter().collect()
}

fn check_pipeline_no_crash(src: &str, label: &str, stats: &mut CrashFuzzStats) {
    stats.total_cases += 1;
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        // 1. Lexer: never panic + all spans in-bounds & valid UTF-8 char boundaries
        let lexed = lex(src);
        for tok in &lexed.tokens {
            if tok.span.start > tok.span.end || tok.span.end > src.len() {
                return Err(format!(
                    "lexer emitted out-of-bounds span {:?} for len {}",
                    tok.span,
                    src.len()
                ));
            }
            if !src.is_char_boundary(tok.span.start) || !src.is_char_boundary(tok.span.end) {
                return Err(format!(
                    "lexer emitted non-UTF8-boundary span {:?}",
                    tok.span
                ));
            }
        }

        // 2. Parser: never panic, never hang
        let parsed = parse(src, &lexed.tokens);

        // 3. Formatter: never panic; if Ok, MUST be idempotent (`fmt(fmt(x)) == fmt(x)`)!
        if let Ok(fmt1) = format_source(src) {
            stats.fmt_idempotent_checked += 1;
            match format_source(&fmt1.formatted) {
                Ok(fmt2) => {
                    if fmt2.changed {
                        return Err(format!(
                            "formatter NOT idempotent!\n--- PASS 1 ---\n{}\n--- PASS 2 ---\n{}",
                            fmt1.formatted, fmt2.formatted
                        ));
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "formatted output failed to re-format cleanly: {:?}\n--- FMT1 ---\n{}",
                        e.diagnostics, fmt1.formatted
                    ));
                }
            }
        }

        // 4. If lex & parse are clean -> run Type Checker + VRA (+ C codegen if clean!)
        if lexed.diagnostics.is_empty() && parsed.diagnostics.is_empty() {
            stats.parsed_clean += 1;
            let checked = check(&parsed.program);
            let vra = verify(&checked.program, &checked.typed);
            if checked.diagnostics.is_empty() && vra.diagnostics.is_empty() {
                stats.checked_clean += 1;
                if emit_c_source(&checked.program, &checked.typed, false, false).is_ok() {
                    stats.c_emitted += 1;
                }
            }
        }
        Ok(())
    }));

    match res {
        Ok(Ok(())) => {}
        Ok(Err(msg)) => {
            stats.failures.push(format!("[{label}] {msg}\nINPUT:\n{src:?}"));
        }
        Err(panic_payload) => {
            let pmsg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic>".to_string()
            };
            stats
                .failures
                .push(format!("[{label}] PANIC: {pmsg}\nINPUT:\n{src:?}"));
        }
    }
}

/// Campaign 1: Adversarial seeds + 2,000 corpus mutations + random UTF-8 token soup.
pub fn run_raw_and_mutation_campaign(seed: u64, mutations: usize) -> CrashFuzzStats {
    let mut rng = Rng::seeded(seed);
    let corpus = load_example_corpus();
    let mut stats = CrashFuzzStats::default();

    for (idx, s) in ADVERSARIAL_SEEDS.iter().enumerate() {
        check_pipeline_no_crash(s, &format!("seed#{idx}"), &mut stats);
        if stats.failures.len() >= 10 {
            return stats;
        }
    }

    for i in 0..mutations {
        let base = rng.pick(&corpus);
        let mutated = mutate_string(&mut rng, base, &corpus);
        check_pipeline_no_crash(&mutated, &format!("mut#{i}(seed={seed})"), &mut stats);
        if stats.failures.len() >= 10 {
            return stats;
        }
    }

    stats
}

fn gen_expr(rng: &mut Rng, vars: &[String], depth: usize) -> String {
    if depth == 0 || rng.chance(35) {
        if !vars.is_empty() && rng.chance(60) {
            return rng.pick(vars).clone();
        }
        return format!("{}", rng.range_i64(-50, 100));
    }
    match rng.usize(5) {
        0 => {
            let ops = ["+", "-", "*"];
            format!(
                "({} {} {})",
                gen_expr(rng, vars, depth - 1),
                rng.pick(&ops),
                gen_expr(rng, vars, depth - 1)
            )
        }
        1 => format!("(-({}))", gen_expr(rng, vars, depth - 1)),
        2 => {
            let cmp = ["<", "<=", ">", ">=", "==", "!="];
            format!(
                "if {} {} {} {{ {} }} else {{ {} }}",
                gen_expr(rng, vars, depth - 1),
                rng.pick(&cmp),
                gen_expr(rng, vars, depth - 1),
                gen_expr(rng, vars, depth - 1),
                gen_expr(rng, vars, depth - 1)
            )
        }
        3 => {
            format!(
                "{{ let tmp_{} = {}; tmp_{} + 1 }}",
                depth,
                gen_expr(rng, vars, depth - 1),
                depth
            )
        }
        _ => format!("{}", rng.range_i64(0, 200)),
    }
}

fn gen_structured_program(rng: &mut Rng) -> String {
    let mut out = String::new();
    let use_enum = rng.chance(70);
    let use_struct = rng.chance(80);
    let use_generic = rng.chance(50);

    if use_struct {
        out.push_str("struct Pair {\n    a: i64,\n    b: i64,\n}\n\n");
    }
    if use_generic {
        out.push_str("struct Wrap<T> {\n    val: T,\n}\n\n");
    }
    if use_enum {
        out.push_str("enum Tag {\n    Empty,\n    Num(i64),\n    Both(i64, i64),\n}\n\n");
    }

    let n_fns = 1 + rng.usize(3);
    for fi in 0..n_fns {
        out.push_str(&format!("fn helper_{fi}(x: i64, y: i64) -> i64 {{\n"));
        let mut vars = vec!["x".to_string(), "y".to_string()];
        let n_stmts = 2 + rng.usize(6);
        for si in 0..n_stmts {
            let vname = format!("v{si}");
            match rng.usize(6) {
                0 => {
                    let e = gen_expr(rng, &vars, 2);
                    out.push_str(&format!("    let mut {vname} = {e}\n"));
                    out.push_str(&format!("    {vname} += 1\n"));
                    vars.push(vname);
                }
                1 => {
                    let e = gen_expr(rng, &vars, 2);
                    out.push_str(&format!("    let {vname} = {e}\n"));
                    vars.push(vname);
                }
                2 => {
                    out.push_str(&format!("    let mut {vname} = 0\n"));
                    let lim = rng.range_i64(1, 8);
                    out.push_str(&format!("    for i in 0..{lim} {{\n"));
                    out.push_str(&format!("        {vname} += i\n"));
                    out.push_str("    }\n");
                    vars.push(vname);
                }
                3 if use_struct => {
                    let e1 = gen_expr(rng, &vars, 1);
                    let e2 = gen_expr(rng, &vars, 1);
                    out.push_str(&format!("    let mut {vname} = 0\n"));
                    out.push_str("    region r {\n");
                    out.push_str(&format!("        let p = @r Pair {{ a: {e1}, b: {e2} }}\n"));
                    out.push_str(&format!("        {vname} = p.a + p.b\n"));
                    out.push_str("    }\n");
                    vars.push(vname);
                }
                4 if use_enum => {
                    let e1 = gen_expr(rng, &vars, 1);
                    out.push_str(&format!("    let t_{si} = Tag.Num({e1})\n"));
                    out.push_str(&format!(
                        "    let {vname} = match t_{si} {{\n        Tag.Empty => 0,\n        Tag.Num(n) => n,\n        Tag.Both(a, b) => a + b,\n    }}\n"
                    ));
                    vars.push(vname);
                }
                _ if use_generic => {
                    let e1 = gen_expr(rng, &vars, 1);
                    out.push_str(&format!("    let w_{si} = Wrap<i64> {{ val: {e1} }}\n"));
                    out.push_str(&format!("    let {vname} = w_{si}.val\n"));
                    vars.push(vname);
                }
                _ => {
                    let e = gen_expr(rng, &vars, 2);
                    out.push_str(&format!("    let {vname} = {e}\n"));
                    vars.push(vname);
                }
            }
        }
        let ret_e = gen_expr(rng, &vars, 2);
        out.push_str(&format!("    return {ret_e}\n}}\n\n"));
    }

    out.push_str("fn main() {\n");
    out.push_str("    let mut acc = 0\n");
    for fi in 0..n_fns {
        let a = rng.range_i64(-10, 20);
        let b = rng.range_i64(-10, 20);
        out.push_str(&format!("    acc += helper_{fi}({a}, {b})\n"));
    }
    out.push_str("    let _ = acc\n}\n");
    out
}

/// Campaign 2: Structured random valid DIV programs verifying full frontend + fmt idempotency + C emit.
pub fn run_structured_grammar_campaign(seed: u64, count: usize) -> CrashFuzzStats {
    let mut rng = Rng::seeded(seed);
    let mut stats = CrashFuzzStats::default();
    for i in 0..count {
        let src = gen_structured_program(&mut rng);
        check_pipeline_no_crash(&src, &format!("struct#{i}(seed={seed})"), &mut stats);
        if stats.failures.len() >= 10 {
            return stats;
        }
    }
    stats
}
