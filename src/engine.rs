//! The engine runs cycles over the configured jobs. For each job it expands the sides into locations, skips the job if its roots overlap another's, and finds the keys. For each key it observes the file at each location, decides what each location should hold, and applies the plan. A key whose files all match their records is skipped. When the job is read_only, the engine reports the plan and writes nothing.
//!
//! A condition that persists across cycles, such as a conflict, is reported when it appears and again when it changes, and stays quiet in between.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash as _, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use globset::GlobMatcher;

use crate::action::{Actions, Shell, Trigger};
use crate::apply::{self, Executor};
use crate::blobs::Blobs;
use crate::decide::{Assignment, Op, Situation, Slot, decide, describe_plan};
use crate::event::{Event, Hook};
use crate::flow::{Kind, Policy};
use crate::disk::{EntryKind, Disk};
use crate::observe::{Recorded, Observation, Snapshot, Transition, classify};
use crate::side::{Key, Location, Side, discover_keys, display_names};
use crate::store::{Intent, Noted, RecordMap, Store, to_epoch_ms};

/// Set by a signal handler or a dashboard command. The engine checks it between keys and ends the cycle early when it is set.
pub static STOP: AtomicBool = AtomicBool::new(false);

// Keys for tracking job-wide conditions in `outcomes`. They start with a NUL character so they cannot collide with the canonical text of a real key.
const KEY_EXPAND: &str = "\0expand";
const KEY_OVERLAP: &str = "\0overlap";
const KEY_ROOT: &str = "\0root";
const KEY_WALK: &str = "\0walk";
const KEY_ERROR: &str = "\0error";

/// A job from the configuration, in the form the engine runs.
pub struct Job {
    pub name: String,
    pub sides: Vec<Side>,
    pub identity: BTreeSet<String>,
    pub split: BTreeSet<String>,
    pub policy: Policy,
    pub ignore: Vec<GlobMatcher>,
    pub ignore_text: Vec<String>,
    pub copy_times: bool,
    /// Whether the job's read_only starts closed.
    pub read_only_default: bool,
    /// Whether the watcher registers the job's roots.
    pub watch: bool,
    pub actions: Actions,
    /// Transform commands for each edge, keyed by (from side, to side).
    pub transforms: BTreeMap<(String, String), Shell>,
    pub log: Option<PathBuf>,
}

impl Job {
    /// A hash of the settings that affect decisions. If it differs from the stored fingerprint, the engine decides each key again instead of skipping the settled ones, until an ungated cycle stores the new fingerprint.
    pub fn fingerprint(&self) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for side in &self.sides {
            side.name.hash(&mut h);
            for loc in &side.patterns {
                loc.pattern.text().hash(&mut h);
                for v in loc.pattern.vars() {
                    for c in &v.constraints {
                        c.text().hash(&mut h);
                    }
                }
            }
        }
        self.policy.fingerprint_text().hash(&mut h);
        self.ignore_text.hash(&mut h);
        for ((a, b), s) in &self.transforms {
            (a, b, &s.text).hash(&mut h);
        }
        format!("{:016x}", h.finish())
    }
}

/// The global read_only and the per-job read_only, held in memory. While a read_only is closed, the engine still finds keys and plans, but it writes nothing to the files or the database.
#[derive(Default)]
pub struct ReadOnlyFlags {
    global: AtomicBool,
    jobs: Mutex<BTreeMap<String, bool>>,
}

impl ReadOnlyFlags {
    /// True when the global read_only is closed.
    pub fn all_read_only(&self) -> bool {
        self.global.load(Ordering::Relaxed)
    }

    /// True when the job's own read_only is closed, ignoring the global read_only.
    pub fn job_flag(&self, job: &str) -> bool {
        *self.jobs.lock().unwrap().get(job).unwrap_or(&false)
    }

    /// True when the global read_only or the job's read_only is closed.
    pub fn is_read_only(&self, job: &str) -> bool {
        self.all_read_only() || self.job_flag(job)
    }

    /// Opens or closes the global read_only in memory only.
    pub fn set_global(&self, read_only: bool) {
        self.global.store(read_only, Ordering::Relaxed);
    }

    /// Opens or closes a job's read_only in memory only.
    pub fn set_job(&self, job: &str, read_only: bool) {
        self.jobs.lock().unwrap().insert(job.into(), read_only);
    }
}

