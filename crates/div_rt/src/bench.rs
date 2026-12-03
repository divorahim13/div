use std::hint::black_box;
use std::slice;
use std::time::{Duration, Instant};

/// Statistical result of a single DIV microbenchmark (`bench "name" { ... }`).
#[derive(Debug, Clone)]
pub struct BenchReport {
    pub name: String,
    pub samples: usize,
    pub iters_per_sample: u64,
    pub min_ns: f64,
    pub median_ns: f64,
    pub mean_ns: f64,
    pub p95_ns: f64,
    pub p99_ns: f64,
    pub stddev_ns: f64,
    pub ops_per_sec: f64,
    pub alloc_delta: i64,
}

/// C-ABI descriptor emitted by `divc_codegen_c` for `--release` LLVM benchmark runners.
#[repr(C)]
pub struct DivBenchEntry {
    pub name_ptr: *const u8,
    pub name_len: usize,
    pub func: extern "C" fn(),
}

/// Anti-DCE compiler optimization barrier for integer/pointer values (`black_box(x)`).
#[no_mangle]
pub extern "C" fn div_rt_black_box_u64(x: u64) -> u64 {
    black_box(x)
}

/// Anti-DCE compiler optimization barrier for `f64` values (`black_box(x)`).
#[no_mangle]
pub extern "C" fn div_rt_black_box_f64(x: f64) -> f64 {
    black_box(x)
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = (p / 100.0) * ((sorted.len() - 1) as f64);
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = idx - (lo as f64);
        sorted[lo] * (1.0 - frac) + sorted[hi] * frac
    }
}

/// Measures a native DIV benchmark function with:
/// 1. Single dry-run + deterministic heap leak audit (`live_allocs()` delta),
/// 2. Warmup loop (stabilizes CPU frequency, caches, and branch predictors),
/// 3. Adaptive batch calibration (avoids timer quantization on sub-microsecond functions),
/// 4. Independent sample collection (`min`, `median`, `mean`, `P95`, `P99`, `stddev`, `ops/sec`).
pub fn measure_fn(
    name: &str,
    func: extern "C" fn(),
    warmup_ms: u64,
    samples: usize,
    min_sample_ms: u64,
) -> BenchReport {
    let samples = samples.max(3);

    // 1. Prime run (one-time lazy init) + deterministic RAII leak audit
    func();
    let alloc_before = crate::div_rt_live_allocs();
    func();
    let alloc_after = crate::div_rt_live_allocs();
    let alloc_delta = alloc_after - alloc_before;

    // 2. Warmup phase (at least 2 extra iterations or until `warmup_ms` elapses)
    let warmup_budget = Duration::from_millis(warmup_ms.max(5));
    let w_start = Instant::now();
    let mut w_count = 0u64;
    while w_count < 2 || w_start.elapsed() < warmup_budget {
        func();
        w_count += 1;
        if w_count >= 2_000_000 {
            break;
        }
    }

    // 3. Adaptive batch calibration: choose `iters_per_sample` so each sample takes >= `min_sample_ms`
    let sample_target = Duration::from_millis(min_sample_ms.max(2));
    let mut iters: u64 = 1;
    loop {
        let t0 = Instant::now();
        for _ in 0..iters {
            func();
        }
        let dt = t0.elapsed();
        if dt >= sample_target || iters >= 1_000_000 {
            break;
        }
        if dt.as_nanos() == 0 {
            iters = (iters * 10).min(1_000_000);
        } else {
            let ratio = (sample_target.as_nanos() as f64) / (dt.as_nanos() as f64);
            let next = ((iters as f64) * ratio.clamp(2.0, 10.0)).ceil() as u64;
            iters = next.max(iters + 1).min(1_000_000);
        }
    }

    // 4. Independent sample measurements
    let mut per_op_ns = Vec::with_capacity(samples);
    for _ in 0..samples {
        let t0 = Instant::now();
        for _ in 0..iters {
            func();
        }
        let dt = t0.elapsed();
        per_op_ns.push((dt.as_nanos() as f64) / (iters as f64));
    }

    per_op_ns.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let min_ns = per_op_ns[0];
    let median_ns = percentile_sorted(&per_op_ns, 50.0);
    let p95_ns = percentile_sorted(&per_op_ns, 95.0);
    let p99_ns = percentile_sorted(&per_op_ns, 99.0);
    let mean_ns = per_op_ns.iter().sum::<f64>() / (per_op_ns.len() as f64);
    let variance = per_op_ns
        .iter()
        .map(|&v| {
            let d = v - mean_ns;
            d * d
        })
        .sum::<f64>()
        / (per_op_ns.len() as f64);
    let stddev_ns = variance.sqrt();
    let ops_per_sec = if median_ns > 0.0 {
        1_000_000_000.0 / median_ns
    } else {
        0.0
    };

    BenchReport {
        name: name.to_string(),
        samples,
        iters_per_sample: iters,
        min_ns,
        median_ns,
        mean_ns,
        p95_ns,
        p99_ns,
        stddev_ns,
        ops_per_sec,
        alloc_delta,
    }
}

