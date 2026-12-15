//! Typed services on the command queue (proposal 5.6, "One declaration,
//! two transports"): the [`service!`](crate::service!) macro and the run-time
//! pieces its expansion uses.
//!
//! The macro turns one table of methods into the **wire layer** of a
//! service: command ids, request and reply types, each method's class, kind
//! and deadline group, a server-side trait (`Ops`) with one flat method per
//! row plus the [`Service`](crate::Service) that decodes and dispatches to
//! it, and a typed blocking client (`Client`). The adapters between that
//! wire layer and the `chibio-api` traits stay hand-written
//! ([`crate::services`]).
//!
//! This module holds what the expansion needs at run time:
//! * [`Call`], [`Reply`] and [`Sink`]: the typed request, responder and
//!   stream sink an `Ops` method gets;
//! * [`CqCallError`] and [`TransportError`]: a failed typed call, and its
//!   mapping onto `HalError` / `ControlError` (design §3.4);
//! * [`CallOptions`]: per-client and per-method deadline overrides;
//! * [`SeqCounters`]: the per-lease sequence numbers of the HAL's output
//!   requests (proposal 12.1);
//! * [`deadlines`]: the default deadline groups;
//! * [`run_sync`]: runs a blocking trait method with the request's deadline
//!   as `chibio_clock`'s request deadline (as today's tarpc server does).

use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chibio_api::control::ControlError;
use chibio_api::hal::HalError;
use chibio_api::ids::LeaseId;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::client::{CqClient, CqError, CqListen, NotDelivered};
use crate::codec;
use crate::mono::MonoNs;
use crate::server::{ConnId, MethodKind, Request, Responder, StreamError, StreamSink};
use crate::wire::{RefuseReason, Refusal};

/// The build version every generated client sends in its hello and every
/// generated server expects. All binaries are built from one commit
/// (design.md §3.6) and share the workspace version, so this is enough to
/// catch a deployment that mixes builds of different versions.
pub const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default deadlines per method group (design.md, "Deadlines"); the tables
/// name them, callers may override them ([`CallOptions`]).
///
/// Deadlines are not a safety mechanism: outputs are kept safe inside the
/// HAL whatever a caller does. A deadline frees a caller from a component
/// that hangs, so it must never fire on one that is merely slow. Hence few,
/// generous groups. The values are today's (`chibio_rpc::deadlines`).
pub mod deadlines {
    use std::time::Duration;
    /// Every call without a longer group below.
    pub const DEFAULT: Duration = Duration::from_secs(30);
    /// Reactor `measure` (an OD measurement takes n × ≈ 1.4 s).
    pub const MEASURE: Duration = Duration::from_secs(60);
    /// `scan`, `reset_fault`, `reprobe_slot`, `rescan`.
    pub const SCAN: Duration = Duration::from_secs(60);
    /// The reactor's stops and experiment changes.
    pub const STOP: Duration = Duration::from_secs(120);
    /// `end_experiment`, `export_csv`.
    pub const LONG: Duration = Duration::from_secs(120);
    /// Added to `max_wait` for the long poll `wait_events`.
    pub const EVENT_WAIT_MARGIN: Duration = Duration::from_secs(10);
    /// The supervisor's liveness polls (HAL `health`, reactor `ping`).
    pub const LIVENESS: Duration = Duration::from_secs(10);
}

/// One row of a service table, as the generated `METHODS` lists it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MethodInfo {
    /// The command id.
    pub id: u16,
    /// The method's name.
    pub name: &'static str,
    /// Who answers.
    pub class: crate::server::Class,
}

// ---------------------------------------------------------------------
// Errors

/// A domain error type that can say "the transport failed" (design §3.4).
/// Implemented for `HalError` and `ControlError`.
pub trait TransportError: Sized {
    /// The server is unreachable, busy, or the connection broke: the
    /// outcome may be unknown.
    fn unavailable(message: String) -> Self;
    /// The deadline passed (the outcome may be unknown), or the request was
    /// refused because it was too old to run.
    fn timeout(message: String) -> Self;
    /// A bug on one of the two sides (unknown command, protocol error, a
    /// body that doesn't decode).
    fn internal(message: String) -> Self;
}