/// Runs cycles over the jobs, using the database, the blob store, and a disk for file operations.
pub struct Engine {
    pub store: Store,
    pub blobs: Blobs,
    pub disk: Box<dyn Disk>,
    pub jobs: Vec<Job>,
    pub hooks: Vec<Hook>,
    pub read_only: Arc<ReadOnlyFlags>,
    /// Paths the daemon itself writes to. No root may contain one of these paths or lie inside one.
    pub reserved: Vec<PathBuf>,
    /// The directory actions and transforms run in, which is the state folder.
    pub workdir: PathBuf,
    /// A hash of the last reported outcome for each (job, key). The engine compares new outcomes against it, so a condition that persists is reported only when it appears or changes.
    outcomes: Mutex<BTreeMap<(String, String), u64>>,
    /// Jobs whose stored fingerprint differs from the configured one. Their keys are decided in full on each cycle until an ungated cycle stores the new fingerprint.
    stale_policy: Mutex<BTreeSet<String>>,
}

/// Counts of the operations applied and the errors in a cycle.
#[derive(Debug, Default, Clone, Copy)]
pub struct CycleSummary {
    pub ops: usize,
    pub errors: usize,
}

/// The observed state of a key at each location, used by both the cycle and the report.
struct Inspection {
    situation: Situation,
    /// No location has the file.
    all_missing: bool,
    /// Each location matches its record, no hold is open on the key, and no full pass was asked for, so the key can be skipped.
    settled: bool,
}

/// The keys found for a job, along with the folders the walk could not read and the recorded keys that the patterns or the ignore list now exclude.
struct Discovery {
    keys: BTreeSet<Key>,
    failures: Vec<String>,
    dropped: Vec<Key>,
}

impl Engine {
    /// Builds an engine. A job's read_only starts closed if its configuration or its persisted flag says so.
    pub fn new(store: Store, blobs: Blobs, disk: Box<dyn Disk>, jobs: Vec<Job>, hooks: Vec<Hook>, workdir: PathBuf) -> Engine {
        let read_only = ReadOnlyFlags::default();
        let mut stale = BTreeSet::new();
        for job in &jobs {
            let persisted = store.flag(&format!("read_only.{}", job.name)).ok().flatten().unwrap_or(false);
            if job.read_only_default || persisted {
                read_only.set_job(&job.name, true);
            }
            if store.fingerprint(&job.name).ok().flatten().as_deref() != Some(job.fingerprint().as_str()) {
                stale.insert(job.name.clone());
            }
        }
        if store.flag("read_only").ok().flatten().unwrap_or(false) {
            read_only.set_global(true);
        }
        Engine { store, blobs, disk, jobs, hooks, read_only: Arc::new(read_only), reserved: Vec::new(), workdir, outcomes: Mutex::default(), stale_policy: Mutex::new(stale) }
    }

    /// Opens or closes the global read_only and persists the flag across restarts.
    pub fn set_all_read_only(&self, read_only: bool) {
        self.read_only.set_global(read_only);
        let _ = self.store.set_flag("read_only", read_only);
    }

    /// Opens or closes a job's read_only and persists the flag across restarts.
    pub fn set_job_read_only(&self, job: &str, read_only: bool) {
        self.read_only.set_job(job, read_only);
        let _ = self.store.set_flag(&format!("read_only.{job}"), read_only);
    }

    /// Passes an event to each hook.
    pub fn emit(&self, event: Event) {
        for hook in &self.hooks {
            hook(&event);
        }
    }

