//! # chibio-control
//!
//! Library behind the `chibio-reactor` binary: the device variable store and
//! raw adapters, the Rhai script runtime (docs/controlscripts.md; the
//! engine and the loader of a script's top level are `chibio-script`'s), the
//! experiment coordinator, the experiment database and the CSV exporter
//! (docs/design.md, "Experiments and data"), and the in-process `ReactorControl`
//! implementation. The exporter is a library module so `chibio-supervisor`
//! can call it for `ControlService::export_csv`.
//!
//! Modules: [`store`], [`adapters`], [`runtime`], [`coordinator`] and
//! [`storage`].

pub mod adapters;
pub mod coordinator;
pub mod runtime;
pub mod store;
pub mod storage;
