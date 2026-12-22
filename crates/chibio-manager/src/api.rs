//! The manager's tarpc services and their async clients, expanded from the
//! command queue's method tables (design.md 3.2), so every list of methods
//! exists once.
//!
//! * [`HalApi`] (`hal.json.sock`): every row of the HAL's table but
//!   `health` (the supervisor's only).
//! * [`ReactorsApi`] (`reactors.json.sock`): every row of the reactor's
//!   table, the device as an extra first argument; not the calls that only
//!   the stack makes (the lifecycle: `join`, `resume`, `run`, `stop`,
//!   `lifecycle_state`: the manager's own, [`crate::lifecycle`]).
//! * [`ControlApi`] (`control.json.sock`): the supervisor's table, and the
//!   manager's own calls ([`crate::local`]): the experiment lifecycle and
//!   its queries, the script calls.
//!
//! One-way and subscription rows have no tarpc form. Every method takes the
//! caller's absolute deadline (`CLOCK_BOOTTIME` ns) as its first argument;
//! the generated clients ([`AsyncHalClient`], [`AsyncReactorsClient`],
//! [`AsyncControlClient`]) fill it in from the row's deadline group.
//!
//! JSON cannot carry NaN or infinity ([`crate::finite`]): the served side
//! refuses a reply holding one (`Internal`), the clients a request holding
//! one (`InvalidArgument`), each with a clear error.
//!
//! The served side ([`Served`]) forwards a row with one generic function,
//! [`Forwarder::call`](crate::forward::Forwarder::call): the row's request
//! type of the cq wire layer (`seq` 0 where it has one), its kind (a
//! switch-off takes the urgent lane), its id.

// The generated client / server methods add `self`, a context and the
// deadline to every service method's arguments; tarpc's generated request
// and response enums have one variant per method, of very different sizes
// (they live only while a call is encoded or decoded).
#![allow(clippy::too_many_arguments, clippy::large_enum_variant)]

use chibio_api::control::{
    ConfigCheck, ControlError, ExperimentConfig, ExperimentEntry, ExperimentScriptFile, ExportCursor, ExportPage, LibraryScript,
    HistoryCursor, HistoryPage, HistoryQuery, MemberSpec, QueryResult, RecordPage, RecordQuery, RunConfig, ScriptSpec, SysConfig,
};
use chibio_api::logs::{LogPage, LogQuery};
use chibio_api::stream::Entry;
use chibio_api::watch::{WatchCursor, WatchFilter, WatchReply};
use chibio_cq::services::prelude::*;
use chibio_cq::services::{hal as hal_wire, reactor as reactor_wire, supervisor as supervisor_wire};

use crate::forward::{REACTOR_URGENT, Target, is_urgent};

