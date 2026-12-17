//! LanControl: routes each program's connections out a chosen network adapter.
//!
//! Modules are added by later tasks.

// A lock guard living through a match/if-let froze the router once.
#![deny(clippy::significant_drop_in_scrutinee)]
#![warn(clippy::significant_drop_tightening)]

pub mod apps;
pub mod autostart;
mod com;
pub mod config;
pub mod deadline;
pub mod direct;
pub mod divert;
pub mod engine;
pub mod flow;
pub mod links;
pub mod logging;
pub mod meter;
pub mod net;
pub mod packet;
pub mod picker;
pub mod procs;
pub mod single_instance;
pub mod ui;
pub mod update;
pub mod usage;
pub mod winupdate;
#[cfg(test)]
pub mod testutil;
