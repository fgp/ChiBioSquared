//! Eight simulated reactors run a whole experiment with fast-growing cultures
//! (turbidostat; half of them also zigzag), which must be controlled. Two versions:
//!
//! * `tests/experiment.rs`: in virtual time, without faults;
//! * `sim-experiment` of the device campaign: in real time, while faults happen,
//!   somewhat more often than on real hardware;
//! * `sim-day` of the device campaign: the same for 24 h, with the faults repeated
//!   every hour, each time on the next reactor.

use chibio_api::backend::TempSensor;
use chibio_api::fault::{FailKind, FaultKind, OpKind, SensorFault};

use crate::fault::Fault;
use crate::scenario::Process;

pub const REACTORS: usize = 8;
/// The simulated growth slows with the OD: the doubling time of a thin culture for which
/// it is 15 min at the target OD of 0.5 (carrying capacity 4).
pub const THIN_DOUBLING_MIN: f64 = 15.0 * (1.0 - 0.5 / 4.0);
/// Faults happen in the first 36 minutes; the cultures must be fine in the last 12.
pub const DURATION_S: f64 = 52.0 * 60.0;
/// The end of the experiment, which has to look as if there had been no faults.
const JUDGED_S: f64 = 12.0 * 60.0;
/// `sim-day`: the faults of [`faults`] every hour; the last 12 minutes of each hour
/// are judged like the end of `sim-experiment`.
pub const CYCLE_S: f64 = 3600.0;
pub const DAY_S: f64 = 24.0 * 3600.0;

/// Whether reactor `r` runs the zigzag.
pub fn zigzags(r: usize) -> bool {
    r < REACTORS / 2
}

pub enum What {
    /// A fault of the simulator, for this many seconds.
    Fault(Fault, f64),
    /// A process is stopped for this many seconds. (Not killed, if it is the HAL: the
    /// simulated cultures live in it.)
    Stop(Process, f64),
    Kill(Process),
}

pub struct Event {
    pub at_s: f64,
    /// `None`: all of them.
    pub reactor: Option<usize>,
    pub name: &'static str,
    pub what: What,
}

/// The faults, in the order they happen.
pub fn faults() -> Vec<Event> {
    let fail = |failure, only| Fault::engine(FaultKind::Fail { failure, only });
    let ir = |fault| Fault::engine(FaultKind::Sensor { sensor: TempSensor::Ir, fault });
    let f = |min: f64, reactor, name, fault, secs| Event { at_s: 60.0 * min, reactor, name, what: What::Fault(fault, secs) };
    let p = |min: f64, reactor, name, what| Event { at_s: 60.0 * min, reactor, name, what };
    vec![
        f(0.0, None, "1 of 1000 operations fails", fail(FailKind::Nack, None).with_probability(0.001).on_whole_bus(), 36.0 * 60.0),
        f(2.0, Some(0), "3 operations fail", fail(FailKind::Nack, None).with_count(3), 30.0),
        f(4.0, Some(5), "wrong temperature", ir(SensorFault::Fixed { value: 1000.0 }), 15.0),
        f(6.0, Some(2), "no answer (timeouts)", fail(FailKind::Timeout, None), 5.0),
        f(8.0, Some(7), "an OD measurement fails", fail(FailKind::Nack, Some(OpKind::ReadSpectrum)).with_count(5), 60.0),
        f(10.0, Some(3), "no temperature", ir(SensorFault::Fail { failure: FailKind::Nack }), 30.0),
        f(12.0, None, "the bus fails", Fault::BusUnusable, 3.0),
        f(15.0, Some(4), "power dip", Fault::engine(FaultKind::PowerCycle), 1.0),
        f(17.0, Some(1), "jams the bus", Fault::engine(FaultKind::Jam), 5.0),
        f(20.0, Some(6), "no answer (NACKs)", fail(FailKind::Nack, None), 30.0),
        p(23.0, Some(1), "reactor process killed", What::Kill(Process::Reactor(1))),
        p(26.0, None, "HAL stops", What::Stop(Process::Hal, 3.0)),
        p(29.0, None, "supervisor stops", What::Stop(Process::Supervisor, 5.0)),
        f(31.0, Some(0), "a pump command seems to fail", Fault::applied_but_failed(Some(OpKind::SetPump)).with_count(1), 120.0),
        f(33.0, Some(5), "loose plug: 2 s in 20", fail(FailKind::Nack, None).with_burst(std::time::Duration::from_secs(2), std::time::Duration::from_secs(18)), 120.0),
    ]
}

