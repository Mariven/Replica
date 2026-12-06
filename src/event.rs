//! Events the engine reports as it works. Each event goes to the hooks, which write log lines, update the counters, and fill the dashboard's list of recent events.

use std::time::SystemTime;

/// Something that happened during a cycle, tied to a job and, where it applies, to a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A key's plan was applied. `detail` describes the operations, `ops` counts them, and `paths` lists the files written or deleted.
    Synced { job: String, key: String, ops: usize, detail: String, paths: Vec<String> },
    /// The key has a plan, but a closed read_only holds it back.
    Blocked { job: String, key: String, detail: String },
    /// A location of the key is held. `reason` says why: a conflict that no resolver rule decides, or an unreadable file.
    Skipped { job: String, key: String, reason: String },
    /// The whole job is waiting. `reason` says why, for example a missing folder for a location that has records.
    Waiting { job: String, reason: String },
    /// A problem that is reported but leaves the job running, such as a failure during the key walk.
    Warned { job: String, key: String, detail: String },
    /// Deciding or applying a key failed. The key is empty if the job failed as a whole.
    Errored { job: String, key: String, error: String },
    /// An intent row left by a process that died while applying a plan.
    Interrupted { job: String, key: String, detail: String },
    /// The pattern behind a location's id has changed since its records were made.
    Moved { job: String, location: String, from: String, to: String },
    /// An action ran. `ok` is false if the command failed to start, exited nonzero, or timed out.
    Action { job: String, name: String, ok: bool, detail: String },
    /// The watcher reported a change under a job's roots.
    Watched { job: String, path: String },
    /// A cycle over the listed jobs finished.
    Cycle { jobs: Vec<String>, ops: usize, errors: usize, millis: u128 },
}

/// The color an event gets in logs and on the dashboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Neutral,
    Warn,
    Bad,
}

impl Event {
    /// The event's job, or an empty string for a cycle event.
    pub fn job(&self) -> &str {
        match self {
            Event::Synced { job, .. } | Event::Blocked { job, .. } | Event::Skipped { job, .. } | Event::Waiting { job, .. }
            | Event::Warned { job, .. } | Event::Errored { job, .. } | Event::Interrupted { job, .. } | Event::Moved { job, .. }
            | Event::Action { job, .. } | Event::Watched { job, .. } => job,
            Event::Cycle { .. } => "",
        }
    }

    /// The event's key, or an empty string if the event is about the job as a whole.
    pub fn key(&self) -> &str {
        match self {
            Event::Synced { key, .. } | Event::Blocked { key, .. } | Event::Skipped { key, .. } | Event::Warned { key, .. } | Event::Errored { key, .. } | Event::Interrupted { key, .. } => key,
            _ => "",
        }
    }

    /// One or two words for the kind of event.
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

    /// The tone used to color the event.
    pub fn tone(&self) -> Tone {
        match self {
            Event::Synced { .. } => Tone::Ok,
            Event::Blocked { .. } | Event::Watched { .. } | Event::Cycle { .. } => Tone::Neutral,
            Event::Skipped { .. } | Event::Waiting { .. } | Event::Warned { .. } | Event::Moved { .. } => Tone::Warn,
            Event::Action { ok: true, .. } => Tone::Ok,
            Event::Action { ok: false, .. } | Event::Errored { .. } | Event::Interrupted { .. } => Tone::Bad,
        }
    }

    /// The event's message, without the job or key.
    pub fn text(&self) -> String {
        match self {
            Event::Synced { detail, .. } => format!("synced: {detail}"),
            Event::Blocked { detail, .. } => format!("blocked by read-only mode: would {detail}"),
            Event::Skipped { reason, .. } => format!("skipped: {reason}"),
            Event::Waiting { reason, .. } => format!("waiting: {reason}"),
            Event::Warned { detail, .. } => format!("warning: {detail}"),
            Event::Errored { error, .. } => format!("error: {error}"),
            Event::Interrupted { detail, .. } => format!("interrupted the last time replica ran: {detail}"),
            Event::Moved { location, from, to, .. } => format!("location {location} moved from {from} to {to}, so replica starts its records for it over"),
            Event::Action { name, ok, detail, .. } => format!("action {name} {}: {detail}", if *ok { "ran" } else { "failed" }),
            Event::Watched { path, .. } => format!("change noticed at {path}"),
            Event::Cycle { jobs, ops, errors, millis } => format!("synced {} in {millis}ms with {} and {}", crate::dashboard::plural(jobs.len(), "job"), crate::dashboard::plural(*ops, "file operation"), crate::dashboard::plural(*errors, "error")),
        }
    }
}

/// A callback the engine calls with each event it emits.
pub type Hook = Box<dyn Fn(&Event) + Send + Sync>;

/// An event and the time it was emitted, as kept in the dashboard's list of recent events.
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