pub fn format_duration_ns(ns: f64) -> String {
    if ns < 1_000.0 {
        format!("{:.1} ns", ns)
    } else if ns < 1_000_000.0 {
        format!("{:.2} us", ns / 1_000.0)
    } else if ns < 1_000_000_000.0 {
        format!("{:.3} ms", ns / 1_000_000.0)
    } else {
        format!("{:.3} s", ns / 1_000_000_000.0)
    }
}

pub fn format_ops(ops: f64) -> String {
    if ops >= 1_000_000_000.0 {
        format!("{:.2} G/s", ops / 1_000_000_000.0)
    } else if ops >= 1_000_000.0 {
        format!("{:.2} M/s", ops / 1_000_000.0)
    } else if ops >= 1_000.0 {
        format!("{:.2} K/s", ops / 1_000.0)
    } else {
        format!("{:.1} /s", ops)
    }
}

/// Formats a single `BenchReport` as a tab-delimited machine-readable line for inter-process `--release` runners.
pub fn format_machine_line(r: &BenchReport) -> String {
    let clean_name = r.name.replace(['\t', '\r', '\n'], " ");
    format!(
        "DIVBENCH\t{}\t{}\t{}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{}",
        clean_name,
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
    )
}

/// Parses a `DIVBENCH\t...` machine-readable line back into a `BenchReport`.
pub fn parse_machine_line(line: &str) -> Option<BenchReport> {
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.len() != 12 || parts[0] != "DIVBENCH" {
        return None;
    }
    Some(BenchReport {
        name: parts[1].to_string(),
        samples: parts[2].parse().ok()?,
        iters_per_sample: parts[3].parse().ok()?,
        min_ns: parts[4].parse().ok()?,
        median_ns: parts[5].parse().ok()?,
        mean_ns: parts[6].parse().ok()?,
        p95_ns: parts[7].parse().ok()?,
        p99_ns: parts[8].parse().ok()?,
        stddev_ns: parts[9].parse().ok()?,
        ops_per_sec: parts[10].parse().ok()?,
        alloc_delta: parts[11].parse().ok()?,
    })
}

/// C-ABI benchmark runner invoked by LLVM Clang 20 `-O3` compiled benchmark executables (`div bench --release`).
/// Reads `DIV_BENCH_SAMPLES`, `DIV_BENCH_WARMUP_MS`, `DIV_BENCH_SAMPLE_MS`, and `DIV_BENCH_FILTER` from env.
#[no_mangle]
pub extern "C" fn div_rt_bench_run_suite(entries: *const DivBenchEntry, count: usize) -> i32 {
    if entries.is_null() || count == 0 {
        return 0;
    }
    let samples = std::env::var("DIV_BENCH_SAMPLES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(15);
    let warmup_ms = std::env::var("DIV_BENCH_WARMUP_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(40);
    let sample_ms = std::env::var("DIV_BENCH_SAMPLE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(8);
    let filter = std::env::var("DIV_BENCH_FILTER").ok().unwrap_or_default();

    let slice = unsafe { slice::from_raw_parts(entries, count) };
    let mut leaked_any = false;
    for entry in slice {
        let name_bytes = if entry.name_ptr.is_null() || entry.name_len == 0 {
            &[][..]
        } else {
            unsafe { slice::from_raw_parts(entry.name_ptr, entry.name_len) }
        };
        let name = String::from_utf8_lossy(name_bytes);
        if !filter.is_empty() && !name.to_lowercase().contains(&filter.to_lowercase()) {
            continue;
        }
        let report = measure_fn(&name, entry.func, warmup_ms, samples, sample_ms);
        if report.alloc_delta != 0 {
            leaked_any = true;
        }
        println!("{}", format_machine_line(&report));
    }
    if leaked_any { 2 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn tiny_work() {
        let mut acc: u64 = 1;
        for i in 1..64u64 {
            acc = acc.wrapping_mul(31).wrapping_add(i);
        }
        let _ = div_rt_black_box_u64(acc);
    }

    #[test]
    fn statistical_bench_engine_calibrates_and_roundtrips_machine_format() {
        let r = measure_fn("tiny hash loop", tiny_work, 10, 7, 3);
        assert_eq!(r.name, "tiny hash loop");
        assert_eq!(r.samples, 7);
        assert!(r.iters_per_sample >= 1);
        assert!(r.min_ns > 0.0 && r.min_ns <= r.median_ns && r.median_ns <= r.p99_ns);
        assert!(r.ops_per_sec > 0.0);

        let line = format_machine_line(&r);
        let parsed = parse_machine_line(&line).expect("machine line must parse cleanly");
        assert_eq!(parsed.name, r.name);
        assert_eq!(parsed.samples, r.samples);
        assert_eq!(parsed.iters_per_sample, r.iters_per_sample);
        assert_eq!(parsed.alloc_delta, r.alloc_delta);
        assert!((parsed.median_ns - r.median_ns).abs() < 1e-3);
    }
}