impl TransportError for HalError {
    fn unavailable(message: String) -> Self {
        HalError::Unavailable { message }
    }
    fn timeout(message: String) -> Self {
        HalError::Timeout { message }
    }
    fn internal(message: String) -> Self {
        HalError::Internal { message }
    }
}

impl TransportError for ControlError {
    fn unavailable(message: String) -> Self {
        ControlError::Unavailable { message }
    }
    fn timeout(message: String) -> Self {
        ControlError::Timeout { message }
    }
    fn internal(message: String) -> Self {
        ControlError::Internal { message }
    }
}

/// A failed typed call: the transport's error, the method's domain error,
/// or a body that didn't encode or decode.
#[derive(Debug)]
pub enum CqCallError<E> {
    /// The queue failed or refused the call.
    Transport {
        /// The method, for messages.
        method: &'static str,
        /// What happened.
        error: CqError,
    },
    /// The server's domain answer.
    Domain(E),
    /// A request that didn't encode, or a reply that didn't decode: the two
    /// sides disagree about the types (a bug, or mixed builds).
    Codec {
        /// The method, for messages.
        method: &'static str,
        /// The codec's message.
        detail: String,
    },
}

impl<E: TransportError> CqCallError<E> {
    /// The domain error this failure stands for (design §3.4):
    ///
    /// | Failure | Error |
    /// |---|---|
    /// | not delivered: busy, no memory | `Unavailable` |
    /// | not delivered: too large | `Internal` |
    /// | timeout (no reply, or connect timed out) | `Timeout` |
    /// | connection failed or ended | `Unavailable` |
    /// | refused `expired` | `Timeout` |
    /// | refused `stale` (caller long gone; not applied) | `Timeout` |
    /// | refused `busy`, `shutting_down`, `dropped` | `Unavailable` |
    /// | refused `unknown_command`, `protocol_error`, `too_large` | `Internal` |
    /// | codec failure | `Internal` |
    /// | domain error | itself |
    pub fn into_domain(self) -> E {
        match self {
            CqCallError::Domain(e) => e,
            CqCallError::Codec { method, detail } => E::internal(format!("{method}: codec: {detail}")),
            CqCallError::Transport { method, error } => match error {
                CqError::NotDelivered(NotDelivered::TooLarge) => {
                    E::internal(format!("{method}: request larger than the maximum message"))
                }
                CqError::NotDelivered(nd) => E::unavailable(format!("{method}: not delivered ({nd:?}): server busy")),
                CqError::Timeout => E::timeout(format!("{method}: no reply by the deadline; outcome unknown")),
                CqError::Unavailable(m) => E::unavailable(format!("{method}: {m}")),
                CqError::Domain(_) => E::internal(format!("{method}: undecoded domain error")),
                CqError::Refused(Refusal { reason, detail }) => {
                    let msg = if detail.is_empty() {
                        format!("{method}: refused ({reason:?})")
                    } else {
                        format!("{method}: refused ({reason:?}): {detail}")
                    };
                    match reason {
                        RefuseReason::Expired | RefuseReason::Stale => E::timeout(msg),
                        RefuseReason::Busy | RefuseReason::ShuttingDown | RefuseReason::Dropped => E::unavailable(msg),
                        RefuseReason::UnknownCommand | RefuseReason::ProtocolError | RefuseReason::TooLarge => {
                            E::internal(msg)
                        }
                    }
                }
            },
        }
    }
}

