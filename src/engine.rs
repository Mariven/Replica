//! Engine for running sync cycles over the configured jobs.
//!
//! For each job, the engine expands the sides into locations, skips the job if its roots overlap another job's roots, and finds the keys.
//! For each key, it observes the file at each location, decides what each location should hold, and applies the plan. Keys whose files all match their records are left alone.
//! While a job is read-only, the engine reports the plan and changes no files.
//!
//! Conditions lasting across cycles, such as a conflict, get reported when they appear and again when they change. Between those moments the engine stays quiet about them.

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

/// Set by a signal handler or a dashboard command. Between keys, the engine checks this flag and ends the cycle early once it is set.
pub static STOP: AtomicBool = AtomicBool::new(false);

// Keys for tracking job-wide conditions in `outcomes`. A leading NUL character keeps them apart from the canonical text of real keys.
const KEY_EXPAND: &str = "\0expand";
const KEY_OVERLAP: &str = "\0overlap";
const KEY_ROOT: &str = "\0root";
const KEY_WALK: &str = "\0walk";
const KEY_ERROR: &str = "\0error";

/// Configured job, in the form the engine runs.
pub struct Job {
    pub name: String,
    pub sides: Vec<Side>,
    pub identity: BTreeSet<String>,
    pub split: BTreeSet<String>,
    pub policy: Policy,
    pub ignore: Vec<GlobMatcher>,
    pub ignore_text: Vec<String>,
    pub copy_times: bool,
    /// True if the job starts in read-only mode.
    pub read_only_default: bool,
    /// True if the watcher registers the job's roots.
    pub watch: bool,
    pub actions: Actions,
    /// Transform commands for each edge, keyed by (from side, to side).
    pub transforms: BTreeMap<(String, String), Shell>,
    pub log: Option<PathBuf>,
}

impl Job {
    /// Hash the settings that affect decisions. When the hash differs from the stored fingerprint, the engine decides each key again, settled keys included. Once a cycle runs outside read-only mode, it stores the new fingerprint.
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

/// Read-only flags kept in memory, for all jobs and for each job. While read-only mode is on, the engine still finds keys and makes plans, but it changes no files and writes nothing to the database.
#[derive(Default)]
pub struct ReadOnlyFlags {
    global: AtomicBool,
    jobs: Mutex<BTreeMap<String, bool>>,
}

impl ReadOnlyFlags {
    /// True when read-only mode is on for all jobs.
    pub fn all_read_only(&self) -> bool {
        self.global.load(Ordering::Relaxed)
    }

    /// True when read-only mode is on for this job itself. This check leaves out the setting for all jobs.
    pub fn job_flag(&self, job: &str) -> bool {
        *self.jobs.lock().unwrap().get(job).unwrap_or(&false)
    }

    /// True when read-only mode is on for this job, either directly or through the setting for all jobs.
    pub fn is_read_only(&self, job: &str) -> bool {
        self.all_read_only() || self.job_flag(job)
    }

    /// Turn read-only mode on or off for all jobs, in memory only.
    pub fn set_global(&self, read_only: bool) {
        self.global.store(read_only, Ordering::Relaxed);
    }

    /// Turn read-only mode on or off for a job, in memory only.
    pub fn set_job(&self, job: &str, read_only: bool) {
        self.jobs.lock().unwrap().insert(job.into(), read_only);
    }
}

/// Engine for running cycles over the jobs. It works through the database, the blob store, and a disk for file operations.
pub struct Engine {
    pub store: Store,
    pub blobs: Blobs,
    pub disk: Box<dyn Disk>,
    pub jobs: Vec<Job>,
    pub hooks: Vec<Hook>,
    pub read_only: Arc<ReadOnlyFlags>,
    /// Paths where replica writes its own data. A root that contains one of these paths, or lies inside one, counts as an overlap.
    pub reserved: Vec<PathBuf>,
    /// Working directory for actions and transforms: the state folder.
    pub workdir: PathBuf,
    /// Hash of the last reported outcome for each (job, key). By comparing new outcomes against these hashes, the engine reports a lasting condition only when it appears or changes.
    outcomes: Mutex<BTreeMap<(String, String), u64>>,
    /// Jobs with a stored fingerprint different from the configured one. Each cycle decides all of their keys until a cycle outside read-only mode stores the new fingerprint.
    stale_policy: Mutex<BTreeSet<String>>,
}

/// Operation and error counts for a cycle.
#[derive(Debug, Default, Clone, Copy)]
pub struct CycleSummary {
    pub ops: usize,
    pub errors: usize,
}

/// Observed state of a key at each location, for use by both the cycle and the report.
struct Inspection {
    situation: Situation,
    /// True if the file is missing at each location.
    all_missing: bool,
    /// True if the cycle can leave the key alone: each location matches its record, the key has no unresolved marks, and no full pass is due.
    settled: bool,
}

/// Keys found for a job, plus the folders the walk failed to read and the recorded keys now excluded by the patterns or the ignore list.
struct Discovery {
    keys: BTreeSet<Key>,
    failures: Vec<String>,
    dropped: Vec<Key>,
}

impl Engine {
    /// Build an engine. A job starts in read-only mode if its configuration or its saved flag turns read-only mode on.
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