    /// Stores a hash of `value` under (job, key) and returns true if it differs from the last one stored, or if nothing was stored yet.
    fn changed(&self, job: &str, key: &str, value: &str) -> bool {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut h);
        let digest = h.finish();
        self.outcomes.lock().unwrap().insert((job.to_owned(), key.to_owned()), digest) != Some(digest)
    }

    /// Clears the stored outcome for (job, key), so the condition is reported again if it comes back.
    fn clear_outcome(&self, job: &str, key: &str) {
        self.outcomes.lock().unwrap().remove(&(job.to_owned(), key.to_owned()));
    }

    /// Reports and removes the intent rows left by a process that died mid-plan.
    pub fn recover(&self) -> Result<Vec<Intent>> {
        let stale = self.store.stale_intents()?;
        for intent in &stale {
            self.emit(Event::Interrupted { job: intent.job.clone(), key: intent.key.to_string(), detail: intent.detail.clone() });
            self.store.clear_intent(&intent.job, &intent.key)?;
        }
        self.blobs.clean_staging();
        Ok(stale)
    }

    /// Expands a job's sides into locations through the engine's disk.
    pub fn expand(&self, job: &Job) -> Result<Vec<Location>> {
        expand(job, self.disk.as_ref())
    }

    /// Expands each job, or only the named ones, and returns the successes and the failures separately, by job index.
    fn expand_all(&self, only: Option<&BTreeSet<String>>) -> (Vec<(usize, Vec<Location>)>, Vec<(usize, String)>) {
        let mut expanded = Vec::new();
        let mut failed = Vec::new();
        for (i, job) in self.jobs.iter().enumerate() {
            if only.is_some_and(|set| !set.contains(&job.name)) {
                continue;
            }
            match self.expand(job) {
                Ok(locations) => expanded.push((i, locations)),
                Err(e) => failed.push((i, format!("{e:#}"))),
            }
        }
        (expanded, failed)
    }

    /// Runs a cycle over all jobs, or only over the named ones.
    pub fn cycle(&self, only: Option<&BTreeSet<String>>) -> Result<CycleSummary> {
        let started = Instant::now();
        let mut summary = CycleSummary::default();
        let (expanded, failed) = self.expand_all(only);
        for (i, error) in &failed {
            let job = &self.jobs[*i].name;
            summary.errors += 1;
            if self.changed(job, KEY_EXPAND, error) {
                self.emit(Event::Errored { job: job.clone(), key: String::new(), error: error.clone() });
            }
        }
        for (i, _) in &expanded {
            self.clear_outcome(&self.jobs[*i].name, KEY_EXPAND);
        }
        // Overlaps are checked across all jobs, even ones outside this cycle, because a fan-out location in a skipped job can overlap a root in one that runs.
        let all = if only.is_some() { self.expand_all(None).0 } else { expanded.clone() };
        let conflicts = footprint_conflicts(&self.jobs, &all, &self.reserved);
        let skip: BTreeSet<usize> = conflicts.iter().flat_map(|c| c.jobs.iter().copied()).collect();
        for i in &skip {
            let job = &self.jobs[*i].name;
            let own: Vec<&str> = conflicts.iter().filter(|c| c.jobs.contains(i)).map(|c| c.message.as_str()).collect();
            if self.changed(job, KEY_OVERLAP, &own.join("\n")) {
                for message in own {
                    self.emit(Event::Errored { job: job.clone(), key: String::new(), error: message.to_owned() });
                }
            }
        }
        for (i, _) in &expanded {
            if !skip.contains(i) {
                self.clear_outcome(&self.jobs[*i].name, KEY_OVERLAP);
            }
        }
        let mut names = Vec::new();
        for (i, locations) in &expanded {
            if STOP.load(Ordering::Relaxed) {
                return Ok(summary);
            }
            if skip.contains(i) {
                summary.errors += 1;
                continue;
            }
            let job = &self.jobs[*i];
            names.push(job.name.clone());
            match self.run_job(job, locations) {
                Ok(s) => {
                    self.clear_outcome(&job.name, KEY_ERROR);
                    summary.ops += s.ops;
                    summary.errors += s.errors;
                }
                Err(e) => {
                    summary.errors += 1;
                    let error = format!("{e:#}");
                    if self.changed(&job.name, KEY_ERROR, &error) {
                        self.emit(Event::Errored { job: job.name.clone(), key: String::new(), error });
                    }
                }
            }
        }
        self.emit(Event::Cycle { jobs: names, ops: summary.ops, errors: summary.errors, millis: started.elapsed().as_millis() });
        Ok(summary)
    }

    /// Records each location's pattern in the database. If a location's pattern changed, its records are dropped, unless the job is read_only. Returns true if any location now starts without records.
    fn note_locations(&self, job: &Job, locations: &[Location]) -> Result<bool> {
        let read_only = self.read_only.is_read_only(&job.name);
        let mut fresh = false;
        for r in locations {
            match self.store.note_location(&job.name, r.id(), Path::new(r.pattern.text()))? {
                Noted::Same => {}
                // A new location has no records, so keys that are settled among the other locations must be decided again to fill it.
                // Under a read_only no files are written, so the row is removed and the location stays new until an ungated cycle fills it.
                Noted::New => {
                    fresh = true;
                    if read_only {
                        self.store.forget_location(&job.name, r.id())?;
                    }
                }
                Noted::Moved(previous) => {
                    self.emit(Event::Moved { job: job.name.clone(), location: r.id().to_owned(), from: previous.clone(), to: r.pattern.text().to_owned() });
                    if !read_only {
                        self.store.forget_location(&job.name, r.id())?;
                        fresh = true;
                    } else {
                        // Under a read_only, the old pattern is written back so the move is reported again when the read_only opens.
                        self.store.note_location(&job.name, r.id(), Path::new(&previous))?;
                    }
                }
            }
        }
        Ok(fresh)
    }

    /// Finds a job's keys from the files under each location and the keys in its records. A recorded key that the patterns or the ignore list now exclude is returned as dropped.
    fn discover(&self, job: &Job, locations: &[Location], records: &RecordMap) -> Result<Discovery> {
        let mut keys = BTreeSet::new();
        let mut failures = Vec::new();
        for r in locations {
            let found = discover_keys(r, &job.identity, &job.ignore, self.disk.as_ref())?;
            failures.extend(found.failures);
            keys.extend(found.keys);
        }
        // A key is kept if each location can place it at a path that matches its pattern and is not ignored.
        let admitted = |key: &Key| locations.iter().all(|r| match r.locate(key) {
            Ok(path) => r.pattern.matches(&path).is_some() && !r.pattern.tail(&path).is_some_and(|t| job.ignore.iter().any(|g| g.is_match(&t))),
            Err(_) => false,
        });
        keys.retain(|k| admitted(k));
        let mut dropped = Vec::new();
        for text in records.keys() {
            let key = Key::parse(text);
            if admitted(&key) {
                keys.insert(key);
            } else {
                dropped.push(key);
            }
        }
        Ok(Discovery { keys, failures, dropped })
    }

    /// A message about the first location whose root folder is missing although it has recorded files. Its volume may be unmounted, so the daemon skips the job instead of treating the files as deleted.
    fn unavailable_root(&self, locations: &[Location], records: &RecordMap) -> Option<String> {
        locations.iter().find(|r| {
            !self.disk.is_dir(r.root()) && records.values().any(|by| matches!(by.get(r.id()), Some(Recorded::Snapshot(_))))
        }).map(|r| format!("{} has records but the folder is missing; treating it as unavailable, not deleted", r.root().display()))
    }

    /// Observes a key at each location and compares each file with its record.
    fn inspect(&self, locations: &[Location], key: &Key, records: &RecordMap, unresolved: &BTreeSet<String>, full: bool) -> Result<Inspection> {
        let text = key.canonical();
        let by_location = records.get(&text);
        let mut slots = Vec::with_capacity(locations.len());
        let mut all_recorded = true;
        for r in locations {
            let recorded = by_location.and_then(|m| m.get(r.id())).cloned().unwrap_or(Recorded::None);
            let path = r.locate(key)?;
            let observation = observe(self.disk.as_ref(), &path, recorded.snapshot());
            // A location with no file and no record has nothing to decide. A file without a record is new, so the key has to be decided.
            all_recorded &= recorded.is_recorded() || observation == Observation::Missing;
            slots.push(Slot { id: r.id().to_owned(), side: r.side.clone(), path, recorded, observation });
        }
        let all_missing = slots.iter().all(|s| s.observation == Observation::Missing);
        let settled = !full && all_recorded && slots.iter().all(|s| s.transition() == Transition::Unchanged) && !unresolved.contains(&text);
        Ok(Inspection { situation: Situation { slots }, all_missing, settled })
    }

    /// Runs a job's part of the cycle. It records the locations, returns early if a root is unavailable, finds the keys, and then decides and applies each key.
    fn run_job(&self, job: &Job, locations: &[Location]) -> Result<CycleSummary> {
        let mut summary = CycleSummary::default();
        let fresh = self.note_locations(job, locations)?;
        let records = self.store.records_for(&job.name)?;
        if let Some(reason) = self.unavailable_root(locations, &records) {
            if self.changed(&job.name, KEY_ROOT, &reason) {
                self.emit(Event::Waiting { job: job.name.clone(), reason });
            }
            return Ok(summary);
        }
        self.clear_outcome(&job.name, KEY_ROOT);
        let found = self.discover(job, locations, &records)?;
        if self.changed(&job.name, KEY_WALK, &found.failures.join("\n")) {
            for f in &found.failures {
                self.emit(Event::Warned { job: job.name.clone(), key: String::new(), detail: f.clone() });
            }
        }
        let read_only = self.read_only.is_read_only(&job.name);
        if !read_only {
            for key in &found.dropped {
                self.store.forget(&job.name, key).with_context(|| format!("forgetting {key} after it left the job"))?;
            }
        }
        let stale = self.stale_policy.lock().unwrap().contains(&job.name);
        let full = stale || fresh;
        let unresolved = self.store.unresolved_for(&job.name)?;
        let names = display_names(locations);
        let name_of: BTreeMap<&str, &str> = locations.iter().zip(&names).map(|(r, n)| (r.id(), n.as_str())).collect();
        let mut changed_any = false;
        for key in &found.keys {
            if STOP.load(Ordering::Relaxed) {
                return Ok(summary);
            }
            match self.resolve_key(job, locations, key, &records, &unresolved, &name_of, full, read_only) {
                Ok(ops) => {
                    summary.ops += ops;
                    changed_any |= ops > 0;
                }
                Err(e) => {
                    summary.errors += 1;
                    let error = format!("{e:#}");
                    let text = key.to_string();
                    if self.changed(&job.name, &key.canonical(), &format!("error {error}")) {
                        self.emit(Event::Errored { job: job.name.clone(), key: text.clone(), error: error.clone() });
                        self.fire(job, Trigger::Error, &[("key", text.as_str()), ("error", error.as_str())]);
                    }
                }
            }
        }
        if stale && !read_only {
            self.store.set_fingerprint(&job.name, &job.fingerprint())?;
            self.stale_policy.lock().unwrap().remove(&job.name);
        }
        if changed_any {
            self.fire(job, Trigger::Changed, &[("ops", &summary.ops.to_string())]);
        }
        Ok(summary)
    }

    /// Runs the job's action for a trigger, if it has one, with `job` added to the variables.
    fn fire(&self, job: &Job, trigger: Trigger, vars: &[(&str, &str)]) {
        if job.actions.is_empty() {
            return;
        }
        let mut map: BTreeMap<String, String> = vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        map.insert("job".into(), job.name.clone());
        if let Some(event) = job.actions.fire(trigger, &job.name, &map, &self.workdir) {
            self.emit(event);
        }
    }

    /// Decides a key and applies the plan, or only reports it if the job is read_only. Returns the number of operations applied.
    fn resolve_key(&self, job: &Job, locations: &[Location], key: &Key, records: &RecordMap, unresolved: &BTreeSet<String>, names: &BTreeMap<&str, &str>, full: bool, read_only: bool) -> Result<usize> {
        let text = key.to_string();
        let canonical = key.canonical();
        let insp = self.inspect(locations, key, records, unresolved, full)?;
        if insp.all_missing {
            if !read_only {
                self.store.forget(&job.name, key)?;
            }
            self.clear_outcome(&job.name, &canonical);
            return Ok(0);
        }
        if insp.settled {
            self.clear_outcome(&job.name, &canonical);
            return Ok(0);
        }
        let assignment = decide(&job.policy, &insp.situation);
        let ops = assignment.ops(&insp.situation);
        let skipped_text = |a: &Assignment| a.skipped.iter().map(|(id, reason)| format!("{}: {reason}", names.get(id.as_str()).unwrap_or(&id.as_str()))).collect::<Vec<_>>();
        if read_only {
            // The held plan is reported again only if the plan or the observed content changes.
            let plan = describe_plan(names, &ops);
            let reasons = skipped_text(&assignment);
            let content: Vec<String> = insp.situation.slots.iter().map(|s| match &s.observation {
                Observation::Present(sn) => crate::observe::short_hash(&sn.hash),
                other => format!("{other:?}"),
            }).collect();
            if self.changed(&job.name, &canonical, &format!("blocked {plan}\n{}\n{}", reasons.join("\n"), content.join(" "))) {
                if !ops.is_empty() {
                    self.emit(Event::Blocked { job: job.name.clone(), key: text.clone(), detail: plan.clone() });
                    self.fire(job, Trigger::Blocked, &[("key", text.as_str()), ("plan", plan.as_str())]);
                }
                for reason in reasons {
                    self.emit(Event::Skipped { job: job.name.clone(), key: text.clone(), reason });
                }
            }
            return Ok(0);
        }
        let n = ops.len();
        let plan = describe_plan(names, &ops);
        let executor = Executor { store: &self.store, blobs: &self.blobs, disk: self.disk.as_ref() };
        let ctx = apply::Context { job: &job.name, key, locations, situation: &insp.situation, copy_times: job.copy_times, transforms: &job.transforms, workdir: &self.workdir };
        let applied = executor.apply(&ctx, &assignment)?;
        for w in applied.warnings {
            self.emit(Event::Warned { job: job.name.clone(), key: text.clone(), detail: w });
        }
        let paths: Vec<String> = applied.paths.iter().map(|p| p.display().to_string()).collect();
        if n > 0 {
            self.clear_outcome(&job.name, &canonical);
            self.emit(Event::Synced { job: job.name.clone(), key: text.clone(), ops: n, detail: plan.clone(), paths: paths.clone() });
            for (op, path) in applied.ops.iter().zip(&paths) {
                let (location, word) = match op {
                    Op::Write { to, .. } => (to.as_str(), "write"),
                    Op::Delete { at } => (at.as_str(), "delete"),
                };
                let side = locations.iter().find(|r| r.id() == location).map(|r| r.side.as_str()).unwrap_or("");
                self.fire(job, Trigger::Synced, &[("key", text.as_str()), ("path", path.as_str()), ("location", location), ("side", side), ("op", word), ("plan", plan.as_str())]);
            }
        } else if assignment.skipped.is_empty() {
            self.clear_outcome(&job.name, &canonical);
            self.emit(Event::Synced { job: job.name.clone(), key: text.clone(), ops: 0, detail: "records aligned, no files changed".into(), paths: Vec::new() });
        }
        let reasons = skipped_text(&assignment);
        if !reasons.is_empty() && self.changed(&job.name, &canonical, &format!("skipped\n{}", reasons.join("\n"))) {
            for reason in &reasons {
                self.emit(Event::Skipped { job: job.name.clone(), key: text.clone(), reason: reason.clone() });
            }
            self.fire(job, Trigger::Conflict, &[("key", text.as_str()), ("reason", reasons.join("; ").as_str())]);
        }
        Ok(n)
    }

    /// Builds a report of each job by inspecting its keys the same way a cycle does, without writing anything.
    pub fn report(&self) -> Report {
        let (expanded, failed) = self.expand_all(None);
        let conflicts = footprint_conflicts(&self.jobs, &expanded, &self.reserved);
        let mut jobs = Vec::new();
        for (i, job) in self.jobs.iter().enumerate() {
            let failed_with = |error: String| JobReport {
                name: job.name.clone(), sides: Vec::new(), locations: Vec::new(), rows: Vec::new(),
                read_only: self.read_only.job_flag(&job.name), unavailable: None, warnings: Vec::new(), error: Some(error),
            };
            let overlaps: Vec<&str> = conflicts.iter().filter(|c| c.jobs.contains(&i)).map(|c| c.message.as_str()).collect();
            if !overlaps.is_empty() {
                jobs.push(failed_with(overlaps.join("; ")));
                continue;
            }
            let Some((_, locations)) = expanded.iter().find(|(j, _)| *j == i) else {
                let error = failed.iter().find(|(j, _)| *j == i).map(|(_, e)| e.clone()).unwrap_or_else(|| "could not expand sides".into());
                jobs.push(failed_with(error));
                continue;
            };
            match self.report_job(job, locations) {
                Ok(r) => jobs.push(r),
                Err(e) => jobs.push(failed_with(format!("{e:#}"))),
            }
        }
        Report { jobs, all_read_only: self.read_only.all_read_only() }
    }

    /// Builds the report for a job: its sides, its locations, and a row for each key with the plan for the next cycle.
    fn report_job(&self, job: &Job, locations: &[Location]) -> Result<JobReport> {
        let sides = job.sides.iter().map(|s| {
            let mut notes = Vec::new();
            if s.patterns.len() > 1 {
                notes.push(format!("{} patterns", s.patterns.len()));
            }
            let fan: Vec<String> = s.var_names().intersection(&job.split).cloned().collect();
            if !fan.is_empty() {
                notes.push(format!("one location per {}", fan.join(", ")));
            }
            SideView { name: s.name.clone(), notes }
        }).collect();
        let names = display_names(locations);
        let views: Vec<LocationView> = locations.iter().zip(&names).map(|(r, name)| LocationView {
            side: r.side.clone(), id: r.id().to_owned(), name: name.clone(), root: r.root().to_path_buf(),
            root_exists: self.disk.is_dir(r.root()), pattern: r.pattern.text().to_owned(),
        }).collect();
        let records = self.store.records_for(&job.name)?;
        let read_only = self.read_only.job_flag(&job.name);
        if let Some(reason) = self.unavailable_root(locations, &records) {
            return Ok(JobReport { name: job.name.clone(), sides, locations: views, rows: Vec::new(), read_only, unavailable: Some(reason), warnings: Vec::new(), error: None });
        }
        let found = self.discover(job, locations, &records)?;
        let unresolved = self.store.unresolved_for(&job.name)?;
        // Each key is decided in full under the same conditions as in a cycle: the policy changed, or the database has not seen one of the locations.
        let mut full = self.stale_policy.lock().unwrap().contains(&job.name);
        for r in locations {
            full |= !self.store.location_known(&job.name, r.id())?;
        }
        let name_of: BTreeMap<&str, &str> = locations.iter().zip(&names).map(|(r, n)| (r.id(), n.as_str())).collect();
        let mut rows = Vec::new();
        for key in &found.keys {
            let insp = self.inspect(locations, key, &records, &unresolved, full)?;
            let cells = insp.situation.slots.iter().map(|s| CellView { observation: s.observation.clone(), transition: s.transition() }).collect();
            let (plan, note) = if insp.settled || insp.all_missing {
                (Vec::new(), None)
            } else {
                let assignment = decide(&job.policy, &insp.situation);
                let ops = assignment.ops(&insp.situation);
                let note = (!assignment.skipped.is_empty()).then(|| {
                    assignment.skipped.iter().map(|(id, reason)| format!("{}: {reason}", name_of.get(id.as_str()).unwrap_or(&id.as_str()))).collect::<Vec<_>>().join("; ")
                });
                (ops, note)
            };
            let plan_text = describe_plan(&name_of, &plan);
            rows.push(RowView { key: key.to_string(), cells, plan, plan_text, note });
        }
        Ok(JobReport { name: job.name.clone(), sides, locations: views, rows, read_only, unavailable: None, warnings: found.failures, error: None })
    }
}

