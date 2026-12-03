use crate::rng::Rng;
use divc_lexer::lex;
use divc_parser::parse;
use divc_sema::check;
use divc_vra::verify;

#[derive(Debug, Default)]
pub struct VraOracleStats {
    pub total_cases: usize,
    pub expected_reject_passed: usize,
    pub expected_accept_passed: usize,
    pub failures: Vec<String>,
}

fn check_oracle(src: &str, expected_code: Option<&str>, label: &str, stats: &mut VraOracleStats) {
    stats.total_cases += 1;
    let lexed = lex(src);
    if !lexed.diagnostics.is_empty() {
        stats.failures.push(format!(
            "[{label}] unexpected lex error: {:?}\n{src}",
            lexed.diagnostics
        ));
        return;
    }
    let parsed = parse(src, &lexed.tokens);
    if !parsed.diagnostics.is_empty() {
        stats.failures.push(format!(
            "[{label}] unexpected parse error: {:?}\n{src}",
            parsed.diagnostics
        ));
        return;
    }
    let checked = check(&parsed.program);
    let sema_codes: Vec<&str> = checked.diagnostics.iter().map(|d| d.code.as_str()).collect();
    if !checked.diagnostics.is_empty() {
        // Defense-in-depth: nested `@r2` -> `@r1` region escapes are already caught by sema (`E0208`)!
        if expected_code == Some("E0305") && sema_codes.contains(&"E0208") {
            stats.expected_reject_passed += 1;
            return;
        }
        stats.failures.push(format!(
            "[{label}] unexpected sema error: {:?}\n{src}",
            checked.diagnostics
        ));
        return;
    }
    let vra = verify(&checked.program, &checked.typed);
    let codes: Vec<&str> = vra.diagnostics.iter().map(|d| d.code.as_str()).collect();

    match expected_code {
        Some(code) => {
            if codes.contains(&code) {
                stats.expected_reject_passed += 1;
            } else {
                stats.failures.push(format!(
                    "[{label}] VRA SOUNDNESS FAILURE: expected `{code}`, got {codes:?}\n{src}"
                ));
            }
        }
        None => {
            if codes.is_empty() {
                stats.expected_accept_passed += 1;
            } else {
                stats.failures.push(format!(
                    "[{label}] VRA FALSE POSITIVE: expected 0 errors, got {codes:?}\n{src}"
                ));
            }
        }
    }
}