    /// Turn read-only mode on or off for all jobs, and save the flag for later restarts.
    pub fn set_all_read_only(&self, read_only: bool) {
        self.read_only.set_global(read_only);
        let _ = self.store.set_flag("read_only", read_only);
    }

    /// Turn read-only mode on or off for a job, and save the flag for later restarts.
    pub fn set_job_read_only(&self, job: &str, read_only: bool) {
        self.read_only.set_job(job, read_only);
        let _ = self.store.set_flag(&format!("read_only.{job}"), read_only);
    }

    /// Pass an event to each hook.
    pub fn emit(&self, event: Event) {
        for hook in &self.hooks {
            hook(&event);
        }
    }

    /// Store a hash of `value` under (job, key). Return true if the hash differs from the previous one or if there was no previous one.
    fn changed(&self, job: &str, key: &str, value: &str) -> bool {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut h);
        let digest = h.finish();
        self.outcomes.lock().unwrap().insert((job.to_owned(), key.to_owned()), digest) != Some(digest)
    }

    /// Clear the stored outcome for (job, key). A condition that returns afterward gets reported again.
    fn clear_outcome(&self, job: &str, key: &str) {
        self.outcomes.lock().unwrap().remove(&(job.to_owned(), key.to_owned()));
    }

    /// Report each interrupted plan left in the journal by an earlier process, and remove its row. Staged blobs from that process are cleaned up as well.
    pub fn recover(&self) -> Result<Vec<Intent>> {
        let stale = self.store.unfinished_intents()?;
        for intent in &stale {
            self.emit(Event::Interrupted { job: intent.job.clone(), key: intent.key.to_string(), detail: intent.detail.clone() });
            self.store.clear_intent(&intent.job, &intent.key)?;
        }
        self.blobs.clean_staging();
        Ok(stale)
    }

    /// Expand a job's sides into locations through the engine's disk.
    pub fn expand(&self, job: &Job) -> Result<Vec<Location>> {
        expand(job, self.disk.as_ref())
    }

    /// Expand each job, or the named jobs alone, and return the successes and failures as separate lists keyed by job index.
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

    /// Run a cycle over all jobs, or over the named jobs alone.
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
        // Check overlaps across all jobs, including jobs outside this cycle. A split location in a job left out of this cycle can still overlap a root in a job that runs.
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

