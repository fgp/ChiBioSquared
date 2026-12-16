#![warn(missing_docs)]
//! The command queue: the transport between the stack's processes
//! (docs/proposal-rpc-redesign.md, section 5).
//!
//! * Unix sockets of type `SOCK_SEQPACKET`: one message per `send`, one per
//!   `recv`, never a partial one ([`sock`]).
//! * A fixed little-endian header and a body ([`wire`]). The core is
//!   codec-agnostic (bodies are `&[u8]`); services use MessagePack with
//!   named fields ([`encode`], [`decode`]).
//! * Sends never block: a full buffer is an error. On a request the caller
//!   gets [`NotDelivered::Busy`]; on a reply or stream item the server
//!   closes the connection.
//! * Every request carries an absolute `CLOCK_MONOTONIC` deadline
//!   ([`MonoNs`]); the server drops expired `read`/`mutate` requests,
//!   never `always`/`safety` ones.
//! * Servers ([`Server`]) have one dispatcher thread per listener and fixed
//!   lanes; no thread is ever created to answer a request.
//! * Clients: [`CqClient`] (blocking, one connection per thread),
//!   [`CqListen`] (subscriptions) and, with the `tokio` feature, `CqMux`
//!   (many calls in flight on one connection).
//! * Typed services (proposal 5.6): the [`service!`] macro generates a
//!   service's wire layer from its method table ([`mod@service`] has its
//!   run-time pieces); [`services`] holds the stack's tables (HAL, reactor,
//!   supervisor, datalogger) and the adapters onto the `chibio-api` traits.
//! * Phase B's data stream: [`batch`] splits lists of entries, events and
//!   records into messages below phase B's `MAX_MESSAGE`
//!   ([`chibio_api::limits`]); the types are in [`chibio_api::stream`].
//! * Process plumbing for the stack's binaries: [`logging`] (a `tracing`
//!   writer that never blocks the logging thread), [`pidlock`] and [`rt`]
//!   (real-time priorities and the budget of the real-time processes).
//! * **The global allocator** of every binary that links this crate (all
//!   of the stack's, their tests and tools): mimalloc (feature `mimalloc`,
//!   on by default; proposal 10, "Allocator"). The libc of the device build
//!   (Zig 0.17's) allocates through a per-CPU slot lock that spins without
//!   sleeping; on the single core a real-time thread that preempted the
//!   slot's holder spun on it for ever. mimalloc allocates from
//!   thread-local heaps and its few locks are `pthread` mutexes (futexes):
//!   a waiter sleeps and the holder runs.
//!
//! # Choices this crate makes where the design is silent
//!
//! * **The hello's answer** is a reply (kind 3) with request id 0: status
//!   `Ok` with a [`wire::HelloReply`], or status `Refused`
//!   ([`RefuseReason::ProtocolError`], with the mismatch in the detail),
//!   after which the server closes the connection. Request ids of calls
//!   start at 1.
//! * **Stream items** use the reply header (kind 4, status `Ok`, the listen
//!   command echoed); their request id is the item's number from 1.
//! * **Refusal bodies** are a MessagePack [`Refusal`] (`reason`, `detail`).
//!   Besides the reasons the design lists there is
//!   [`RefuseReason::Dropped`]: a [`Responder`] dropped without an answer
//!   (or whose handler panicked). The mapping of refusals to the
//!   `chibio-api` errors (`Timeout`, `Unavailable`, `Internal`) belongs to
//!   the adapters (WP2); this crate returns [`CqError::Refused`].
//! * **A message kind that doesn't fit the method's class** (a call for a
//!   one-way method or the reverse) is refused with `ProtocolError` (calls)
//!   or dropped with a warning (one-way messages); the connection stays.
//!   Malformed messages close it.
//! * **Slow handlers on a dispatcher** (`Inline`, `Deferred`, `OneWay`,
//!   `Listen` taking more than 5 ms) are logged with a warning and counted
//!   ([`ServerStats::slow_handlers`]) in every build, instead of a
//!   `debug_assert!`: a panic would kill the dispatcher (its listener stops
//!   answering) and make debug-build tests flaky on a loaded host, where
//!   preemption alone can exceed 5 ms.
//! * **Handler panics** are caught on dispatchers and lanes; the responder
//!   then refuses with `Dropped`.
//! * **A dead reused connection** (`EPIPE`, `ECONNRESET` on send, e.g.
//!   after a server restart) is reconnected once and the message sent
//!   again. This is not a retry: the failed send provably delivered
//!   nothing.
//! * **The `sender` field** is compared with `SO_PEERCRED` only for a debug
//!   log: a socket inherited across `fork` legitimately differs.
//! * **Send buffers** on the server: the stack listener's connections
//!   [`sock::CALL_BUFFER`], the external listener's (multiplexed)
//!   [`sock::STREAM_BUFFER`]; a connection that subscribes is raised to the
//!   stream buffer. All configurable on the [`ServerBuilder`].

/// The global allocator (see the crate docs).
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod batch;
#[cfg(feature = "datalogger")]
pub mod keyed;
pub mod client;
pub mod codec;
pub mod logging;
pub mod mono;
pub mod parent_pipe;
#[cfg(feature = "tokio")]
pub mod mux;
pub mod pidlock;
pub mod rt;
pub mod server;
pub mod service;
mod service_macro;
pub mod services;
pub mod sock;
pub mod wire;

pub use client::{ClientOptions, CqClient, CqError, CqListen, NotDelivered, process_instance};
pub use codec::{CodecError, decode, encode};
pub use mono::MonoNs;
#[cfg(feature = "tokio")]
pub use mux::CqMux;
pub use server::{
    Class, ConnId, Drain, MethodKind, MethodSpec, Poster, Request, Responder, Server, ServerBuilder, ServerStats, Service,
    StreamError, StreamSink,
};
#[doc(hidden)]
pub use tracing as __tracing;
pub use wire::{MAX_MESSAGE, MAX_REPLY_BODY, MAX_REQUEST_BODY, Refusal, RefuseReason};

#[cfg(all(test, feature = "mimalloc"))]
mod allocator_tests {
    unsafe extern "C" {
        fn mi_is_in_heap_region(p: *const std::ffi::c_void) -> bool;
    }

    /// The global allocator is mimalloc: a `Box` lives in its heap.
    #[test]
    fn the_global_allocator_is_mimalloc() {
        let b = Box::new([7u8; 100]);
        // SAFETY: a query on a live pointer; mimalloc only looks it up.
        assert!(unsafe { mi_is_in_heap_region(b.as_ptr().cast()) });
    }
}
