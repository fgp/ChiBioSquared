//! The adapters' HAL calls as split calls (docs/datasink.md 3): the
//! adapters thread starts a call and goes on; the reply comes back later,
//! when the HAL connection is readable or the call's deadline passed (a
//! timed action's start: when the HAL answers, however late).
//!
//! [`HalOps`] is the interface the step uses; [`SyncHalOps`] makes each
//! call at once over a blocking [`Reactor`] (tests, an in-process HAL), so
//! a step there behaves as with blocking calls. The reactor process uses
//! [`CqHalOps`], the split calls of `chibio-cq` on the adapters thread's
//! HAL connection (the connection its HAL poll uses too).

use std::collections::{HashMap, VecDeque};
use std::os::fd::RawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::hal::{ActionTag, DEFAULT_START_DEADLINE, HalError, HalResult, LeaseGrant, OutputLevel, Reactor};
use chibio_api::ids::{DeviceId, Direction, LeaseId, Output, PumpId, Resource};
use chibio_cq::service::{CqCallError, decode_reply};
use chibio_cq::services::hal::{self as wire, HalClient};
use chibio_cq::{MonoNs, SplitCall, codec};

/// A HAL call of the adapters.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Acquire { holder: String, resources: Vec<Resource>, duration: Duration },
    Renew { lease: LeaseId, duration: Duration },
    Release { lease: LeaseId },
    SetOutputs { lease: LeaseId, levels: Vec<OutputLevel>, ttl: Option<Duration> },
    /// `deadline`: the time left until the start's absolute deadline (a
    /// script's timed action, `ACTION_START_DEADLINE`; the call goes out
    /// at once: the same instant), as the HAL request's deadline instead
    /// of the method's default. The HAL refuses the start once it has
    /// passed (`Timeout`: not started); the call itself waits for the
    /// HAL's answer, however late, or the connection's end: the deadline
    /// is the HAL's alone, so a late answer is never taken for "not
    /// started". `None`: the method's default deadline, as any call.
    RunPump { lease: LeaseId, pump: PumpId, direction: Direction, duration: Duration, tag: Option<ActionTag>, deadline: Option<Duration> },
    Pulse { lease: LeaseId, output: Output, level: f64, duration: Duration, tag: Option<ActionTag>, deadline: Option<Duration> },
}

/// What a call returned: a grant (`acquire`, `renew`) or nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum Done {
    Grant(LeaseGrant),
    Unit,
}

/// Makes the adapters' [`HalOps`] (the reactor's configuration).
pub type HalOpsFactory = Arc<dyn Fn() -> Box<dyn HalOps> + Send + Sync>;

/// The HAL calls of the adapters thread, without waiting. Used on one
/// thread (a split call's reply comes back on the connection of the thread
/// that started it).
pub trait HalOps: Send {
    /// Starts `op`; returns its ticket. Never waits for the HAL (a new
    /// connection is the exception: at most the connect timeout). A call
    /// that could not be sent completes at once, with its error.
    fn start(&mut self, op: Op) -> u64;
    /// The calls that completed since the last call, each once: with the
    /// HAL's answer, or `Timeout` once the deadline passed without one (not
    /// for a timed action's start with its own deadline: see [`Op::RunPump`]).
    fn collect(&mut self) -> Vec<(u64, HalResult<Done>)>;
    /// The connection whose readability means a reply may be there
    /// (`None`: nothing to wait for).
    fn fd(&self) -> Option<RawFd>;
    /// Whether replies come later, on the thread that started the call
    /// (split calls): then only the adapters thread may use these ops.
    fn is_split(&self) -> bool;
    /// Drops the HAL connection, as a lost one (the HAL was found hung,
    /// docs/design.md 6.5): every call still out ends with `Unavailable`
    /// (outcome unknown) at the next [`collect`](Self::collect), a late
    /// reply on the old connection is never seen, and the next call
    /// connects anew. Nothing to do without a connection (blocking calls).
    fn drop_connection(&mut self, _why: &str) {}
}

/// [`HalOps`] over a blocking [`Reactor`]: each call is made in
/// [`start`](HalOps::start); its result is ready at once.
pub struct SyncHalOps {
    reactor: Arc<dyn Reactor>,
    next: u64,
    done: VecDeque<(u64, HalResult<Done>)>,
}

impl SyncHalOps {
    pub fn new(reactor: Arc<dyn Reactor>) -> SyncHalOps {
        SyncHalOps { reactor, next: 0, done: VecDeque::new() }
    }
}

