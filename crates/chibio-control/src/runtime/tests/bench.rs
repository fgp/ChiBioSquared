//! Overhead measurements Ignored by default; run with
//! `cargo test -p chibio-control --release --lib bench -- --ignored --nocapture`
//! (or on the device through `deploy/device-test.sh`).

use std::time::Instant;

use super::*;

/// A thermostat-sized handler: device reads, a helper, state, a write.
fn script(i: usize) -> String {
    format!(
        r#"
export("target", #{{ default: 30.0, min: 0.0, max: 50.0, direction: "bidirectional" }});
own(["{res}"]);
on(every(1.0), "control");
state.integral = 0.0;
state.hist = [];
const GAIN = 0.25;
fn pi(e) {{
    if e.abs() < 2.0 {{ state.integral = clamp(state.integral + 0.0005 * e, 0.0, 1.0); }}
    GAIN * e + state.integral
}}
fn control(info) {{
    let e = s{i}.target - hw.temp.ir;
    {res}.level = clamp(pi(e) * 0.01, 0.0, 1.0);
    state.hist.push(e);
    if state.hist.len() > 10 {{ state.hist.remove(0); }}
}}
"#,
        res = ["led_a", "led_c", "led_d", "led_e"][i]
    )
}

fn rss_kb() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find(|l| l.starts_with("VmRSS:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[test]
#[ignore]
fn bench_handler_overhead_and_rss() {
    let rss0 = rss_kb();
    let h = harness();
    let srcs: Vec<(String, String)> = (0..4).map(|i| (format!("s{i}"), script(i))).collect();
    let t = Instant::now();
    h.host.load(&srcs).unwrap();
    let load = t.elapsed();
    h.host.start(StartOptions::default()).unwrap();
    super::activate_all(&h.host);
    h.settle();
    let rss1 = rss_kb();
    let n = 500u32;
    let t = Instant::now();
    h.adv(f64::from(n) - 0.5);
    let el = t.elapsed();
    let runs: usize = (0..4).map(|i| h.rec.runs(&format!("s{i}")).len()).sum();
    assert_eq!(runs, 4 * n as usize);
    for i in 0..4 {
        assert!(h.errors(&format!("s{i}")).is_empty());
    }
    let rss2 = rss_kb();

    // The handler call alone (engine, resolver, store, state commit), no
    // thread hand-off or virtual-clock driving.
    let c: Arc<dyn Clock> = h.clock.clone();
    let env = Env::new(RuntimeEnv::new(h.store.clone(), c, h.health.clone()));
    let ns: Arc<std::collections::HashSet<String>> = Arc::new(
        ["led_a", "temp", "s0"].iter().map(|s| s.to_string()).collect(),
    );
    let mut comp = chibio_script::engine::load("s0", &script(0), &env.script, &ns).unwrap();
    h.host.stop();
    h.store.claim(&["led_a"], &Owner::Script("s0".into())).unwrap();
    let m = 2000u32;
    let t = Instant::now();
    for _ in 0..m {
        comp.ctx.state.lock().unwrap().begin();
        comp.call("control", vec![rhai::Map::new().into()]).unwrap();
        comp.ctx.state.lock().unwrap().commit(1 << 20).unwrap();
    }
    let call = t.elapsed().as_secs_f64() * 1e6 / f64::from(m);
    println!(
        "BENCH: load 4 scripts (validate + compile) {:.1} ms; {} handler runs in {:.1} ms \
         → {:.0} µs per run (incl. thread hand-off, timers, state commit); \
         handler call alone {:.0} µs; \
         RSS before {:?} kB, with 4 scripts loaded/started {:?} kB, after runs {:?} kB",
        load.as_secs_f64() * 1e3,
        runs,
        el.as_secs_f64() * 1e3,
        el.as_secs_f64() * 1e6 / runs as f64,
        call,
        rss0,
        rss1,
        rss2
    );
}