/// The faults of an experiment of `duration_s`: [`faults`] once, or, for a longer one,
/// [`faults`] in every [`CYCLE_S`], at random (from `seed`):
/// * when: anywhere in the first [`FAULT_WINDOW_S`] of the cycle (so faults may overlap);
/// * how long: a third to twice the time of [`faults`];
/// * which reactor: each reactor gets each fault equally often (in 24 cycles: 3 times).
///
/// The faults on the whole bus at a low rate stay as they are, at the start of every cycle.
pub fn schedule(duration_s: f64, seed: u64) -> Vec<Event> {
    if duration_s <= CYCLE_S {
        return faults();
    }
    let mut rng = SplitMix(seed);
    let cycles = (duration_s / CYCLE_S).floor() as usize;
    let n = faults().len();
    // For each fault, the reactors of the cycles: every reactor equally often, shuffled.
    let mut targets: Vec<std::vec::IntoIter<usize>> = (0..n)
        .map(|_| {
            let mut t: Vec<usize> = (0..cycles.div_ceil(REACTORS) * REACTORS).map(|i| i % REACTORS).collect();
            for i in (1..t.len()).rev() {
                t.swap(i, rng.below(i + 1));
            }
            t.into_iter()
        })
        .collect();
    let mut v = Vec::new();
    for k in 0..cycles {
        let start = k as f64 * CYCLE_S;
        for (i, mut e) in faults().into_iter().enumerate() {
            if e.at_s == 0.0 && e.reactor.is_none() {
                e.at_s = start;
                v.push(e);
                continue;
            }
            let scale = 1.0 / 3.0 + rng.unit() * (2.0 - 1.0 / 3.0);
            let len = match &mut e.what {
                What::Fault(Fault::Engine(f), secs) if matches!(f.kind, FaultKind::PowerCycle) => *secs,
                What::Fault(_, secs) | What::Stop(_, secs) => {
                    *secs *= scale;
                    *secs
                }
                What::Kill(_) => 0.0,
            };
            e.at_s = start + rng.unit() * (FAULT_WINDOW_S - len).max(0.0);
            let r = targets[i].next().expect("a reactor for every cycle");
            if e.reactor.is_some() {
                e.reactor = Some(r);
            }
            if let What::Kill(Process::Reactor(_)) = e.what {
                e.reactor = Some(r);
                e.what = What::Kill(Process::Reactor(r));
            }
            v.push(e);
        }
    }
    v.sort_by(|a, b| a.at_s.total_cmp(&b.at_s));
    v
}

/// Faults of `sim-day` happen in the first 36 minutes of every cycle.
pub const FAULT_WINDOW_S: f64 = 36.0 * 60.0;

/// A small seeded generator (SplitMix64), enough to place faults.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// In [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// The ends of the judged windows of an experiment of `duration_s`: its end, or the end of
/// every cycle.
fn judged_until(duration_s: f64) -> Vec<f64> {
    if duration_s <= CYCLE_S {
        vec![duration_s]
    } else {
        (1..=(duration_s / CYCLE_S).floor() as usize).map(|k| k as f64 * CYCLE_S).collect()
    }
}