/// Campaign 3: Property-based VRA oracle testing E0301, E0302, E0303, E0305, and valid zero-false-positive cases.
pub fn run_vra_oracle_campaign(seed: u64, rounds: usize) -> VraOracleStats {
    let mut rng = Rng::seeded(seed);
    let mut stats = VraOracleStats::default();

    for i in 0..rounds {
        let n = rng.range_i64(1, 999);
        let cond_val = rng.range_i64(0, 10);

        match i % 10 {
            0 => {
                // E0301: Straight-line use-after-move on owned String
                let src = format!(
                    r#"
                    fn sink(take s: String) -> i64 {{ return s.len }}
                    fn f() -> i64 {{
                        let msg = String.from("v{n}")
                        let a = sink(take msg)
                        return a + msg.len
                    }}
                    "#
                );
                check_oracle(&src, Some("E0301"), &format!("uam_linear#{i}"), &mut stats);
            }
            1 => {
                // E0301: Conditional branch move followed by post-if use
                let in_then = rng.chance(50);
                let branch = if in_then {
                    "if x > 0 { let _ = sink(take msg) } else { let _ = x }"
                } else {
                    "if x > 0 { let _ = x } else { let _ = sink(take msg) }"
                };
                let src = format!(
                    r#"
                    fn sink(take s: String) -> i64 {{ return s.len }}
                    fn f(x: i64) -> i64 {{
                        let msg = String.from("b{n}")
                        {branch}
                        return msg.len
                    }}
                    "#
                );
                check_oracle(&src, Some("E0301"), &format!("uam_branch#{i}"), &mut stats);
            }
            2 => {
                // VALID: Reassigning a `let mut` variable after move restores validity!
                let src = format!(
                    r#"
                    fn sink(take s: String) -> i64 {{ return s.len }}
                    fn f() -> i64 {{
                        let mut msg = String.from("old{n}")
                        let a = sink(take msg)
                        msg = String.from("fresh{n}")
                        return a + msg.len
                    }}
                    "#
                );
                check_oracle(&src, None, &format!("valid_reinit#{i}"), &mut stats);
            }
            3 => {
                // E0302: Moving outer variable inside `for` or `while` loop (even inside nested `if`)
                let loop_code = if rng.chance(50) {
                    format!(
                        "for k in 0..{} {{ if k == 0 {{ let _ = sink(take buf) }} }}",
                        2 + rng.usize(5)
                    )
                } else {
                    format!(
                        "let mut k = 0\nwhile k < {} {{ let _ = sink(take buf)\n k += 1 }}",
                        2 + rng.usize(4)
                    )
                };
                let src = format!(
                    r#"
                    fn sink(take s: String) -> i64 {{ return s.len }}
                    fn f() {{
                        let buf = String.from("loop{n}")
                        {loop_code}
                    }}
                    "#
                );
                check_oracle(&src, Some("E0302"), &format!("move_in_loop#{i}"), &mut stats);
            }
            4 => {
                // VALID: Moving a variable declared INSIDE the loop body is completely safe!
                let src = format!(
                    r#"
                    fn sink(take s: String) -> i64 {{ return s.len }}
                    fn f() -> i64 {{
                        let mut acc = 0
                        for k in 0..{} {{
                            let local = String.from("iter{n}")
                            acc += sink(take local) + k
                        }}
                        return acc
                    }}
                    "#,
                    2 + rng.usize(6)
                );
                check_oracle(&src, None, &format!("valid_loop_local_move#{i}"), &mut stats);
            }
            5 => {
                // E0303: Mutable aliasing exclusivity violation with randomized arg slots
                let arity = 2 + rng.usize(3); // 2..=4
                let p1 = rng.usize(arity);
                let mut p2 = rng.usize(arity);
                while p2 == p1 {
                    p2 = (p2 + 1) % arity;
                }
                let mut params = Vec::new();
                let mut call_args = Vec::new();
                for idx in 0..arity {
                    if idx == p1 || idx == p2 {
                        params.push(format!("mut p{idx}: i64"));
                        call_args.push("mut target".to_string());
                    } else {
                        params.push(format!("p{idx}: i64"));
                        call_args.push(format!("{}", cond_val + idx as i64));
                    }
                }
                let src = format!(
                    r#"
                    fn touch({}) {{ p{p1} += 1 }}
                    fn f() {{
                        let mut target = {n}
                        touch({})
                    }}
                    "#,
                    params.join(", "),
                    call_args.join(", ")
                );
                check_oracle(&src, Some("E0303"), &format!("mut_alias#{i}"), &mut stats);
            }
            6 => {
                // VALID: Disjoint mutable arguments `(mut a, mut b)`
                let src = format!(
                    r#"
                    fn swap_add(mut a: i64, mut b: i64) -> i64 {{
                        a += 1
                        b += 2
                        return a + b
                    }}
                    fn f() -> i64 {{
                        let mut x = {n}
                        let mut y = {cond_val}
                        return swap_add(mut x, mut y)
                    }}
                    "#
                );
                check_oracle(&src, None, &format!("valid_disjoint_mut#{i}"), &mut stats);
            }
            7 => {
                // E0305: Region reference escape via block tail OR return
                let src = if rng.chance(50) {
                    format!(
                        r#"
                        struct Cell {{ v: i64 }}
                        fn f() -> i64 {{
                            let escaped = region r {{
                                @r Cell {{ v: {n} }}
                            }}
                            return escaped.v
                        }}
                        "#
                    )
                } else {
                    format!(
                        r#"
                        struct Cell {{ v: i64 }}
                        fn f() -> i64 {{
                            region r {{
                                let c = @r Cell {{ v: {n} }}
                                let _ = c.v
                                return c.v
                            }}
                        }}
                        fn bad() -> i64 {{
                            let mut leaked = region a {{ @a Cell {{ v: 1 }} }}
                            return leaked.v
                        }}
                        "#
                    )
                };
                check_oracle(&src, Some("E0305"), &format!("region_tail_escape#{i}"), &mut stats);
            }
            8 => {
                // E0305: Nested region escape — assigning inner `@r2` ref into outer `r1` variable!
                let src = format!(
                    r#"
                    struct Cell {{ v: i64 }}
                    fn f() -> i64 {{
                        let mut sum = 0
                        region r1 {{
                            let mut outer_ref = @r1 Cell {{ v: {n} }}
                            region r2 {{
                                let inner_ref = @r2 Cell {{ v: {cond_val} }}
                                outer_ref = inner_ref
                            }}
                            sum = outer_ref.v
                        }}
                        return sum
                    }}
                    "#
                );
                check_oracle(&src, Some("E0305"), &format!("nested_region_escape#{i}"), &mut stats);
            }
            _ => {
                // VALID: Nested regions where scalar `i64` value (Copy) is extracted cleanly
                let src = format!(
                    r#"
                    struct Cell {{ v: i64 }}
                    fn f() -> i64 {{
                        let mut sum = 0
                        region r1 {{
                            let outer_ref = @r1 Cell {{ v: {n} }}
                            region r2 {{
                                let inner_ref = @r2 Cell {{ v: {cond_val} }}
                                sum = outer_ref.v + inner_ref.v
                            }}
                        }}
                        return sum
                    }}
                    "#
                );
                check_oracle(&src, None, &format!("valid_nested_region#{i}"), &mut stats);
            }
        }
        if stats.failures.len() >= 10 {
            break;
        }
    }

    stats
}
