//! The HAL's command-queue methods ([`chibio_cq::services::hal::Ops`]) over
//! [`HalCore`]: `Inline` methods answer on the dispatcher; `Deferred` ones
//! start the core's completion form and are answered by whoever finishes
//! the operation (an executor, `hal-maint`, the event hub), so a slow
//! reactor never holds up the dispatcher (hal.md 9.2).
//!
//! * **Deadlines.** A `read` or `mutate` request already past its deadline
//!   is refused `expired`; one that passes it while queued doesn't run
//!   (the core's `Deadline`, checked when the job starts). `safety` and
//!   `always` requests have none.
//! * **Sequence numbers** (hal.md 2.10): the core checks `seq` when the
//!   output job starts; a request older than one applied on its lease is
//!   refused `stale` without being applied. Switch-offs never are.
//! * **Texts** in errors are cut to `MAX_EVENT_TEXT` before they are sent.

use std::sync::Arc;

use chibio_api::backend::Backend;
use chibio_api::hal::{Controller, HalAdmin, HalError, HalResult};
use chibio_cq::RefuseReason;
use chibio_cq::server::MethodKind;
use chibio_cq::service::{Call, Reply};
use chibio_cq::services::hal::*;
use chibio_cq::services::prelude::*;
use chibio_hal_core::{Deadline, Done, HalCore, SeqDone, Stale};
use serde::Serialize;

/// The HAL core on the command queue.
pub struct HalServer<B: Backend> {
    core: Arc<HalCore<B>>,
}

impl<B: Backend> HalServer<B> {
    pub fn new(core: Arc<HalCore<B>>) -> Self {
        HalServer { core }
    }
}

type R<T> = Reply<T, HalError>;

fn send<T: Serialize>(reply: R<T>, r: HalResult<T>) {
    reply.send(r.map_err(HalError::cut_texts));
}

/// A [`Done`] that answers `reply`.
fn done<T: Serialize + Send + 'static>(reply: R<T>) -> Done<T> {
    Box::new(move |r| send(reply, r))
}

/// A [`SeqDone`] that answers `reply`, or refuses it `stale`.
fn seq_done(reply: R<()>) -> SeqDone<()> {
    Box::new(move |r| match r {
        Ok(r) => send(reply, r),
        Err(Stale) => reply.refuse_with(RefuseReason::Stale, "a newer request on the lease was applied"),
    })
}

/// The deadline the core checks: a `read` or `mutate` request's, on the
/// core's clock (the time left now, from the core's now); `None` (`Ok`)
/// for `safety` and `always`. `Err` (the reply back) if it has already
/// passed: refused `expired`.
fn deadline<B: Backend, A, T: Serialize>(core: &HalCore<B>, call: &Call<A>, reply: R<T>) -> Result<(Deadline, R<T>), ()> {
    match call.kind {
        MethodKind::Always | MethodKind::Safety => Ok((None, reply)),
        MethodKind::Read | MethodKind::Mutate => {
            if call.is_expired() {
                reply.refuse(RefuseReason::Expired);
                Err(())
            } else {
                Ok((call.deadline.map(|d| core.deadline_in(d.remaining())), reply))
            }
        }
    }
}

