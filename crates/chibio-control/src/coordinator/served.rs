//! [`Served`]: the coordinator served on the command queue
//! (`chibio-reactor`; proposal 4.5, docs/rpc-methods.md, "Reactor").
//!
//! The reactor's method table names each method's class: `ping`,
//! `variables` and `manual_keepalive` are `Inline` (answered by the
//! dispatcher; they take only leaf locks, see the lock audit in
//! rpc-methods.md), the rest run on the lanes `api`, `lifecycle` and
//! `measure`, long-lived threads of the server. Every handler runs on a
//! plain thread, so calls that reach the HAL (manual measurements) run
//! where they are, with the HAL client's own per-thread connection.
//!
//! **Deadlines.** `read` and `mutate` requests already past their deadline
//! don't run ([`answer_sync`]). `join` and `resume` are `always`, and carry
//! the caller's absolute deadline into the lifecycle lock (`life_by`): one
//! that waited for the lock past its deadline (the caller was told
//! `Timeout`) does nothing. `run`, `stop` and the deactivations always run
//! (the generation check stops a stale one).

use std::path::Path;
use std::sync::Arc;

use chibio_api::control::{ControlError, LifecycleState, MeasureResult, PingInfo, ReactorControl, ReactorStatus};
use chibio_api::ids::DeviceId;
use chibio_api::stream::PlainValue;
use chibio_api::vars::{Value, VarSnapshot};
use chibio_cq::service::{Call, Reply, answer_sync};
use chibio_cq::services::reactor::{self as wire, Ops};

use super::Coordinator;

use chibio_cq::rt::prio;

type R<T> = Reply<T, ControlError>;

/// Serves the coordinator over the command queue.
pub struct Served(pub Arc<Coordinator>);

/// Serves `coordinator` on `reactor-<device>.sock` (the supervisor) and
/// `reactor-<device>.ext.sock` (the outside clients) in `socket_dir`, with
/// the table's lanes.
/// The dispatcher and the lanes run real time (proposal 10, [`prio`]).
pub fn serve(socket_dir: &Path, device: &DeviceId, coordinator: Arc<Coordinator>) -> std::io::Result<chibio_cq::Server> {
    let builder = wire::server_builder()
        .listener(wire::socket_path(socket_dir, device))
        .ext_listener(wire::ext_socket_path(socket_dir, device))
        .dispatcher_sched(prio::REACTOR_DISPATCH)
        .lane_sched("lifecycle", prio::REACTOR_LIFECYCLE)
        .lane_sched("api", prio::REACTOR_LANES)
        .lane_sched("measure", prio::REACTOR_LANES);
    wire::serve(builder, Arc::new(Served(coordinator)))
}

impl Ops for Served {
    fn ping(&self, call: Call<wire::ping::Request>, reply: R<PingInfo>) {
        answer_sync(call, reply, |_| self.0.ping())
    }
    fn status(&self, call: Call<wire::status::Request>, reply: R<ReactorStatus>) {
        answer_sync(call, reply, |_| self.0.status())
    }
    fn variables(&self, call: Call<wire::variables::Request>, reply: R<VarSnapshot>) {
        answer_sync(call, reply, |_| self.0.variables())
    }
    fn lifecycle_state(&self, call: Call<wire::lifecycle_state::Request>, reply: R<LifecycleState>) {
        answer_sync(call, reply, |_| self.0.lifecycle_state())
    }
    fn set_value(&self, call: Call<wire::set_value::Request>, reply: R<PlainValue>) {
        answer_sync(call, reply, |a| self.0.set_value(&a.key, a.value))
    }
    fn manual_set(&self, call: Call<wire::manual_set::Request>, reply: R<Value>) {
        answer_sync(call, reply, |a| self.0.manual_set(&a.session, &a.name, a.value))
    }
    fn release_manual(&self, call: Call<wire::release_manual::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.0.release_manual(&a.session, &a.resource))
    }
    fn manual_keepalive(&self, call: Call<wire::manual_keepalive::Request>, reply: R<Vec<String>>) {
        answer_sync(call, reply, |a| self.0.manual_keepalive(&a.session))
    }
    fn script_state(&self, call: Call<wire::script_state::Request>, reply: R<chibio_cq::services::prelude::JsonMap>) {
        answer_sync(call, reply, |a| self.0.script_state(&a.script))
    }
    fn join(&self, call: Call<wire::join::Request>, reply: R<()>) {
        let by = call.deadline_instant();
        answer_sync(call, reply, |a| match by {
            Some(by) => self.0.join_by(a.request, by),
            None => self.0.join(a.request),
        })
    }
    fn resume(&self, call: Call<wire::resume::Request>, reply: R<()>) {
        let by = call.deadline_instant();
        answer_sync(call, reply, |a| match by {
            Some(by) => self.0.resume_by(a.chunk, by),
            None => self.0.resume(a.chunk),
        })
    }
    fn run(&self, call: Call<wire::run::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.0.run(a.request))
    }
    fn stop(&self, call: Call<wire::stop::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.0.stop(&a.experiment, a.generation))
    }
    fn activate_script(&self, call: Call<wire::activate_script::Request>, reply: R<()>) {
        // (Takes ownership and starts a thread: quick, so no deadline of
        // its own.)
        answer_sync(call, reply, |a| self.0.activate_script(&a.name))
    }
    fn deactivate_script(&self, call: Call<wire::deactivate_script::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.0.deactivate_script(&a.name))
    }
    fn deactivate_all(&self, call: Call<wire::deactivate_all::Request>, reply: R<()>) {
        answer_sync(call, reply, |_| self.0.deactivate_all())
    }
    fn measure(&self, call: Call<wire::measure::Request>, reply: R<MeasureResult>) {
        answer_sync(call, reply, |a| self.0.measure(a.request))
    }
}
