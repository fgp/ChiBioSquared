//! The steady state of `hal-safety` and `hal-watchdog` allocates nothing
//! (docs/proposal-rpc-redesign.md 10: no allocation in the HAL's loops).
//! A counting allocator counts the allocations of those two threads (marked
//! by the core's thread hook) while two reactors hold leases with outputs
//! on and a `wait_events` long poll waits.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chibio_api::hal::{Controller, OutputLevel};
use chibio_api::{Led, Output, Resource, Slot};
use chibio_hal_core::ThreadHook;
use common::*;

thread_local! {
    /// The thread is counted. `const`, no destructor: reading it never
    /// allocates.
    static WATCHED: Cell<bool> = const { Cell::new(false) };
}

static ALLOCS: AtomicU64 = AtomicU64::new(0);

struct Counting;

impl Counting {
    fn count(&self) {
        if WATCHED.try_with(Cell::get).unwrap_or(false) {
            ALLOCS.fetch_add(1, Ordering::SeqCst);
        }
    }
}

// SAFETY: forwards to `System`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        self.count();
        // SAFETY: as the caller's.
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        self.count();
        // SAFETY: as the caller's.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        self.count();
        // SAFETY: as the caller's.
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: as the caller's.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn safety_and_watchdog_loops_allocate_nothing_in_the_steady_state() {
    let opts = chibio_hal_core::HalCoreOptions {
        thread_start: ThreadHook(Some(Arc::new(|name: &str| {
            if name == "hal-safety" || name == "hal-watchdog" {
                WATCHED.set(true);
            }
        }))),
        ..fast_options()
    };
    // safety_tick 20 ms, watchdog 10/30 ms.
    let r = rig_with(vec![(Slot::M0, MockReactor::new(ID0)), (Slot::M2, MockReactor::new(ID1))], fast_config(), opts);
    let led = Output::Led(Led::A);
    for d in [ID0, ID1] {
        let rx = r.hal.reactor(&id(d));
        let g = rx.acquire("dev/t", &[Resource::Output(led)], Duration::from_secs(60)).unwrap();
        rx.set_outputs(g.lease, &[OutputLevel::new(led, 0.5)], Some(Duration::from_secs(60))).unwrap();
    }
    // A long poll waiting in the event hub through the whole measurement.
    let rx = r.hal.reactor(&id(ID0));
    let poll = std::thread::spawn(move || rx.wait_events(u64::MAX - 1, Duration::from_secs(3)));
    // The safety passes of the set-up are done well before this.
    std::thread::sleep(ms(500));
    // The mock logs every watchdog edge: room for them, so that its log
    // doesn't count.
    r.w().pin_log.reserve(10_000);
    let before = ALLOCS.load(Ordering::SeqCst);
    // About 50 safety ticks and 25 watchdog toggles.
    std::thread::sleep(ms(1000));
    let n = ALLOCS.load(Ordering::SeqCst) - before;
    assert_eq!(n, 0, "hal-safety and hal-watchdog allocated {n} times in 1 s of steady state");
    poll.join().unwrap().unwrap();
}