impl<E: fmt::Display> fmt::Display for CqCallError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CqCallError::Transport { method, error } => write!(f, "{method}: {error}"),
            CqCallError::Domain(e) => write!(f, "{e}"),
            CqCallError::Codec { method, detail } => write!(f, "{method}: codec: {detail}"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for CqCallError<E> {}

// ---------------------------------------------------------------------
// Client side

/// Deadline overrides of a generated client (like today's
/// `chibio_rpc::client::ClientOptions`). The first that applies wins: the
/// call's own argument, then [`CallOptions::method_deadlines`], then
/// [`CallOptions::deadline`], then the table's group.
///
/// For `wait_events` (deadline `max_wait + EVENT_WAIT_MARGIN`) an override
/// replaces the margin, not the total, so a short override can't time out
/// a long poll.
#[derive(Clone, Debug, Default)]
pub struct CallOptions {
    /// Replaces the default deadline of every method.
    pub deadline: Option<Duration>,
    /// Per method (by name, e.g. `"info"`).
    pub method_deadlines: HashMap<String, Duration>,
}

impl CallOptions {
    /// The override for `method`, if any (`explicit` is the call's own).
    pub fn resolve(&self, method: &str, explicit: Option<Duration>) -> Option<Duration> {
        explicit.or_else(|| self.method_deadlines.get(method).copied()).or(self.deadline)
    }

    /// These options with `method`'s deadline set to `d`.
    pub fn with_method(mut self, method: &str, d: Duration) -> Self {
        self.method_deadlines.insert(method.to_string(), d);
        self
    }
}

/// What the per-lease sequence number is kept by (proposal 12.1).
pub trait SeqKey {
    /// The counter's key.
    fn seq_key(&self) -> u64;
}

impl SeqKey for LeaseId {
    fn seq_key(&self) -> u64 {
        self.0
    }
}

impl SeqKey for u64 {
    fn seq_key(&self) -> u64 {
        *self
    }
}

/// The per-lease sequence numbers a client puts into the HAL's output
/// requests (proposal 12.1). One counter per lease, shared by every clone
/// and thread of the client; the first number is 1.
///
/// The HAL refuses a request with a lower number than one it applied
/// (`stale`). That is only correct while all requests on a lease come from
/// serialised senders and from **one** counter: a process must use one
/// client (and its clones) per HAL for each lease.
#[derive(Debug, Default)]
pub struct SeqCounters {
    map: Mutex<HashMap<u64, u64>>,
}

impl SeqCounters {
    /// The next number for `key`.
    pub fn next(&self, key: u64) -> u64 {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let n = map.entry(key).or_insert(0);
        *n += 1;
        *n
    }

    /// The last number taken for `key`.
    pub fn current(&self, key: u64) -> Option<u64> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).get(&key).copied()
    }

    /// Forgets `key` (its lease was released), so the map doesn't grow
    /// with every lease a long-running process ever held.
    pub fn forget(&self, key: u64) {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
    }
}

/// One typed call: encodes `req`, sends it with the absolute deadline
/// `now + total` (`safety` kinds through [`CqClient::call_safety`]), and
/// decodes the answer. Used by the generated clients.
pub fn call<Req, T, E>(
    cq: &CqClient,
    method: &'static str,
    command: u16,
    kind: MethodKind,
    req: &Req,
    total: Duration,
) -> Result<T, CqCallError<E>>
where
    Req: Serialize,
    T: DeserializeOwned,
    E: DeserializeOwned,
{
    let body = codec::encode(req).map_err(|e| CqCallError::Codec { method, detail: e.to_string() })?;
    let deadline = MonoNs::after(total);
    let answer = if kind == MethodKind::Safety {
        cq.call_safety(command, &body, deadline)
    } else {
        cq.call(command, &body, deadline)
    };
    match answer {
        Ok(b) => codec::decode(&b).map_err(|e| CqCallError::Codec { method, detail: format!("reply: {e}") }),
        Err(CqError::Domain(b)) => Err(match codec::decode::<E>(&b) {
            Ok(e) => CqCallError::Domain(e),
            Err(e) => CqCallError::Codec { method, detail: format!("domain error: {e}") },
        }),
        Err(error) => Err(CqCallError::Transport { method, error }),
    }
}

/// Sends a typed one-way message. Used by the generated clients.
pub fn send_oneway<Req: Serialize, E>(
    cq: &CqClient,
    method: &'static str,
    command: u16,
    req: &Req,
) -> Result<(), CqCallError<E>> {
    let body = codec::encode(req).map_err(|e| CqCallError::Codec { method, detail: e.to_string() })?;
    cq.send_oneway(command, &body).map_err(|error| CqCallError::Transport { method, error })
}

