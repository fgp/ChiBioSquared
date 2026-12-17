//! Every HAL start power-cycles the reactors: the watchdog pin is held low
//! for `powercycle_off_s` before the watchdog starts toggling, and the
//! boot wait and the first scan come after that (final correctness review,
//! item 6).

mod common;

use std::time::Instant;

use chibio_api::Slot;
use common::*;

#[test]
fn the_watchdog_is_held_low_for_the_off_time_before_the_first_scan() {
    let t0 = Instant::now();
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let cfg = fast_config();
    let off = cfg.safety.powercycle_off_s;
    let w = r.w();
    let (first_t, first_high) = *w.pin_log.first().expect("the pin was driven");
    assert!(!first_high, "the start drives the pin low first");
    let first_toggle = w.pin_log.iter().find(|(_, h)| *h).expect("the watchdog toggles").0;
    assert!(
        first_toggle - first_t >= off,
        "pin low for only {:?} (powercycle_off_s {off:?})",
        first_toggle - first_t
    );
    assert!(first_toggle - t0 >= off);
    let first_probe = w
        .log
        .iter()
        .find(|(_, _, c)| *c == Call::Probe)
        .expect("the initial scan probed")
        .0;
    // (The start's wait counts from the end of the off time; the first
    // toggle may come a little later, when the watchdog thread runs.)
    assert!(
        first_probe + ms(20) >= first_toggle + cfg.watchdog.boot_wait,
        "probed {:?} after the first toggle (boot wait {:?})",
        first_probe - first_toggle,
        cfg.watchdog.boot_wait
    );
}
