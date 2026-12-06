//! End-to-end tests of these job features, run over temporary folders:
//!     - a split side with a constraint
//!     - labeled patterns keeping their ids as others are added
//!     - a file recreated after a recorded deletion
//!     - transforms along an edge
//!     - actions on synced keys and on cycles with changes
//!     - jobs stamped out with `each`
//!     - a moved location
//!     - settled keys decided again after a policy change
//!     - read-only settings kept across restarts
//!     - ignore lists

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use replica::blobs::Blobs;
use replica::config;
use replica::engine::{Engine, JobState};
use replica::event::{Event, Hook};
use replica::disk::Local;
use replica::store::Store;
use tempfile::TempDir;

/// Events recorded from an engine, each formatted as a `kind job key: text` line.
type Events = Arc<Mutex<Vec<String>>>;

/// Build an engine from the jobs section of a configuration, keeping state under `tmp` and recording its events.
fn engine_with_events(tmp: &TempDir, jobs_yaml: &str) -> (Engine, Events) {
    engine_from(tmp, &format!("state: {}\njobs:\n{jobs_yaml}", tmp.path().join("state").display()))
}

/// Build an engine from a full configuration text, recording its events and applying the global `read_only` setting.
fn engine_from(tmp: &TempDir, yaml: &str) -> (Engine, Events) {
    let loaded = config::load(yaml, Path::new("/cfg/config.yaml")).unwrap();
    let state = loaded.settings.state.clone().unwrap();
    let store = Store::open(&state.join("state.db")).unwrap();
    let blobs = Blobs { dir: state.join("blobs"), max_size: 1 << 20 };
    let seen: Events = Arc::default();
    let sink = seen.clone();
    let hook: Hook = Box::new(move |e: &Event| {
        if !matches!(e, Event::Cycle { .. }) {
            sink.lock().unwrap().push(format!("{} {} {}: {}", e.kind(), e.job(), e.key(), e.text()));
        }
    });
    let eng = Engine::new(store, blobs, Box::new(Local), loaded.jobs, vec![hook], tmp.path().to_path_buf());
    if loaded.settings.read_only {
        eng.set_all_read_only(true);
    }
    (eng, seen)
}

/// Build an engine from the jobs section alone, discarding the events.
fn engine(tmp: &TempDir, jobs_yaml: &str) -> Engine {
    engine_with_events(tmp, jobs_yaml).0
}

/// Write a file, creating parent folders as needed.
fn write(path: impl AsRef<Path>, content: &str) {
    fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Read a file as text, or None if it is missing.
fn read(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// Count the recorded event lines beginning with `prefix`.
fn count(events: &Events, prefix: &str) -> usize {
    events.lock().unwrap().iter().filter(|l| l.starts_with(prefix)).count()
}

#[test]
fn declared_split_with_a_constraint_skips_unwanted_folders() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("Projects");
    write(tmp.path().join("rules/main.md"), "v1");
    for p in ["alpha", "beta", ".git", "node_modules"] {
        fs::create_dir_all(projects.join(p)).unwrap();
    }
    let eng = engine(&tmp, &format!(
        "    style:\n      sides:\n        source: {}/rules/main.md\n        dest: \"{}/{{project: ~[a-z]+~}}/docs/main.md\"\n      split: [project]\n      flow: \"source -> dest [edit create]\"\n",
        tmp.path().display(), projects.display()
    ));
    eng.cycle(None).unwrap();
    assert_eq!(read(projects.join("alpha/docs/main.md")).unwrap(), "v1");
    assert_eq!(read(projects.join("beta/docs/main.md")).unwrap(), "v1");
    assert!(!projects.join(".git/docs").exists());
    assert!(!projects.join("node_modules/docs").exists());
    let report = eng.report();
    let ids: Vec<&str> = report.jobs[0].locations.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["source", "dest[project=alpha]", "dest[project=beta]"]);
    let names: Vec<&str> = report.jobs[0].locations.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["source", "dest (alpha)", "dest (beta)"]);
    assert_eq!(report.jobs[0].rows[0].key, "(the file)");
}

