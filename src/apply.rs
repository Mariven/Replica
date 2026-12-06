//! Executor for a key's assignment. It changes the files first and commits the records afterward.
//!
//! Stages run in order. A failure stops the remaining stages.
//! 1. Stage: copy the content of each write into the blob store.
//! 2. Archive: save each file about to be overwritten or deleted.
//! 3. Journal: write the journal row and place the markers.
//! 4. Write: write and delete files through the disk.
//! 5. Commit: replace the records in a single transaction.
//!
//! After a failed stage, the executor removes the markers and the journal row but leaves the records unchanged. On its next cycle, replica plans the key again from those last committed records.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result, bail};

use crate::action::{Shell, transform};
use crate::blobs::Blobs;
use crate::decide::{Assignment, Op, Situation, Slot, describe_ops};
use crate::disk::{Disk, marker_path};
use crate::observe::{Recorded, Hash, Observation, Snapshot, hex};
use crate::side::{Key, Location};
use crate::store::Store;

/// Job, key, locations, and observations for a plan, plus the job's options.
pub struct Context<'a> {
    pub job: &'a str,
    pub key: &'a Key,
    pub locations: &'a [Location],
    pub situation: &'a Situation,
    /// When true, each written file gets the modification time of its source location.
    pub copy_times: bool,
    /// Transform commands keyed by (from side, to side). Each command rewrites content sent from the first side to the second.
    pub transforms: &'a BTreeMap<(String, String), Shell>,
    /// Working directory for transform commands.
    pub workdir: &'a Path,
}

/// Result of applying a plan.
#[derive(Debug, Default)]
pub struct Applied {
    pub ops: Vec<Op>,
    /// Paths written or deleted by the plan, passed to the actions that run afterward.
    pub paths: Vec<PathBuf>,
    /// Minor problems reported alongside a successful plan, such as permission bits that failed to apply.
    pub warnings: Vec<String>,
}

/// Executor with handles to the database, the blob store, and the disk.
pub struct Executor<'a> {
    pub store: &'a Store,
    pub blobs: &'a Blobs,
    pub disk: &'a dyn Disk,
}

/// Content for a write: the blob's hash and size, plus the modification time and mode of the source location.
struct Source {
    hash: Hash,
    size: u64,
    mtime: SystemTime,
    mode: Option<u32>,
}

/// Marker files placed for a plan. When the value is dropped, its destructor removes them, whether the plan succeeded or failed.
struct Markers<'a> {
    disk: &'a dyn Disk,
    paths: Vec<PathBuf>,
}

impl Drop for Markers<'_> {
    fn drop(&mut self) {
        for marker in &self.paths {
            let _ = self.disk.remove(marker);
        }
    }
}