    /// Save each location's pattern in the database. When a location's pattern changed, drop its records, unless the job is read-only. Return true if some location now starts without records.
    fn note_locations(&self, job: &Job, locations: &[Location]) -> Result<bool> {
        let read_only = self.read_only.is_read_only(&job.name);
        let mut fresh = false;
        for r in locations {
            match self.store.note_location(&job.name, r.id(), Path::new(r.pattern.text()))? {
                Noted::Same => {}
                // New locations have no records. Keys settled among the other locations need deciding again to fill the new one.
                // In read-only mode, forget the row again. That way the location stays new until a cycle outside read-only mode fills it.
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
                        // In read-only mode, write the old pattern back. Replica then reports the move again once read-only mode is off.
                        self.store.note_location(&job.name, r.id(), Path::new(&previous))?;
                    }
                }
            }
        }
        Ok(fresh)
    }

    /// Find a job's keys from the files under each location and from its records. Recorded keys now excluded by the patterns or the ignore list go in the dropped list.
    fn discover(&self, job: &Job, locations: &[Location], records: &RecordMap) -> Result<Discovery> {
        let mut keys = BTreeSet::new();
        let mut failures = Vec::new();
        for r in locations {
            let found = discover_keys(r, &job.identity, &job.ignore, self.disk.as_ref())?;
            failures.extend(found.failures);
            keys.extend(found.keys);
        }
        // Keep a key if each location can place it at a path matching its pattern and outside the ignore list.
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

    /// Return a message for the first location with recorded files and a missing root folder. The volume may be unmounted. In that case the job waits for the folder instead of recording the files as deleted.
    fn unavailable_root(&self, locations: &[Location], records: &RecordMap) -> Option<String> {
        locations.iter().find(|r| {
            !self.disk.is_dir(r.root()) && records.values().any(|by| matches!(by.get(r.id()), Some(Recorded::Snapshot(_))))
        }).map(|r| format!("{} has recorded files, but the folder is missing. Replica waits for it to come back instead of treating the files as deleted.", r.root().display()))
    }

    /// Observe a key at each location and compare each file with its record.
    fn inspect(&self, locations: &[Location], key: &Key, records: &RecordMap, unresolved: &BTreeSet<String>, full: bool) -> Result<Inspection> {
        let text = key.canonical();
        let by_location = records.get(&text);
        let mut slots = Vec::with_capacity(locations.len());
        let mut all_recorded = true;
        for r in locations {
            let recorded = by_location.and_then(|m| m.get(r.id())).cloned().unwrap_or(Recorded::None);
            let path = r.locate(key)?;
            let observation = observe(self.disk.as_ref(), &path, recorded.snapshot());
            // Locations with no file and no record need no decision. A file without a record is new. Its key then needs a decision.
            all_recorded &= recorded.is_recorded() || observation == Observation::Missing;
            slots.push(Slot { id: r.id().to_owned(), side: r.side.clone(), path, recorded, observation });
        }
        let all_missing = slots.iter().all(|s| s.observation == Observation::Missing);
        let settled = !full && all_recorded && slots.iter().all(|s| s.transition() == Transition::Unchanged) && !unresolved.contains(&text);
        Ok(Inspection { situation: Situation { slots }, all_missing, settled })
    }

    /// Run a job's part of the cycle:
    /// 1. Save the locations.
    /// 2. Return early if a root is unavailable.
    /// 3. Find the keys.
    /// 4. Decide and apply each key.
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

    /// Run the job's action for a trigger, if it has one, with `job` added to the variables.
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

    /// Decide a key and apply the plan. In read-only mode, report the plan instead. Return the number of operations applied.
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
            // Report a blocked plan again only when the plan or the observed content changes.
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
            self.emit(Event::Synced { job: job.name.clone(), key: text.clone(), ops: 0, detail: "only the records changed".into(), paths: Vec::new() });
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

    /// Build a report of each job by inspecting its keys as a cycle does, with nothing written.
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
                let error = failed.iter().find(|(j, _)| *j == i).map(|(_, e)| e.clone()).unwrap_or_else(|| "failed to expand sides".into());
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

    /// Build the report for a job: its sides, its locations, and a row for each key with the plan for the next cycle.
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
        // Decide all keys in full under the same conditions as a cycle does: after a policy change, or when the database lacks one of the locations.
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

/// Expand a job's sides into locations through a disk.
pub fn expand(job: &Job, disk: &dyn Disk) -> Result<Vec<Location>> {
    let mut out = Vec::new();
    for side in &job.sides {
        out.extend(side.expand(&job.identity, disk)?);
    }
    Ok(out)
}

/// Observe the file at a path. When its size and modification time match the record to the millisecond, reuse the recorded hash and skip reading the file.
pub fn observe(disk: &dyn Disk, path: &Path, record: Option<&Snapshot>) -> Observation {
    let meta = match disk.stat(path) {
        Ok(Some(m)) => m,
        Ok(None) => return Observation::Missing,
        Err(e) => return Observation::Unreadable(e.to_string()),
    };
    if meta.kind != EntryKind::File {
        return Observation::Unreadable(format!("expected a regular file at {}", path.display()));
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

/// Classify a slot's transition for the dashboard.
pub fn transition_of(recorded: &Recorded, observation: &Observation) -> Transition {
    classify(recorded, observation)
}

/// Overlap between two location footprints, or between a footprint and a reserved path.
pub struct Conflict {
    /// Jobs involved, as indexes into the engine's job list.
    pub jobs: Vec<usize>,
    pub message: String,
    /// True if the overlap is with a reserved path instead of another location.
    pub reserved: bool,
}

/// Find each pair of location footprints where one lies inside the other, plus each footprint overlapping a reserved path.
pub fn footprint_conflicts(jobs: &[Job], expanded: &[(usize, Vec<Location>)], reserved: &[PathBuf]) -> Vec<Conflict> {
    let mut items: Vec<(PathBuf, usize, &Location)> = expanded.iter().flat_map(|(i, rs)| rs.iter().map(move |r| (r.pattern.footprint(), *i, r))).collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    for (i, (fa, ra, a)) in items.iter().enumerate() {
        // In the sorted list, footprints under fa come right after it. `take_while` stops at the first footprint outside fa.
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
                    message: format!("{} ({}/{}) overlaps {}, where replica keeps its own files", fa.display(), jobs[*ra].name, a.id(), r.display()),
                    reserved: true,
                });
            }
        }
    }
    out
}

