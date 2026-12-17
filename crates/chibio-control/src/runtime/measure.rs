//! `measure(request, "handler")` (docs/controlscripts.md, "Measurements"):
//! the thread that carries out a request (parsed by
//! [`chibio_script::request`]).
//!
//! A request is an effect of its handler run. When the run has committed,
//! [`start`] runs the measurement on a thread of its own and queues the result
//! for the handler, as a one-shot that carries data. At most one measurement
//! per handler is wanted at a time: a new request for the same handler, a
//! deactivation and a stop cancel the one in flight ([`Timers::start_measuring`],
//! [`Timers::cancel_measurements`]); its result is then dropped.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use chibio_api::hal::HalResult;
use chibio_clock::Signal;
use chibio_script::engine::panic_message;
use chibio_script::request::Request;
use rhai::{Dynamic, Map};

use super::host::{Slot, lock};
use super::{Env, Hardware};

/// What a measurement delivers: the handler's argument and `info.error`.
#[derive(Clone, Debug)]
pub(crate) struct Measured {
    pub result: Map,
    pub error: Option<String>,
}

/// Measures, one part after the other in the legacy order (OD, temperatures,
/// FP; app.py:2183-2193), then the spectra. A part that fails is `()`; the
/// others are still measured. Ends early, with a useless result, once
/// `cancel` is raised.
fn run(req: &Request, hw: &Hardware, cancel: &Signal) -> Measured {
    let mut result = Map::new();
    let mut errors = Vec::new();
    // The outputs the run has written reach the HAL before the measurement.
    hw.adapters.apply_now();
    if let Some(n) = req.od {
        let r = hw.measure.measure_od_readings(n, Some(cancel)).map(floats);
        result.insert("od".into(), part("od", r, &mut errors));
    }
    if req.temperatures && !cancel.is_raised() {
        let r = hw.adapters.read_temperatures().map(|t| {
            let mut m = Map::new();
            for (k, v) in [("internal", t.internal), ("external", t.external), ("ir", t.ir)] {
                m.insert(k.into(), v.map(Dynamic::from_float).unwrap_or(Dynamic::UNIT));
            }
            m.insert("ir_glitch".into(), Dynamic::from_bool(t.ir_glitch));
            Dynamic::from_map(m)
        });
        result.insert("temperatures".into(), part("temperatures", r, &mut errors));
    }
    let mut fps = Map::new();
    for (name, f) in &req.fp {
        if cancel.is_raised() {
            break;
        }
        let r = hw.measure.measure_fp(f.led, &f.bands, f.gain, f.level).map(floats);
        fps.insert(name.as_str().into(), part(name, r, &mut errors));
    }
    result.insert("fp".into(), Dynamic::from_map(fps));
    let mut spectra = Map::new();
    for (name, s) in &req.spectra {
        if cancel.is_raised() {
            break;
        }
        let r = hw.measure.measure_spectrum(&s.bands, s.gain, s.steps, &s.light).map(|x| {
            let mut m = Map::new();
            for b in &s.bands {
                m.insert(b.name().into(), Dynamic::from_int(i64::from(x.get(*b).unwrap_or(0))));
            }
            Dynamic::from_map(m)
        });
        spectra.insert(name.as_str().into(), part(name, r, &mut errors));
    }
    result.insert("spectra".into(), Dynamic::from_map(spectra));
    let error = (!errors.is_empty()).then(|| errors.join("; "));
    Measured { result, error }
}

/// A result in which everything failed.
fn all_failed(req: &Request, error: String) -> Measured {
    let failed = |names: Vec<&String>| {
        Dynamic::from_map(names.into_iter().map(|n| (n.as_str().into(), Dynamic::UNIT)).collect())
    };
    let mut result = Map::new();
    result.insert("fp".into(), failed(req.fp.iter().map(|(n, _)| n).collect()));
    result.insert("spectra".into(), failed(req.spectra.iter().map(|(n, _)| n).collect()));
    Measured { result, error: Some(error) }
}

fn floats(v: Vec<f64>) -> Dynamic {
    Dynamic::from_array(v.into_iter().map(Dynamic::from_float).collect())
}

fn part(name: &str, r: HalResult<Dynamic>, errors: &mut Vec<String>) -> Dynamic {
    r.unwrap_or_else(|e| {
        errors.push(format!("{name}: {e}"));
        Dynamic::UNIT
    })
}

/// Starts a committed run's measurement: exactly one result reaches the
/// handler, unless the measurement is cancelled (module docs) or the process
/// ends.
pub(super) fn start(env: &Arc<Env>, slot: &Arc<Slot>, req: Request) {
    let Some(hw) = env.hardware.clone() else { return };
    let cancel = {
        // Under the lock that a deactivation takes after clearing `active`:
        // either this sees the script inactive, or the deactivation cancels.
        let mut t = lock(&slot.timers);
        if !slot.is_active() || slot.ctx.stopped() {
            return;
        }
        t.start_measuring(&req.handler)
    };
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let (env2, slot2, req2, cancel2) = (env.clone(), slot.clone(), req.clone(), cancel.clone());
    let spawned = std::thread::Builder::new()
        .name(format!("measure:{}", slot.info.name))
        .spawn(chibio_cq::logging::inherit(move || {
            chibio_cq::rt::set_current(&format!("measure:{}", slot2.info.name), chibio_cq::rt::prio::REACTOR);
            let _p = env2.clock.participant(&format!("measure:{}", slot2.info.name));
            let _ = tx.send(());
            let m = catch_unwind(AssertUnwindSafe(|| run(&req2, &hw, &cancel2)))
                .unwrap_or_else(|p| all_failed(&req2, format!("internal error (panic): {}", panic_message(p))));
            deliver(&env2, &slot2, &req2.handler, &cancel2, m);
        }));
    match spawned {
        // Registered with the clock before this run ends, so that virtual time
        // cannot pass in between.
        Ok(_) => {
            let _ = rx.recv();
        }
        Err(e) => {
            let m = all_failed(&req, format!("starting the measurement: {e}"));
            deliver(env, slot, &req.handler, &cancel, m);
        }
    }
}

fn deliver(env: &Env, slot: &Slot, handler: &str, cancel: &Signal, m: Measured) {
    {
        let mut t = lock(&slot.timers);
        // Raised only under this lock.
        if cancel.is_raised() {
            return;
        }
        t.add_result(handler, m, env.timeline.exp_now());
    }
    slot.ctx.wake.raise();
}
