//! The stop's clear against the script threads' last reports (stage 5 of
//! docs/datasink.md). At `stop` the script threads send their last values
//! on their own connections, then the lifecycle lane sends the clear of the
//! script keys on its own. The datalogger reads the connections
//! independently, so the clear can be read before or after a script's last
//! report. What must hold (review G2, "Stamp"): every value of the stopped
//! run is stamped at or before the clear, every value of a later run after
//! it; then the live view has no script key of the stopped run in either
//! order, and the later run's keys in either order.
//!
//! The test records what the reactor sends, per connection, on a datalogger
//! that also serves it, and replays it into fresh datalogger boards in
//! adverse orders: the lanes' connections first, and last.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use chibio_api::control::{ControlError, RunRequest};
use chibio_api::stream::{
    CheckpointArgs, ClearPattern, DataloggerLiveness, EventBatch, PlainValue, StreamItem,
    ValueBatch,
};
use chibio_cq::ConnId;
use chibio_cq::service::{Call, Reply, Sink};
use chibio_cq::services::datalogger::{self as wire, Ops};
use chibio_datalogger::serve::DataloggerService;

use super::*;

/// One message as the datalogger received it.
#[derive(Clone, Debug)]
enum Msg {
    Hello(String),
    Values(ValueBatch),
    Events(EventBatch),
    Checkpoint(CheckpointArgs),
    Clear(ClearPattern, u64),
    Closed,
}

/// A datalogger service that records every sender's message and serves
/// them on.
struct Recording {
    inner: Arc<DataloggerService>,
    log: Mutex<Vec<(ConnId, Msg)>>,
}

impl Recording {
    fn note(&self, conn: ConnId, m: Msg) {
        self.log.lock().unwrap().push((conn, m));
    }
}

type R<T> = Reply<T, ControlError>;

impl Ops for Recording {
    fn health(&self, call: Call<wire::health::Request>, reply: R<DataloggerLiveness>) {
        self.inner.health(call, reply)
    }
    fn event(&self, call: Call<wire::event::Request>) {
        self.note(call.conn, Msg::Events(call.args.batch.clone()));
        self.inner.event(call)
    }
    fn value(&self, call: Call<wire::value::Request>) {
        self.note(call.conn, Msg::Values(call.args.batch.clone()));
        self.inner.value(call)
    }
    fn checkpoint(&self, call: Call<wire::checkpoint::Request>) {
        self.note(
            call.conn,
            Msg::Checkpoint(CheckpointArgs {
                stamp: call.args.stamp,
                dropped: call.args.dropped,
            }),
        );
        self.inner.checkpoint(call)
    }
    fn clear(&self, call: Call<wire::clear::Request>) {
        self.note(
            call.conn,
            Msg::Clear(call.args.pattern.clone(), call.args.stamp),
        );
        self.inner.clear(call)
    }
    fn open_experiment(&self, call: Call<wire::open_experiment::Request>, reply: R<()>) {
        self.inner.open_experiment(call, reply)
    }
    fn close_experiment(&self, call: Call<wire::close_experiment::Request>, reply: R<()>) {
        self.inner.close_experiment(call, reply)
    }
    fn flush(&self, call: Call<wire::flush::Request>, reply: R<()>) {
        self.inner.flush(call, reply)
    }
    fn record(&self, call: Call<wire::record::Request>, reply: R<()>) {
        self.inner.record(call, reply)
    }
    fn stop_recording(&self, call: Call<wire::stop_recording::Request>, reply: R<()>) {
        self.inner.stop_recording(call, reply)
    }
    fn listen(&self, call: Call<wire::listen::Request>, sink: Sink<StreamItem>) {
        self.inner.listen(call, sink)
    }
    fn connection_opened(
        &self,
        conn: ConnId,
        client: &str,
        instance_id: u64,
    ) -> Option<chibio_cq::Drain> {
        self.note(conn, Msg::Hello(client.to_string()));
        self.inner.connection_opened(conn, client, instance_id)
    }
    fn connection_closed(&self, conn: ConnId) {
        self.note(conn, Msg::Closed);
        self.inner.connection_closed(conn)
    }
}

/// The recorded messages, per connection in arrival order, with the
/// connection's name; connections by id.
fn per_connection(log: &[(ConnId, Msg)]) -> BTreeMap<ConnId, (String, Vec<Msg>)> {
    let mut m: BTreeMap<ConnId, (String, Vec<Msg>)> = BTreeMap::new();
    for (c, msg) in log {
        let e = m.entry(*c).or_default();
        match msg {
            Msg::Hello(n) => e.0 = n.clone(),
            _ => e.1.push(msg.clone()),
        }
    }
    m
}

fn is_lane(name: &str) -> bool {
    name.ends_with("/lifecycle") || name.ends_with("/api") || name.contains("/lane-")
}

