//! Tests of the `--hold` keep-alive loop against a recording fake reactor.

use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use chibio_api::control::*;
use chibio_api::vars::{Value, VarName, VarSnapshot};

use super::*;

/// Records the manual calls; everything else is unused by `hold`.
#[derive(Default)]
struct Fake {
    log: Mutex<Vec<String>>,
    keepalives: AtomicUsize,
    /// From this keep-alive on, the session holds nothing (expired).
    lose_at: Option<usize>,
}

impl ReactorControl for Fake {
    fn manual_keepalive(&self, s: &ManualSession) -> ControlResult<Vec<String>> {
        let n = self.keepalives.fetch_add(1, Ordering::SeqCst);
        self.log.lock().unwrap().push(format!("keepalive {s}"));
        Ok(if self.lose_at.is_some_and(|l| n >= l) { vec![] } else { vec!["pump1".into()] })
    }
    fn release_manual(&self, s: &ManualSession, r: &str) -> ControlResult<()> {
        self.log.lock().unwrap().push(format!("release {s} {r}"));
        Ok(())
    }
    fn ping(&self) -> ControlResult<PingInfo> { unimplemented!() }
    fn status(&self) -> ControlResult<ReactorStatus> { unimplemented!() }
    fn variables(&self) -> ControlResult<VarSnapshot> { unimplemented!() }
    fn set_variable(&self, _: &VarName, _: Value) -> ControlResult<Value> { unimplemented!() }
    fn manual_set(&self, _: &ManualSession, _: &VarName, _: Value) -> ControlResult<Value> { unimplemented!() }
    fn script_state(&self, _: &str) -> ControlResult<serde_json::Map<String, serde_json::Value>> { unimplemented!() }
    fn join(&self, _: RunConfig) -> ControlResult<()> { unimplemented!() }
    fn activate_script(&self, _: &str) -> ControlResult<()> { unimplemented!() }
    fn deactivate_script(&self, _: &str) -> ControlResult<()> { unimplemented!() }
    fn deactivate_all(&self) -> ControlResult<()> { unimplemented!() }
    fn history(&self, _: HistoryQuery) -> ControlResult<HistoryRange> { unimplemented!() }
    // MERGE (WP5): history, variable_updates, records, library leave ReactorControl; delete them here.
    fn variable_updates(&self, _: u64, _: Vec<String>, _: u32) -> ControlResult<VariableUpdates> { unimplemented!() }
    fn records(&self, _: RecordQuery) -> ControlResult<RecordPage> { unimplemented!() }
    fn measure(&self, _: MeasureRequest) -> ControlResult<MeasureResult> { unimplemented!() }
    fn library(&self) -> ControlResult<Vec<LibraryScript>> { unimplemented!() }
    fn validate_config(&self, _: RunConfig) -> ControlResult<ConfigCheck> { unimplemented!() }
    fn join_experiment(&self, _: ExperimentRef) -> ControlResult<()> { unimplemented!() }
    fn leave_experiment(&self) -> ControlResult<()> { unimplemented!() }
}

fn run_hold(fake: &Fake, ticks: usize) -> (Vec<String>, Vec<String>) {
    let s = new_session();
    let stop = AtomicBool::new(false);
    let warnings = Mutex::new(Vec::new());
    let held = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            hold(fake, &s, Duration::from_millis(60), &stop, &|m| {
                warnings.lock().unwrap().push(m.to_string())
            })
            .unwrap()
        });
        while fake.keepalives.load(Ordering::SeqCst) < ticks {
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap()
    });
    (held, warnings.into_inner().unwrap())
}

#[test]
fn hold_renews_until_stopped_then_releases() {
    let fake = Fake::default();
    let (held, warnings) = run_hold(&fake, 4);
    assert_eq!(held, vec!["pump1".to_string()]);
    assert!(warnings.is_empty(), "{warnings:?}");
    let log = fake.log.lock().unwrap();
    assert!(log.iter().filter(|l| l.starts_with("keepalive")).count() >= 4);
    assert!(log.last().unwrap().starts_with("release ctl-"), "{log:?}");
    assert!(log.last().unwrap().ends_with(" pump1"));
}

#[test]
fn hold_reports_a_lost_session_and_releases_nothing() {
    let fake = Fake { lose_at: Some(2), ..Default::default() };
    let (held, warnings) = run_hold(&fake, 4);
    assert!(held.is_empty());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("lost manual control of pump1"));
    assert!(!fake.log.lock().unwrap().iter().any(|l| l.starts_with("release")));
}

#[test]
fn session_ids_are_valid_and_distinct() {
    let (a, b) = (new_session(), new_session());
    assert_ne!(a, b);
    assert!(a.as_str().starts_with("ctl-"));
}
