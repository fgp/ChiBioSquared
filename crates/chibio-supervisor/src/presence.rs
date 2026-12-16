//! The presence notices (proposal 7): at every start, restart and end of a
//! reactor process the supervisor tells the manager, one-way
//! (`reactor_presence` on `manager.sock`), from one thread
//! (`sup-presence`) on one connection, so they arrive in order. A send
//! that fails (no manager, a full buffer) is tried again about once a
//! second until it goes through. Only the newest state per device matters,
//! so pending notices are coalesced: a device keeps its place in the queue
//! and its newest state. Nothing waits on the manager: [`Presence::notify`]
//! only queues.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use chibio_api::control::{Presence as State, PresenceNotice};
use chibio_api::ids::DeviceId;
use chibio_cq::services::manager;

/// Time between attempts while a send fails.
pub const RETRY: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Pending {
    order: VecDeque<DeviceId>,
    state: HashMap<DeviceId, State>,
}

/// The queue of notices and its sender. See the module docs.
pub struct Presence {
    pending: Mutex<Pending>,
    cv: Condvar,
    stopping: AtomicBool,
    client: manager::Client,
}

impl Presence {
    /// Notices for the manager listening at `socket` (`manager.sock`).
    pub fn new(socket: impl Into<PathBuf>) -> Presence {
        Presence {
            pending: Mutex::new(Pending::default()),
            cv: Condvar::new(),
            stopping: AtomicBool::new(false),
            client: manager::Client::new(socket, "supervisor"),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues `device`'s newest presence. Never blocks on the manager.
    pub fn notify(&self, device: &DeviceId, presence: State) {
        let mut p = self.lock();
        if p.state.insert(device.clone(), presence).is_none() {
            p.order.push_back(device.clone());
        }
        self.cv.notify_all();
    }

    /// Devices with a notice not sent yet.
    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.lock().order.len()
    }

    /// Ends [`run`](Presence::run) (what is pending is dropped).
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    /// The `sup-presence` thread: sends the queue's front, in order, until
    /// [`stop`](Presence::stop).
    pub fn run(&self) {
        let mut failing = false;
        loop {
            let (device, presence) = {
                let mut p = self.lock();
                loop {
                    if self.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(d) = p.order.front() {
                        let s = p.state[d];
                        break (d.clone(), s);
                    }
                    chibio_cq::rt::before_block();
                    p = self.cv.wait(p).unwrap_or_else(|e| e.into_inner());
                }
            };
            let notice = PresenceNotice { device: device.clone(), presence };
            match self.client.reactor_presence(notice) {
                Ok(()) => {
                    if failing {
                        tracing::info!("presence notices reach the manager again");
                        failing = false;
                    }
                    tracing::debug!(%device, ?presence, "presence notice sent");
                    let mut p = self.lock();
                    // A newer state that came meanwhile stays queued.
                    if p.state.get(&device) == Some(&presence) {
                        p.state.remove(&device);
                        p.order.pop_front();
                    }
                }
                Err(e) => {
                    if !failing {
                        tracing::debug!("presence notice not sent ({e}); retrying every {RETRY:?}");
                        failing = true;
                    }
                    let p = self.lock();
                    if self.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    chibio_cq::rt::before_block();
                    let _ = self.cv.wait_timeout(p, RETRY);
                    // (a notify wakes it early; the next attempt is then
                    // at most one message later: harmless)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    use chibio_api::control::{ControlError, PingInfo};
    use chibio_cq::service::{Call, Reply};
    use chibio_cq::services::manager::{self as wire, Ops};

    /// A fake manager listener: records the notices.
    #[derive(Default)]
    struct FakeManager {
        got: Mutex<Vec<(DeviceId, State, Instant)>>,
    }

    impl Ops for FakeManager {
        fn reactor_presence(&self, call: Call<wire::reactor_presence::Request>) {
            let n = call.args.notice;
            self.got.lock().unwrap().push((n.device, n.presence, Instant::now()));
        }
        fn ping(&self, _call: Call<wire::ping::Request>, reply: Reply<PingInfo, ControlError>) {
            reply.ok(PingInfo { device_id: None, pid: std::process::id(), version: String::new(), uptime_s: 0.0 });
        }
    }

    fn serve(path: &std::path::Path) -> (Arc<FakeManager>, chibio_cq::Server) {
        let m = Arc::new(FakeManager::default());
        let server = wire::serve(wire::server_builder().listener(path), m.clone()).unwrap();
        (m, server)
    }

    fn dev(n: u32) -> DeviceId {
        DeviceId::new(format!("M{n}-test000{n}")).unwrap()
    }

    fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
        let t0 = Instant::now();
        while !f() {
            assert!(t0.elapsed() < timeout, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn got(m: &FakeManager) -> Vec<(DeviceId, State)> {
        m.got.lock().unwrap().iter().map(|(d, s, _)| (d.clone(), *s)).collect()
    }

    #[test]
    fn notices_arrive_in_order_one_each() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("manager.sock");
        let (m, server) = serve(&path);
        let p = Arc::new(Presence::new(&path));
        let t = { let p = p.clone(); std::thread::spawn(move || p.run()) };
        let seq = [(dev(0), State::Present), (dev(1), State::Present), (dev(0), State::Gone), (dev(0), State::Present), (dev(1), State::Gone)];
        for (d, s) in &seq {
            p.notify(d, *s);
            // One at a time: each start, restart and end is its own notice.
            wait_for("notice delivered", Duration::from_secs(5), || p.pending() == 0);
        }
        wait_for("all received", Duration::from_secs(5), || got(&m).len() == seq.len());
        assert_eq!(got(&m), seq);
        p.stop();
        t.join().unwrap();
        server.shutdown();
    }

    /// With no listener nothing blocks and notices are coalesced; once the
    /// listener appears the newest state of each device arrives within
    /// about a second, in the order the devices were first queued.
    #[test]
    fn an_absent_manager_blocks_nothing_and_gets_the_newest_state() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("manager.sock");
        let p = Arc::new(Presence::new(&path));
        let t = { let p = p.clone(); std::thread::spawn(move || p.run()) };
        let t0 = Instant::now();
        for i in 0..50 {
            p.notify(&dev(1), if i % 2 == 0 { State::Present } else { State::Gone });
            p.notify(&dev(2), State::Present);
        }
        p.notify(&dev(2), State::Gone);
        assert!(t0.elapsed() < Duration::from_millis(100), "notify never waits");
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(p.pending(), 2, "coalesced to one per device");
        let (m, server) = serve(&path);
        let up = Instant::now();
        wait_for("delivered after the listener appeared", Duration::from_secs(3), || got(&m).len() == 2);
        let first = m.got.lock().unwrap()[0].2;
        assert!(first.duration_since(up) < Duration::from_millis(1500), "within about a second: {:?}", first.duration_since(up));
        assert_eq!(got(&m), [(dev(1), State::Gone), (dev(2), State::Gone)]);
        p.stop();
        t.join().unwrap();
        server.shutdown();
    }
}
