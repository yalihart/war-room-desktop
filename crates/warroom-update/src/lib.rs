//! War Room auto-updater. No Slint and no app types in here: the app crate wires it.
//!
//! Hard rules this crate keeps: one plain unauthenticated GET per check (no IDs, no token), a timeout on every network
//! call, capped backoff, nothing signed or hashed wrongly is ever installed, and nothing here is on the alert path.

pub mod config;
pub mod controller;
pub mod download;
pub mod github;
pub mod install;
pub mod manifest;
pub mod prio;
pub mod schedule;
pub mod state;
pub mod version;