/// A typed subscription: the stream items of one `Listen` method.
pub struct Listener<T, E> {
    inner: CqListen,
    method: &'static str,
    _types: PhantomData<fn() -> (T, E)>,
}

impl<T: DeserializeOwned, E> Listener<T, E> {
    /// Subscribes: connects to the client's socket and sends the listen
    /// command. Used by the generated clients.
    pub fn connect<Req: Serialize>(
        cq: &CqClient,
        hello: &crate::client::ClientOptions,
        method: &'static str,
        command: u16,
        req: &Req,
    ) -> Result<Self, CqCallError<E>> {
        let body = codec::encode(req).map_err(|e| CqCallError::Codec { method, detail: e.to_string() })?;
        let inner =
            CqListen::connect(cq.path(), hello, command, &body).map_err(|error| CqCallError::Transport { method, error })?;
        Ok(Listener { inner, method, _types: PhantomData })
    }

    /// The next item: `Ok(None)` if none arrived within `timeout`; a
    /// transport error once the subscription ended (see [`CqListen::next`]).
    pub fn next(&mut self, timeout: Duration) -> Result<Option<T>, CqCallError<E>> {
        let method = self.method;
        match self.inner.next(timeout) {
            Ok(None) => Ok(None),
            Ok(Some(b)) => codec::decode(&b)
                .map(Some)
                .map_err(|e| CqCallError::Codec { method, detail: format!("stream item: {e}") }),
            Err(error) => Err(CqCallError::Transport { method, error }),
        }
    }

    /// The server's instance id, once its hello answer arrived.
    pub fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }
}

// ---------------------------------------------------------------------
// Server side

/// A decoded request, as an `Ops` method gets it.
#[derive(Debug)]
pub struct Call<R> {
    /// The method's arguments (the generated request struct).
    pub args: R,
    /// The absolute deadline, if the caller set one.
    pub deadline: Option<MonoNs>,
    /// The kind the dispatcher gave the request (for `switch` methods it
    /// depends on the arguments).
    pub kind: MethodKind,
    /// The client's name from its hello, for logs.
    pub client: Arc<str>,
    /// The request id (0 for one-way messages).
    pub request_id: u64,
    /// The connection it came on (see
    /// [`Service::connection_closed`](crate::Service::connection_closed)).
    pub conn: ConnId,
}

impl<R> Call<R> {
    /// Whether the request may no longer run: a `read` or `mutate` request
    /// whose deadline has passed.
    pub fn is_expired(&self) -> bool {
        matches!(self.kind, MethodKind::Read | MethodKind::Mutate) && self.deadline.is_some_and(MonoNs::has_passed)
    }

    /// The deadline as an `Instant` (both are `CLOCK_MONOTONIC` on Linux;
    /// an `Instant` can't be built from nanoseconds, so it is computed from
    /// the time remaining).
    pub fn deadline_instant(&self) -> Option<Instant> {
        self.deadline.map(|d| Instant::now() + d.remaining())
    }
}

/// Decodes a request's body into a [`Call`]; the error is the codec's
/// message, for a `protocol_error` refusal. Used by the generated
/// dispatch.
pub fn decode_call<R: DeserializeOwned>(req: Request) -> Result<Call<R>, String> {
    let args = codec::decode(&req.body).map_err(|e| format!("command {}: {e}", req.command))?;
    Ok(Call { args, deadline: req.deadline, kind: req.kind, client: req.client, request_id: req.request_id, conn: req.conn })
}

/// The right to answer one request with a `Result<T, E>`, from any thread.
/// Wraps [`Responder`]: dropped without an answer, the caller gets
/// `refused: dropped` (`Unavailable`).
pub struct Reply<T, E> {
    responder: Responder,
    _types: PhantomData<fn(T, E)>,
}

impl<T: Serialize, E: Serialize> Reply<T, E> {
    /// Wraps a responder.
    pub fn new(responder: Responder) -> Self {
        Reply { responder, _types: PhantomData }
    }