/// Makes `op` on `r` (blocking). A timed action's start goes to the HAL
/// with its deadline (its own, else [`DEFAULT_START_DEADLINE`], the
/// request's default): the HAL refuses it if late.
pub fn call_blocking(r: &dyn Reactor, op: Op) -> HalResult<Done> {
    let unit = |x: HalResult<()>| x.map(|()| Done::Unit);
    let by = |d: Option<Duration>| d.unwrap_or(DEFAULT_START_DEADLINE);
    match op {
        Op::Acquire { holder, resources, duration } => r.acquire(&holder, &resources, duration).map(Done::Grant),
        Op::Renew { lease, duration } => r.renew(lease, duration).map(Done::Grant),
        Op::Release { lease } => unit(r.release(lease)),
        Op::SetOutputs { lease, levels, ttl } => unit(r.set_outputs(lease, &levels, ttl)),
        Op::RunPump { lease, pump, direction, duration, tag, deadline } => {
            unit(r.run_pump(lease, pump, direction, duration, tag, by(deadline)))
        }
        Op::Pulse { lease, output, level, duration, tag, deadline } => {
            unit(r.pulse(lease, output, level, duration, tag, by(deadline)))
        }
    }
}

impl HalOps for SyncHalOps {
    fn start(&mut self, op: Op) -> u64 {
        self.next += 1;
        let r = call_blocking(&*self.reactor, op);
        self.done.push_back((self.next, r));
        self.next
    }

    fn collect(&mut self) -> Vec<(u64, HalResult<Done>)> {
        self.done.drain(..).collect()
    }

    fn fd(&self) -> Option<RawFd> {
        None
    }

    fn is_split(&self) -> bool {
        false
    }
}

/// After a call could not be sent (no connection to the HAL), the calls
/// of this long fail at once with the same error rather than each trying
/// to connect again (at most [`CONNECT_TIMEOUT`](chibio_cq::client::CONNECT_TIMEOUT)
/// each): the step stays short while the HAL is being replaced. They are
/// retried as any call with an unknown outcome.
const REFUSE_AFTER_SEND_FAILURE: Duration = Duration::from_secs(1);

/// [`HalOps`] over the command queue: split calls on the calling thread's
/// HAL connection, with the deadlines and per-lease sequence numbers of
/// the blocking client (`client`'s, shared with its clones). Used on the
/// adapters thread only.
pub struct CqHalOps {
    client: HalClient,
    device: DeviceId,
    next: u64,
    out: HashMap<u64, Out>,
    done: Vec<(u64, HalResult<Done>)>,
    refuse: Option<(Instant, HalError)>,
}

struct Out {
    /// Dropped with the ops: the client forgets the call.
    call: SplitCall,
    method: &'static str,
    grant: bool,
    /// A `release`: a confirmed one ends the lease's numbering.
    release: Option<LeaseId>,
}

impl CqHalOps {
    /// The factory for `client`'s device `device`.
    pub fn factory(client: HalClient, device: DeviceId) -> HalOpsFactory {
        Arc::new(move || {
            Box::new(CqHalOps {
                client: client.clone(),
                device: device.clone(),
                next: 0,
                out: HashMap::new(),
                done: Vec::new(),
                refuse: None,
            }) as Box<dyn HalOps>
        })
    }

    /// Sends `req` of method `id`/`method` with the deadline the blocking
    /// call would have (`deadline`, from the method's group and the
    /// client's overrides) or a timed action's own. `awaiting`: no
    /// timeout of our own, the call ends with the HAL's answer or the
    /// connection's end ([`Op::RunPump`]).
    fn send<Req: serde::Serialize>(
        &mut self,
        id: u16,
        method: &'static str,
        req: &Req,
        deadline: Duration,
        awaiting: bool,
    ) -> Result<SplitCall, HalError> {
        if let Some((until, e)) = &self.refuse {
            if Instant::now() < *until {
                return Err(e.clone());
            }
            self.refuse = None;
        }
        let body = codec::encode(req).map_err(|e| HalError::Internal { message: format!("{method}: codec: {e}") })?;
        let cq = self.client.client().cq();
        let sent = if awaiting {
            cq.start_awaiting(id, &body, MonoNs::after(deadline))
        } else {
            cq.start(id, &body, MonoNs::after(deadline))
        };
        match sent {
            Ok(n) => Ok(n),
            Err(e) => {
                let e = decode_reply::<(), HalError>(method, Err(e)).map_err(CqCallError::into_domain).unwrap_err();
                self.refuse = Some((Instant::now() + REFUSE_AFTER_SEND_FAILURE, e.clone()));
                Err(e)
            }
        }
    }
}

