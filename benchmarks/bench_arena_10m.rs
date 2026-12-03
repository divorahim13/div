// Fair Benchmark Counterpart (Rust): 10,000,000 per-request heap allocations (1,000 requests × 10,000 items)
// Represents standard idiomatic Rust heap allocation (Vec<Box<RequestItem>> without external arena crates).
use std::hint::black_box;
use std::time::Instant;

struct RequestItem {
    #[allow(dead_code)]
    id: i64,
    price: i64,
    qty: i64,
}

fn main() {
    let t0 = Instant::now();
    let mut grand_total: i64 = 0;

    for req_id in 0..1000_i64 {
        let mut req_items: Vec<Box<RequestItem>> = Vec::with_capacity(10_000);
        let mut acc: i64 = 0;
        for i in 0..10_000_i64 {
            let item = Box::new(RequestItem {
                id: req_id + i,
                price: i * 3,
                qty: (i % 7) + 1,
            });
            acc += item.price * item.qty;
            req_items.push(black_box(item));
        }
        black_box(&req_items);
        grand_total += acc;
        // `req_items` drops here -> calls `free` 10,000 times per request!
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "Rust (Box heap) 10M Alloc + Drop => grand_total = {} | Exec: {:.2} ms",
        grand_total, elapsed_ms
    );
}
