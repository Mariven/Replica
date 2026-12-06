//! Filesystem change notifications for the main loop. For each change under a watched root, the watcher sends a notice. On receipt, the main loop marks the jobs in the notice as dirty and syncs them early, ahead of the next scheduled cycle. Scheduled cycles still scan all files. Those scans catch any change the watcher missed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

use crate::engine::Job;
use crate::disk::Disk;
use crate::side::Location;

/// Message from the watcher to the main loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Change to a path under a watched root. `jobs` lists the jobs with a root that contains the path.
    Changed { jobs: Vec<String>, path: PathBuf },
}

/// Watched roots, each with the names of the jobs it belongs to.
#[derive(Default)]
struct Roots {
    by_root: BTreeMap<PathBuf, BTreeSet<String>>,
}

impl Roots {
    /// Names of the jobs with a root that contains the path, in sorted order.
    fn jobs_for(&self, path: &Path) -> Vec<String> {
        let mut out = BTreeSet::new();
        for (root, jobs) in &self.by_root {
            if path.starts_with(root) {
                out.extend(jobs.iter().cloned());
            }
        }
        out.into_iter().collect()
    }
}

/// Running watcher for the jobs with `watch` turned on.
pub struct Watch {
    _watcher: RecommendedWatcher,
    roots: Arc<Mutex<Roots>>,
}

impl Watch {
    /// Start watching the jobs with `watch` turned on. Replica registers the root of each location. For a split side it also registers the folder where new locations appear. For each change under those roots, the watcher sends a notice on `tx`.
    pub fn start(jobs: &[Job], disk: &dyn Disk, tx: Sender<Notice>) -> Result<Watch> {
        let roots = Arc::new(Mutex::new(Roots::default()));
        let shared = roots.clone();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            // Skip access events, since reading a file changes nothing.
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            let guard = shared.lock().unwrap();
            for path in event.paths {
                let jobs = guard.jobs_for(&path);
                if !jobs.is_empty() {
                    let _ = tx.send(Notice::Changed { jobs, path });
                }
            }
        }).context("starting the filesystem watcher")?;
        let mut registered = BTreeSet::new();
        for job in jobs.iter().filter(|r| r.watch) {
            for root in watch_roots(job, disk) {
                roots.lock().unwrap().by_root.entry(root.clone()).or_default().insert(job.name.clone());
                if registered.insert(root.clone()) && disk.is_dir(&root) {
                    // Register a root only once its folder exists. Until then, scheduled cycles pick up any changes under it.
                    if let Err(e) = watcher.watch(&root, RecursiveMode::Recursive) {
                        eprintln!("watch: cannot watch {}: {e}", root.display());
                    }
                }
            }
        }
        Ok(Watch { _watcher: watcher, roots })
    }

    /// List the watched roots for the status output.
    pub fn roots(&self) -> Vec<PathBuf> {
        self.roots.lock().unwrap().by_root.keys().cloned().collect()
    }
}

/// Folders to watch for a job: the root of each location and of each side pattern. On a split side, the pattern root is the folder where new locations appear.
pub fn watch_roots(job: &Job, disk: &dyn Disk) -> Vec<PathBuf> {
    let mut out: BTreeSet<PathBuf> = BTreeSet::new();
    for side in &job.sides {
        for loc in &side.patterns {
            out.insert(loc.pattern.root().to_path_buf());
        }
        if let Ok(locations) = side.expand(&job.identity, disk) {
            out.extend(locations.iter().map(|r: &Location| r.root().to_path_buf()));
        }
    }
    // Drop each root that lies inside another, since the watch on the outer root is recursive.
    let list: Vec<PathBuf> = out.into_iter().collect();
    list.iter().filter(|p| !list.iter().any(|q| q != *p && p.starts_with(q))).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_map_paths_to_jobs() {
        let mut roots = Roots::default();
        roots.by_root.entry(PathBuf::from("/a")).or_default().insert("one".into());
        roots.by_root.entry(PathBuf::from("/a/b")).or_default().insert("two".into());
        roots.by_root.entry(PathBuf::from("/c")).or_default().insert("three".into());
        assert_eq!(roots.jobs_for(Path::new("/a/b/f.txt")), vec!["one", "two"]);
        assert_eq!(roots.jobs_for(Path::new("/c/x")), vec!["three"]);
        assert!(roots.jobs_for(Path::new("/d/x")).is_empty());
    }
}
