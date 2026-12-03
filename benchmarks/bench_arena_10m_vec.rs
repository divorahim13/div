// Fair Benchmark Counterpart (Rust - Flat Vec): 10,000,000 struct pushes in contiguous Vec per request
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
        let mut req_items: Vec<RequestItem> = Vec::with_capacity(10_000);
        let mut acc: i64 = 0;
        for i in 0..10_000_i64 {
            req_items.push(RequestItem {
                id: req_id + i,
                price: i * 3,
                qty: (i % 7) + 1,
            });
            let item = black_box(req_items.last().unwrap());
            acc += item.price * item.qty;
        }
        black_box(&req_items);
        grand_total += acc;
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "Rust (Flat Vec) 10M Alloc => grand_total = {} | Exec: {:.2} ms",
        grand_total, elapsed_ms
    );
}
