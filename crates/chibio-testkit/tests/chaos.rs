//! Seeded chaos runs (docs/FAULT-TEST-PLAN.md §6.3 `chaos`): random
//! fault schedules, option changes, script toggles and reactor restarts over
//! hours of virtual time with the standard set running, all invariants
//! checked continuously (see `chibio_testkit::chaos`).
//!
//! * Default `cargo test`: seeds 1..=10, 3 virtual hours each.
//! * `CHIBIO_CHAOS_SEEDS=200` runs seeds 1..=200 (the first 10 as above, the
//!   rest in `chaos_more_seeds`, a few in parallel); `CHIBIO_CHAOS_FIRST=n`
//!   starts at seed `n` there; `CHIBIO_CHAOS_HOURS=24` changes the length.
//! * `CHIBIO_CHAOS_REPLAY=<seed>` runs only that seed (test `chaos_replay`)
//!   and prints the list of events it generates.
//!
//! A failing seed prints its events and the report. Replay is faithful for
//! the schedule (generated from the seed alone); the simulator's own random
//! draws (probabilistic faults) depend on thread interleaving, so a rare
//! failure may need a few replays.

use chibio_testkit::chaos::{self, ChaosConfig};

fn hours() -> f64 {
    std::env::var("CHIBIO_CHAOS_HOURS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3.0)
}

fn run_seed(seed: u64) -> Result<(), String> {
    let cfg = ChaosConfig::new(seed).hours(hours());
    let r = chaos::scenario(&cfg).run_in_proc();
    if r.passed() {
        return Ok(());
    }
    let mut msg = format!(
        "chaos seed {seed} ({} reactor(s), {} h) failed\nevents:\n",
        cfg.reactors, cfg.hours
    );
    for e in chaos::describe(&cfg) {
        msg += &format!("  t={:>7.0}s r{} {}\n", e.t_s, e.reactor, e.what);
    }
    msg += &format!(
        "replay: CHIBIO_CHAOS_REPLAY={seed} cargo test -p chibio-testkit --test chaos chaos_replay -- --ignored --nocapture\n\n{}",
        r.to_markdown()
    );
    Err(msg)
}

macro_rules! seeds {
    ($($(#[$m:meta])* $name:ident => $seed:expr;)*) => {
        $(
            #[test]
            $(#[$m])*
            fn $name() {
                if let Err(msg) = run_seed($seed) {
                    panic!("{msg}");
                }
            }
        )*
    };
}

seeds! {
    chaos_seed_01 => 1;
    chaos_seed_02 => 2;
    chaos_seed_03 => 3;
    chaos_seed_04 => 4;
    chaos_seed_05 => 5;
    chaos_seed_06 => 6;
    chaos_seed_07 => 7;
    chaos_seed_08 => 8;
    chaos_seed_09 => 9;
    chaos_seed_10 => 10;
}

/// Seeds 11..=N for `CHIBIO_CHAOS_SEEDS=N` (nothing to do if unset or <= 10).
#[test]
fn chaos_more_seeds() {
    let n: u64 = std::env::var("CHIBIO_CHAOS_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let first: u64 = std::env::var("CHIBIO_CHAOS_FIRST")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(11)
        .max(11);
    if n < first {
        return;
    }
    let seeds: Vec<u64> = (first..=n).collect();
    let workers = std::thread::available_parallelism()
        .map(|p| p.get() / 3)
        .unwrap_or(2)
        .max(1);
    let failures = std::sync::Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(seed) = seeds.get(i) else { break };
                    if let Err(msg) = run_seed(*seed) {
                        eprintln!("{msg}");
                        failures.lock().unwrap().push(*seed);
                    }
                }
            });
        }
    });
    let mut failed = failures.into_inner().unwrap();
    failed.sort();
    assert!(
        failed.is_empty(),
        "chaos seeds failed: {failed:?} (details above; replay each with CHIBIO_CHAOS_REPLAY=<seed>)"
    );
}

/// One seed from `CHIBIO_CHAOS_REPLAY`, with its events printed first.
#[test]
#[ignore = "replay helper: set CHIBIO_CHAOS_REPLAY=<seed>"]
fn chaos_replay() {
    let Some(seed) = std::env::var("CHIBIO_CHAOS_REPLAY")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
    else {
        panic!("set CHIBIO_CHAOS_REPLAY=<seed>");
    };
    let cfg = ChaosConfig::new(seed).hours(hours());
    for e in chaos::describe(&cfg) {
        eprintln!("t={:>7.0}s r{} {}", e.t_s, e.reactor, e.what);
    }
    if let Err(msg) = run_seed(seed) {
        panic!("{msg}");
    }
}

/// The generator itself: deterministic per seed, different between seeds,
/// every event inside the run and clear of the quiet tail.
#[test]
fn chaos_generator_is_deterministic_and_bounded() {
    let a = chaos::describe(&ChaosConfig::new(3));
    let b = chaos::describe(&ChaosConfig::new(3));
    let c = chaos::describe(&ChaosConfig::new(4));
    assert_eq!(
        a.iter()
            .map(|e| (e.t_s.to_bits(), e.what.clone()))
            .collect::<Vec<_>>(),
        b.iter()
            .map(|e| (e.t_s.to_bits(), e.what.clone()))
            .collect::<Vec<_>>()
    );
    assert_ne!(
        a.iter().map(|e| e.what.clone()).collect::<Vec<_>>(),
        c.iter().map(|e| e.what.clone()).collect::<Vec<_>>()
    );
    let cfg = ChaosConfig::new(3);
    assert!(a.len() > 5, "{} events", a.len());
    assert!(a.iter().all(|e| e.t_s >= 300.0 && e.t_s < cfg.hours * 3600.0 - cfg.quiet_tail_min * 60.0 + 1.0));
}
