// Fair Benchmark Counterpart (Rust): Pure CPU recursive fib(38)
use std::hint::black_box;
use std::time::Instant;

fn fib(n: i64) -> i64 {
    if n <= 1 {
        return n;
    }
    fib(n - 1) + fib(n - 2)
}

fn main() {
    let t0 = Instant::now();
    let res = fib(black_box(38));
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("Rust (-O) fib(38) = {} | Exec: {:.2} ms", res, elapsed_ms);
}