/// Expands a job's sides into locations through a disk.
pub fn expand(job: &Job, disk: &dyn Disk) -> Result<Vec<Location>> {
    let mut out = Vec::new();
    for side in &job.sides {
        out.extend(side.expand(&job.identity, disk)?);
    }
    Ok(out)
}

/// Observes the file at a path. If its size and mtime match the record to the millisecond, the recorded hash is reused instead of reading the file.
pub fn observe(disk: &dyn Disk, path: &Path, record: Option<&Snapshot>) -> Observation {
    let meta = match disk.stat(path) {
        Ok(Some(m)) => m,
        Ok(None) => return Observation::Missing,
        Err(e) => return Observation::Unreadable(e.to_string()),
    };
    if meta.kind != EntryKind::File {
        return Observation::Unreadable(format!("{} is not a regular file", path.display()));
    }
    if let Some(r) = record {
        if to_epoch_ms(r.mtime) == to_epoch_ms(meta.mtime) && r.size == meta.size {
            return Observation::Present(Snapshot { mtime: meta.mtime, size: meta.size, hash: r.hash });
        }
    }
    let hashed = disk.open(path).and_then(|mut f| {
        let mut hasher = blake3::Hasher::new();
        std::io::copy(&mut f, &mut hasher)?;
        Ok(*hasher.finalize().as_bytes())
    });
    match hashed {
        Ok(hash) => Observation::Present(Snapshot { mtime: meta.mtime, size: meta.size, hash }),
        Err(e) => Observation::Unreadable(e.to_string()),
    }
}