    /// Answers with the method's result.
    pub fn send(self, result: Result<T, E>) {
        match result {
            Ok(v) => self.ok(v),
            Err(e) => self.err(e),
        }
    }

    /// Answers with a value.
    pub fn ok(self, value: T) {
        match codec::encode(&value) {
            Ok(b) => self.responder.ok(&b),
            Err(e) => self.encode_failed(e),
        }
    }

    /// Answers with a domain error.
    pub fn err(self, error: E) {
        match codec::encode(&error) {
            Ok(b) => self.responder.err(&b),
            Err(e) => self.encode_failed(e),
        }
    }

    fn encode_failed(self, e: codec::CodecError) {
        tracing::error!(command = self.responder.command(), "reply doesn't encode: {e}");
        self.responder.refuse_with(RefuseReason::ProtocolError, &format!("reply doesn't encode: {e}"));
    }
}

impl<T, E> Reply<T, E> {
    /// Refuses the request (e.g. [`RefuseReason::Stale`]).
    pub fn refuse(self, reason: RefuseReason) {
        self.responder.refuse(reason);
    }

    /// Refuses the request, with a detail for the client's logs.
    pub fn refuse_with(self, reason: RefuseReason, detail: &str) {
        self.responder.refuse_with(reason, detail);
    }

    /// Whether the connection is gone (the answer would be dropped).
    pub fn is_closed(&self) -> bool {
        self.responder.is_closed()
    }

    /// The untyped responder (for code that forwards raw bodies).
    pub fn into_responder(self) -> Responder {
        self.responder
    }
}

impl<T, E> fmt::Debug for Reply<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Reply").field(&self.responder).finish()
    }
}

/// Why a typed stream item wasn't sent.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SinkError {
    /// See [`StreamError::Closed`]: drop the sink.
    #[error("subscription closed")]
    Closed,
    /// See [`StreamError::TooLarge`]: not sent, the subscription stays.
    #[error("stream item too large")]
    TooLarge,
    /// The item didn't encode (a bug); not sent.
    #[error("stream item doesn't encode: {0}")]
    Encode(String),
}

/// The typed sending end of a subscription (wraps [`StreamSink`]).
pub struct Sink<T> {
    inner: StreamSink,
    _types: PhantomData<fn(T)>,
}

impl<T> Clone for Sink<T> {
    fn clone(&self) -> Self {
        Sink { inner: self.inner.clone(), _types: PhantomData }
    }
}

impl<T: Serialize> Sink<T> {
    /// Wraps a sink.
    pub fn new(inner: StreamSink) -> Self {
        Sink { inner, _types: PhantomData }
    }

    /// Pushes one item (see [`StreamSink::push`]).
    pub fn push(&self, item: &T) -> Result<(), SinkError> {
        let body = codec::encode(item).map_err(|e| SinkError::Encode(e.to_string()))?;
        self.inner.push(&body).map_err(|e| match e {
            StreamError::Closed => SinkError::Closed,
            StreamError::TooLarge => SinkError::TooLarge,
        })
    }

    /// Whether the subscription is over.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Ends the subscription.
    pub fn close(&self) {
        self.inner.close();
    }

    /// The untyped sink.
    pub fn into_inner(self) -> StreamSink {
        self.inner
    }
}

impl<T> fmt::Debug for Sink<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Sink").field(&self.inner).finish()
    }
}

/// Runs a blocking implementation for `call` the way today's tarpc server
/// does (`chibio-rpc/src/server.rs`, `blocking`): a `read` or `mutate`
/// request runs with its deadline as `chibio_clock`'s request deadline,
/// so the HAL core drops device operations whose caller has given up;
/// `always` and `safety` requests run without one. Returns `None` (and
/// the caller refuses with `expired`) if a `read`/`mutate` request is
/// already past its deadline.
pub fn run_sync<R, T>(call: &Call<R>, f: impl FnOnce() -> T) -> Option<T> {
    match call.kind {
        MethodKind::Always | MethodKind::Safety => Some(f()),
        MethodKind::Read | MethodKind::Mutate => {
            if call.is_expired() {
                return None;
            }
            Some(chibio_api::clock::with_request_deadline(call.deadline_instant(), f))
        }
    }
}

