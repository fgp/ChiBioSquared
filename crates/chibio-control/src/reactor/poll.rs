//! The adapters thread's HAL poll (docs/datasink.md 3, review M1): `hal_info` and the
//! device's `info` every `poll_interval`, as split calls that the thread
//! never waits for. It starts them, goes on with its loop (lease renewals,
//! applies, its data sink), and collects the replies when the HAL
//! connection becomes readable or the deadline passes.

use std::os::fd::RawFd;
use std::sync::Arc;
use std::time::Duration;

use chibio_api::hal::{Controller, HalError, HalInfo, HalResult, Reactor, ReactorInfo};
use chibio_api::ids::DeviceId;
use chibio_cq::service::{CqCallError, decode_reply};
use chibio_cq::services::hal::{self as wire, HalClient};
use chibio_cq::{MonoNs, SplitCall, codec};

/// How long a poll's replies may take; past it the poll counts as failed.
pub const HAL_POLL_DEADLINE: Duration = Duration::from_secs(3);

/// One poll's results: `hal_info()` and `info()`.
pub type PollResult = (HalResult<HalInfo>, HalResult<ReactorInfo>);

/// A HAL poll of one device, made on the adapters thread and used only
/// there.
pub trait HalPoll {
    /// Starts a poll (both calls). Only once the last poll's results
    /// were given.
    fn start(&mut self);
    /// The results once both calls are done (`None`: still out). Each
    /// poll's results are given once.
    fn poll(&mut self) -> Option<PollResult>;
    /// The connection whose readability means a reply may be there
    /// (`None`: nothing to wait for; poll again at the deadline).
    fn fd(&self) -> Option<RawFd>;
}

/// Makes the poll on the adapters thread (a split call lives on its
/// thread's connection).
pub type HalPollFactory = Arc<dyn Fn() -> Box<dyn HalPoll> + Send + Sync>;

/// The blocking poll of an in-process HAL (tests, the simulation): both
/// calls at `start`, results at once.
pub struct SyncHalPoll {
    hal: Arc<dyn Controller>,
    reactor: Arc<dyn Reactor>,
    done: Option<PollResult>,
}

impl SyncHalPoll {
    /// The factory for `hal`'s device `device`.
    pub fn factory(hal: Arc<dyn Controller>, device: DeviceId) -> HalPollFactory {
        Arc::new(move || {
            let reactor = hal.reactor(&device);
            Box::new(SyncHalPoll { hal: hal.clone(), reactor, done: None }) as Box<dyn HalPoll>
        })
    }
}

impl HalPoll for SyncHalPoll {
    fn start(&mut self) {
        let info = self.reactor.info();
        let hal_info = self.hal.hal_info();
        self.done = Some((hal_info, info));
    }

    fn poll(&mut self) -> Option<PollResult> {
        self.done.take()
    }

    fn fd(&self) -> Option<RawFd> {
        None
    }
}

/// The poll over the command queue (the reactor process): two split calls
/// on the adapters thread's HAL connection. Dropping it abandons the calls
/// still out (a poll given up: the client forgets them, their late
/// replies are discarded).
pub struct CqHalPoll {
    client: HalClient,
    device: DeviceId,
    hal_info: Option<Out<HalInfo>>,
    info: Option<Out<ReactorInfo>>,
}

enum Out<T> {
    Waiting(SplitCall),
    Done(HalResult<T>),
}

impl CqHalPoll {
    /// The factory for `client`'s device `device`.
    pub fn factory(client: HalClient, device: DeviceId) -> HalPollFactory {
        Arc::new(move || Box::new(CqHalPoll { client: client.clone(), device: device.clone(), hal_info: None, info: None }) as Box<dyn HalPoll>)
    }

    fn start_one<Req: serde::Serialize, T: serde::de::DeserializeOwned>(&self, id: u16, req: &Req) -> Out<T> {
        let body = match codec::encode(req) {
            Ok(b) => b,
            Err(e) => return Out::Done(Err(HalError::Internal { message: format!("encoding a poll: {e}") })),
        };
        match self.client.client().cq().start(id, &body, MonoNs::after(HAL_POLL_DEADLINE)) {
            Ok(n) => Out::Waiting(n),
            Err(e) => Out::Done(decode_reply::<T, HalError>("poll", Err(e)).map_err(CqCallError::into_domain)),
        }
    }

    fn collect<T: serde::de::DeserializeOwned>(&self, out: &mut Option<Out<T>>, method: &'static str) {
        if let Some(Out::Waiting(id)) = out {
            if let Some(r) = self.client.client().cq().try_reply(id) {
                *out = Some(Out::Done(decode_reply::<T, HalError>(method, r).map_err(CqCallError::into_domain)));
            }
        }
    }
}

impl HalPoll for CqHalPoll {
    fn start(&mut self) {
        self.hal_info = Some(self.start_one(wire::hal_info::ID, &wire::hal_info::Request {}));
        self.info = Some(self.start_one(wire::info::ID, &wire::info::Request { device: self.device.clone() }));
    }

    fn poll(&mut self) -> Option<PollResult> {
        let (mut a, mut b) = (self.hal_info.take(), self.info.take());
        self.collect(&mut a, "hal_info");
        self.collect(&mut b, "info");
        match (a, b) {
            (Some(Out::Done(x)), Some(Out::Done(y))) => Some((x, y)),
            (a, b) => {
                self.hal_info = a;
                self.info = b;
                None
            }
        }
    }

    fn fd(&self) -> Option<RawFd> {
        self.client.client().cq().conn_fd()
    }
}