/// What was seen of one reactor.
#[derive(Clone, Debug)]
pub struct Sample {
    /// Seconds since the start of the experiment.
    pub t: f64,
    /// The true OD and temperature.
    pub od: f64,
    pub temp_c: f64,
    /// `od.value`
    pub measured: f64,
    /// `zigzag.growth_rate`
    pub growth: f64,
}

/// A summary of an experiment of `duration_s`, and what is wrong.
pub fn judge(r: usize, all: &[Sample], duration_s: f64, faults: bool) -> (String, Vec<String>) {
    let mut bad = Vec::new();
    let mut want = |name: &str, x: f64, lo: f64, hi: f64| {
        if !(lo..=hi).contains(&x) {
            bad.push(format!("reactor {r}: {name} {x:.3} (expected {lo} to {hi})"));
        }
    };
    let range = |s: &mut dyn Iterator<Item = f64>| s.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), x| (a.min(x), b.max(x)));
    // From when the culture has grown to the target.
    let (min, max) = range(&mut all.iter().skip_while(|s| s.od < 0.5).map(|s| s.od));
    let growth = all.last().map_or(f64::NAN, |s| s.growth);

    // With faults: a reactor that is not reachable for a few minutes grows, and a pump that
    // runs when its reactor (or the HAL) stops answering keeps pumping, 4 ml/s.
    // (A zigzag turns at 0.46; a full dose of 5 ml into 20 ml from there leaves 0.37.)
    want("lowest OD", min, if faults { 0.15 } else if zigzags(r) { 0.30 } else { 0.35 }, 0.50);
    want("highest OD", max, 0.50, 0.85);
    // The end, or the end of every hour, has to look as if there had been no faults.
    let ends = judged_until(duration_s);
    let mut last = String::new();
    for until in &ends {
        let when = if ends.len() > 1 { format!(" in hour {:.0}", until / 3600.0) } else { String::new() };
        let window = || all.iter().filter(|s| s.t >= until - JUDGED_S && s.t < *until);
        let (end_min, end_max) = range(&mut window().map(|s| s.od));
        let (cold, warm) = range(&mut window().map(|s| s.temp_c));
        // A zigzag dilutes about a third of the vial with medium at the ambient 25 °C;
        // the chemostat's medium ramp lets the thermostat heat ahead of it (without the
        // ramp: down to about 33 °C).
        // A zigzag's dilution drops the culture by a degree or two: the chemostat's
        // medium ramp, which would soften that, is off by default (it belongs under a
        // controller that does not plan its own dosing), so this is master's bound.
        want(&format!("lowest temperature{when}"), cold, if zigzags(r) { 32.0 } else { 36.0 }, 38.0);
        want(&format!("highest temperature{when}"), warm, 36.0, 38.0);
        if zigzags(r) {
            // A zigzag takes about as long as the judged window, or longer (the medium
            // ramp): it need not hold a whole one (their number is judged below).
            want(&format!("lowest OD at the end{when}"), end_min, 0.33, 0.50);
            want(&format!("highest OD at the end{when}"), end_max, 0.45, 0.70);
        } else {
            want(&format!("lowest OD at the end{when}"), end_min, 0.45, 0.55);
            want(&format!("highest OD at the end{when}"), end_max, 0.45, 0.55);
        }
        last = format!("at the end {end_min:.3} to {end_max:.3}; {cold:.1} to {warm:.1} °C");
    }
    let mut text = format!("reactor {r}: OD {min:.3} to {max:.3}, {last}");
    if zigzags(r) {
        // The zigzag's band is 0.46 to 0.54; it turns two readings above, and a dose or two below.
        let n = zigzag_count(all.iter().map(|s| s.od));
        // About one in 11 minutes, after the first few.
        want("number of zigzags", n as f64, (duration_s / 1200.0).floor(), (duration_s / 480.0).ceil());
        // It starts at 2.0 and slowly approaches the true rate of 2.8, but how well it does is
        // not the point here: only that the zigzag keeps producing a plausible number.
        want("estimated growth rate", growth, 0.5, 6.0);
        text += &format!("; {n} zigzags, growth rate {growth:.2}/h");
    }
    (text, bad)
}