/// Answers `reply` with the result of a blocking implementation, with the
/// deadline handling of [`run_sync`]. The usual body of a synchronous
/// `Ops` method.
pub fn answer_sync<R, T: Serialize, E: Serialize>(call: Call<R>, reply: Reply<T, E>, f: impl FnOnce(R) -> Result<T, E>) {
    let Call { args, deadline, kind, client, request_id, conn } = call;
    let call = Call { args: (), deadline, kind, client, request_id, conn };
    match run_sync(&call, || f(args)) {
        Some(r) => reply.send(r),
        None => reply.refuse(RefuseReason::Expired),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(error: CqError) -> HalError {
        CqCallError::<HalError>::Transport { method: "m", error }.into_domain()
    }

    fn refused(reason: RefuseReason) -> HalError {
        map(CqError::Refused(Refusal { reason, detail: "d".into() }))
    }

    #[test]
    fn transport_failures_map_as_design_3_4_says() {
        use HalError::*;
        assert!(matches!(map(CqError::NotDelivered(NotDelivered::Busy)), Unavailable { .. }));
        assert!(matches!(map(CqError::NotDelivered(NotDelivered::NoMemory)), Unavailable { .. }));
        assert!(matches!(map(CqError::NotDelivered(NotDelivered::TooLarge)), Internal { .. }));
        assert!(matches!(map(CqError::Timeout), Timeout { .. }));
        assert!(matches!(map(CqError::Unavailable("eof".into())), Unavailable { .. }));
        assert!(matches!(refused(RefuseReason::Expired), Timeout { .. }));
        assert!(matches!(refused(RefuseReason::Stale), Timeout { .. }));
        assert!(matches!(refused(RefuseReason::Busy), Unavailable { .. }));
        assert!(matches!(refused(RefuseReason::ShuttingDown), Unavailable { .. }));
        assert!(matches!(refused(RefuseReason::Dropped), Unavailable { .. }));
        assert!(matches!(refused(RefuseReason::UnknownCommand), Internal { .. }));
        assert!(matches!(refused(RefuseReason::ProtocolError), Internal { .. }));
        assert!(matches!(refused(RefuseReason::TooLarge), Internal { .. }));
        let codec = CqCallError::<HalError>::Codec { method: "m", detail: "x".into() }.into_domain();
        assert!(matches!(codec, Internal { .. }));
        let e = HalError::LeaseExpired { lease: LeaseId(3) };
        assert_eq!(CqCallError::Domain(e.clone()).into_domain(), e);
        // The method and the refusal's detail reach the message.
        let HalError::Timeout { message } = refused(RefuseReason::Stale) else { unreachable!() };
        assert!(message.contains("m:") && message.contains("Stale") && message.contains('d'), "{message}");
    }

    #[test]
    fn control_errors_map_too() {
        let e = CqCallError::<ControlError>::Transport { method: "m", error: CqError::Timeout }.into_domain();
        assert!(matches!(e, ControlError::Timeout { .. }));
    }

    #[test]
    fn deadline_overrides_resolve_in_order() {
        let o = CallOptions { deadline: Some(Duration::from_secs(5)), ..Default::default() }
            .with_method("info", Duration::from_secs(3));
        assert_eq!(o.resolve("info", Some(Duration::from_secs(1))), Some(Duration::from_secs(1)));
        assert_eq!(o.resolve("info", None), Some(Duration::from_secs(3)));
        assert_eq!(o.resolve("health", None), Some(Duration::from_secs(5)));
        assert_eq!(CallOptions::default().resolve("health", None), None);
    }

    #[test]
    fn seq_counters_count_per_key_from_one() {
        let s = SeqCounters::default();
        assert_eq!(s.next(7), 1);
        assert_eq!(s.next(7), 2);
        assert_eq!(s.next(8), 1);
        assert_eq!(s.current(7), Some(2));
        s.forget(7);
        assert_eq!(s.current(7), None);
    }
}
