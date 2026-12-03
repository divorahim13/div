// Fair Benchmark Counterpart (Idiomatic Rust AoS): 5,000,000 Accounts (320 MB), 10x Scan (50M rows!)
// Exact same 8 fields (64 bytes/struct), compiled with `rustc -O` (full LLVM optimization!).
use std::hint::black_box;
use std::time::Instant;

struct FastAccount {
    #[allow(dead_code)]
    id: i64,
    #[allow(dead_code)]
    tier: i64,
    #[allow(dead_code)]
    region_code: i64,
    #[allow(dead_code)]
    created_at: i64,
    #[allow(dead_code)]
    updated_at: i64,
    #[allow(dead_code)]
    risk_score: f64,
    balance: f64,
    active: i64,
}

#[inline(never)]
fn scan_active_balance(accounts: &[FastAccount], fee_rate: f64) -> f64 {
    let factor = 1.0 - fee_rate;
    let mut total = 0.0;
    for acc in accounts {
        if acc.active != 0 {
            total += acc.balance * factor;
        }
    }
    total
}

fn main() {
    let n: usize = 5_000_000;
    let t_pop0 = Instant::now();
    let mut accounts: Vec<FastAccount> = Vec::with_capacity(n);
    for i in 0..n as i64 {
        let bal = if i % 4 == 0 { 250.5 } else { 100.25 };
        accounts.push(FastAccount {
            id: i,
            tier: i % 5,
            region_code: i % 16,
            created_at: 1700000000 + i,
            updated_at: 1700001000 + i,
            risk_score: 0.15,
            balance: bal,
            active: i % 2,
        });
    }
    let pop_ms = t_pop0.elapsed().as_secs_f64() * 1000.0;

    let t_scan0 = Instant::now();
    let mut checksum = 0.0;
    for _ in 0..10 {
        checksum += scan_active_balance(black_box(&accounts), black_box(0.05));
    }
    let scan_ms = t_scan0.elapsed().as_secs_f64() * 1000.0;

    println!(
        "Rust -O AoS Vec (5M rows x 10 scans = 50M rows) => checksum = {:.1}",
        checksum
    );
    println!("  Populate 5M rows : {:.2} ms", pop_ms);
    println!("  10x Scan (50M)   : {:.2} ms", scan_ms);
}
