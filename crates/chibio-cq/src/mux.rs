//! [`CqMux`]: one connection with many calls in flight, on tokio (feature
//! `tokio`). For the RPC service, the one client that multiplexes
//! (design.md 3.2).

use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::unix::AsyncFd;
use tokio::sync::oneshot;

use crate::client::{self, ClientOptions, CqError, GRACE, NotDelivered};
use crate::mono::MonoNs;
use crate::sock;
use crate::wire::{self, MAX_MESSAGE, MAX_REQUEST_BODY, Message, MsgKind};

type Waiter = oneshot::Sender<Result<Vec<u8>, CqError>>;

struct Waiters {
    map: HashMap<u64, Waiter>,
    /// Set once the connection ended; no new waiter is registered after.
    closed: Option<String>,
}

struct Inner {
    fd: AsyncFd<OwnedFd>,
    waiters: Mutex<Waiters>,
    next_id: AtomicU64,
    instance_id: AtomicU64,
}

impl Inner {
    fn close(&self, why: &str) {
        let mut w = self.waiters.lock().unwrap();
        if w.closed.is_none() {
            w.closed = Some(why.to_owned());
        }
        for (_, tx) in w.map.drain() {
            let _ = tx.send(Err(CqError::Unavailable(why.to_owned())));
        }
    }
}

/// A multiplexed connection: many calls in flight on one socket, each
/// answered through its own waiter (request id → oneshot). A reader task
/// on the current tokio runtime completes the waiters.
///
/// It doesn't reconnect: once [`CqMux::is_closed`], make a new one. Every
/// call outstanding when the connection ends fails with `Unavailable`
/// (outcome unknown). Use [`sock::STREAM_BUFFER`] as the send buffer.
pub struct CqMux {
    inner: Arc<Inner>,
    reader: tokio::task::JoinHandle<()>,
}

impl CqMux {
    /// Connects to `path` (the connect runs on the blocking pool) and
    /// starts the reader task. Must be called inside a tokio runtime.
    pub async fn connect(path: &Path, opts: &ClientOptions) -> Result<CqMux, CqError> {
        let (p, o) = (path.to_owned(), opts.clone());
        let fd = tokio::task::spawn_blocking(move || client::open(&p, &o, o.connect_timeout))
            .await
            .map_err(|e| CqError::Unavailable(e.to_string()))??;
        // SAFETY: the OwnedFd stays open and unchanged for the AsyncFd's life.
        let fd = unsafe { AsyncFd::register(fd) }.map_err(|e| CqError::Unavailable(e.to_string()))?;
        let inner = Arc::new(Inner {
            fd,
            waiters: Mutex::new(Waiters { map: HashMap::new(), closed: None }),
            next_id: AtomicU64::new(1),
            instance_id: AtomicU64::new(0),
        });
        let reader = tokio::spawn(read_loop(inner.clone()));
        Ok(CqMux { inner, reader })
    }

    /// Whether the connection has ended.
    pub fn is_closed(&self) -> bool {
        self.inner.waiters.lock().unwrap().closed.is_some()
    }

    /// The server's instance id, once its hello answer arrived.
    pub fn instance_id(&self) -> Option<u64> {
        Some(self.inner.instance_id.load(Ordering::Relaxed)).filter(|&i| i != 0)
    }

    /// Calls `command` with `body`; waits until `deadline` plus
    /// [`GRACE`]. Errors as for [`client::CqClient::call`].
    pub async fn call(&self, command: u16, body: &[u8], deadline: MonoNs) -> Result<Vec<u8>, CqError> {
        if body.len() > MAX_REQUEST_BODY {
            return Err(CqError::NotDelivered(NotDelivered::TooLarge));
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut w = self.inner.waiters.lock().unwrap();
            if let Some(why) = &w.closed {
                return Err(CqError::Unavailable(why.clone()));
            }
            w.map.insert(id, tx);
        }
        let h = client::request_header(MsgKind::Request, command, id, deadline.as_nanos());
        match sock::send(self.inner.fd.get_ref().as_fd(), &wire::encode_request(&h, body)) {
            Ok(()) => {}
            // The reader is about to see the end of the connection, and
            // fails this waiter with the reason (e.g. a refused hello).
            Err(sock::SendError::PeerGone) => {}
            Err(e) => {
                self.inner.waiters.lock().unwrap().map.remove(&id);
                return Err(client::not_delivered(e));
            }
        }
        match tokio::time::timeout(deadline.saturating_add(GRACE).remaining(), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(CqError::Unavailable("connection closed".into())),
            Err(_) => {
                self.inner.waiters.lock().unwrap().map.remove(&id);
                Err(CqError::Timeout)
            }
        }
    }

    /// Sends a one-way message (`NotDelivered(Busy)` on a full buffer).
    pub fn send_oneway(&self, command: u16, body: &[u8]) -> Result<(), CqError> {
        if body.len() > MAX_REQUEST_BODY {
            return Err(CqError::NotDelivered(NotDelivered::TooLarge));
        }
        let h = client::request_header(MsgKind::OneWay, command, 0, 0);
        sock::send(self.inner.fd.get_ref().as_fd(), &wire::encode_request(&h, body)).map_err(client::not_delivered)
    }
}

impl Drop for CqMux {
    fn drop(&mut self) {
        self.reader.abort();
        self.inner.close("client dropped");
    }
}

impl std::fmt::Debug for CqMux {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CqMux").field("closed", &self.is_closed()).finish()
    }
}

async fn read_loop(inner: Arc<Inner>) {
    let mut buf = vec![0u8; MAX_MESSAGE + 1];
    let why = loop {
        let mut guard = match inner.fd.readable().await {
            Ok(g) => g,
            Err(e) => break e.to_string(),
        };
        let n = match guard.try_io(|fd| sock::recv(fd.get_ref().as_fd(), &mut buf)) {
            Ok(Ok(0)) => break "connection closed by the server".to_owned(),
            Ok(Ok(n)) => n,
            Ok(Err(e)) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
            Ok(Err(e)) => break e.to_string(),
            Err(_would_block) => continue,
        };
        let (h, body) = match wire::parse(&buf[..n]) {
            Ok(Message::Reply(h, body)) if h.kind == MsgKind::Reply => (h, body),
            Ok(other) => break format!("protocol error: unexpected {other:?}"),
            Err(e) => break format!("protocol error: {e}"),
        };
        if h.request_id == 0 {
            match client::hello_answer(&h, body) {
                Ok(id) => inner.instance_id.store(id, Ordering::Relaxed),
                Err(e) => break format!("hello: {e}"),
            }
            continue;
        }
        // A missing waiter timed out: the late reply is dropped.
        let tx = inner.waiters.lock().unwrap().map.remove(&h.request_id);
        if let Some(tx) = tx {
            let _ = tx.send(client::reply_result(h.status, body));
        }
    };
    tracing::debug!("cq mux connection ended: {why}");
    inner.close(&why);
}