/// Classifies a slot's transition, for the dashboard.
pub fn transition_of(recorded: &Recorded, observation: &Observation) -> Transition {
    classify(recorded, observation)
}

/// An overlap between two location footprints, or between a footprint and a reserved path.
pub struct Conflict {
    /// The jobs involved, as indexes into the engine's job list.
    pub jobs: Vec<usize>,
    pub message: String,
    /// True if the overlap is with a reserved path instead of another location.
    pub reserved: bool,
}

/// Finds each pair of location footprints where one lies inside the other, and each footprint that overlaps a reserved path.
pub fn footprint_conflicts(jobs: &[Job], expanded: &[(usize, Vec<Location>)], reserved: &[PathBuf]) -> Vec<Conflict> {
    let mut items: Vec<(PathBuf, usize, &Location)> = expanded.iter().flat_map(|(i, rs)| rs.iter().map(move |r| (r.pattern.footprint(), *i, r))).collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    for (i, (fa, ra, a)) in items.iter().enumerate() {
        // The list is sorted, so footprints under fa come right after it and the scan can stop at the first one outside it.
        for (fb, rb, b) in items[i + 1..].iter().take_while(|(fb, _, _)| fb.starts_with(fa)) {
            out.push(Conflict {
                jobs: if ra == rb { vec![*ra] } else { vec![(*ra).min(*rb), (*ra).max(*rb)] },
                message: format!("overlapping roots: {} ({}/{}) and {} ({}/{})", fa.display(), jobs[*ra].name, a.id(), fb.display(), jobs[*rb].name, b.id()),
                reserved: false,
            });
        }
        for r in reserved {
            if r.starts_with(fa) || fa.starts_with(r) {
                out.push(Conflict {
                    jobs: vec![*ra],
                    message: format!("{} ({}/{}) overlaps {}, which location itself writes", fa.display(), jobs[*ra].name, a.id(), r.display()),
                    reserved: true,
                });
            }
        }
    }
    out
}