/// How often the OD rose above the band and then fell below it.
fn zigzag_count(ods: impl Iterator<Item = f64>) -> usize {
    let (mut n, mut up) = (0, false);
    for od in ods {
        if !up && od > 0.54 {
            up = true;
        } else if up && od < 0.46 {
            up = false;
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_faults_are_valid() {
        let device = chibio_api::ids::DeviceId::new("1234").unwrap();
        for e in super::schedule(super::DAY_S, 1) {
            if let super::What::Fault(f, _) = e.what {
                crate::stack::to_spec(&device, &f).validate().unwrap_or_else(|m| panic!("{}: {m}", e.name));
            }
        }
    }

    #[test]
    fn a_day_has_every_fault_every_hour_on_every_reactor_equally_often() {
        let day = super::schedule(super::DAY_S, 7);
        let once = super::faults();
        assert_eq!(day.len(), 24 * once.len());
        assert!(day.windows(2).all(|w| w[0].at_s <= w[1].at_s));
        for k in 0..24 {
            let start = k as f64 * super::CYCLE_S;
            let hour: Vec<_> = day.iter().filter(|e| e.at_s >= start && e.at_s < start + super::CYCLE_S).collect();
            assert_eq!(hour.len(), once.len(), "hour {k}");
            assert!(hour.iter().all(|e| e.at_s < start + super::FAULT_WINDOW_S));
            for e in &hour {
                let end = match e.what {
                    super::What::Fault(_, s) | super::What::Stop(_, s) => e.at_s + s,
                    super::What::Kill(_) => e.at_s,
                };
                assert!(end <= start + super::FAULT_WINDOW_S + 1.0, "{} ends at {end} in hour {k}", e.name);
            }
        }
        for f in once.iter().filter(|f| f.reactor.is_some() && f.at_s > 0.0) {
            let mut per = [0; 8];
            day.iter().filter(|e| e.name == f.name).for_each(|e| per[e.reactor.unwrap()] += 1);
            assert_eq!(per, [3; 8], "{}", f.name);
        }
        assert_ne!(day.iter().map(|e| e.at_s).collect::<Vec<_>>(), super::schedule(super::DAY_S, 8).iter().map(|e| e.at_s).collect::<Vec<_>>());
        assert_eq!(super::schedule(super::DURATION_S, 7).len(), once.len());
    }

    #[test]
    fn a_controlled_day_passes_and_a_bad_hour_fails() {
        // Every 5 s: a turbidostat at 0.5, and a zigzag between 0.40 and 0.58 every 10 minutes.
        let day = |od: &dyn Fn(f64) -> f64| -> Vec<super::Sample> {
            (0..(super::DAY_S / 5.0) as usize)
                .map(|i| {
                    let t = i as f64 * 5.0;
                    super::Sample { t, od: od(t), temp_c: 37.0, measured: od(t), growth: 2.5 }
                })
                .collect()
        };
        let flat = day(&|_| 0.5);
        let zig = day(&|t| { let x = (t % 600.0) / 600.0; if x < 0.8 { 0.40 + 0.18 * x / 0.8 } else { 0.58 - 0.18 * (x - 0.8) / 0.2 } });
        assert_eq!(super::judge(4, &flat, super::DAY_S, true).1, Vec::<String>::new());
        assert_eq!(super::judge(0, &zig, super::DAY_S, true).1, Vec::<String>::new());
        // Hour 7 ends off target.
        let bad = day(&|t| if (6.0 * 3600.0 + 3000.0..7.0 * 3600.0).contains(&t) { 0.6 } else { 0.5 });
        let problems = super::judge(4, &bad, super::DAY_S, true).1;
        assert!(problems.iter().any(|p| p.contains("in hour 7")), "{problems:?}");
    }
}
