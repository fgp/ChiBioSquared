//! `chibio-script-test` end to end (the binary).

use std::process::Command;

fn run(code: &str, file: &str, sim: &str) -> std::process::Output {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join(file);
    std::fs::write(&f, code).unwrap();
    Command::new(env!("CARGO_BIN_EXE_chibio-script-test"))
        .arg(&f)
        .args(["--sim", sim, "--json"])
        .output()
        .unwrap()
}

#[test]
fn a_probe_script_runs_for_ten_simulated_minutes() {
    let o = run(
        r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
on(every(60.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; probe.n = state.n; }
"#,
        "probe.rhai",
        "10m",
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["script"], "probe");
    assert!(v["variables"]["probe.n"].as_i64().unwrap() >= 9, "{v}");
}

#[test]
fn a_failing_script_is_reported() {
    let o = run("on(every(10.0), \"tick\");\nfn tick(info) { throw \"boom\"; }\n", "bad.rhai", "2m");
    assert!(!o.status.success());
}