/// A problem found by `check`, with a flag for whether it involves a reserved path.
pub struct Problem {
    pub message: String,
    pub reserved: bool,
}

/// Expands each job and lists the expansion failures and overlapping footprints. The check subcommand and the daemon's startup both use it.
pub fn check(jobs: &[Job], reserved: &[PathBuf], disk: &dyn Disk) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut expanded = Vec::new();
    for (i, job) in jobs.iter().enumerate() {
        match expand(job, disk) {
            Ok(rs) => expanded.push((i, rs)),
            Err(e) => problems.push(Problem { message: format!("{}: {e:#}", job.name), reserved: false }),
        }
    }
    problems.extend(footprint_conflicts(jobs, &expanded, reserved).into_iter().map(|c| Problem { message: c.message, reserved: c.reserved }));
    problems
}

/// The state of each job, with the global read_only.
pub struct Report {
    pub jobs: Vec<JobReport>,
    pub all_read_only: bool,
}

/// The state of a job. The variants run from worst to best, so the minimum across jobs gives the overall state.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum JobState {
    Error,
    /// A root with recorded files is missing, so the job is skipped until it comes back.
    Unavailable,
    /// Some keys await a sync.
    Waiting(usize),
    /// Some keys have plans, but a read_only holds them back.
    Blocked(usize),
    /// Part of a tree could not be read.
    Degraded,
    /// A configured folder does not exist yet.
    FolderMissing,
    InSync,
}