#[test]
fn named_locations_keep_their_identity_when_siblings_come_and_go() {
    let tmp = TempDir::new().unwrap();
    let (src, x, y) = (tmp.path().join("src"), tmp.path().join("x"), tmp.path().join("y"));
    write(src.join("a.mdc"), "v1");
    let one = format!("    rules:\n      sides:\n        source: {}/\n        dest: {{ x: {}/ }}\n      flow: \"source -> dest [edit create]\"\n", src.display(), x.display());
    let eng = engine(&tmp, &one);
    eng.cycle(None).unwrap();
    assert_eq!(read(x.join("a.mdc")).unwrap(), "v1");
    assert_eq!(eng.store.locations_with_records("rules").unwrap(), BTreeSet::from(["dest[x]".to_string(), "source".to_string()]));

    // After location y is added, x keeps its records and only y gets the file from source.
    let two = format!("    rules:\n      sides:\n        source: {}/\n        dest: {{ x: {}/, y: {}/ }}\n      flow: \"source -> dest [edit create]\"\n", src.display(), x.display(), y.display());
    let (eng2, events) = engine_with_events(&tmp, &two);
    eng2.cycle(None).unwrap();
    assert_eq!(read(y.join("a.mdc")).unwrap(), "v1");
    let resolved: Vec<String> = events.lock().unwrap().iter().filter(|l| l.starts_with("synced")).cloned().collect();
    assert_eq!(resolved, vec!["synced rules a.mdc: synced: copy source -> dest (y)"]);
    let ids: BTreeSet<String> = eng2.store.locations_with_records("rules").unwrap();
    assert_eq!(ids, BTreeSet::from(["dest[x]".to_string(), "dest[y]".to_string(), "source".to_string()]));
}

#[test]
fn a_file_recreated_after_a_deletion_wins_over_the_old_copy() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "old");
    write(b.join("f.txt"), "old");
    let eng = engine(&tmp, &format!("    g:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source <-> dest [edit]\"\n", a.display(), b.display()));
    eng.cycle(None).unwrap();
    // With no delete edge in the flow, the deletion stays at source, recorded as deleted.
    fs::remove_file(a.join("f.txt")).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "old");
    // At source, the recreated file counts as a change. Its new content travels to dest.
    write(a.join("f.txt"), "new");
    eng.cycle(None).unwrap();
    assert_eq!(read(a.join("f.txt")).unwrap(), "new");
    assert_eq!(read(b.join("f.txt")).unwrap(), "new");
}

#[test]
fn a_transform_rewrites_content_along_its_edge_and_the_receiver_stays_quiet() {
    let tmp = TempDir::new().unwrap();
    let (src, out) = (tmp.path().join("src"), tmp.path().join("out"));
    write(src.join("a.txt"), "shout");
    let (eng, events) = engine_with_events(&tmp, &format!(
        "    up:\n      sides: {{ src: {}/, out: {}/ }}\n      flow: \"src -> out [edit create delete]\"\n      transform: {{ \"src -> out\": \"tr a-z A-Z < ${{in}} > ${{out}}\" }}\n",
        src.display(), out.display()
    ));
    eng.cycle(None).unwrap();
    assert_eq!(read(out.join("a.txt")).unwrap(), "SHOUT");
    let before = count(&events, "synced");
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(count(&events, "synced"), before, "the transformed output reads as unchanged on quiet cycles");
    write(src.join("a.txt"), "again");
    eng.cycle(None).unwrap();
    assert_eq!(read(out.join("a.txt")).unwrap(), "AGAIN");
    fs::remove_file(src.join("a.txt")).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(out.join("a.txt")), None);
}

#[test]
fn actions_fire_once_per_synced_key_and_once_per_changed_cycle() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    let log = tmp.path().join("actions.log");
    write(a.join("f.txt"), "1");
    write(a.join("g.txt"), "2");
    let (eng, events) = engine_with_events(&tmp, &format!(
        "    g:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source -> dest [edit create]\"\n      on:\n        synced: \"echo synced ${{key}} ${{op}} ${{side}} >> {log}\"\n        changed: \"echo changed ${{job}} >> {log}\"\n",
        a.display(), b.display(), log = log.display()
    ));
    eng.cycle(None).unwrap();
    let lines: Vec<String> = read(&log).unwrap().lines().map(str::to_owned).collect();
    assert_eq!(lines, vec!["synced f.txt write dest", "synced g.txt write dest", "changed g"]);
    assert_eq!(count(&events, "action g"), 3);
    // With no changes, a cycle runs no actions.
    eng.cycle(None).unwrap();
    assert_eq!(read(&log).unwrap().lines().count(), 3);
}

