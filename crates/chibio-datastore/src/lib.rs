//! The datastore (docs/proposal-rpc-redesign.md, section 6;
//! docs/proposal-data-collector.md, section 3), without its transport.
//!
//! | Module | Content |
//! |---|---|
//! | [`db`] | the write side of the experiment database: [`db::ExperimentDb`], [`db::ReactorDb`], [`db::SupervisorDb`], the schema |

pub mod db;
