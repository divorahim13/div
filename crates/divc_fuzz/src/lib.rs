pub mod crash;
pub mod differential;
pub mod raii_torture;
pub mod rng;
pub mod vra_oracle;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serializes live-execution tests that inspect global `div_rt_live_allocs()`.
    static LIVE_ALLOC_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn fuzz_campaign_1_raw_utf8_and_corpus_mutations_never_crash() {
        let stats = crash::run_raw_and_mutation_campaign(0xD17F_0001, 2_000);
        assert!(
            stats.failures.is_empty(),
            "Crash/idempotency fuzzer uncovered {} real bug(s):\n{}",
            stats.failures.len(),
            stats.failures.join("\n===\n")
        );
        assert!(stats.total_cases >= 2_000);
        println!(
            "[FUZZ-1] {} raw+mutated cases: 0 panics | {} clean parses | {} fmt-idempotent | {} C-emitted",
            stats.total_cases, stats.parsed_clean, stats.fmt_idempotent_checked, stats.c_emitted
        );
    }

    #[test]
    fn fuzz_campaign_2_structured_random_grammar_fmt_idempotent_and_safe() {
        let stats = crash::run_structured_grammar_campaign(0xD17F_0002, 500);
        assert!(
            stats.failures.is_empty(),
            "Structured grammar fuzzer uncovered {} real bug(s):\n{}",
            stats.failures.len(),
            stats.failures.join("\n===\n")
        );
        assert_eq!(stats.parsed_clean, 500);
        assert_eq!(stats.checked_clean, 500);
        assert_eq!(stats.fmt_idempotent_checked, 500);
        assert_eq!(stats.c_emitted, 500);
        println!(
            "[FUZZ-2] {} structured random programs: 100% parsed, type-checked, VRA-safe, fmt-idempotent, & C-emitted!",
            stats.total_cases
        );
    }

    #[test]
    fn fuzz_campaign_3_property_based_vra_soundness_oracle() {
        let stats = vra_oracle::run_vra_oracle_campaign(0xD17F_0003, 500);
        assert!(
            stats.failures.is_empty(),
            "VRA soundness oracle uncovered {} real bug(s):\n{}",
            stats.failures.len(),
            stats.failures.join("\n===\n")
        );
        assert_eq!(stats.total_cases, 500);
        assert_eq!(stats.expected_reject_passed + stats.expected_accept_passed, 500);
        println!(
            "[FUZZ-3] {} VRA property-oracle cases: {} true rejects (E0301-E0305), {} clean accepts, 0 false positives/negatives!",
            stats.total_cases, stats.expected_reject_passed, stats.expected_accept_passed
        );
    }

    #[test]
    fn fuzz_campaign_4_randomized_control_flow_raii_zero_leak_torture() {
        let _guard = LIVE_ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stats = raii_torture::run_raii_torture_campaign(0xD17F_0004, 40);
        assert!(
            stats.failures.is_empty(),
            "RAII torture fuzzer uncovered real leak/bug:\n{}",
            stats.failures.join("\n===\n")
        );
        assert_eq!(stats.executed_zero_leak, 40);
        println!(
            "[FUZZ-4] {} live JIT control-flow RAII torture programs (break/continue/early-return/?/nested): 0 leaks, 0 double-frees!",
            stats.executed_zero_leak
        );
    }

    #[test]
    fn fuzz_campaign_5_differential_cranelift_jit_vs_llvm_o3_bit_exact() {
        let _guard = LIVE_ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stats = differential::run_differential_campaign(0xD17F_0005, 5, 10);
        assert!(
            stats.failures.is_empty(),
            "Differential Cranelift vs LLVM -O3 fuzzer uncovered real divergence:\n{}",
            stats.failures.join("\n===\n")
        );
        assert_eq!(stats.matched_exact, 50);
        println!(
            "[FUZZ-5] {} random kernels across {} batches: Cranelift JIT == LLVM Clang 20 -O3 BIT-FOR-BIT + 0 leaks!",
            stats.matched_exact, stats.batches
        );
    }
}