/// Problem found by `check`, with a flag for whether it involves a reserved path.
pub struct Problem {
    pub message: String,
    pub reserved: bool,
}

/// Expand each job, then list the expansion failures plus the overlapping footprints. Both the `check` subcommand and replica's startup call this function.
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

/// State of each job, plus whether read-only mode is on for all jobs.
pub struct Report {
    pub jobs: Vec<JobReport>,
    pub all_read_only: bool,
}

/// Overall state of a job. Variants are ordered from worst to best. For the overall state across jobs, take the minimum.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum JobState {
    Error,
    /// Missing root folder with recorded files. Until the folder comes back, the job waits.
    Unavailable,
    /// Keys waiting for the next sync, with their count.
    Waiting(usize),
    /// Keys with plans blocked by read-only mode, with their count.
    Blocked(usize),
    /// Part of a folder tree was unreadable.
    Degraded,
    /// Configured folder yet to be created.
    FolderMissing,
    InSync,
}

impl JobState {
    /// Name of the state in `status.json`.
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

/// Report for a job, as the dashboard shows it.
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
    /// Count the rows waiting for a sync and the rows blocked by read-only mode, in that order. Read-only mode blocks only rows with a plan. Rows with a skip note and no plan count as waiting whether read-only mode is on or off.
    pub fn counts(&self, all_read_only: bool) -> (usize, usize) {
        let read_only = all_read_only || self.read_only;
        let planned = self.rows.iter().filter(|r| !r.plan.is_empty()).count();
        let noted = self.rows.iter().filter(|r| r.plan.is_empty() && r.note.is_some()).count();
        if read_only { (noted, planned) } else { (planned + noted, 0) }
    }

    /// Work out the job's overall state from the worst condition that applies.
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

/// Side as listed on the dashboard.
pub struct SideView {
    pub name: String,
    pub notes: Vec<String>,
}

/// Location shown as a column on the dashboard.
pub struct LocationView {
    pub side: String,
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub root_exists: bool,
    pub pattern: String,
}

/// Dashboard row for a key: a cell for each location, the plan for the next cycle, and a note explaining any skip.
pub struct RowView {
    pub key: String,
    pub cells: Vec<CellView>,
    pub plan: Vec<Op>,
    pub plan_text: String,
    pub note: Option<String>,
}

impl RowView {
    /// True if the row has a plan or a skip note.
    pub fn needs_attention(&self) -> bool {
        !self.plan.is_empty() || self.note.is_some()
    }
}

/// Dashboard cell with the observation at a location and the transition from its record.
pub struct CellView {
    pub observation: Observation,
    pub transition: Transition,
}

/// List the kinds of change the flow carries into a side, for the `explain` command.
pub fn incoming_kinds(policy: &Policy, side: &str) -> Vec<Kind> {
    Kind::ALL.into_iter().filter(|k| policy.flow.has_incoming(*k, side)).collect()
}

/// Return an error if the configuration defines no jobs.
pub fn ensure_jobs(jobs: &[Job]) -> Result<()> {
    if jobs.is_empty() {
        bail!("the configuration defines no jobs");
    }
    Ok(())
}
