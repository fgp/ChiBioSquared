//! `chibio-ioctl-probe`: a test process for the `strace` driver (host tests;
//! docs/FAULT-TEST-PLAN.md §4.2). It mimics the HAL's thread layout: threads
//! named `hal-exec-M0`, `hal-exec-M1` and `hal-watchdog`, each doing
//! `ioctl`s on one regular file (standing in for `/dev/i2c-2`). Plain
//! `ioctl`s on a regular file fail with `ENOTTY`; an `strace` injection
//! makes them fail with the injected error (or slows them down).
//!
//! Output (stdout): `THREAD <name> <tid>` once per thread, then every 0.5 s
//! `STATS <name> <total> <ENOTTY> <EREMOTEIO> <ETIMEDOUT> <other>`.
//! Exits after `--secs` seconds (default 60) or when stdin closes. Linux only.

#![cfg_attr(not(target_os = "linux"), allow(unused_imports))]

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("chibio-ioctl-probe: needs Linux");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: chibio-ioctl-probe <file> [--secs N] [--period-ms N]");
    let mut secs = 60.0;
    let mut period = 5u64;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--secs" => secs = args.next().and_then(|s| s.parse().ok()).unwrap_or(60.0),
            "--period-ms" => period = args.next().and_then(|s| s.parse().ok()).unwrap_or(5),
            _ => {}
        }
    }
    let file = Arc::new(std::fs::OpenOptions::new().read(true).write(true).open(&path).expect("open"));
    let stop = Arc::new(AtomicBool::new(false));
    let names = ["hal-exec-M0", "hal-exec-M1", "hal-watchdog"];
    let counters: Vec<Arc<[AtomicU64; 5]>> = names.iter().map(|_| Arc::new(Default::default())).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut handles = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let (file, stop, c, tx) = (file.clone(), stop.clone(), counters[i].clone(), tx.clone());
        handles.push(
            std::thread::Builder::new()
                .name((*name).into())
                .spawn(move || {
                    // SAFETY: gettid has no arguments and cannot fail.
                    let tid = unsafe { libc::syscall(libc::SYS_gettid) };
                    let _ = tx.send((i, tid));
                    while !stop.load(Ordering::Relaxed) {
                        // SAFETY: an ioctl with a request that no regular file implements.
                        let r = unsafe { libc::ioctl(file.as_raw_fd(), 0x0703 as _, 0usize) };
                        let k = if r == 0 {
                            4
                        } else {
                            match std::io::Error::last_os_error().raw_os_error() {
                                Some(libc::ENOTTY) => 0,
                                Some(libc::EREMOTEIO) => 1,
                                Some(libc::ETIMEDOUT) => 2,
                                _ => 3,
                            }
                        };
                        c[k].fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(period));
                    }
                })
                .expect("spawn"),
        );
    }
    drop(tx);
    for _ in 0..names.len() {
        let (i, tid) = rx.recv().expect("thread start");
        println!("THREAD {} {tid}", names[i]);
    }
    // A watcher: stop when stdin closes.
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut s = String::new();
            while std::io::stdin().read_line(&mut s).map(|n| n > 0).unwrap_or(false) {
                s.clear();
            }
            stop.store(true, Ordering::Relaxed);
        });
    }
    let t0 = Instant::now();
    while t0.elapsed().as_secs_f64() < secs && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
        for (i, n) in names.iter().enumerate() {
            let v: Vec<u64> = counters[i].iter().map(|x| x.load(Ordering::Relaxed)).collect();
            println!("STATS {n} {} {} {} {} {}", v.iter().sum::<u64>(), v[0], v[1], v[2], v[3] + v[4]);
        }
    }
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }
}
