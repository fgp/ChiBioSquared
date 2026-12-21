//! # chibio-control
//!
//! Library behind the `chibio-reactor` binary: the device variable store and
//! raw adapters, the Rhai script runtime (docs/controlscripts.md; the
//! engine and the loader of a script's top level are `chibio-script`'s), the
//! reactor (its lifecycle, and its owner threads' data streams to the
//! datalogger, docs/datasink.md), and the
//! in-process `ReactorControl` implementation. The reactor links no SQLite:
//! the datalogger writes the experiment database, the manager owns the
//! experiment folders and the export (`chibio_manager::storage`).
//!
//! Modules: [`store`], [`adapters`], [`runtime`] and [`reactor`].

pub mod adapters;
pub mod reactor;
pub mod runtime;
pub mod store;
