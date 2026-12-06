//! Events that the engine reports while it works. Each event goes to the hooks. Hooks write log lines, update the counters, and fill the dashboard's list of recent events.

use std::time::SystemTime;

/// Something that happened during a cycle, tied to a job and, where it applies, to a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Replica applied the plan for a key. `detail` describes the operations, `ops` counts them, and `paths` lists the files written or deleted.
    Synced { job: String, key: String, ops: usize, detail: String, paths: Vec<String> },
    /// Read-only mode blocked the plan for a key.
    Blocked { job: String, key: String, detail: String },
    /// Replica skipped a location of the key. `reason` gives the cause: an unreadable file, or a conflict that the `resolve` rules leave undecided.
    Skipped { job: String, key: String, reason: String },
    /// Replica is waiting to sync the whole job. `reason` gives the cause, such as a missing folder for a location with records.
    Waiting { job: String, reason: String },
    /// Nonfatal problem, such as a failure during the walk over a location's files. Replica reports it and keeps the job running.
    Warned { job: String, key: String, detail: String },
    /// Replica failed to decide or apply a key. `key` is empty when the whole job failed.
    Errored { job: String, key: String, error: String },
    /// Journal row left behind by an earlier run that stopped partway through a plan.
    Interrupted { job: String, key: String, detail: String },
    /// Pattern of a location changed since replica made its records.
    Moved { job: String, location: String, from: String, to: String },
    /// Replica ran an action. `ok` is false if the command failed to start, exited nonzero, or timed out.
    Action { job: String, name: String, ok: bool, detail: String },
    /// Change under one of a job's roots, reported by the watcher.
    Watched { job: String, path: String },
    /// Replica finished a cycle over the listed jobs.
    Cycle { jobs: Vec<String>, ops: usize, errors: usize, millis: u128 },
}

/// Color of an event in logs and on the dashboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Neutral,
    Warn,
    Bad,
}

impl Event {
    /// Job of the event, or an empty string for a cycle event.
    pub fn job(&self) -> &str {
        match self {
            Event::Synced { job, .. } | Event::Blocked { job, .. } | Event::Skipped { job, .. } | Event::Waiting { job, .. }
            | Event::Warned { job, .. } | Event::Errored { job, .. } | Event::Interrupted { job, .. } | Event::Moved { job, .. }
            | Event::Action { job, .. } | Event::Watched { job, .. } => job,
            Event::Cycle { .. } => "",
        }
    }

    /// Key of the event, or an empty string when the event concerns the whole job.
    pub fn key(&self) -> &str {
        match self {
            Event::Synced { key, .. } | Event::Blocked { key, .. } | Event::Skipped { key, .. } | Event::Warned { key, .. } | Event::Errored { key, .. } | Event::Interrupted { key, .. } => key,
            _ => "",
        }
    }

    /// Short name for the kind of event, such as `synced` or `blocked`.
    pub fn kind(&self) -> &'static str {
        match self {
            Event::Synced { .. } => "synced",
            Event::Blocked { .. } => "blocked",
            Event::Skipped { .. } => "skipped",
            Event::Waiting { .. } => "waiting",
            Event::Warned { .. } => "warning",
            Event::Errored { .. } => "error",
            Event::Interrupted { .. } => "interrupted",
            Event::Moved { .. } => "moved",
            Event::Action { .. } => "action",
            Event::Watched { .. } => "watched",
            Event::Cycle { .. } => "cycle",
        }
    }

    /// Tone for coloring the event.
    pub fn tone(&self) -> Tone {
        match self {
            Event::Synced { .. } => Tone::Ok,
            Event::Blocked { .. } | Event::Watched { .. } | Event::Cycle { .. } => Tone::Neutral,
            Event::Skipped { .. } | Event::Waiting { .. } | Event::Warned { .. } | Event::Moved { .. } => Tone::Warn,
            Event::Action { ok: true, .. } => Tone::Ok,
            Event::Action { ok: false, .. } | Event::Errored { .. } | Event::Interrupted { .. } => Tone::Bad,
        }
    }

    /// Message for the event, without the job or key.
    pub fn text(&self) -> String {
        match self {
            Event::Synced { detail, .. } => format!("synced: {detail}"),
            Event::Blocked { detail, .. } => format!("blocked by read-only mode: would {detail}"),
            Event::Skipped { reason, .. } => format!("skipped: {reason}"),
            Event::Waiting { reason, .. } => format!("waiting: {reason}"),
            Event::Warned { detail, .. } => format!("warning: {detail}"),
            Event::Errored { error, .. } => format!("error: {error}"),
            Event::Interrupted { detail, .. } => format!("interrupted the last time replica ran: {detail}"),
            Event::Moved { location, from, to, .. } => format!("location {location} moved from {from} to {to}. Unless read-only mode is on, replica drops its old records and treats it as a new location"),
            Event::Action { name, ok, detail, .. } => format!("action {name} {}: {detail}", if *ok { "ran" } else { "failed" }),
            Event::Watched { path, .. } => format!("change noticed at {path}"),
            Event::Cycle { jobs, ops, errors, millis } => format!("synced {} in {millis}ms with {} and {}", crate::dashboard::plural(jobs.len(), "job"), crate::dashboard::plural(*ops, "file operation"), crate::dashboard::plural(*errors, "error")),
        }
    }
}

/// Callback for the engine to call with each event it emits.
pub type Hook = Box<dyn Fn(&Event) + Send + Sync>;

/// Event paired with the time it was emitted, for the dashboard's list of recent events.
#[derive(Clone, Debug)]
pub struct Stamped {
    pub at: SystemTime,
    pub event: Event,
}

impl Stamped {
    /// Stamp an event with the current time.
    pub fn now(event: &Event) -> Stamped {
        Stamped { at: SystemTime::now(), event: event.clone() }
    }
}