#[test]
fn each_stamps_out_independent_jobs_that_can_be_read_only_separately() {
    let tmp = TempDir::new().unwrap();
    // Give each copy its own pair of folders, since jobs sharing a folder are reported as overlapping.
    for p in ["alpha", "beta"] {
        write(tmp.path().join(p).join("rules/x.mdc"), "v1");
    }
    let yaml = format!(
        "state: {state}\nvars: {{ root: {root} }}\njobs:\n  rules:\n    each: {{ project: [alpha, beta] }}\n    sides: {{ source: \"${{root}}/${{project}}/rules/\", dest: \"${{root}}/${{project}}/.cursor/\" }}\n    flow: \"source -> dest [edit create]\"\n",
        state = tmp.path().join("state").display(), root = tmp.path().display()
    );
    let (eng, _) = engine_from(&tmp, &yaml);
    let names: Vec<&str> = eng.jobs.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["rules-alpha", "rules-beta"]);
    eng.set_job_read_only("rules-beta", true);
    eng.cycle(None).unwrap();
    assert_eq!(read(tmp.path().join("alpha/.cursor/x.mdc")).unwrap(), "v1");
    assert_eq!(read(tmp.path().join("beta/.cursor/x.mdc")), None);
    let report = eng.report();
    assert_eq!(report.jobs[1].state(false), JobState::Blocked(1));
}

#[test]
fn a_moved_location_starts_over_and_is_reported() {
    let tmp = TempDir::new().unwrap();
    let (a, b, c) = (tmp.path().join("a"), tmp.path().join("b"), tmp.path().join("c"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");
    let pair = |dest: &PathBuf| format!("    g:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source <-> dest [edit create]\"\n", a.display(), dest.display());
    let eng = engine(&tmp, &pair(&b));
    eng.cycle(None).unwrap();
    // Point dest at c, a folder with different content. Since the pattern behind dest changed, replica drops its old records and dest starts fresh.
    write(c.join("f.txt"), "theirs");
    let (eng2, events) = engine_with_events(&tmp, &pair(&c));
    eng2.cycle(None).unwrap();
    assert_eq!(count(&events, "moved g"), 1, "{:?}", events.lock().unwrap());
    // With no records at c and records at source, the file at c counts as new and takes the content from source.
    assert_eq!(read(c.join("f.txt")).unwrap(), "v1");
    assert_eq!(read(b.join("f.txt")).unwrap(), "v1", "the old location is left alone");
}

#[test]
fn a_policy_change_re_evaluates_settled_keys() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    let eng = engine(&tmp, &format!("    g:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source <-> dest [edit]\"\n", a.display(), b.display()));
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")), None, "without a create edge, nothing is copied");
    // With a create edge added, the policy fingerprint changes. On the next cycle, replica decides the settled key again and copies the file.
    let eng2 = engine(&tmp, &format!("    g:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source <-> dest [edit create]\"\n", a.display(), b.display()));
    eng2.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v1");
}

#[test]
fn read_only_mode_persists_across_restarts_and_the_config_can_force_it_on() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    let yaml = format!("    g:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source -> dest [edit create]\"\n", a.display(), b.display());
    let eng = engine(&tmp, &yaml);
    eng.set_all_read_only(true);
    eng.set_job_read_only("g", true);
    drop(eng);
    let eng2 = engine(&tmp, &yaml);
    assert!(eng2.read_only.all_read_only() && eng2.read_only.job_flag("g"), "read-only mode comes back on for every job and for g");
    eng2.set_all_read_only(false);
    eng2.set_job_read_only("g", false);
    eng2.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v1");
    // With `read_only: true` in the config, the job starts read-only on each restart, whatever was set before.
    let read_only = format!("    g:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source -> dest [edit create]\"\n      read_only: true\n", a.display(), b.display());
    let eng3 = engine(&tmp, &read_only);
    assert!(eng3.read_only.job_flag("g"));
}