impl Executor<'_> {
    /// Apply the assignment for a key. `Assignment::ops` compares it with the observations to get the writes and deletes.
    pub fn apply(&self, ctx: &Context, assignment: &Assignment) -> Result<Applied> {
        let ops = assignment.ops(ctx.situation);
        let locations: BTreeMap<&str, &Location> = ctx.locations.iter().map(|r| (r.id(), r)).collect();
        let slots: BTreeMap<&str, &Slot> = ctx.situation.slots.iter().map(|s| (s.id.as_str(), s)).collect();
        let location = |id: &str| locations.get(id).copied().with_context(|| format!("plan refers to unknown location {id:?}"));
        let slot = |id: &str| slots.get(id).copied().with_context(|| format!("plan refers to unknown location {id:?}"));

        // Stage 1: put the content of each write in the blob store. Content already in the store is reused. Other content is read from a location observed with that hash. For an edge with a transform, stage the transform's output as well and write that output in place of the original.
        let mut staged: BTreeSet<Hash> = BTreeSet::new();
        let mut sources: BTreeMap<String, Source> = BTreeMap::new();
        for op in &ops {
            let Op::Write { to, hash, from } = op else { continue };
            let donor = slot(from)?;
            let donor_path = location(from)?.locate(ctx.key)?;
            let mtime = donor.observation.snapshot().map(|s| s.mtime).with_context(|| format!("location {from:?} is the source of a write but has no file"))?;
            let mode = self.disk.stat(&donor_path).ok().flatten().map(|m| m.mode);
            let size = self.stage_hash(hash, from, &donor_path, &slots, &locations, ctx.key, &mut staged)?;
            let edge = (donor.side.clone(), slot(to)?.side.clone());
            let source = match ctx.transforms.get(&edge) {
                Some(shell) => self.transform(shell, hash, ctx.workdir, &mut staged)?,
                None => Source { hash: *hash, size, mtime, mode },
            };
            sources.insert(to.clone(), Source { mtime, mode, ..source });
        }

        // Stage 2: archive each target whose content is about to be overwritten or deleted.
        for op in &ops {
            let (id, reason) = match op {
                Op::Write { to, .. } => (to, "overwritten"),
                Op::Delete { at } => (at, "deleted"),
            };
            let target = slot(id)?;
            let Some(snap) = target.observation.snapshot() else { continue };
            if let Some(src) = sources.get(id.as_str()) {
                if src.hash == snap.hash {
                    continue;
                }
            }
            let path = location(id)?.locate(ctx.key)?;
            self.archive(ctx.job, ctx.key, id, &path, snap, reason)?;
        }

        // Stage 3: write the journal row, then place a marker beside each file about to be created or deleted.
        if !ops.is_empty() {
            self.store.write_intent(ctx.job, ctx.key, &describe_ops(&ops)).context("writing the journal row")?;
        }
        let mut markers = Markers { disk: self.disk, paths: Vec::new() };
        for op in &ops {
            let (word, id) = match op {
                Op::Write { to, .. } if slot(to)?.observation == Observation::Missing => ("create", to),
                Op::Write { .. } => continue,
                Op::Delete { at } => ("delete", at),
            };
            let target = location(id)?.locate(ctx.key)?;
            if let Err(e) = self.place_marker(&target, ctx.job, ctx.key, id, word) {
                let _ = self.store.clear_intent(ctx.job, ctx.key);
                return Err(e);
            }
            markers.paths.push(marker_path(&target));
        }

        // Stage 4: write and delete files. `outcomes` starts as a copy of the observations. Stage 5 then also commits the observed state of locations outside the plan.
        let mut outcomes: BTreeMap<&str, Recorded> = ctx.situation.slots.iter().map(|s| (s.id.as_str(), outcome_of(s))).collect();
        let mut applied = Applied::default();
        let executed: Result<()> = (|| {
            for op in &ops {
                match op {
                    Op::Write { to, .. } => {
                        let target = slot(to)?;
                        let path = location(to)?.locate(ctx.key)?;
                        let src = &sources[to.as_str()];
                        // New files get the source's permission bits. An overwrite keeps the target's existing bits, as cp does.
                        let mode = match &target.observation {
                            Observation::Missing => src.mode,
                            _ => self.disk.stat(&path).ok().flatten().map(|m| m.mode).or(src.mode),
                        };
                        let mut reader = self.blobs.open(&src.hash)?;
                        let written = self.disk.write(&path, &mut reader, ctx.copy_times.then_some(src.mtime), mode)?;
                        applied.warnings.extend(written.warning);
                        outcomes.insert(to.as_str(), Recorded::Snapshot(Snapshot { mtime: written.mtime, size: src.size, hash: src.hash }));
                        applied.paths.push(path);
                    }
                    Op::Delete { at } => {
                        let path = location(at)?.locate(ctx.key)?;
                        self.disk.remove(&path).with_context(|| format!("deleting {}", path.display()))?;
                        outcomes.insert(at.as_str(), Recorded::Deleted);
                        applied.paths.push(path);
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = executed {
            let _ = self.store.clear_intent(ctx.job, ctx.key);
            drop(markers);
            self.sweep(&staged);
            return Err(e);
        }

        // Stage 5: in a single transaction, commit the records, mark skipped locations unresolved, and remove the journal row.
        let held: BTreeMap<&str, &str> = assignment.skipped.iter().map(|(id, reason)| (id.as_str(), reason.as_str())).collect();
        let committed = self.store.transaction(|store| {
            for (id, recorded) in &outcomes {
                match held.get(id) {
                    Some(reason) => store.mark_unresolved(ctx.job, ctx.key, id, reason)?,
                    None => {
                        store.commit_record(ctx.job, ctx.key, id, recorded)?;
                        store.clear_unresolved(ctx.job, ctx.key, id)?;
                    }
                }
            }
            store.clear_intent(ctx.job, ctx.key)
        }).context("committing records");
        drop(markers);
        self.sweep(&staged);
        if let Err(e) = committed {
            // Files are already in place at this point. Return the error with its cause after removing the journal row. At startup, replica treats any leftover journal row as an interrupted plan, while this plan did finish changing the files.
            let _ = self.store.clear_intent(ctx.job, ctx.key);
            return Err(e);
        }
        applied.ops = ops;
        Ok(applied)
    }

    /// Put the content with this hash in the blob store and return its size. Content already in the store needs no reading. Otherwise read the source location first, then any other location observed with the same hash.
    fn stage_hash(&self, hash: &Hash, from: &str, donor_path: &Path, slots: &BTreeMap<&str, &Slot>, locations: &BTreeMap<&str, &Location>, key: &Key, staged: &mut BTreeSet<Hash>) -> Result<u64> {
        if staged.contains(hash) || self.blobs.has(hash) {
            return Ok(self.disk.stat(donor_path).ok().flatten().map(|m| m.size).unwrap_or_else(|| slots.get(from).and_then(|s| s.observation.snapshot()).map(|s| s.size).unwrap_or(0)));
        }
        let mut holders: Vec<(&str, PathBuf)> = vec![(from, donor_path.to_path_buf())];
        for (id, slot) in slots {
            if *id != from && slot.observation.hash() == Some(*hash) {
                if let Some(r) = locations.get(id) {
                    holders.push((id, r.locate(key)?));
                }
            }
        }
        let mut last_error = None;
        for (id, path) in holders {
            let mut reader = match self.disk.open(&path) {
                Ok(r) => r,
                Err(e) => { last_error = Some(anyhow::anyhow!("reading {} at location {id}: {e}", path.display())); continue; }
            };
            let (got, size) = self.blobs.stage(&mut reader).with_context(|| format!("staging {}", path.display()))?;
            if got == *hash {
                staged.insert(got);
                return Ok(size);
            }
            // File content changed after the cycle observed it. Try the next location, in case it still has the expected content.
            staged.insert(got);
            last_error = Some(anyhow::anyhow!("{} changed while the plan was being applied (expected {}, read {})", path.display(), hex(hash), hex(&got)));
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no location holds content {}", hex(hash))))
    }

    /// Run a transform on a staged blob and stage the output as the content of the write.
    fn transform(&self, shell: &Shell, input: &Hash, workdir: &Path, staged: &mut BTreeSet<Hash>) -> Result<Source> {
        let output = self.blobs.dir.join(format!(".transform-{}-{}", std::process::id(), hex(input)));
        let result = transform(shell, &self.blobs.path(input), &output, workdir).and_then(|()| {
            let mut f = std::fs::File::open(&output)?;
            self.blobs.stage(&mut f)
        });
        let _ = std::fs::remove_file(&output);
        let (hash, size) = result?;
        staged.insert(hash);
        Ok(Source { hash, size, mtime: SystemTime::now(), mode: None })
    }

    /// Copy a file about to be overwritten or deleted into the blob store, and add an archive row for it. Then evict old revisions until the archive fits within `archive.max_size`.
    fn archive(&self, job: &str, key: &Key, id: &str, path: &Path, snap: &Snapshot, reason: &str) -> Result<()> {
        let mut reader = match self.disk.open(path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("reading {} for the archive", path.display())),
        };
        let (hash, size) = self.blobs.stage(&mut reader).with_context(|| format!("archiving {} before it is {reason}", path.display()))?;
        if hash != snap.hash {
            bail!("{} changed while the plan was being applied (expected {}, read {})", path.display(), hex(&snap.hash), hex(&hash));
        }
        let row = self.store.archive_insert(job, key, id, path, &hash, size, reason)?;
        self.blobs.evict(self.store, row)
    }

    /// Write the marker file beside a target that is about to be created or deleted.
    fn place_marker(&self, target: &Path, job: &str, key: &Key, id: &str, op: &str) -> Result<()> {
        let started = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let text = format!(
            "service: replica\npid: {}\njob: {job}\nkey: {key}\nlocation: {id}\nop: {op}\nstarted: {started}\nnote: replica removes this marker when the operation commits. A marker left behind means the operation is still running or stopped partway.\n",
            std::process::id(),
        );
        self.disk.put(&marker_path(target), text.as_bytes()).with_context(|| format!("writing marker beside {}", target.display()))
    }

    /// Remove the blobs staged for this plan. Blobs referenced by an archive row stay.
    fn sweep(&self, staged: &BTreeSet<Hash>) {
        for hash in staged {
            let _ = self.blobs.sweep(self.store, hash);
        }
    }
}

/// Pick the record to commit for a location outside the plan.
/// - A present file gets its observed snapshot.
/// - A recorded file that is now missing gets a deletion record.
/// - Otherwise the location keeps its current record.
fn outcome_of(slot: &Slot) -> Recorded {
    match (&slot.recorded, &slot.observation) {
        (_, Observation::Present(s)) => Recorded::Snapshot(s.clone()),
        (Recorded::Snapshot(_), Observation::Missing) => Recorded::Deleted,
        (recorded, _) => recorded.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decide::Desired;
    use crate::flow::Policy;
    use crate::disk::Local;
    use crate::pattern::{Binding, Pattern};
    use std::fs;
    use tempfile::TempDir;

    /// Observe a path for a test: a snapshot if the file is readable, Missing otherwise.
    fn observe(path: &Path) -> Observation {
        match fs::read(path) {
            Ok(bytes) => Observation::Present(Snapshot { mtime: fs::metadata(path).unwrap().modified().unwrap(), size: bytes.len() as u64, hash: *blake3::hash(&bytes).as_bytes() }),
            Err(_) => Observation::Missing,
        }
    }

    /// Create a database and a blob store in the temp dir, plus locations a, b, and c in sibling folders.
    fn setup(tmp: &TempDir) -> (Store, Blobs, Vec<Location>) {
        let store = Store::open(&tmp.path().join("state.db")).unwrap();
        let blobs = Blobs { dir: tmp.path().join("blobs"), max_size: 1 << 20 };
        let locations = ["a", "b", "c"].iter().map(|s| Location::new(s, None, Binding::new(), Pattern::parse(&format!("{}/{s}/", tmp.path().display())).unwrap())).collect();
        (store, blobs, locations)
    }

    /// Build the situation of a key in job "r" by pairing each location's record with a fresh observation of its file.
    fn situation(locations: &[Location], key: &Key, store: &Store) -> Situation {
        let records = store.records_for("r").unwrap();
        Situation { slots: locations.iter().map(|r| {
            let path = r.locate(key).unwrap();
            let recorded = records.get(&key.canonical()).and_then(|m| m.get(r.id())).cloned().unwrap_or(Recorded::None);
            Slot { id: r.id().to_owned(), side: r.side.clone(), path: path.clone(), recorded, observation: observe(&path) }
        }).collect() }
    }

    #[test]
    fn a_plan_can_overwrite_a_location_whose_old_content_another_location_receives() {
        let tmp = TempDir::new().unwrap();
        let (store, blobs, locations) = setup(&tmp);
        let key = Key::parse("path=f.txt");
        fs::create_dir_all(tmp.path().join("a")).unwrap();
        fs::create_dir_all(tmp.path().join("b")).unwrap();
        fs::create_dir_all(tmp.path().join("c")).unwrap();
        fs::write(tmp.path().join("a/f.txt"), "from a").unwrap();
        fs::write(tmp.path().join("b/f.txt"), "from b").unwrap();
        fs::write(tmp.path().join("c/f.txt"), "old").unwrap();
        let sit = situation(&locations, &key, &store);
        // b gets a's content while c gets b's old content. Writes refer to content by hash. Any order of the writes gives the same result.
        let policy = Policy::parse("a -> b [edit]; {a, b} -> c [edit]", "b > a").unwrap();
        let assignment = crate::decide::decide(&policy, &sit);
        let exec = Executor { store: &store, blobs: &blobs, disk: &Local };
        let ctx = Context { job: "r", key: &key, locations: &locations, situation: &sit, copy_times: true, transforms: &BTreeMap::new(), workdir: tmp.path() };
        let applied = exec.apply(&ctx, &assignment).unwrap();
        assert_eq!(applied.ops.len(), 2);
        assert_eq!(fs::read_to_string(tmp.path().join("b/f.txt")).unwrap(), "from a");
        assert_eq!(fs::read_to_string(tmp.path().join("c/f.txt")).unwrap(), "from b");
        // Check the archive for both overwritten files and the records for the new hashes. Check also that the journal row is gone, along with the markers.
        let archived = store.archive_entries("r").unwrap();
        assert_eq!(archived.len(), 2);
        assert!(store.unfinished_intents().unwrap().is_empty());
        let records = store.records_for("r").unwrap();
        assert_eq!(records[&key.canonical()]["c"].snapshot().unwrap().hash, *blake3::hash(b"from b").as_bytes());
        assert!(fs::read_dir(tmp.path().join("b")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains("replica")));
    }

    #[test]
    fn deletes_leave_deletion_records_and_missing_untouched_locations_leave_no_record() {
        let tmp = TempDir::new().unwrap();
        let (store, blobs, locations) = setup(&tmp);
        let key = Key::parse("path=f.txt");
        fs::create_dir_all(tmp.path().join("a")).unwrap();
        fs::create_dir_all(tmp.path().join("b")).unwrap();
        fs::write(tmp.path().join("b/f.txt"), "doomed").unwrap();
        store.commit_record("r", &key, "a", &Recorded::Snapshot(Snapshot { mtime: SystemTime::UNIX_EPOCH, size: 6, hash: [1; 32] })).unwrap();
        let sit = situation(&locations, &key, &store);
        let mut assignment = Assignment::default();
        assignment.desired.insert("a".into(), Desired::Keep);
        assignment.desired.insert("b".into(), Desired::Absent);
        assignment.desired.insert("c".into(), Desired::Keep);
        let exec = Executor { store: &store, blobs: &blobs, disk: &Local };
        let ctx = Context { job: "r", key: &key, locations: &locations, situation: &sit, copy_times: true, transforms: &BTreeMap::new(), workdir: tmp.path() };
        exec.apply(&ctx, &assignment).unwrap();
        assert!(!tmp.path().join("b/f.txt").exists());
        let records = store.records_for("r").unwrap();
        let row = &records[&key.canonical()];
        assert_eq!(row["a"], Recorded::Deleted, "a recorded file found missing gets a deletion record");
        assert_eq!(row["b"], Recorded::Deleted, "a deleted file gets a deletion record");
        assert!(!row.contains_key("c"), "a location without the file and without a record gets no record");
        assert_eq!(store.archive_entries("r").unwrap()[0].reason, "deleted");
    }

    #[test]
    fn a_transform_rewrites_content_on_the_way() {
        let tmp = TempDir::new().unwrap();
        let (store, blobs, locations) = setup(&tmp);
        let key = Key::parse("path=f.txt");
        fs::create_dir_all(tmp.path().join("a")).unwrap();
        fs::write(tmp.path().join("a/f.txt"), "shout").unwrap();
        let sit = situation(&locations, &key, &store);
        let mut assignment = Assignment::default();
        assignment.desired.insert("b".into(), Desired::Content { from: "a".into(), hash: *blake3::hash(b"shout").as_bytes() });
        let transforms: BTreeMap<(String, String), Shell> = [(("a".to_string(), "b".to_string()), Shell { text: "tr a-z A-Z < ${in} > ${out}".into(), timeout: crate::action::DEFAULT_TIMEOUT })].into_iter().collect();
        let exec = Executor { store: &store, blobs: &blobs, disk: &Local };
        let ctx = Context { job: "r", key: &key, locations: &locations, situation: &sit, copy_times: false, transforms: &transforms, workdir: tmp.path() };
        exec.apply(&ctx, &assignment).unwrap();
        assert_eq!(fs::read_to_string(tmp.path().join("b/f.txt")).unwrap(), "SHOUT");
        let records = store.records_for("r").unwrap();
        assert_eq!(records[&key.canonical()]["b"].snapshot().unwrap().hash, *blake3::hash(b"SHOUT").as_bytes(), "the receiver records the output hash");
    }

    #[test]
    fn a_failed_write_leaves_records_journal_and_markers_clean() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (store, blobs, locations) = setup(&tmp);
        let key = Key::parse("path=f.txt");
        fs::create_dir_all(tmp.path().join("a")).unwrap();
        fs::create_dir_all(tmp.path().join("b")).unwrap();
        fs::write(tmp.path().join("a/f.txt"), "v2").unwrap();
        fs::write(tmp.path().join("b/f.txt"), "v1").unwrap();
        let sit = situation(&locations, &key, &store);
        let mut assignment = Assignment::default();
        assignment.desired.insert("b".into(), Desired::Content { from: "a".into(), hash: *blake3::hash(b"v2").as_bytes() });
        fs::set_permissions(tmp.path().join("b"), fs::Permissions::from_mode(0o500)).unwrap();
        let exec = Executor { store: &store, blobs: &blobs, disk: &Local };
        let ctx = Context { job: "r", key: &key, locations: &locations, situation: &sit, copy_times: true, transforms: &BTreeMap::new(), workdir: tmp.path() };
        let err = exec.apply(&ctx, &assignment).unwrap_err().to_string();
        fs::set_permissions(tmp.path().join("b"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(err.contains("creating temp file"), "{err}");
        assert!(store.unfinished_intents().unwrap().is_empty());
        assert!(store.records_for("r").unwrap().is_empty());
        assert_eq!(fs::read_to_string(tmp.path().join("b/f.txt")).unwrap(), "v1");
    }
}