impl JobState {
    /// The state's name in `status.json`.
    pub fn word(&self) -> &'static str {
        match self {
            JobState::Error => "error",
            JobState::Unavailable => "unavailable",
            JobState::Waiting(_) => "waiting",
            JobState::Blocked(_) => "blocked",
            JobState::Degraded => "degraded",
            JobState::FolderMissing => "folder missing",
            JobState::InSync => "in sync",
        }
    }
}

/// The report for a job, as the dashboard shows it.
pub struct JobReport {
    pub name: String,
    pub sides: Vec<SideView>,
    pub locations: Vec<LocationView>,
    pub rows: Vec<RowView>,
    pub read_only: bool,
    pub unavailable: Option<String>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

impl JobReport {
    /// Counts the rows waiting a sync and the rows a read_only holds back, in that order. Only rows with a plan can be held. A row with a hold note and no plan counts as waiting whether the read_only is open or closed.
    pub fn counts(&self, all_read_only: bool) -> (usize, usize) {
        let read_only = all_read_only || self.read_only;
        let planned = self.rows.iter().filter(|r| !r.plan.is_empty()).count();
        let noted = self.rows.iter().filter(|r| r.plan.is_empty() && r.note.is_some()).count();
        if read_only { (noted, planned) } else { (planned + noted, 0) }
    }