#[test]
fn ignore_globs_keep_files_out_of_every_job() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    write(a.join(".DS_Store"), "junk");
    write(a.join("sub/.DS_Store"), "junk");
    write(a.join("sub/g.txt"), "v1");
    write(a.join("notes.tmp"), "scratch");
    let yaml = format!(
        "state: {}\nignore: [\".DS_Store\", \"**/.DS_Store\"]\njobs:\n  g:\n    sides: {{ source: {}/, dest: {}/ }}\n    ignore: [\"*.tmp\"]\n    flow: \"source -> dest [edit create]\"\n",
        tmp.path().join("state").display(), a.display(), b.display()
    );
    let (eng, _) = engine_from(&tmp, &yaml);
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v1");
    assert_eq!(read(b.join("sub/g.txt")).unwrap(), "v1");
    assert!(!b.join(".DS_Store").exists() && !b.join("sub/.DS_Store").exists() && !b.join("notes.tmp").exists());
    assert!(eng.report().jobs[0].rows.iter().all(|r| !r.key.contains("DS_Store") && !r.key.ends_with(".tmp")));
}

#[test]
fn where_constraints_can_exclude_with_a_leading_bang() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("app.js"), "1");
    write(a.join("app.min.js"), "2");
    write(a.join("readme.md"), "3");
    let eng = engine(&tmp, &format!(
        "    g:\n      sides: {{ source: {}/, dest: {}/ }}\n      where: {{ path: [\"*.js\", \"!*.min.js\"] }}\n      flow: \"source -> dest [edit create]\"\n", a.display(), b.display()
    ));
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("app.js")).unwrap(), "1");
    assert!(!b.join("app.min.js").exists() && !b.join("readme.md").exists());
}

#[test]
fn a_cycle_over_named_jobs_leaves_the_others_alone() {
    let tmp = TempDir::new().unwrap();
    let (a, b, c, d) = (tmp.path().join("a"), tmp.path().join("b"), tmp.path().join("c"), tmp.path().join("d"));
    write(a.join("f.txt"), "1");
    write(c.join("f.txt"), "1");
    let eng = engine(&tmp, &format!(
        "    one:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source -> dest [edit create]\"\n    two:\n      sides: {{ source: {}/, dest: {}/ }}\n      flow: \"source -> dest [edit create]\"\n",
        a.display(), b.display(), c.display(), d.display()
    ));
    eng.cycle(Some(&BTreeSet::from(["one".to_string()]))).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "1");
    assert_eq!(read(d.join("f.txt")), None);
    eng.cycle(None).unwrap();
    assert_eq!(read(d.join("f.txt")).unwrap(), "1");
}

#[test]
fn a_location_found_while_read_only_is_filled_once_writing_resumes() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("Projects");
    write(tmp.path().join("rules/main.md"), "v1");
    fs::create_dir_all(projects.join("alpha")).unwrap();
    let eng = engine(&tmp, &format!(
        "    style:\n      sides:\n        source: {}/rules/main.md\n        dest: \"{}/{{project}}/docs/main.md\"\n      split: [project]\n      flow: \"source -> dest [edit create]\"\n",
        tmp.path().display(), projects.display()
    ));
    eng.cycle(None).unwrap();
    assert_eq!(read(projects.join("alpha/docs/main.md")).unwrap(), "v1");
    // While read-only mode is on, a new project folder appears. Its plan is blocked. Once read-only mode is off, beta must still count as new.
    eng.set_all_read_only(true);
    fs::create_dir_all(projects.join("beta")).unwrap();
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(projects.join("beta/docs/main.md")), None);
    assert_eq!(eng.report().jobs[0].state(true), JobState::Blocked(1));
    eng.set_all_read_only(false);
    eng.cycle(None).unwrap();
    assert_eq!(read(projects.join("beta/docs/main.md")).unwrap(), "v1");
}
