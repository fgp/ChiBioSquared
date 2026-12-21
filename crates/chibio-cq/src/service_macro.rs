//! The `service!` macro (design.md 3.2). Lives in its own file because
//! `#[macro_export]` macros are exported at the crate root anyway; the
//! run-time pieces are in [`crate::service`].

/// Generates the command-queue wire layer of one service from its method
/// table (design.md 3.2, docs/rpc-methods.md).
///
/// Expand it inside a module of its own: everything it generates is
/// placed there, under fixed names.
///
/// # Grammar
///
/// ```text
/// service <ident> {
///     name: "<hello service name>",
///     error: <domain error type>,
///     types: [<module path>],      // glob-imported: every type, deadline
///                                  // group and predicate the rows name
/// }
/// /// doc comments and attributes per row (copied to the generated items)
/// <id> <method>(<arg>: <Type>, ...) -> <Response> [<Class>, <Kind>, <Deadline> (, seq(<arg>))?];
/// ...
/// ```
///
/// * **Id:** the command id, a `u16` literal, unique in the table (checked
///   at compile time).
/// * **Class:** `Inline`, `Deferred` or `Deferred(<note>)` (the note names
///   the answering thread, for the reader only), `Lane(<lane>)`, `OneWay`
///   (a one-way message: `Response` must be `()`; kind and deadline are
///   unused) or `Listen` (a subscription: `Response` is the stream item;
///   the deadline is unused).
/// * **Kind:** `read`, `mutate`, `always`, `safety`, or
///   `switch(<predicate>(<arg>, ...))`: `safety` if
///   `<predicate>(&arg, ...)` is true (the request only switches
///   something off), else `mutate`. The kind decides whether the queue
///   may drop the request once its deadline passed, and whether the client
///   uses [`CqClient::call_safety`](crate::CqClient::call_safety).
/// * **Deadline:** a group constant (`DEFAULT`), or `<arg> + <GROUP>`
///   (the argument's value plus the group, for long polls). A caller's
///   override replaces the group, not the argument.
/// * **`seq(<arg>)`:** the request carries `seq: u64`, the per-lease
///   sequence number (hal.md 2.10). The client takes it from its
///   [`SeqCounters`](crate::service::SeqCounters), keyed by `<arg>`
///   ([`SeqKey`](crate::service::SeqKey)); the caller never passes it.
///
/// # What it generates
///
/// * `SERVICE` (the hello's service name), `Error` (the domain error),
///   `METHODS` (id, name and class of every row).
/// * Per row a module named like the method, with `ID`, `NAME`, `CLASS`,
///   `DEADLINE` (the group), `Request` (owned arguments, plus `seq`;
///   serde, MessagePack with named fields), `Response`, and `kind(&Request)`
///   and `deadline(&Request, override)`.
/// * `Ops`: the server-side trait, one method per row, taking the decoded
///   [`Call`](crate::service::Call) and a typed
///   [`Reply`](crate::service::Reply) (`OneWay`: no reply; `Listen`: a
///   typed [`Sink`](crate::service::Sink)). A `Deferred` implementation
///   keeps the reply and answers from another thread.
/// * `Dispatch<O>`: the [`Service`](crate::Service) that decodes a request
///   and calls `O: Ops`. A body that doesn't decode is refused
///   (`protocol_error`).
/// * `lanes()`, `server_builder()` (a [`ServerBuilder`](crate::ServerBuilder)
///   with the table's lanes) and `serve(builder, ops)`.
/// * `Client`: a typed blocking client over [`CqClient`](crate::CqClient).
///   Per row a method taking the arguments and an optional deadline
///   override, returning `Result<Response, CqCallError<Error>>`
///   ([`CqCallError`](crate::service::CqCallError)); `OneWay` methods send
///   and return at once, `Listen` methods return a
///   [`Listener`](crate::service::Listener). Clones share the connections,
///   the deadline overrides ([`CallOptions`](crate::service::CallOptions))
///   and the sequence counters.
///
/// The expanding crate needs `serde` as a dependency (the request structs
/// derive its traits). The generated module defines `Error`, `Client`,
/// `Ops`, `Dispatch`, `SERVICE`, `METHODS` and the per-method modules
/// (`Request`, `Response`, `ID`, …): the types the table names must not
/// use these names (the domain error can't be called `Error`).
///
/// # Re-expanding a table
///
/// The tables in [`crate::services`] are themselves macros that take a
/// callback, `hal_methods!(path::to::macro)`, and invoke it with the table
/// in the grammar above. `service!` is one such callback; another crate can
/// pass its own (the tarpc side in `chibio-manager`), so each table is written
/// once.
///
/// # Example
///
/// ```
/// pub mod types {
///     pub use chibio_cq::service::deadlines::*;
///     pub type DemoError = String;
///     /// `set` with level 0 switches off.
///     pub fn is_off(level: &f64) -> bool {
///         *level == 0.0
///     }
/// }
///
/// pub mod demo {
///     chibio_cq::service! {
///         service demo { name: "demo", error: DemoError, types: [crate::types] }
///         /// Echoes its argument.
///         1 echo(text: String) -> String [Inline, read, DEFAULT];
///         2 set(lease: u64, level: f64) -> () [Deferred(worker), switch(is_off(level)), DEFAULT, seq(lease)];
///     }
/// }
///
/// use std::sync::Arc;
/// use chibio_cq::service::{Call, Reply};
///
/// struct Impl;
/// impl demo::Ops for Impl {
///     fn echo(&self, call: Call<demo::echo::Request>, reply: Reply<String, String>) {
///         reply.ok(call.args.text);
///     }
///     fn set(&self, call: Call<demo::set::Request>, reply: Reply<(), String>) {
///         // A Deferred handler would hand `reply` to its worker here.
///         assert!(call.args.seq >= 1);
///         reply.ok(());
///     }
/// }
///
/// # fn main() {
/// let dir = tempfile::tempdir().unwrap();
/// let path = dir.path().join("demo.sock");
/// let server = demo::serve(demo::server_builder().listener(&path), Arc::new(Impl)).unwrap();
/// let client = demo::Client::new(&path, "doc-test");
/// assert_eq!(client.echo("hi".into(), None).unwrap(), "hi");
/// client.set(7, 0.0, None).unwrap();
/// assert_eq!(client.seq_counters().current(7), Some(1));
/// assert_eq!(demo::set::kind(&demo::set::Request { lease: 7, level: 0.0, seq: 1 }), chibio_cq::MethodKind::Safety);
/// server.shutdown();
/// # }
/// ```
#[macro_export]
macro_rules! service {
    (
        $(#[$smeta:meta])*
        service $svc:ident {
            name: $sname:literal,
            error: $err:ty,
            types: [$($types:tt)*] $(,)?
        }
        $(
            $(#[$meta:meta])*
            $id:literal $name:ident ( $($arg:ident : $ty:ty),* $(,)? ) -> $out:ty
            [ $class:ident $(( $($cnote:tt)* ))? , $kind:ident $(( $($kspec:tt)* ))? , $dl:ident $(+ $dl2:ident)? $(, seq($seqarg:ident))? ]
            ;
        )*
    ) => {
        #[allow(unused_imports)]
        use $($types)*::*;

        $(#[$smeta])*
        #[doc = concat!("The service name in the hello: `", $sname, "`.")]
        pub const SERVICE: &str = $sname;

        /// The service's domain error.
        pub type Error = $err;

        // Command ids must be unique: a duplicate is a compile error here.
        const _: () = {
            let ids: &[u16] = &[$($id),*];
            let mut i = 0;
            while i < ids.len() {
                let mut j = i + 1;
                while j < ids.len() {
                    if ids[i] == ids[j] {
                        panic!(concat!("duplicate command id in service ", stringify!($svc)));
                    }
                    j += 1;
                }
                i += 1;
            }
        };

        /// Every method of the table, in table order.
        pub const METHODS: &[$crate::service::MethodInfo] = &[
            $( $crate::service::MethodInfo { id: $id, name: stringify!($name), class: $name::CLASS }, )*
        ];

        $(
            $(#[$meta])*
            pub mod $name {
                #[allow(unused_imports)]
                use super::*;

                /// The command id.
                pub const ID: u16 = $id;
                /// The method's name.
                pub const NAME: &str = stringify!($name);
                /// Who answers.
                pub const CLASS: $crate::Class = $crate::__cq_class!($class $(( $($cnote)* ))?);
                /// The default deadline group.
                pub const DEADLINE: ::std::time::Duration = $crate::__cq_group!($dl $(+ $dl2)?);

                $crate::__cq_request_struct! { [$($seqarg)?] $($arg : $ty),* }

                /// What the method returns (the stream item, for `Listen`).
                pub type Response = $out;

                /// The request's deadline kind.
                pub fn kind(r: &Request) -> $crate::MethodKind {
                    $crate::__cq_kind!(r; $kind $(( $($kspec)* ))?)
                }

                /// The kind of an encoded request (the dispatcher's
                /// [`Service::spec`]($crate::Service::spec)). A body that
                /// doesn't decode counts as `mutate`; it is refused later.
                pub fn kind_of_body(body: &[u8]) -> $crate::MethodKind {
                    $crate::__cq_kind_body!(body; $kind $(( $($kspec)* ))?)
                }

                /// The request's deadline (relative): `over` replaces the
                /// group.
                pub fn deadline(r: &Request, over: ::std::option::Option<::std::time::Duration>) -> ::std::time::Duration {
                    $crate::__cq_deadline!(r, over; $dl $(+ $dl2)?)
                }
            }
        )*

        /// The server side: one method per table row.
        pub trait Ops: ::std::marker::Send + ::std::marker::Sync + 'static {
            $( $crate::__cq_ops_fn! { [$(#[$meta])*] $class $name } )*

            /// A connection is gone (see
            /// [`Service::connection_closed`]($crate::Service::connection_closed)):
            /// drop what is tied to it. By default nothing.
            fn connection_closed(&self, conn: $crate::ConnId) {
                let _ = conn;
            }

            /// See [`Service::after_oneway`]($crate::Service::after_oneway).
            fn after_oneway(&self) -> ::std::option::Option<$crate::Drain> {
                ::std::option::Option::None
            }

            /// See [`Service::connection_opened`]($crate::Service::connection_opened).
            fn connection_opened(&self, conn: $crate::ConnId, client: &str, instance_id: u64) -> ::std::option::Option<$crate::Drain> {
                let _ = (conn, client, instance_id);
                ::std::option::Option::None
            }
        }

        /// The [`Service`]($crate::Service) that decodes requests and
        /// calls an [`Ops`] implementation.
        pub struct Dispatch<O: ?Sized> {
            ops: ::std::sync::Arc<O>,
        }

        impl<O: ?Sized> Dispatch<O> {
            /// Dispatches to `ops`.
            pub fn new(ops: ::std::sync::Arc<O>) -> Self {
                Dispatch { ops }
            }
        }

        impl<O: Ops + ?Sized> $crate::Service for Dispatch<O> {
            fn spec(&self, command: u16, body: &[u8]) -> ::std::option::Option<$crate::MethodSpec> {
                match command {
                    $( $name::ID => ::std::option::Option::Some($crate::MethodSpec { class: $name::CLASS, kind: $name::kind_of_body(body) }), )*
                    _ => ::std::option::Option::None,
                }
            }

            #[allow(unreachable_code)]
            fn handle(&self, req: $crate::server::Request, responder: $crate::Responder) {
                match req.command {
                    $( $name::ID => $crate::__cq_route!(@call $class; self.ops, $name, req, responder), )*
                    _ => responder.refuse($crate::RefuseReason::UnknownCommand),
                }
            }

            fn handle_oneway(&self, req: $crate::server::Request) {
                match req.command {
                    $( $name::ID => $crate::__cq_route!(@oneway $class; self.ops, $name, req), )*
                    _ => $crate::__tracing::warn!(command = req.command, "one-way message with an unknown command; dropped"),
                }
            }

            fn listen(&self, req: $crate::server::Request, sink: $crate::StreamSink) {
                match req.command {
                    $( $name::ID => $crate::__cq_route!(@listen $class; self.ops, $name, req, sink), )*
                    _ => sink.close(),
                }
            }

            fn connection_closed(&self, conn: $crate::ConnId) {
                self.ops.connection_closed(conn);
            }

            fn method_name(&self, command: u16) -> ::std::option::Option<&'static str> {
                METHODS.iter().find(|m| m.id == command).map(|m| m.name)
            }

            fn after_oneway(&self) -> ::std::option::Option<$crate::Drain> {
                self.ops.after_oneway()
            }

            fn connection_opened(&self, conn: $crate::ConnId, client: &str, instance_id: u64) -> ::std::option::Option<$crate::Drain> {
                self.ops.connection_opened(conn, client, instance_id)
            }
        }

        /// The lanes the table names, each once.
        pub fn lanes() -> ::std::vec::Vec<&'static str> {
            let mut v = ::std::vec::Vec::new();
            for m in METHODS {
                if let $crate::Class::Lane(l) = m.class {
                    if !v.contains(&l) {
                        v.push(l);
                    }
                }
            }
            v
        }

        /// A server builder for this service, with its lanes; add the
        /// listeners.
        pub fn server_builder() -> $crate::ServerBuilder {
            lanes().into_iter().fold($crate::Server::builder(SERVICE, $crate::service::BUILD_VERSION), |b, l| b.lane(l))
        }

        /// Starts `builder` serving `ops`.
        pub fn serve<O: Ops + ?Sized>(builder: $crate::ServerBuilder, ops: ::std::sync::Arc<O>) -> ::std::io::Result<$crate::Server> {
            builder.start(::std::sync::Arc::new(Dispatch::new(ops)))
        }

        /// The typed client. Cheap to clone; clones share the connections
        /// (one per thread), the deadline overrides and the sequence
        /// counters.
        #[derive(Clone)]
        pub struct Client {
            cq: ::std::sync::Arc<$crate::CqClient>,
            hello: ::std::sync::Arc<$crate::ClientOptions>,
            seq: ::std::sync::Arc<$crate::service::SeqCounters>,
            options: ::std::sync::Arc<$crate::service::CallOptions>,
        }

        impl ::std::fmt::Debug for Client {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.debug_struct("Client").field("path", &self.cq.path()).field("options", &self.options).finish()
            }
        }

        impl Client {
            /// A client of the server at `path`; `client_name` appears in
            /// the server's logs. Doesn't connect yet.
            pub fn new(path: impl ::std::convert::Into<::std::path::PathBuf>, client_name: impl ::std::convert::Into<::std::string::String>) -> Self {
                Self::with_hello(path, $crate::ClientOptions::new(SERVICE, client_name, $crate::service::BUILD_VERSION))
            }

            /// A client with explicit hello and socket options.
            pub fn with_hello(path: impl ::std::convert::Into<::std::path::PathBuf>, hello: $crate::ClientOptions) -> Self {
                let path = path.into();
                Client {
                    cq: ::std::sync::Arc::new($crate::CqClient::new(path, hello.clone())),
                    hello: ::std::sync::Arc::new(hello),
                    seq: ::std::default::Default::default(),
                    options: ::std::default::Default::default(),
                }
            }

            /// The same client (sharing everything else) with other
            /// deadline overrides.
            pub fn with_options(&self, options: $crate::service::CallOptions) -> Self {
                Client { options: ::std::sync::Arc::new(options), ..self.clone() }
            }

            /// The same client whose every call has deadline `d` (a
            /// per-method override still wins).
            pub fn with_deadline(&self, d: ::std::time::Duration) -> Self {
                let mut o = (*self.options).clone();
                o.deadline = ::std::option::Option::Some(d);
                self.with_options(o)
            }

            /// The deadline overrides.
            pub fn options(&self) -> &$crate::service::CallOptions {
                &self.options
            }

            /// The socket path.
            pub fn path(&self) -> &::std::path::Path {
                self.cq.path()
            }

            /// The hello and socket options.
            pub fn hello(&self) -> &$crate::ClientOptions {
                &self.hello
            }

            /// The server's instance id from the last hello answer.
            pub fn instance_id(&self) -> ::std::option::Option<u64> {
                self.cq.instance_id()
            }

            /// The per-lease sequence counters (shared by all clones).
            pub fn seq_counters(&self) -> &$crate::service::SeqCounters {
                &self.seq
            }

            /// The untyped client underneath, for a split call
            /// ([`CqClient::start`]($crate::CqClient::start)): encode the
            /// method's `Request`, send it with its `ID`, and decode what
            /// [`try_reply`]($crate::CqClient::try_reply) returns with
            /// [`decode_reply`]($crate::service::decode_reply) into its
            /// `Response`.
            pub fn cq(&self) -> &$crate::CqClient {
                &self.cq
            }

            $( $crate::__cq_client_fn! { [$(#[$meta])*] $class [$($seqarg)?] $name ( $($arg : $ty),* ) } )*
        }
    };
}

// ---------------------------------------------------------------------
// Helpers of `service!` (not part of the API)

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_class {
    (Inline) => { $crate::Class::Inline };
    (Deferred $(( $($note:tt)* ))?) => { $crate::Class::Deferred };
    (Lane($lane:ident)) => { $crate::Class::Lane(stringify!($lane)) };
    (OneWay) => { $crate::Class::OneWay };
    (Listen) => { $crate::Class::Listen };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_group {
    ($g:ident) => { $g };
    ($a:ident + $g:ident) => { $g };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_deadline {
    ($r:ident, $over:ident; $g:ident) => {{
        let _ = $r;
        $over.unwrap_or($g)
    }};
    ($r:ident, $over:ident; $a:ident + $g:ident) => {
        $r.$a.saturating_add($over.unwrap_or($g))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_kind {
    (@static read) => { $crate::MethodKind::Read };
    (@static mutate) => { $crate::MethodKind::Mutate };
    (@static always) => { $crate::MethodKind::Always };
    (@static safety) => { $crate::MethodKind::Safety };
    ($r:ident; switch( $p:ident ( $($a:ident),* $(,)? ) )) => {
        if $p($(&$r.$a),*) { $crate::MethodKind::Safety } else { $crate::MethodKind::Mutate }
    };
    ($r:ident; $k:ident) => {{
        let _ = $r;
        $crate::__cq_kind!(@static $k)
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_kind_body {
    ($b:ident; switch $($rest:tt)*) => {
        match $crate::codec::decode::<Request>($b) {
            ::std::result::Result::Ok(r) => kind(&r),
            ::std::result::Result::Err(_) => $crate::MethodKind::Mutate,
        }
    };
    ($b:ident; $k:ident) => {{
        let _ = $b;
        $crate::__cq_kind!(@static $k)
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_request_struct {
    ([] $($arg:ident : $ty:ty),*) => {
        /// The method's arguments, as they travel.
        #[derive(Clone, Debug, ::serde::Serialize, ::serde::Deserialize)]
        #[allow(missing_docs)]
        pub struct Request {
            $( pub $arg: $ty, )*
        }
    };
    ([$seqarg:ident] $($arg:ident : $ty:ty),*) => {
        /// The method's arguments, as they travel, with the per-lease
        /// sequence number (hal.md 2.10).
        #[derive(Clone, Debug, ::serde::Serialize, ::serde::Deserialize)]
        #[allow(missing_docs)]
        pub struct Request {
            $( pub $arg: $ty, )*
            /// The per-lease sequence number, from 1; the server refuses a
            /// request older than one it applied (`stale`).
            pub seq: u64,
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_ops_fn {
    ([$($m:tt)*] OneWay $name:ident) => {
        $($m)*
        fn $name(&self, call: $crate::service::Call<$name::Request>);
    };
    ([$($m:tt)*] Listen $name:ident) => {
        $($m)*
        fn $name(&self, call: $crate::service::Call<$name::Request>, sink: $crate::service::Sink<$name::Response>);
    };
    ([$($m:tt)*] $class:ident $name:ident) => {
        $($m)*
        fn $name(&self, call: $crate::service::Call<$name::Request>, reply: $crate::service::Reply<$name::Response, Error>);
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_route {
    (@call OneWay; $ops:expr, $name:ident, $req:ident, $resp:ident) => {
        $resp.refuse_with($crate::RefuseReason::ProtocolError, "a one-way method")
    };
    (@call Listen; $ops:expr, $name:ident, $req:ident, $resp:ident) => {
        $resp.refuse_with($crate::RefuseReason::ProtocolError, "a subscription")
    };
    (@call $class:ident; $ops:expr, $name:ident, $req:ident, $resp:ident) => {
        match $crate::service::decode_call::<$name::Request>($req) {
            ::std::result::Result::Ok(call) => $ops.$name(call, $crate::service::Reply::new($resp)),
            ::std::result::Result::Err(detail) => $resp.refuse_with($crate::RefuseReason::ProtocolError, &detail),
        }
    };
    (@oneway OneWay; $ops:expr, $name:ident, $req:ident) => {
        match $crate::service::decode_call::<$name::Request>($req) {
            ::std::result::Result::Ok(call) => $ops.$name(call),
            ::std::result::Result::Err(detail) => $crate::__tracing::warn!("one-way message dropped: {detail}"),
        }
    };
    (@oneway $class:ident; $ops:expr, $name:ident, $req:ident) => {
        $crate::__tracing::warn!(command = $req.command, "one-way message for a call; dropped")
    };
    (@listen Listen; $ops:expr, $name:ident, $req:ident, $sink:ident) => {
        match $crate::service::decode_call::<$name::Request>($req) {
            ::std::result::Result::Ok(call) => $ops.$name(call, $crate::service::Sink::new($sink)),
            ::std::result::Result::Err(detail) => {
                $crate::__tracing::warn!("listen request dropped: {detail}");
                $sink.close();
            }
        }
    };
    (@listen $class:ident; $ops:expr, $name:ident, $req:ident, $sink:ident) => {
        $sink.close()
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_build {
    ($seqs:expr; $name:ident; [] $($arg:ident),*) => {
        $name::Request { $($arg),* }
    };
    ($seqs:expr; $name:ident; [$s:ident] $($arg:ident),*) => {{
        let seq = $seqs.next($crate::service::SeqKey::seq_key(&$s));
        $name::Request { $($arg,)* seq }
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cq_client_fn {
    ([$($m:tt)*] OneWay [$($s:ident)?] $name:ident ( $($arg:ident : $ty:ty),* )) => {
        $($m)*
        pub fn $name(&self, $($arg: $ty),*) -> ::std::result::Result<(), $crate::service::CqCallError<Error>> {
            let req = $crate::__cq_build!(self.seq; $name; [$($s)?] $($arg),*);
            $crate::service::send_oneway(&self.cq, $name::NAME, $name::ID, &req)
        }
    };
    ([$($m:tt)*] Listen [$($s:ident)?] $name:ident ( $($arg:ident : $ty:ty),* )) => {
        $($m)*
        pub fn $name(&self, $($arg: $ty),*)
            -> ::std::result::Result<$crate::service::Listener<$name::Response, Error>, $crate::service::CqCallError<Error>>
        {
            let req = $crate::__cq_build!(self.seq; $name; [$($s)?] $($arg),*);
            $crate::service::Listener::connect(&self.cq, &self.hello, $name::NAME, $name::ID, &req)
        }
    };
    ([$($m:tt)*] $class:ident [$($s:ident)?] $name:ident ( $($arg:ident : $ty:ty),* )) => {
        $($m)*
        #[allow(clippy::too_many_arguments)]
        pub fn $name(&self, $($arg: $ty,)* deadline: ::std::option::Option<::std::time::Duration>)
            -> ::std::result::Result<$name::Response, $crate::service::CqCallError<Error>>
        {
            let req = $crate::__cq_build!(self.seq; $name; [$($s)?] $($arg),*);
            let kind = $name::kind(&req);
            let total = $name::deadline(&req, self.options.resolve($name::NAME, deadline));
            $crate::service::call(&self.cq, $name::NAME, $name::ID, kind, &req, total)
        }
    };
}
