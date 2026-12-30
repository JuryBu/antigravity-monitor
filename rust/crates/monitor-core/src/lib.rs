#![recursion_limit = "256"]

//! Antigravity Monitor native Rust core engine (`monitor-core`).

pub mod adaptive_steps;
pub mod config;
pub mod constants;
pub mod diagnostics;
pub mod engine;
pub mod formatting;
pub mod freshness_stats;
pub mod ledger;
pub mod log_tailer;
pub mod models;
pub mod paths;
pub mod protobuf;
pub mod quota;
pub mod serializers;
pub mod slot_manager;
pub mod sqlite_reader;
pub mod startup;
pub mod step_classifier;
pub mod transcripts;
pub mod updater;
pub mod version;
pub mod winhttp;