/// The callback of a cq table: walks its rows and hands the ones with a
/// tarpc form to [`tarpc_service!`]. Called as
/// `table!(tarpc_rows, [<tag>] { <header> } [<extra rows>])`; `<tag>` is
/// `hal`, `reactor` or `supervisor`.
macro_rules! tarpc_rows {
    ([$tag:ident] $h:tt [$($extra:tt)*] service $svc:ident { $($ignored:tt)* } $($rows:tt)*) => {
        $crate::api::tarpc_rows!(@m $tag $h [$($extra)*] $($rows)*);
    };
    // The end: the service.
    (@m $tag:ident $h:tt $acc:tt) => {
        $crate::api::tarpc_service!($h $acc);
    };
    // One-way messages and subscriptions: not on tarpc.
    (@m $tag:ident $h:tt $acc:tt $(#[$mm:meta])* $id:literal $name:ident $args:tt -> $out:ty [OneWay $($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m $tag $h $acc $($rest)*);
    };
    (@m $tag:ident $h:tt $acc:tt $(#[$mm:meta])* $id:literal $name:ident $args:tt -> $out:ty [Listen $($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m $tag $h $acc $($rest)*);
    };
    // Not exposed: the HAL's health is the supervisor's; the reactor's
    // lifecycle calls are the stack's.
    (@m hal $h:tt $acc:tt $(#[$mm:meta])* $id:literal health $args:tt -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m hal $h $acc $($rest)*);
    };
    (@m reactor $h:tt $acc:tt $(#[$mm:meta])* $id:literal join $args:tt -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m reactor $h $acc $($rest)*);
    };
    (@m reactor $h:tt $acc:tt $(#[$mm:meta])* $id:literal resume $args:tt -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m reactor $h $acc $($rest)*);
    };
    (@m reactor $h:tt $acc:tt $(#[$mm:meta])* $id:literal run $args:tt -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m reactor $h $acc $($rest)*);
    };
    (@m reactor $h:tt $acc:tt $(#[$mm:meta])* $id:literal stop $args:tt -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m reactor $h $acc $($rest)*);
    };
    (@m reactor $h:tt $acc:tt $(#[$mm:meta])* $id:literal add_script $args:tt -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m reactor $h $acc $($rest)*);
    };
    (@m reactor $h:tt $acc:tt $(#[$mm:meta])* $id:literal lifecycle_state $args:tt -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m reactor $h $acc $($rest)*);
    };
    // A reactor's row: the device first.
    (@m reactor $h:tt [$($acc:tt)*] $(#[$mm:meta])* $id:literal $name:ident ($($a:ident : $t:ty),* $(,)?) -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m reactor $h [$($acc)* reactor { $(#[$mm])* $name (device: DeviceId $(, $a : $t)*) -> $out [$($at)*] }] $($rest)*);
    };
    (@m $tag:ident $h:tt [$($acc:tt)*] $(#[$mm:meta])* $id:literal $name:ident ($($a:ident : $t:ty),* $(,)?) -> $out:ty [$($at:tt)*]; $($rest:tt)*) => {
        $crate::api::tarpc_rows!(@m $tag $h [$($acc)* $tag { $(#[$mm])* $name ($($a : $t),*) -> $out [$($at)*] }] $($rest)*);
    };
}
pub(crate) use tarpc_rows;

/// The tarpc service of one socket, its served side and its async client.
macro_rules! tarpc_service {
    (
        { trait $Trait:ident, $TClient:ident; client $Client:ident; blocking $Blocking:ident; error $err:ty; }
        [ $( $kind:ident { $(#[$m:meta])* $name:ident ( $($a:ident : $t:ty),* ) -> $out:ty [$($at:tt)*] } )* ]
    ) => {
        #[tarpc::service]
        pub trait $Trait {
            $( async fn $name(deadline: i64, $($a: $t),*) -> Result<$out, $err>; )*
        }

        impl $Trait for $crate::server::Served {
            $(
                async fn $name(self, _ctx: ::tarpc::context::Context, deadline: i64, $($a: $t),*) -> Result<$out, $err> {
                    let deadline = ::chibio_cq::MonoNs::from_nanos(deadline);
                    let r: Result<$out, $err> = $crate::api::fwd_body!($kind; self, deadline, $name, [$($a),*], [$($at)*]);
                    // JSON would carry a non-finite float as `null`.
                    match r.as_ref().ok().and_then($crate::finite::non_finite) {
                        Some(x) => Err(<$err as ::chibio_cq::service::TransportError>::internal(
                            $crate::finite::message(stringify!($name), "reply", x),
                        )),
                        None => r,
                    }
                }
            )*
        }

        $crate::__impl_connect!($TClient);

        #[doc = concat!("Async client of [`", stringify!($Trait), "`]: connects at the first call, reconnects after a failure, never repeats a call. Cheap to clone; clones share the connection.")]
        #[derive(Clone)]
        pub struct $Client {
            link: $crate::client::Link<$TClient, $err>,
        }

        impl $Client {
            /// A client of the manager's socket `socket`.
            pub fn new(socket: impl Into<::std::path::PathBuf>) -> Self {
                $Client { link: $crate::client::Link::new(socket.into()) }
            }

            /// A client sharing this connection, with other options.
            pub fn with_options(&self, options: $crate::client::ClientOptions) -> Self {
                $Client { link: self.link.with_options(options) }
            }

            /// A client sharing this connection whose every call has the
            /// deadline group `deadline` (a long poll adds its `max_wait`).
            pub fn with_deadline(&self, deadline: ::std::time::Duration) -> Self {
                let mut o = (*self.link.opts).clone();
                o.deadline = Some(deadline);
                self.with_options(o)
            }

            /// The socket path.
            pub fn socket(&self) -> &::std::path::Path {
                self.link.path()
            }

            $(
                $(#[$m])*
                pub async fn $name(&self, $($a: $t),*) -> Result<$out, $err> {
                    if let Some(x) = $crate::finite::non_finite(&($(&$a,)*)) {
                        return Err(<$err as $crate::forward::ArgumentError>::invalid_argument(
                            $crate::finite::message(stringify!($name), "request", x),
                        ));
                    }
                    let over = self.link.opts.override_for(stringify!($name));
                    let total = $crate::api::client_deadline!(over; [$($at)*]);
                    self.link
                        .call(stringify!($name), total, move |c, ctx, dl| async move { c.$name(ctx, dl, $($a),*).await })
                        .await
                }
            )*
        }

        #[doc = concat!("Blocking client of [`", stringify!($Trait), "`] over [`", stringify!($Client), "`] (see [`block`](crate::client::block)).")]
        #[derive(Clone)]
        pub struct $Blocking {
            inner: $Client,
            rt: ::tokio::runtime::Handle,
        }

        impl $Blocking {
            /// A client of the manager's socket `socket` on the
            /// process-global client runtime.
            pub fn new(socket: impl Into<::std::path::PathBuf>) -> Self {
                Self::with_runtime(socket, $crate::runtime::global_handle())
            }

            /// A client of `socket` on the runtime `rt`.
            pub fn with_runtime(socket: impl Into<::std::path::PathBuf>, rt: ::tokio::runtime::Handle) -> Self {
                $Blocking { inner: $Client::new(socket), rt }
            }

            /// A client sharing this connection, with other options.
            pub fn with_options(&self, options: $crate::client::ClientOptions) -> Self {
                $Blocking { inner: self.inner.with_options(options), rt: self.rt.clone() }
            }

            /// A client sharing this connection whose every call has the
            /// deadline group `deadline`.
            pub fn with_deadline(&self, deadline: ::std::time::Duration) -> Self {
                $Blocking { inner: self.inner.with_deadline(deadline), rt: self.rt.clone() }
            }

            /// The async client under it.
            pub fn as_async(&self) -> &$Client {
                &self.inner
            }

            $(
                $(#[$m])*
                pub fn $name(&self, $($a: $t),*) -> Result<$out, $err> {
                    let c = self.inner.clone();
                    $crate::client::block(&self.rt, async move { c.$name($($a),*).await })
                }
            )*
        }
    };
}
pub(crate) use tarpc_service;

/// A row's deadline (relative) from its deadline group, `over` replacing
/// the group.
macro_rules! client_deadline {
    ($o:ident; [$c:ident $(($($cn:tt)*))?, $k:ident $(($($ks:tt)*))?, $a:ident + $g:ident $(, seq($s:ident))?]) => {
        $a.saturating_add($o.unwrap_or($g))
    };
    ($o:ident; [$c:ident $(($($cn:tt)*))?, $k:ident $(($($ks:tt)*))?, $g:ident $(, seq($s:ident))?]) => {
        $o.unwrap_or($g)
    };
}
pub(crate) use client_deadline;

/// A row's cq request: its arguments, and `seq` 0 where the row has a
/// per-lease number (hal.md 2.10: the manager's two lanes are not ordered
/// against each other).
macro_rules! fwd_request {
    ($w:ident :: $name:ident; [$($a:ident),*]; [$c:ident $(($($cn:tt)*))?, $k:ident $(($($ks:tt)*))?, $g:ident $(+ $g2:ident)?, seq($s:ident)]) => {
        $w::$name::Request { $($a,)* seq: 0 }
    };
    ($w:ident :: $name:ident; [$($a:ident),*]; $at:tt) => {
        $w::$name::Request { $($a),* }
    };
}
pub(crate) use fwd_request;

/// The body of a served method: forwarded to its target, or the manager's
/// own (`local`).
macro_rules! fwd_body {
    (hal; $s:ident, $d:ident, $name:ident, [$($a:ident),*], $at:tt) => {{
        let req = $crate::api::fwd_request!(hal_wire::$name; [$($a),*]; $at);
        let kind = hal_wire::$name::kind(&req);
        let urgent = is_urgent(kind, hal_wire::$name::NAME, &[]);
        $s.fwd.call_kind(Target::Hal, hal_wire::$name::NAME, hal_wire::$name::ID, kind, urgent, &req, $d).await
    }};
    (supervisor; $s:ident, $d:ident, $name:ident, [$($a:ident),*], $at:tt) => {{
        let req = $crate::api::fwd_request!(supervisor_wire::$name; [$($a),*]; $at);
        let kind = supervisor_wire::$name::kind(&req);
        let urgent = is_urgent(kind, supervisor_wire::$name::NAME, &[]);
        $s.fwd.call_kind(Target::Supervisor, supervisor_wire::$name::NAME, supervisor_wire::$name::ID, kind, urgent, &req, $d).await
    }};
    (reactor; $s:ident, $d:ident, $name:ident, [$dev:ident $(, $a:ident)*], $at:tt) => {{
        let req = $crate::api::fwd_request!(reactor_wire::$name; [$($a),*]; $at);
        let kind = reactor_wire::$name::kind(&req);
        let urgent = is_urgent(kind, reactor_wire::$name::NAME, REACTOR_URGENT);
        $s.fwd.call_kind(Target::Reactor($dev), reactor_wire::$name::NAME, reactor_wire::$name::ID, kind, urgent, &req, $d).await
    }};
    (local; $s:ident, $d:ident, $name:ident, [$($a:ident),*], $at:tt) => {
        $s.local.$name($d, $($a),*).await
    };
}
pub(crate) use fwd_body;

chibio_cq::hal_methods!(crate::api::tarpc_rows, [hal] { trait HalApi, HalApiClient; client AsyncHalClient; blocking HalClient; error HalError; } []);

chibio_cq::reactor_methods!(
    crate::api::tarpc_rows,
    [reactor] { trait ReactorsApi, ReactorsApiClient; client AsyncReactorsClient; blocking ReactorsClient; error ControlError; } []
);

chibio_cq::supervisor_methods!(
    crate::api::tarpc_rows,
    [supervisor] { trait ControlApi, ControlApiClient; client AsyncControlClient; blocking ControlClient; error ControlError; }
    [
        local {
            /// Creates an experiment (design.md 7.12) with its members; their
            /// joins run in the background.
            create_experiment(request: CreateExperiment) -> ExperimentInfo [Local, always, LONG]
        }
        local {
            /// Ends the current experiment (design.md 7.12).
            end_experiment() -> ExperimentInfo [Local, always, LONG]
        }
        local {
            /// Adds a device to the current experiment, then joins it; a
            /// member already is refused (`InvalidState`).
            add_device(member: MemberSpec) -> () [Local, always, DEFAULT]
        }
        local {
            /// Adds a script of the experiment's copy of the library to a
            /// member's running reactor, switched off (design.md 7.4).
            add_script(device: DeviceId, script: ScriptSpec) -> () [Local, always, DEFAULT]
        }
        local {
            /// Deletes an experiment's folder; not the current one.
            delete_experiment(experiment: String) -> () [Local, always, DEFAULT]
        }
        local {
            /// Replaces an experiment's notes (`None`: the current one).
            set_notes(experiment: Option<String>, notes: String) -> ExperimentInfo [Local, always, DEFAULT]
        }
        local {
            /// Names a reactor in the current experiment.
            set_name(device: DeviceId, name: Option<String>) -> () [Local, always, DEFAULT]
        }
        local {
            /// Overrides one metadata field of a variable of the current
            /// experiment (design.md 7.14); today only `record`. Answers
            /// with the reactors the setting was applied on — a reactor
            /// that refuses is not an error, and an empty answer means
            /// every one of them did.
            set_variable_meta(name: VarName, field: String, value: Value) -> Vec<DeviceId> [Local, always, DEFAULT]
        }
        local {
            /// The system default of a script setting (design.md 7.13), if
            /// one is set.
            get_default(name: VarName) -> Option<Value> [Local, read, DEFAULT]
        }
        local {
            /// Sets (`Some`) or removes (`None`) the system default of a
            /// script setting; only `input` and `bidirectional` variables of
            /// a library script (`InvalidArgument` else).
            set_default(name: VarName, value: Option<Value>) -> () [Local, always, DEFAULT]
        }
        local {
            /// Every experiment with its condition, newest first.
            experiments() -> Vec<ExperimentEntry> [Local, read, DEFAULT]
        }
        local {
            /// One experiment.
            experiment(experiment: String) -> ExperimentInfo [Local, read, DEFAULT]
        }
        local {
            /// The experiment the pointer names.
            current_experiment() -> Option<ExperimentInfo> [Local, read, DEFAULT]
        }
        local {
            /// The members' scripts and stored state.
            experiment_state(experiment: Option<String>) -> ExperimentState [Local, read, DEFAULT]
        }
        local {
            /// CSV files per device in the experiment's `export/` folder.
            export(request: ExportRequest) -> ExportResult [Local, always, LONG]
        }
        local {
            /// One page of a device's CSV file (design.md 7.9), rendered on
            /// the call from the committed rows; writes nothing. `page`
            /// `None`: the first page (the header and the first rows).
            export_page(experiment: String, device: DeviceId, page: Option<ExportCursor>) -> ExportPage [Local, read, DEFAULT]
        }
        local {
            /// The system-wide settings: data root, library roots, the
            /// library as paths.
            sysconfig() -> SysConfig [Local, read, DEFAULT]
        }
        local {
            /// The library's scripts with their declarations, parsed on the
            /// call (cached by modification time).
            scripts() -> Vec<LibraryScript> [Local, read, DEFAULT]
        }
        local {
            /// Where an experiment's files are (`None`: the current one).
            experiment_config(experiment: Option<String>) -> ExperimentConfig [Local, read, DEFAULT]
        }
        local {
            /// The files of an experiment's copy of the library, with the
            /// declarations stored at the creation; with `include_sources`
            /// their text.
            experiment_scripts(experiment: Option<String>, include_sources: bool) -> Vec<ExperimentScriptFile>
                [Local, read, DEFAULT]
        }
        local {
            /// Checks a reactor's set of scripts: against the library
            /// (`None`) or an experiment's copy with its hashes.
            validate_config(experiment: Option<String>, config: RunConfig) -> ConfigCheck [Local, read, DEFAULT]
        }
        local {
            /// A consistent snapshot of a device's live state under
            /// `prefix` (`None`: the system state); design.md 7.8.
            state(device: Option<DeviceId>, prefix: String) -> Vec<Entry> [Local, read, DEFAULT]
        }
        local {
            /// The items after `cursor` under `filter` (design.md 7.8), waiting up to
            /// `max_wait` (at most 10 s) for one.
            watch_next(cursor: WatchCursor, filter: Vec<WatchFilter>, max_wait: Duration) -> WatchReply
                [Local, read, max_wait + EVENT_WAIT_MARGIN]
        }
        local {
            /// A page of the journal (the stack's units or all) under
            /// `query`; going newer, waits up to `max_wait` (at most 10 s)
            /// for an entry.
            logs(query: LogQuery, max_wait: Duration) -> LogPage [Local, read, max_wait + EVENT_WAIT_MARGIN]
        }
        local {
            /// One page of a device's downsampled history (`page` `None`:
            /// the first; `experiment` `None`: the current one).
            history(device: DeviceId, experiment: Option<String>, query: HistoryQuery, page: Option<HistoryCursor>)
                -> HistoryPage [Local, read, DEFAULT]
        }
        local {
            /// A device's records (committed and in the window).
            records(device: DeviceId, experiment: Option<String>, query: RecordQuery) -> RecordPage
                [Local, read, DEFAULT]
        }
        local {
            /// SQL on the experiment database as given (design.md 7.11).
            query(experiment: Option<String>, sql: String, params: Vec<serde_json::Value>) -> QueryResult
                [Local, always, LONG]
        }
    ]
);