/// `wire::<m>`'s request deadline as the blocking client computes it.
macro_rules! deadline {
    ($c:expr, $m:ident, $req:expr) => {
        wire::$m::deadline($req, $c.client().options().resolve(wire::$m::NAME, None))
    };
}

impl HalOps for CqHalOps {
    fn start(&mut self, op: Op) -> u64 {
        self.next += 1;
        let ticket = self.next;
        let dev = self.device.clone();
        let seq = |c: &HalClient, l: LeaseId| c.client().seq_counters().next(l.0);
        let (sent, method, grant, release) = match op {
            Op::Acquire { holder, resources, duration } => {
                let r = wire::acquire::Request { device: dev, holder, resources, duration };
                let d = deadline!(self.client, acquire, &r);
                (self.send(wire::acquire::ID, wire::acquire::NAME, &r, d, false), wire::acquire::NAME, true, None)
            }
            Op::Renew { lease, duration } => {
                let r = wire::renew::Request { device: dev, lease, duration };
                let d = deadline!(self.client, renew, &r);
                (self.send(wire::renew::ID, wire::renew::NAME, &r, d, false), wire::renew::NAME, true, None)
            }
            Op::Release { lease } => {
                let r = wire::release::Request { device: dev, lease };
                let d = deadline!(self.client, release, &r);
                (self.send(wire::release::ID, wire::release::NAME, &r, d, false), wire::release::NAME, false, Some(lease))
            }
            Op::SetOutputs { lease, levels, ttl } => {
                let r = wire::set_outputs::Request { device: dev, lease, levels, ttl, seq: seq(&self.client, lease) };
                let d = deadline!(self.client, set_outputs, &r);
                (self.send(wire::set_outputs::ID, wire::set_outputs::NAME, &r, d, false), wire::set_outputs::NAME, false, None)
            }
            Op::RunPump { lease, pump, direction, duration, tag, deadline } => {
                let r = wire::run_pump::Request { device: dev, lease, pump, direction, duration, tag, seq: seq(&self.client, lease) };
                let d = deadline.unwrap_or_else(|| deadline!(self.client, run_pump, &r));
                let sent = self.send(wire::run_pump::ID, wire::run_pump::NAME, &r, d, deadline.is_some());
                (sent, wire::run_pump::NAME, false, None)
            }
            Op::Pulse { lease, output, level, duration, tag, deadline } => {
                let r = wire::pulse::Request { device: dev, lease, output, level, duration, tag, seq: seq(&self.client, lease) };
                let d = deadline.unwrap_or_else(|| deadline!(self.client, pulse, &r));
                let sent = self.send(wire::pulse::ID, wire::pulse::NAME, &r, d, deadline.is_some());
                (sent, wire::pulse::NAME, false, None)
            }
        };
        match sent {
            Ok(call) => {
                self.out.insert(ticket, Out { call, method, grant, release });
            }
            Err(e) => self.done.push((ticket, Err(e))),
        }
        ticket
    }

    fn collect(&mut self) -> Vec<(u64, HalResult<Done>)> {
        let cq = self.client.client().cq();
        let mut finished = Vec::new();
        for (ticket, o) in &self.out {
            if let Some(r) = cq.try_reply(&o.call) {
                let r = if o.grant {
                    decode_reply::<LeaseGrant, HalError>(o.method, r).map(Done::Grant)
                } else {
                    decode_reply::<(), HalError>(o.method, r).map(|()| Done::Unit)
                };
                let r = r.map_err(CqCallError::into_domain);
                // As the blocking client: only a confirmed release ends
                // the numbering (after a timeout the lease may live on).
                if let (Some(l), Ok(_)) = (o.release, &r) {
                    self.client.client().seq_counters().forget(l.0);
                }
                finished.push((*ticket, r));
            }
        }
        for (t, _) in &finished {
            self.out.remove(t);
        }
        let mut all = std::mem::take(&mut self.done);
        all.append(&mut finished);
        all
    }

    fn fd(&self) -> Option<RawFd> {
        self.client.client().cq().conn_fd()
    }

    fn is_split(&self) -> bool {
        true
    }

    fn drop_connection(&mut self, why: &str) {
        // The thread's connection, shared with its HAL poll (whose calls
        // are not out when the adapters drop it: right after a failed
        // poll).
        self.client.client().cq().drop_connection(why);
    }
}
