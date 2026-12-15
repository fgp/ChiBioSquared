//! Latency micro-benchmark of a call over the command queue (port of
//! `chibio-manager/tests/latency.rs`). Prints a table; asserts only a very
//! generous bound.
//!
//!   cargo test -p chibio-cq --release --test latency -- --ignored --nocapture
//!   deploy/device-test.sh -p chibio-cq --release --test latency -- --ignored --nocapture

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_cq::{MonoNs, encode};
use common::*;

fn bench(name: &str, n: usize, mut f: impl FnMut()) -> Duration {
    for _ in 0..50 {
        f(); // warm-up (connect, caches)
    }
    let mut t = Vec::with_capacity(n);
    for _ in 0..n {
        let s = Instant::now();
        f();
        t.push(s.elapsed());
    }
    t.sort();
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let mean = t.iter().map(|d| us(*d)).sum::<f64>() / n as f64;
    println!(
        "{name:<34} n={n:<5} min {:>7.1} us  median {:>7.1} us  p95 {:>7.1} us  p99 {:>7.1} us  max {:>7.0} us  mean {:>7.1} us",
        us(t[0]),
        us(t[n / 2]),
        us(t[n * 95 / 100]),
        us(t[n * 99 / 100]),
        us(t[n - 1]),
        mean
    );
    t[n / 2]
}

#[test]
#[ignore = "benchmark"]
fn call_latency() {
    let h = Harness::new();
    let c = Arc::new(h.client());
    let n = if cfg!(debug_assertions) { 2000 } else { 20000 };
    let dl = || MonoNs::after(Duration::from_secs(5));

    println!("\nchibio-cq call latency (CqClient -> SOCK_SEQPACKET -> dispatcher -> handler)");
    let m1 = bench("Inline echo, empty", n, || {
        c.call(cmd::ECHO, b"", dl()).unwrap();
    });
    let b64 = vec![1u8; 64];
    bench("Inline echo, 64 B", n, || {
        c.call(cmd::ECHO, &b64, dl()).unwrap();
    });
    let b4k = vec![1u8; 4096];
    bench("Inline echo, 4 KiB", n, || {
        c.call(cmd::ECHO, &b4k, dl()).unwrap();
    });
    let b60k = vec![1u8; 60 * 1024];
    bench("Inline echo, 60 KiB", n / 10, || {
        c.call(cmd::ECHO, &b60k, dl()).unwrap();
    });
    bench("Deferred (worker thread replies)", n, || {
        c.call(cmd::DEFERRED, &b64, dl()).unwrap();
    });
    bench("Lane (lane thread replies)", n, || {
        c.call(cmd::LANE_SLOW, &ms(0), dl()).unwrap();
    });
    let args = encode(&(1u32, 2u64, vec![0.5f64, 0.0, 1.0], Some(30u64))).unwrap();
    bench("Inline echo, msgpack args", n, || {
        c.call(cmd::ECHO, &args, dl()).unwrap();
    });

    // One-way throughput (the datalogger's appends).
    let start = Instant::now();
    let mut sent = 0;
    while sent < n {
        if c.send_oneway(cmd::RECORD, &b64).is_ok() {
            sent += 1;
        }
    }
    h.svc.wait_records(n, Duration::from_secs(60));
    println!("one-way 64 B: {:.0} msgs/s", n as f64 / start.elapsed().as_secs_f64());

    // Throughput with 4 threads, each on its own connection.
    let threads = 4;
    let per = n / 2;
    let start = Instant::now();
    let joins: Vec<_> = (0..threads)
        .map(|_| {
            let c = c.clone();
            std::thread::spawn(move || {
                for _ in 0..per {
                    c.call(cmd::ECHO, b"", MonoNs::after(Duration::from_secs(5))).unwrap();
                }
            })
        })
        .collect();
    for j in joins {
        j.join().unwrap();
    }
    let el = start.elapsed();
    println!("{threads} threads x {per} echo(): {:.0} calls/s", (threads * per) as f64 / el.as_secs_f64());

    assert!(m1 < Duration::from_millis(20), "median latency {m1:?} is far above expectations");
}
