//! The allocator livelock (docs/proposal-rpc-redesign.md 10, "Allocator").
//!
//! On the device (one CPU) the libc of the Zig build allocates through a
//! slot lock that spins without sleeping. A `SCHED_FIFO` thread that
//! preempted a `SCHED_OTHER` thread holding the slot spun on it for ever
//! (the HAL's `hal-safety` did, 2026-12-16, and the watchdog starved). This
//! test puts the two side by side on one CPU: a `SCHED_FIFO` thread that
//! allocates every millisecond next to a `SCHED_OTHER` thread that
//! allocates continuously; the `SCHED_FIFO` thread's CPU time must stay
//! small. A budget (`RLIMIT_RTTIME`, soft limit 500 ms) demotes the thread
//! if it spins, so that a failure ends the test instead of holding the CPU
//! (the kernel's RT throttle is the next backstop).
//!
//! Needs real-time priority (root): on the device,
//! `alloc_livelock-<hash> --ignored --test-threads=1`. It passes with
//! mimalloc (the default) and fails with the system allocator of the Zig
//! build (`--no-default-features`). On a machine with several CPUs run it
//! under `taskset -c 0`: the Zig allocator counts the CPUs it may use when
//! it first finds a slot busy, and with more than one it moves to another
//! slot instead of spinning.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chibio_cq::rt::{self, BudgetConfig, Sched, ThreadBudget};

/// How long the real-time thread runs.
const RUN: Duration = Duration::from_secs(3);
/// Its CPU time must stay below this (it sleeps 1 ms between rounds of a
/// few allocations: a few percent of `RUN` on the device).
const MAX_CPU: Duration = Duration::from_millis(300);

/// The calling thread's CPU time.
fn thread_cpu() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime into a live timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Pins the calling thread, and the threads it creates later, to CPU 0.
fn pin_to_cpu0() {
    // SAFETY: a zeroed cpu_set_t is the empty set; sched_setaffinity reads it.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(0, &mut set);
        assert_eq!(libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set), 0, "sched_setaffinity");
    }
}

#[test]
#[ignore = "needs real-time priority (root): run on the device"]
fn a_fifo_thread_allocating_next_to_a_busy_allocator_does_not_spin() {
    pin_to_cpu0();
    rt::init(rt::Mode::On);
    rt::install_budget(BudgetConfig {
        soft: Duration::from_millis(500),
        hard: Duration::from_secs(5),
        repromote_after: Duration::from_secs(3600),
        demote: true,
    })
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    // SCHED_OTHER (as the test thread that creates it): allocates
    // and frees all the time, keeping up to 64 blocks of varying size.
    let busy = std::thread::spawn(move || {
        let mut keep: Vec<Vec<u8>> = Vec::with_capacity(64);
        let mut n: u64 = 0;
        while !stop2.load(Ordering::Relaxed) {
            let v = vec![n as u8; 16 + (n % 2000) as usize];
            if keep.len() == 64 {
                keep.swap_remove((n % 64) as usize);
            }
            keep.push(v);
            n += 1;
        }
        n
    });
    let Sched::Fifo(prio) = rt::prio::HAL else { unreachable!() };
    let budget = ThreadBudget::new("fifo-alloc");
    let b2 = budget.clone();
    let fifo = std::thread::spawn(move || {
        let _a = rt::attach(&b2, rt::prio::HAL);
        let policy = rt::current_policy(0).unwrap();
        let cpu0 = thread_cpu();
        let t0 = Instant::now();
        let mut rounds: u64 = 0;
        while t0.elapsed() < RUN {
            std::thread::sleep(Duration::from_millis(1));
            let v: Vec<Box<[u8]>> = (0..8).map(|i| vec![i as u8; 16 << i].into_boxed_slice()).collect();
            std::hint::black_box(&v);
            drop(v);
            rounds += 1;
        }
        (policy, thread_cpu() - cpu0, rounds)
    });
    let (policy, cpu, rounds) = fifo.join().unwrap();
    stop.store(true, Ordering::Relaxed);
    let busy_allocs = busy.join().unwrap();
    eprintln!(
        "FIFO thread: {rounds} rounds, CPU {cpu:?}, demotions {}; busy thread: {busy_allocs} allocations",
        budget.demotions()
    );
    assert_eq!(policy, (libc::SCHED_FIFO, i32::from(prio)), "needs real-time priority (root)");
    assert_eq!(budget.demotions(), 0, "the FIFO thread ran 500 ms without blocking: it spun in the allocator");
    assert!(cpu < MAX_CPU, "the FIFO thread used {cpu:?} of CPU in {RUN:?}: it spun in the allocator");
}