    /// The job's overall state, taken from the worst condition that applies.
    pub fn state(&self, all_read_only: bool) -> JobState {
        if self.error.is_some() {
            return JobState::Error;
        }
        if self.unavailable.is_some() {
            return JobState::Unavailable;
        }
        let (waiting, held) = self.counts(all_read_only);
        if waiting > 0 {
            return JobState::Waiting(waiting);
        }
        if held > 0 {
            return JobState::Blocked(held);
        }
        if !self.warnings.is_empty() {
            return JobState::Degraded;
        }
        if self.locations.iter().any(|r| !r.root_exists) {
            return JobState::FolderMissing;
        }
        JobState::InSync
    }
}

/// A side as the dashboard lists it.
pub struct SideView {
    pub name: String,
    pub notes: Vec<String>,
}

/// A location, shown as a column on the dashboard.
pub struct LocationView {
    pub side: String,
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub root_exists: bool,
    pub pattern: String,
}

/// A key's row on the dashboard: a cell for each location, the plan for the next cycle, and a note explaining any hold.
pub struct RowView {
    pub key: String,
    pub cells: Vec<CellView>,
    pub plan: Vec<Op>,
    pub plan_text: String,
    pub note: Option<String>,
}

impl RowView {
    /// True if the row has a plan or a hold note.
    pub fn needs_attention(&self) -> bool {
        !self.plan.is_empty() || self.note.is_some()
    }
}

/// A cell holds the observation at a location and the transition from its recorded.
pub struct CellView {
    pub observation: Observation,
    pub transition: Transition,
}

/// The kinds of change the flow carries into a side, for the explain command.
pub fn incoming_kinds(policy: &Policy, side: &str) -> Vec<Kind> {
    Kind::ALL.into_iter().filter(|k| policy.flow.has_incoming(*k, side)).collect()
}

/// Fails if the configuration defines no jobs.
pub fn ensure_jobs(jobs: &[Job]) -> Result<()> {
    if jobs.is_empty() {
        bail!("the configuration defines no jobs");
    }
    Ok(())
}
