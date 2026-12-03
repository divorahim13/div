// Native Rust HTTP/1.1 Keep-Alive Load Generator (8 concurrent connections, full Content-Length read!)
use std::env;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread;
use std::time::Instant;

fn read_http_response(stream: &mut TcpStream, buf: &mut [u8]) -> usize {
    let mut filled = 0usize;
    let header_end = loop {
        let n = stream.read(&mut buf[filled..]).expect("read failed");
        if n == 0 {
            panic!("server closed connection early");
        }
        filled += n;
        if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    // Parse Content-Length (case-insensitive)
    let mut content_len = 0usize;
    if let Ok(hdr_str) = std::str::from_utf8(&buf[..header_end]) {
        for line in hdr_str.lines() {
            let lower = line.to_ascii_lowercase();
            if let Some(val) = lower.strip_prefix("content-length:") {
                if let Ok(cl) = val.trim().parse::<usize>() {
                    content_len = cl;
                }
            }
        }
    }

    let total_expected = header_end + content_len;
    while filled < total_expected {
        let n = stream.read(&mut buf[filled..]).expect("body read failed");
        if n == 0 {
            panic!("server closed connection during body");
        }
        filled += n;
    }
    filled
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 6 {
        eprintln!("Usage: bench_http_load <addr> <path> <threads> <reqs_per_thread> <expected>");
        std::process::exit(1);
    }
    let addr = args[1].clone();
    let path = args[2].clone();
    let threads: usize = args[3].parse().unwrap();
    let reqs_per_thread: usize = args[4].parse().unwrap();
    let expected = args[5].clone();

    let raw_req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: keep-alive\r\n\r\n",
        path, addr
    )
    .into_bytes();

    // Warmup & verify response payload
    {
        let mut s = TcpStream::connect(&addr).expect("failed to connect to server");
        let _ = s.set_nodelay(true);
        s.write_all(&raw_req).unwrap();
        let mut buf = [0u8; 4096];
        let n = read_http_response(&mut s, &mut buf);
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.contains(&expected),
            "Unexpected HTTP response (expected `{}`):\n{}",
            expected,
            resp
        );
    }

    let t_start = Instant::now();
    let mut handles = Vec::new();

    for _ in 0..threads {
        let addr_c = addr.clone();
        let req_c = raw_req.clone();
        let exp_c = expected.clone();
        handles.push(thread::spawn(move || {
            let mut s = TcpStream::connect(&addr_c).expect("worker connect failed");
            let _ = s.set_nodelay(true);
            let mut buf = [0u8; 4096];
            let mut latencies_us = Vec::with_capacity(reqs_per_thread);

            for _ in 0..reqs_per_thread {
                let r0 = Instant::now();
                s.write_all(&req_c).expect("write failed");
                let n = read_http_response(&mut s, &mut buf);
                let dt_us = r0.elapsed().as_secs_f64() * 1_000_000.0;
                if n == 0 {
                    panic!("empty response");
                }
                latencies_us.push(dt_us);
            }
            let last = String::from_utf8_lossy(&buf);
            assert!(last.contains(&exp_c));
            latencies_us
        }));
    }

    let mut all_lats = Vec::with_capacity(threads * reqs_per_thread);
    for h in handles {
        all_lats.extend(h.join().unwrap());
    }
    let total_secs = t_start.elapsed().as_secs_f64();
    let total_reqs = all_lats.len();
    let rps = (total_reqs as f64) / total_secs;

    all_lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg_us: f64 = all_lats.iter().sum::<f64>() / (total_reqs as f64);
    let p50_us = all_lats[total_reqs / 2];
    let p99_us = all_lats[(total_reqs * 99) / 100];

    println!(
        "  Total: {} reqs in {:.2} ms | Throughput: {:>10.0} req/sec | Avg: {:>6.1} us | P50: {:>6.1} us | P99: {:>6.1} us",
        total_reqs,
        total_secs * 1000.0,
        rps,
        avg_us,
        p50_us,
        p99_us
    );
}
