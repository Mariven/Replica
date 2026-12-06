//! Replica keeps files in sync between folders on one machine.
//!
//! - [`pattern`]: path patterns with variables, matching and substitution.
//! - [`side`]: sides, keys, locations, and the walk that finds the keys under a location.
//! - [`observe`]: snapshots, records, observations, and how a file changed between its record and the current observation.
//! - [`flow`]: flow statements, the closure over their edges, and the `resolve` rules.
//! - [`decide`]: the rules that decide what each location of a key should hold.
//! - [`disk`]: file operations behind a trait, with the local filesystem implementation.
//! - [`blobs`]: the content-addressed blob store.
//! - [`store`]: the SQLite state database.
//! - [`apply`]: the executor. It carries out a key's plan as file writes and database records.
//! - [`event`]: events and hooks.
//! - [`action`]: shell commands for actions and transforms.
//! - [`engine`]: cycles, discovery, reports, and read-only mode.
//! - [`config`]: loading and validating the configuration.
//! - [`watch`]: filesystem notifications for the main loop.
//! - [`dashboard`]: the loopback HTTP dashboard.
//! - [`cli`]: command-line parsing and most of the subcommands.
//! - [`service`]: the launchd service behind start, stop, and restart.

pub mod pattern;
pub mod side;
pub mod observe;
pub mod flow;
pub mod decide;
pub mod disk;
pub mod blobs;
pub mod store;
pub mod apply;
pub mod event;
pub mod action;
pub mod engine;
pub mod config;
pub mod watch;
pub mod dashboard;
pub mod cli;
pub mod service;
