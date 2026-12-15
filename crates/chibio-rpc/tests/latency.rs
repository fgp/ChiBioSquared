//! Latency micro-benchmark of a call over the Unix socket (blocking facade,
//! fake implementation). Prints a table; asserts only a very generous bound.
//!
//!   cargo test -p chibio-rpc --release --test latency -- --ignored --nocapture
//!   deploy/device-test.sh -p chibio-rpc --release --test latency -- --ignored --nocapture
//!

mod common;

use std::time::{Duration, Instant};

use chibio_api::hal::{Controller, HalAdmin};
use chibio_api::ids::LeaseId;
use chibio_rpc::client::{HalClient, ReactorClient};
use chibio_api::control::ReactorControl;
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
        "{name:<34} n={n:<5} min {:>7.0} us  median {:>7.0} us  p95 {:>7.0} us  p99 {:>7.0} us  max {:>7.0} us  mean {:>7.0} us",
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
    let hal = FakeHal::new();
    let rc = FakeReactorControl::new();
    let _s1 = h.start_hal(&hal);
    let _s2 = h.start_reactor(&rc);
    let hc = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    let rcl = ReactorClient::with_runtime(h.reactor_path(), h.rt.handle());
    let r = hc.reactor(&m0());
    let n = if cfg!(debug_assertions) { 300 } else { 2000 };

    println!("\nchibio-rpc call latency (blocking facade -> tarpc/JSON -> Unix socket -> spawn_blocking -> fake)");
    let m1 = bench("HAL release(lease) -> ()", n, || r.release(LeaseId(1)).unwrap());
    bench("HAL read_temperatures()", n, || {
        r.read_temperatures().unwrap();
    });
    bench("HAL info() (ReactorInfo)", n, || {
        r.info().unwrap();
    });
    bench("HAL devices() (3 x DeviceSummary)", n, || {
        hc.devices().unwrap();
    });
    bench("HAL health()", n, || {
        hc.health(None).unwrap();
    });
    bench("HAL all_off()", n, || hc.all_off(&m0()).unwrap());
    bench("Reactor ping()", n, || {
        rcl.ping().unwrap();
    });
    bench("Reactor variables() (4 vars)", n, || {
        rcl.variables().unwrap();
    });
    bench("Reactor status()", n, || {
        rcl.status().unwrap();
    });

    // throughput with 4 concurrent callers on one connection
    let threads = 4;
    let per = n / 2;
    let start = Instant::now();
    let joins: Vec<_> = (0..threads)
        .map(|_| {
            let r = hc.reactor(&m0());
            std::thread::spawn(move || {
                for _ in 0..per {
                    r.release(LeaseId(1)).unwrap();
                }
            })
        })
        .collect();
    for j in joins {
        j.join().unwrap();
    }
    let el = start.elapsed();
    println!("{threads} threads x {per} release(): {:.0} calls/s", (threads * per) as f64 / el.as_secs_f64());

    assert!(m1 < Duration::from_millis(20), "median latency {m1:?} is far above expectations");
}