impl<B: Backend> Ops for HalServer<B> {
    fn devices(&self, _call: Call<devices::Request>, reply: R<Vec<DeviceSummary>>) {
        send(reply, self.core.devices());
    }
    fn scan(&self, call: Call<scan::Request>, reply: R<Vec<DeviceSummary>>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        self.core.scan_then(d, done(reply));
    }
    fn health(&self, _call: Call<health::Request>, reply: R<HalHealth>) {
        send(reply, self.core.health());
    }
    fn hal_info(&self, _call: Call<hal_info::Request>, reply: R<HalInfo>) {
        send(reply, self.core.hal_info());
    }
    fn info(&self, call: Call<info::Request>, reply: R<ReactorInfo>) {
        send(reply, self.core.handle(&call.args.device).info_now());
    }
    fn acquire(&self, call: Call<acquire::Request>, reply: R<LeaseGrant>) {
        let a = call.args;
        send(reply, self.core.handle(&a.device).acquire_now(&a.holder, &a.resources, a.duration));
    }
    fn renew(&self, call: Call<renew::Request>, reply: R<LeaseGrant>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        let a = call.args;
        self.core.handle(&a.device).renew_then(a.lease, a.duration, d, done(reply));
    }
    fn release(&self, call: Call<release::Request>, reply: R<()>) {
        let a = call.args;
        self.core.handle(&a.device).release_then(a.lease, done(reply));
    }
    fn set_outputs(&self, call: Call<set_outputs::Request>, reply: R<()>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        let a = call.args;
        self.core.handle(&a.device).set_outputs_then(a.lease, a.levels, a.ttl, a.seq, d, seq_done(reply));
    }
    fn run_pump(&self, call: Call<run_pump::Request>, reply: R<()>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        let a = call.args;
        self.core.handle(&a.device).run_pump_then(
            a.lease,
            a.pump,
            a.direction,
            a.duration,
            a.tag,
            a.seq,
            d,
            seq_done(reply),
        );
    }
    fn pulse(&self, call: Call<pulse::Request>, reply: R<()>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        let a = call.args;
        self.core.handle(&a.device).pulse_then(a.lease, a.output, a.level, a.duration, a.tag, a.seq, d, seq_done(reply));
    }
    fn wait_events(&self, call: Call<wait_events::Request>, reply: R<ActionEvents>) {
        // Answered by a completion or at `max_wait` (hal-safety); the
        // client's deadline is `max_wait` plus a margin.
        let a = call.args;
        self.core.handle(&a.device).wait_events_then(a.after_seq, a.max_wait, done(reply));
    }
    fn stop_pumps(&self, call: Call<stop_pumps::Request>, reply: R<()>) {
        let a = call.args;
        self.core.handle(&a.device).stop_pumps_then(a.lease, a.seq, seq_done(reply));
    }
    fn read_temperatures(&self, call: Call<read_temperatures::Request>, reply: R<Temperatures>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        self.core.handle(&call.args.device).read_temperatures_then(d, done(reply));
    }
    fn measure_spectrum(&self, call: Call<measure_spectrum::Request>, reply: R<Spectrum>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        let a = call.args;
        self.core.handle(&a.device).measure_spectrum_then(a.request, d, done(reply));
    }
    fn force_release(&self, call: Call<force_release::Request>, reply: R<u32>) {
        let a = call.args;
        self.core.force_release_then(&a.device, a.holder_prefix.as_deref(), done(reply));
    }
    fn all_off(&self, call: Call<all_off::Request>, reply: R<()>) {
        self.core.all_off_then(&call.args.device, done(reply));
    }
    fn all_off_everywhere(&self, _call: Call<all_off_everywhere::Request>, reply: R<()>) {
        self.core.all_off_everywhere_then(done(reply));
    }
    fn reset_fault(&self, call: Call<reset_fault::Request>, reply: R<ReactorInfo>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        self.core.reset_fault_then(&call.args.device, d, done(reply));
    }
    fn reset_heater_lock(&self, call: Call<reset_heater_lock::Request>, reply: R<()>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        self.core.reset_heater_lock_then(&call.args.device, d, done(reply));
    }
    fn reprobe_slot(&self, call: Call<reprobe_slot::Request>, reply: R<SlotStatus>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        self.core.reprobe_slot_then(call.args.slot, d, done(reply));
    }
    fn sim_set_od(&self, call: Call<sim_set_od::Request>, reply: R<()>) {
        send(reply, self.core.sim_set_od(&call.args.device, call.args.od));
    }
    fn fault_inject(&self, call: Call<fault_inject::Request>, reply: R<FaultId>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        self.core.fault_inject_then(call.args.spec, d, done(reply));
    }
    fn fault_clear(&self, call: Call<fault_clear::Request>, reply: R<u32>) {
        let Ok((d, reply)) = deadline(&self.core, &call, reply) else { return };
        self.core.fault_clear_then(call.args.id, d, done(reply));
    }
    fn fault_list(&self, _call: Call<fault_list::Request>, reply: R<Vec<ActiveFault>>) {
        send(reply, self.core.fault_list());
    }
    fn sim_snapshot(&self, call: Call<sim_snapshot::Request>, reply: R<SimSnapshot>) {
        send(reply, self.core.sim_snapshot(&call.args.device));
    }
}