/// Replays the connections in `order` (each to its end, as a datalogger
/// may read them) into a fresh board; the device's live view.
fn replay(
    rig: &Rig,
    conns: &BTreeMap<ConnId, (String, Vec<Msg>)>,
    order: &[ConnId],
) -> BTreeMap<String, Option<PlainValue>> {
    let dir = tempfile::tempdir().unwrap();
    let ds = Datalogger::new(rig.clock.clone(), DataloggerConfig::new(dir.path()));
    for c in order {
        let (name, msgs) = &conns[c];
        ds.hello(*c, name);
        for m in msgs {
            match m.clone() {
                Msg::Hello(_) => {}
                Msg::Values(b) => ds.value(*c, b),
                Msg::Events(b) => ds.event(*c, b),
                Msg::Checkpoint(a) => ds.checkpoint(*c, a),
                Msg::Clear(p, s) => ds.clear(*c, p, s),
                Msg::Closed => ds.closed(*c),
            }
        }
    }
    ds.inspect(|b| b.state_of(&Some(rig.id.clone())))
}

/// A script that writes a recorded variable twice a second (a tick and
/// a one-shot 0.3 s later), and its committed field.
const BUSY: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
on(every(1.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; busy.n = state.n; on(after(0.3), "again"); }
fn again(info) { busy.n = state.n + 1000; }
"#;

/// An inactive script with an input.
const QUIET: &str = r#"declare_variable("x", #{ direction: "input", defaultvalue: 4 });"#;

/// Stops at points spread over the busy script's one-second cycle (in a
/// handler run, between runs): in every order the stopped run's script keys
/// are gone from the live view, also after several runs; a run started
/// right after the last stop keeps its keys in every order.
#[test]
fn the_stops_clear_and_the_scripts_last_reports_agree_in_any_order() {
    let rig = Rig::new();
    let sock = rig.dir.path().join("rec-sock");
    let ds = Datalogger::new(
        rig.clock.clone(),
        DataloggerConfig::new(rig.dir.path().join("rec")),
    );
    let rec = Arc::new(Recording {
        inner: DataloggerService::new(ds),
        log: Mutex::default(),
    });
    let server = wire::serve(chibio_datalogger::serve::server_builder(&sock), rec.clone()).unwrap();
    let c = Reactor::new(
        rig.config(),
        rig.clock.clone(),
        rig.hal.clone(),
        wire::socket_path(&sock),
    )
    .unwrap();
    rig.settle();
    let rows = rig.scripts(&[("busy", BUSY), ("quiet", QUIET)]);
    let script_key = |k: &str| ClearPattern::script_keys().matches(k);
    let check = |what: &str, want_scripts: bool| {
        // Everything sent is in the recording (non-blocking sends; the
        // dispatcher reads them in real time).
        std::thread::sleep(Duration::from_millis(300));
        let conns = per_connection(&rec.log.lock().unwrap());
        let (lanes, others): (Vec<ConnId>, Vec<ConnId>) =
            conns.keys().partition(|c| is_lane(&conns[*c].0));
        assert!(
            !lanes.is_empty(),
            "a lane connection: {:?}",
            conns.values().map(|c| &c.0).collect::<Vec<_>>()
        );
        let orders = [
            (
                "lanes first",
                lanes.iter().chain(&others).copied().collect::<Vec<_>>(),
            ),
            ("lanes last", others.iter().chain(&lanes).copied().collect()),
        ];
        for (name, order) in orders {
            let live = replay(&rig, &conns, &order);
            let keys: Vec<&String> = live.keys().filter(|k| script_key(k)).collect();
            if want_scripts {
                for k in [
                    "run/active/busy",
                    "run/active/quiet",
                    "var/quiet.x",
                    "status/script/busy",
                ] {
                    assert!(
                        live.contains_key(k),
                        "{what}, {name}: {k} missing: {keys:?}"
                    );
                }
            } else {
                assert!(
                    keys.is_empty(),
                    "{what}, {name}: script keys left after the stop: {keys:?}"
                );
            }
        }
    };
    // Stops at points in and between the runs.
    for (i, frac) in [0.25, 1.1, 2.3, 0.45, 3.0, 0.999, 1.3].into_iter().enumerate() {
        let generation = rig.join_and_run(&c, rows.clone(), &["busy"]);
        rig.run_for(frac);
        rig.drive(|| c.stop(&rig.exp.folder, generation).unwrap());
        check(&format!("stop {i} after {frac} s"), false);
        rig.run_for(0.05);
    }
    // A run right after a stop. (One microsecond, the stamps' resolution,
    // passes in between: at the very same instant the new run's keys are
    // stamped like the clear and count as cleared, in either order. Only a
    // virtual clock can do that; on the device a stop and the next join are
    // RPCs apart.)
    let generation = rig.join_and_run(&c, rows.clone(), &["busy"]);
    rig.run_for(0.7);
    rig.drive(|| c.stop(&rig.exp.folder, generation).unwrap());
    rig.run_for(0.000001);
    let req = rig.join_request(rows.clone());
    let generation = req.generation;
    c.join(req).unwrap();
    c.run(RunRequest {
        experiment: rig.exp.folder.clone(),
        generation,
        chunks: 0,
    })
    .unwrap();
    rig.settle();
    check("a run started at the stop's instant", true);
    rig.crash(c);
    server.shutdown();
}
