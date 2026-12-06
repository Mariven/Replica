//! End-to-end tests of the core sync scenarios, run over temporary folders. Tests case_1 to case_5 cover the use cases replica was built for: two folders synced both ways, a file with a different name on each side, a mirror into listed folders, a split side found on disk, and a path rewrite.
//! Each test loads jobs from YAML and builds an engine over a fresh state database. It then runs cycles and checks the files, records, report, and events.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use replica::blobs::Blobs;
use replica::config::{self, Loaded};
use replica::engine::{Engine, JobState};
use replica::event::{Event, Hook};
use replica::disk::Local;
use replica::observe::hex;
use replica::side::Key;
use replica::store::Store;
use tempfile::TempDir;

/// Load config text the way replica does, with a fixed file path for error messages.
fn load(yaml: &str) -> anyhow::Result<Loaded> {
    config::load(yaml, Path::new("/cfg/config.yaml"))
}

/// Load a broken config and return the error text. Panics if the loader accepts it.
fn load_error(yaml: &str) -> String {
    match load(yaml) {
        Err(e) => format!("{e:#}"),
        Ok(_) => panic!("config was accepted:\n{yaml}"),
    }
}

/// Build an engine over jobs given as YAML, with the state database and blob store inside the temporary directory.
fn engine(tmp: &TempDir, jobs_yaml: &str) -> Engine {
    engine_with_events(tmp, jobs_yaml).0
}

/// Events recorded from an engine, each as a `kind job key: text` line.
type Events = Arc<Mutex<Vec<String>>>;

/// Build an engine over the jobs, with a hook that records each event it emits.
fn engine_with_events(tmp: &TempDir, jobs_yaml: &str) -> (Engine, Events) {
    let loaded = load(&format!("jobs:\n{jobs_yaml}")).unwrap();
    let seen: Events = Arc::default();
    let sink = seen.clone();
    let hook: Hook = Box::new(move |e: &Event| {
        sink.lock().unwrap().push(format!("{} {} {}: {}", e.kind(), e.job(), e.key(), e.text()));
    });
    (build(tmp, &tmp.path().join("state.db"), loaded, vec![hook]), seen)
}

/// Build an engine on the local filesystem from loaded jobs, with its store at `db`, its blob store inside the temporary directory, and the temporary directory as its working directory.
fn build(tmp: &TempDir, db: &Path, loaded: Loaded, hooks: Vec<Hook>) -> Engine {
    let blobs = Blobs { dir: tmp.path().join("blobs"), max_size: 1 << 20 };
    Engine::new(Store::open(db).unwrap(), blobs, Box::new(Local), loaded.jobs, hooks, tmp.path().to_path_buf())
}

/// YAML for a job with folder `a` as its `source` side, folder `b` as its `dest` side, and the given flow. Callers can append more fields at the same indentation.
fn pair(name: &str, a: &Path, b: &Path, flow: &str) -> String {
    format!("    {name}:\n      sides: {{ source: \"{}/\", dest: \"{}/\" }}\n      flow: \"{flow}\"\n", a.display(), b.display())
}

/// Write text to a path, creating parent directories as needed.
fn write(path: impl AsRef<Path>, content: &str) {
    fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Read a file as text, or None if it is missing.
fn read(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// Set a file's modification time to `secs` seconds after the Unix epoch. Tests use this to order files by age regardless of how fast they run.
fn set_mtime(path: impl AsRef<Path>, secs: u64) {
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
}

/// Count the recorded event lines starting with `prefix`.
fn count(events: &Events, prefix: &str) -> usize {
    events.lock().unwrap().iter().filter(|l| l.starts_with(prefix)).count()
}

/// List the display names of a job's locations, in report order.
fn location_names(eng: &Engine, job: usize) -> Vec<String> {
    eng.report().jobs[job].locations.iter().map(|r| r.name.clone()).collect()
}

#[test]
fn case_1_two_folders_bidirectional() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("mylibrary"), tmp.path().join("desktop-library"));
    write(a.join("app.js"), "console.log(1)");
    write(a.join("util.js"), "util");
    write(a.join("notes.txt"), "not js");
    write(b.join("app.js"), "console.log(1)");
    write(b.join("util.js"), "util");

    let eng = engine(&tmp, &format!(
        "    mylibrary:\n      sides: {{ source: \"{}/\", dest: \"{}/\" }}\n      where: {{ path: \"*.js\" }}\n      flow: \"source <-> dest [edit]\"\n",
        a.display(), b.display()
    ));

    // On the first cycle, replica records both folders. After that, an edit on either side travels to the other.
    eng.cycle(None).unwrap();
    write(a.join("app.js"), "console.log(2)");
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("app.js")).unwrap(), "console.log(2)");

    write(b.join("util.js"), "util v2");
    eng.cycle(None).unwrap();
    assert_eq!(read(a.join("util.js")).unwrap(), "util v2");

    // notes.txt stays behind, since the `where` constraint matches .js files only.
    assert_eq!(read(b.join("notes.txt")), None);
}

#[test]
fn case_2_rename_via_two_literal_files() {
    let tmp = TempDir::new().unwrap();
    let (conf_dir, desk) = (tmp.path().join("nginx/conf.d"), tmp.path().join("Desktop"));
    write(conf_dir.join("default.conf"), "server {}");

    // Each side is a single file. A job like this pairs two files with different names.
    let eng = engine(&tmp, &format!(
        "    nginx-default:\n      sides: {{ source: \"{}/default.conf\", dest: \"{}/nginx-conf.txt\" }}\n      flow: \"source <-> dest [edit]\"\n",
        conf_dir.display(), desk.display()
    ));

    // On the first cycle, replica records the source file. An empty file created at dest afterward counts as new and takes the source content.
    eng.cycle(None).unwrap();
    write(desk.join("nginx-conf.txt"), "");
    eng.cycle(None).unwrap();
    assert_eq!(read(desk.join("nginx-conf.txt")).unwrap(), "server {}");

    // Edits to the Desktop copy travel back to default.conf.
    write(desk.join("nginx-conf.txt"), "server { listen 80; }");
    eng.cycle(None).unwrap();
    assert_eq!(read(conf_dir.join("default.conf")).unwrap(), "server { listen 80; }");
}

#[test]
fn case_3_mirror_into_listed_folders() {
    let tmp = TempDir::new().unwrap();
    let rules = tmp.path().join("rules");
    let projects: Vec<PathBuf> = ["bouncer", "duckmaster", "screamio"].iter().map(|p| tmp.path().join(p).join("docs/style")).collect();
    write(rules.join("main_style.md"), "v1");
    for p in &projects {
        write(p.join("main_style.md"), "v1");
    }

    // Several patterns are listed for the dest side. Each one becomes a location labeled with its pattern text.
    let listed: Vec<String> = projects.iter().map(|p| format!("          - \"{}/main_style.md\"", p.display())).collect();
    let eng = engine(&tmp, &format!(
        "    style-guide:\n      sides:\n        source: \"{}/main_style.md\"\n        dest:\n{}\n      flow: \"source -> dest [edit]\"\n",
        rules.display(), listed.join("\n")
    ));

    eng.cycle(None).unwrap();
    write(rules.join("main_style.md"), "v2");
    eng.cycle(None).unwrap();
    for p in &projects {
        assert_eq!(read(p.join("main_style.md")).unwrap(), "v2");
    }

    // After a local edit at a dest location, replica finds no edge for it to travel along and reverts the file to the source content.
    write(projects[1].join("main_style.md"), "local heresy");
    eng.cycle(None).unwrap();
    assert_eq!(read(projects[1].join("main_style.md")).unwrap(), "v2");

    // Locations of a side take their labels as names. In this job, each label is the pattern as written in the config.
    let mut expected = vec!["source".to_string()];
    expected.extend(projects.iter().map(|p| format!("dest ({}/main_style.md)", p.display())));
    assert_eq!(location_names(&eng, 0), expected);
}

/// YAML for the case 4 job. It copies a single source file into each project folder under `projects_dir`.
fn style_guide_split(rules: &Path, projects_dir: &Path) -> String {
    format!(
        "    style-guide-all:\n      sides:\n        source: \"{}/main_style.md\"\n        dest: \"{}/{{project}}/docs/style/main_style.md\"\n      split: [project]\n      flow: \"source -> dest [edit create]\"\n",
        rules.display(), projects_dir.display()
    )
}

#[test]

fn case_4_discovered_split() {
    let tmp = TempDir::new().unwrap();
    let rules = tmp.path().join("rules");
    let projects_dir = tmp.path().join("Projects");
    write(rules.join("main_style.md"), "v1");
    for p in ["bouncer", "duckmaster"] {
        write(projects_dir.join(p).join("docs/style/main_style.md"), "old");
    }

    // For each folder under Projects, the split variable gives the job a location.
    let eng = engine(&tmp, &style_guide_split(&rules, &projects_dir));

    eng.cycle(None).unwrap();
    for p in ["bouncer", "duckmaster"] {
        assert_eq!(read(projects_dir.join(p).join("docs/style/main_style.md")).unwrap(), "v1");
    }

    // On the next cycle, replica finds a project folder added later and copies the style guide into it over the create edge.
    fs::create_dir_all(projects_dir.join("screamio")).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(projects_dir.join("screamio/docs/style/main_style.md")).unwrap(), "v1");

    // Split locations are named by the value of the split variable.
    assert_eq!(location_names(&eng, 0), vec!["source", "dest (bouncer)", "dest (duckmaster)", "dest (screamio)"]);
}

#[test]
fn case_4_discovered_split_fills_the_projects_present_at_start() {
    let tmp = TempDir::new().unwrap();
    let rules = tmp.path().join("rules");
    let projects_dir = tmp.path().join("Projects");
    write(rules.join("main_style.md"), "v1");
    for p in ["bouncer", "duckmaster"] {
        write(projects_dir.join(p).join("docs/style/main_style.md"), "old");
    }
    // screamio has no docs folder yet. It still gets a location, since the split variable matches the folders directly under Projects.
    fs::create_dir_all(projects_dir.join("screamio")).unwrap();

    // On the first cycle, replica copies the source content into each project. screamio gets its file over the create edge.
    let eng = engine(&tmp, &style_guide_split(&rules, &projects_dir));
    eng.cycle(None).unwrap();
    for p in ["bouncer", "duckmaster", "screamio"] {
        assert_eq!(read(projects_dir.join(p).join("docs/style/main_style.md")).unwrap(), "v1");
    }

    // Later edits at the source reach each project. An edit made inside a project has no edge to travel along. Replica reverts it on the next sync.
    write(rules.join("main_style.md"), "v2");
    eng.cycle(None).unwrap();
    write(projects_dir.join("bouncer/docs/style/main_style.md"), "local heresy");
    eng.cycle(None).unwrap();
    for p in ["bouncer", "duckmaster", "screamio"] {
        assert_eq!(read(projects_dir.join(p).join("docs/style/main_style.md")).unwrap(), "v2");
    }

    // Split locations are named by the value of the split variable and listed in folder order.
    assert_eq!(location_names(&eng, 0), vec!["source", "dest (bouncer)", "dest (duckmaster)", "dest (screamio)"]);
}

#[test]
fn case_5_path_template_rewrite() {
    let tmp = TempDir::new().unwrap();
    let (flat, nested) = (tmp.path().join("scripts/skills"), tmp.path().join("claude/skills"));
    write(flat.join("prose.md"), "write plainly");
    write(nested.join("prose/SKILL.md"), "write plainly");
    write(flat.join("humanizer.md"), "no em dashes");
    write(flat.join("notes.txt"), "not a skill");

    let eng = engine(&tmp, &format!(
        "    skills:\n      sides: {{ source: \"{}/{{name}}.md\", dest: \"{}/{{name}}/SKILL.md\" }}\n      flow: \"source <-> dest [edit create]\"\n",
        flat.display(), nested.display()
    ));

    // Replica takes the value of `{name}` from each source file name and substitutes it into the nested dest pattern.
    eng.cycle(None).unwrap();
    assert_eq!(read(nested.join("humanizer/SKILL.md")).unwrap(), "no em dashes");
    // notes.txt falls outside `{name}.md` and stays out of the job.
    assert_eq!(read(nested.join("notes.txt")), None);

    // Edits travel between the flat and nested names in both directions.
    write(flat.join("prose.md"), "write plainly, v2");
    eng.cycle(None).unwrap();
    assert_eq!(read(nested.join("prose/SKILL.md")).unwrap(), "write plainly, v2");
    write(nested.join("prose/SKILL.md"), "write plainly, v3");
    eng.cycle(None).unwrap();
    assert_eq!(read(flat.join("prose.md")).unwrap(), "write plainly, v3");

    // For a variable missing from some sides, the loader returns an error naming it.
    let err = load_error("jobs:\n    bad:\n      sides: { a: \"/x/{name}.md\", b: \"/y/{other}/f.md\" }\n      flow: \"a <-> b\"\n");
    assert!(err.contains("{name}") || err.contains("{other}"), "unexpected error: {err}");

    // For a `{name}` pattern paired with a whole folder, loading fails for the same reason.
    assert!(load("jobs:\n    bad2:\n      sides: { a: \"/x/{name}.md\", b: \"/y/\" }\n      flow: \"a <-> b\"\n").is_err());
}

#[test]
fn lifecycle_create_restore_and_propagate() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "hello");
    write(a.join("only-here.txt"), "solo");
    write(b.join("f.txt"), "hello");

    let eng = engine(&tmp, &pair("g", &a, &b, "source <-> dest [edit]"));

    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("only-here.txt")), None);
    // With no create edge, only-here.txt stays where it is and the job still counts as in sync.
    let report = eng.report();
    assert_eq!(report.jobs[0].state(false), JobState::InSync);
    assert!(!report.jobs[0].rows.iter().find(|r| r.key == "only-here.txt").unwrap().needs_attention());

    // Without a create edge, a deleted copy stays deleted.
    fs::remove_file(b.join("f.txt")).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")), None);

    // With a create edge into dest, the missing f.txt is restored from source and only-here.txt is copied over. A later deletion at dest is restored the same way.
    let eng2 = engine(&tmp, &pair("g2", &a, &b, "source <-> dest [edit]; source -> dest [create]"));
    eng2.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "hello");
    assert_eq!(read(b.join("only-here.txt")).unwrap(), "solo");
    fs::remove_file(b.join("f.txt")).unwrap();
    eng2.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "hello");

    // With a delete edge, deleting the file at source deletes it at dest too.
    let eng3 = engine(&tmp, &pair("g3", &a, &b, "source <-> dest [edit]; source -> dest [delete]"));
    eng3.cycle(None).unwrap();
    fs::remove_file(a.join("f.txt")).unwrap();
    eng3.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")), None);
    eng3.cycle(None).unwrap();  // With f.txt missing everywhere, this cycle clears its records.
    assert_eq!(read(a.join("f.txt")), None);
}

#[test]
fn conflict_is_skipped_without_a_rule_and_newer_breaks_the_tie() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "base");
    write(b.join("f.txt"), "base");

    let eng = engine(&tmp, &pair("g", &a, &b, "source <-> dest [edit]"));
    eng.cycle(None).unwrap();

    // Different edits on both sides make a conflict. Replica skips the key and leaves both files as they are.
    write(a.join("f.txt"), "from a");
    write(b.join("f.txt"), "from b");
    eng.cycle(None).unwrap();
    assert_eq!(read(a.join("f.txt")).unwrap(), "from a");
    assert_eq!(read(b.join("f.txt")).unwrap(), "from b");

    // With a `newer` rule, the newer file wins.
    let eng2 = engine(&tmp, &format!("{}      resolve: \"source newer dest\"\n", pair("g2", &a, &b, "source <-> dest [edit]")));
    set_mtime(a.join("f.txt"), 1_000);
    set_mtime(b.join("f.txt"), 2_000);
    eng2.cycle(None).unwrap();
    assert_eq!(read(a.join("f.txt")).unwrap(), "from b");
    assert_eq!(read(b.join("f.txt")).unwrap(), "from b");
}

#[test]
fn unsettled_conflict_persists_while_the_rest_syncs() {
    let tmp = TempDir::new().unwrap();
    let dirs: Vec<PathBuf> = ["a", "b", "c", "d"].iter().map(|n| tmp.path().join(n)).collect();
    for d in &dirs {
        write(d.join("f.txt"), "base");
    }
    let (a, b, c, d) = (&dirs[0], &dirs[1], &dirs[2], &dirs[3]);

    let (eng, events) = engine_with_events(&tmp, &format!(
        "    quad:\n      sides: {{ a: \"{}/\", b: \"{}/\", c: \"{}/\", d: \"{}/\" }}\n      flow: \"a -> b [edit]; {{a, c}} -> d [edit]\"\n",
        a.display(), b.display(), c.display(), d.display()
    ));
    eng.cycle(None).unwrap();

    // Edits from a and c both reach d. Replica skips d as a conflict, while b takes the edit from a.
    write(a.join("f.txt"), "from a");
    write(c.join("f.txt"), "from c");
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "from a");
    assert_eq!(read(d.join("f.txt")).unwrap(), "base");

    // In later cycles, the conflict at d stays on the report even with no file changes.
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    let report = eng.report();
    let row = report.jobs[0].rows.iter().find(|r| r.key == "f.txt").unwrap();
    assert!(row.note.as_deref().unwrap_or("").contains("conflict"), "note: {:?}", row.note);
    assert!(row.needs_attention());
    assert_eq!(report.jobs[0].state(false), JobState::Waiting(1));
    assert_eq!(read(d.join("f.txt")).unwrap(), "base");
    // Replica reports the conflict once, when it first appears.
    assert_eq!(count(&events, "skipped quad f.txt"), 1, "{:?}", events.lock().unwrap());

    // Once a and c agree, d takes their content and the conflict clears.
    write(c.join("f.txt"), "from a");
    eng.cycle(None).unwrap();
    assert_eq!(read(d.join("f.txt")).unwrap(), "from a");
    let report = eng.report();
    let row = report.jobs[0].rows.iter().find(|r| r.key == "f.txt").unwrap();
    assert_eq!(row.note, None);
    assert_eq!(report.jobs[0].state(false), JobState::InSync);
}

#[test]
fn self_writes_do_not_churn() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");

    let (eng, events) = engine_with_events(&tmp, &pair("g", &a, &b, "source <-> dest [edit]"));
    eng.cycle(None).unwrap();
    write(a.join("f.txt"), "v2");
    eng.cycle(None).unwrap();
    // Each synced event carries its plan text. On the first cycle, replica found two identical files and only recorded them.
    let resolved: Vec<String> = events.lock().unwrap().iter().filter(|l| l.starts_with("synced")).cloned().collect();
    assert_eq!(resolved, vec![
        "synced g f.txt: synced: only the records changed",
        "synced g f.txt: synced: copy source -> dest",
    ]);

    // On later cycles, the copy at dest matches its record and replica leaves it alone.
    let b_mtime = fs::metadata(b.join("f.txt")).unwrap().modified().unwrap();
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(fs::metadata(b.join("f.txt")).unwrap().modified().unwrap(), b_mtime);
    assert_eq!(read(a.join("f.txt")).unwrap(), "v2");
    assert_eq!(read(b.join("f.txt")).unwrap(), "v2");
}

#[test]
fn interrupted_plan_is_reported_and_the_key_is_synced_again() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");

    let db = tmp.path().join("state.db");
    let yaml = format!("jobs:\n{}", pair("g", &a, &b, "source <-> dest [edit]"));

    {
        let eng = build(&tmp, &db, load(&yaml).unwrap(), vec![]);
        eng.cycle(None).unwrap();
        // Simulate a process killed partway through a plan: a journal row with no commit, plus a half-written file at dest.
        eng.store.write_intent("g", &Key::parse("path=f.txt"), "copy source -> dest").unwrap();
        write(b.join("f.txt"), "torn write");
    }

    // On startup, a new engine reports the interrupted plan through its hook and clears the journal row. Its next cycle syncs the key again from the files on disk.
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen2 = seen.clone();
    let hook: Hook = Box::new(move |e: &Event| {
        if let Event::Interrupted { key, .. } = e {
            seen2.lock().unwrap().push(key.clone());
        }
    });
    let eng = build(&tmp, &db, load(&yaml).unwrap(), vec![hook]);
    let cleared = eng.recover().unwrap();
    assert_eq!(*seen.lock().unwrap(), vec!["f.txt".to_string()]);
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].detail, "copy source -> dest");
    eng.cycle(None).unwrap();
    // Since the torn write differs from its record, it counts as an edit at dest and travels to source.
    assert_eq!(read(a.join("f.txt")).unwrap(), "torn write");
}

#[test]
fn arbitrary_side_names_beyond_source_and_dest() {
    let tmp = TempDir::new().unwrap();
    let (a, b, c) = (tmp.path().join("a"), tmp.path().join("b"), tmp.path().join("c"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");
    write(c.join("f.txt"), "v1");

    // Sides can have any name, even one starting with a dollar sign. This flow lists two of them in braces.
    let eng = engine(&tmp, &format!(
        "    tri:\n      sides:\n        first: \"{}/\"\n        second: \"{}/\"\n        \"$backup\": \"{}/\"\n      flow: \"first -> {{second, $backup}} [edit]\"\n",
        a.display(), b.display(), c.display()
    ));
    eng.cycle(None).unwrap();
    write(a.join("f.txt"), "v2");
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v2");
    assert_eq!(read(c.join("f.txt")).unwrap(), "v2");

    // Rejected configs: a flow naming an undeclared side, a job with no flow, and an unknown field.
    let rejects = |yaml: &str, needle: &str| {
        let err = load_error(yaml);
        assert!(err.contains(needle), "unexpected error: {err}");
    };
    rejects("jobs:\n    bad:\n      sides: { x: /tmp/x/, y: /tmp/y/ }\n      flow: \"x -> z\"\n", "undeclared");
    rejects("jobs:\n    idle:\n      sides: { x: /tmp/x/, y: /tmp/y/ }\n      resolve: \"x > y\"\n", "carries nothing");
    rejects("jobs:\n    old:\n      sides: { x: /tmp/x/, y: /tmp/y/ }\n      flow: \"x <-> y\"\n      content: bidirectional\n", "unknown field");
}

#[test]
fn read_only_mode_blocks_writes_and_reports_the_plan() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");

    let (eng, events) = engine_with_events(&tmp, &pair("g", &a, &b, "source <-> dest [edit]"));
    eng.cycle(None).unwrap();

    // While read-only mode is on for every job, replica still plans and reports the change, but dest keeps its old content.
    eng.read_only.set_global(true);
    write(a.join("f.txt"), "v2");
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v1");
    // Replica reports the blocked plan once, across all three cycles.
    assert_eq!(count(&events, "blocked g f.txt"), 1, "{:?}", events.lock().unwrap());

    // In the report, the row for f.txt shows the blocked plan.
    let report = eng.report();
    let row = report.jobs[0].rows.iter().find(|r| r.key == "f.txt").unwrap();
    assert_eq!(row.plan.len(), 1);
    assert_eq!(row.plan_text, "copy source -> dest");
    assert_eq!(report.jobs[0].state(true), JobState::Blocked(1));

    // Once read-only mode is off, the next cycle makes the blocked write.
    eng.read_only.set_global(false);
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v2");
    // After read-only mode goes back on, replica reports a new edit as blocked again, since it synced the earlier plan in between.
    eng.read_only.set_global(true);
    write(a.join("f.txt"), "v2b");
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(count(&events, "blocked g f.txt"), 2, "{:?}", events.lock().unwrap());
    eng.read_only.set_global(false);
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v2b");

    // With `read_only: true` in the config, the job starts out read-only.
    let loaded = load(&format!("jobs:\n{}      read_only: true\n", pair("g", &a, &b, "source <-> dest [edit]"))).unwrap();
    assert!(loaded.jobs[0].read_only_default);
    let eng2 = build(&tmp, &tmp.path().join("state2.db"), loaded, vec![]);
    eng2.cycle(None).unwrap();
    write(a.join("f.txt"), "v3");
    eng2.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v2b");
    // While a job is read-only, its cycles record nothing. Before read-only mode goes off, the test sets source back to match dest. After that, the first writing cycle records matching files.
    write(a.join("f.txt"), "v2b");
    eng2.set_job_read_only("g", false);
    eng2.cycle(None).unwrap();
    write(a.join("f.txt"), "v3");
    eng2.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v3");
}

#[test]
fn archive_keeps_overwritten_and_deleted_content() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "old content");
    write(b.join("f.txt"), "old content");
    write(a.join("gone.txt"), "delete me");
    write(b.join("gone.txt"), "delete me");

    let mut eng = engine(&tmp, &pair("g", &a, &b, "source <-> dest [edit]; source -> dest [delete]"));
    let dir = eng.blobs.dir.clone();
    eng.cycle(None).unwrap();

    // When a file at dest is overwritten or deleted, its old content goes into the blob store with an archive row.
    write(a.join("f.txt"), "new content");
    fs::remove_file(a.join("gone.txt")).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "new content");
    assert_eq!(read(b.join("gone.txt")), None);

    let entries = eng.store.archive_entries("g").unwrap();
    assert_eq!(entries.len(), 2);
    let overwritten = entries.iter().find(|e| e.reason == "overwritten").unwrap();
    assert_eq!(read(dir.join(hex(&overwritten.hash))).unwrap(), "old content");
    assert!(overwritten.path.contains("b/f.txt") || overwritten.path.ends_with("f.txt"));
    let deleted = entries.iter().find(|e| e.reason == "deleted").unwrap();
    assert_eq!(read(dir.join(hex(&deleted.hash))).unwrap(), "delete me");

    // Identical content archived from different paths is stored once.
    write(a.join("f.txt"), "delete me");
    eng.cycle(None).unwrap();  // b/f.txt is overwritten and "new content" is archived.
    write(a.join("f.txt"), "final");
    eng.cycle(None).unwrap();  // b/f.txt is overwritten again and "delete me" is archived, but its blob is already stored from gone.txt.
    let (rows, bytes) = eng.store.archive_stats().unwrap();
    assert_eq!(rows, 4);
    let unique: std::collections::BTreeSet<String> = eng.store.archive_entries("g").unwrap().into_iter().map(|e| hex(&e.hash)).collect();
    assert_eq!(unique.len(), 3, "'delete me' must be stored once");
    assert_eq!(bytes as usize, "old content".len() + "new content".len() + "delete me".len());

    // With a tiny archive.max_size, replica evicts the older rows and keeps only the newest.
    eng.blobs = Blobs { dir: dir.clone(), max_size: 1 };
    write(a.join("f.txt"), "post-cap");
    eng.cycle(None).unwrap();
    let entries = eng.store.archive_entries("g").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(read(dir.join(hex(&entries[0].hash))).unwrap(), "final");
    // Once the last archive row for a blob is evicted, the blob file is deleted from disk.
    assert!(!dir.join(blake3::hash(b"old content").to_hex().to_string()).exists());
}

#[test]
fn overlapping_roots_are_reported_and_skipped_while_the_rest_syncs() {
    let tmp = TempDir::new().unwrap();
    let (a, nested) = (tmp.path().join("a"), tmp.path().join("a/nested"));
    let (c, d) = (tmp.path().join("c"), tmp.path().join("d"));
    let (e, f) = (tmp.path().join("e"), tmp.path().join("f"));
    write(a.join("f.txt"), "x");
    write(nested.join("g.txt"), "y");
    write(e.join("h.txt"), "fine");

    let flow = "source <-> dest [edit]; source -> dest [create]";
    let (eng, events) = engine_with_events(&tmp, &format!("{}{}{}", pair("g1", &a, &c, flow), pair("g2", &nested, &d, flow), pair("g3", &e, &f, flow)));
    // Despite the overlapping roots, the cycle succeeds. Replica reports and skips g1 and g2 while g3 syncs.
    eng.cycle(None).unwrap();
    assert_eq!(read(c.join("f.txt")), None);
    assert_eq!(read(d.join("g.txt")), None);
    assert_eq!(read(f.join("h.txt")).unwrap(), "fine");
    let errors: Vec<String> = events.lock().unwrap().iter().filter(|l| l.starts_with("error")).cloned().collect();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors.iter().all(|l| l.contains("overlapping roots")), "{errors:?}");
    assert!(errors.iter().any(|l| l.starts_with("error g1 ")) && errors.iter().any(|l| l.starts_with("error g2 ")), "{errors:?}");
    // In the report, both jobs show the error. A second cycle emits no new error events.
    let report = eng.report();
    assert!(report.jobs[0].error.as_deref().unwrap_or("").contains("overlapping roots"));
    assert!(report.jobs[1].error.as_deref().unwrap_or("").contains("overlapping roots"));
    assert_eq!(report.jobs[0].state(false), JobState::Error);
    assert_eq!(report.jobs[2].state(false), JobState::InSync);
    eng.cycle(None).unwrap();
    assert_eq!(count(&events, "error"), 2, "{:?}", events.lock().unwrap());
}

#[test]
fn literal_file_patterns_claim_one_file_not_their_folder() {
    let tmp = TempDir::new().unwrap();
    let (conf, desk, lib, lib_copy) = (tmp.path().join("conf.d"), tmp.path().join("Desktop"), tmp.path().join("Desktop/mylibrary"), tmp.path().join("lib-copy"));
    write(conf.join("default.conf"), "server {}");
    write(lib.join("app.js"), "1");

    // nginx-conf.txt goes into Desktop, the folder holding the mylibrary root as well. A single-file side covers just its own file. Both jobs run, with no overlap between their roots.
    let flow = "source <-> dest [edit]; source -> dest [create]";
    let eng = engine(&tmp, &format!(
        "    nginx:\n      sides: {{ source: \"{}/default.conf\", dest: \"{}/nginx-conf.txt\" }}\n      flow: \"{flow}\"\n{}",
        conf.display(), desk.display(), pair("lib", &lib, &lib_copy, flow)
    ));
    eng.cycle(None).unwrap();
    assert_eq!(read(desk.join("nginx-conf.txt")).unwrap(), "server {}");
    assert_eq!(read(lib_copy.join("app.js")).unwrap(), "1");
    assert!(eng.report().jobs.iter().all(|r| r.error.is_none()));
}

#[test]
fn reserved_paths_inside_a_root_are_refused() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "x");
    let (mut eng, events) = engine_with_events(&tmp, &pair("g", &a, &b, "source <-> dest [edit]; source -> dest [create]"));
    // Replica rejects a job log inside a root, since each write to the log shows up as an edit on the next cycle.
    eng.reserved = vec![a.join("logs/g.log")];
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")), None);
    assert_eq!(count(&events, "error g"), 1, "{:?}", events.lock().unwrap());
    assert!(events.lock().unwrap()[0].contains("where replica keeps its own files"));
    let report = eng.report();
    assert_eq!(report.jobs[0].state(false), JobState::Error);
}

#[test]
fn profile_defaults_and_variable_expansion() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "hello");

    // Job g takes its flow and log from the default profile. Its log path expands `${state}` and `${job}`.
    let state = tmp.path().join("live");
    let yaml = format!(
        "state: \"{}\"\nprofiles:\n    default:\n      flow: \"source <-> dest [edit]; source -> dest [create]\"\n      log: \"${{state}}/logs/${{job}}.log\"\njobs:\n    g:\n      sides: {{ source: \"{}/\", dest: \"{}/\" }}\n",
        state.display(), a.display(), b.display()
    );
    let loaded = load(&yaml).unwrap();
    assert_eq!(loaded.jobs[0].log.as_deref(), Some(state.join("logs/g.log").as_path()));
    assert_eq!(config::reserved_paths(&loaded.settings, &loaded.jobs), vec![state.clone(), state.join("logs/g.log")]);

    let eng = build(&tmp, &loaded.settings.db_path().unwrap(), loaded, vec![]);
    eng.cycle(None).unwrap();
    // Over the create edge from the profile, f.txt is copied to dest.
    assert_eq!(read(b.join("f.txt")).unwrap(), "hello");

    // Fields set on the job override the same fields in the profile.
    let yaml2 = "profiles:\n    default:\n      flow: \"source <-> dest [edit]\"\n      where: { path: \"*.md\" }\njobs:\n    h:\n      sides: { source: /tmp/x/, dest: /tmp/y/ }\n      where: { path: \"*.js\" }\n";
    let loaded = load(yaml2).unwrap();
    let pattern = &loaded.jobs[0].sides[0].patterns[0].pattern;
    assert!(pattern.matches(Path::new("/tmp/x/a.js")).is_some());
    assert!(pattern.matches(Path::new("/tmp/x/a.md")).is_none());

    // Patterns with variables load as plain YAML strings.
    let yaml3 = "jobs:\n    t:\n      sides: { source: \"/x/{name}.md\", dest: \"/y/{name}/SKILL.md\" }\n      flow: \"source <-> dest [edit]\"\n";
    assert!(load(yaml3).is_ok());

    // Variables referring to each other in a loop fail to load.
    let yaml4 = "jobs:\n    g:\n      vars: { a: \"${b}\", b: \"${a}\" }\n      sides: { source: /tmp/x/, dest: /tmp/y/ }\n      flow: \"source <-> dest [edit]\"\n      log: \"${a}\"\n";
    let err = match load(yaml4) {
        Err(e) => e.root_cause().to_string(),
        Ok(_) => panic!("circular reference was accepted"),
    };
    assert!(err.contains("circular"), "unexpected error: {err}");
}

#[test]
fn missing_recorded_root_is_not_a_mass_deletion() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "precious");
    write(b.join("f.txt"), "precious");

    let (eng, events) = engine_with_events(&tmp, &pair("g", &a, &b, "source <-> dest [edit delete]"));
    eng.cycle(None).unwrap();

    // Remove the whole dest folder, as happens when a volume is unmounted or a root is renamed.
    // Replica treats a missing root with records as unavailable and keeps the deletions from traveling to source.
    fs::remove_dir_all(&b).unwrap();
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(a.join("f.txt")).unwrap(), "precious");
    // In the report, the job is unavailable, with the reason and no rows. Replica emits the waiting event once.
    let report = eng.report();
    assert!(report.jobs[0].unavailable.as_deref().unwrap_or("").contains("folder is missing"));
    assert!(report.jobs[0].rows.is_empty());
    assert_eq!(report.jobs[0].state(false), JobState::Unavailable);
    assert_eq!(count(&events, "waiting g"), 1, "{:?}", events.lock().unwrap());

    // Once the folder is back, syncing resumes.
    write(b.join("f.txt"), "precious");
    eng.cycle(None).unwrap();
    write(a.join("f.txt"), "precious v2");
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "precious v2");
    assert!(eng.report().jobs[0].unavailable.is_none());
}

#[test]
fn markers_bracket_creates_and_deletes() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");

    let eng = engine(&tmp, &pair("g", &a, &b, "source <-> dest [edit]; source -> dest [create delete]"));

    // Before a create or a delete, replica puts a marker beside the target file. It removes the marker once the plan commits.
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v1");
    assert_eq!(read(b.join("f.txt.replica.tmp")), None);

    fs::remove_file(a.join("f.txt")).unwrap();
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")), None);
    assert_eq!(read(b.join("f.txt.replica.tmp")), None);

    // Replica skips markers left behind by a crash when it scans a folder. They stay out of the job's keys.
    write(b.join("g.txt.replica.tmp"), "service: replica\nop: create\n");
    eng.cycle(None).unwrap();
    assert_eq!(read(a.join("g.txt.replica.tmp")), None);
    assert!(eng.report().jobs[0].rows.iter().all(|r| !r.key.contains("replica.tmp")));
}

#[test]
fn narrowed_pattern_drops_recorded_files_it_no_longer_covers() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("app.js"), "js");
    write(a.join("notes.md"), "md v1");

    let flow = "source <-> dest [edit]; source -> dest [create]";
    let eng = engine(&tmp, &pair("g", &a, &b, flow));
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("notes.md")).unwrap(), "md v1");

    // Narrow the same job to *.js. notes.md still has records but no longer matches.
    let eng2 = engine(&tmp, &format!("{}      where: {{ path: \"*.js\" }}\n", pair("g", &a, &b, flow)));
    write(a.join("notes.md"), "md v2");
    write(a.join("app.js"), "js v2");
    eng2.cycle(None).unwrap();
    assert_eq!(read(b.join("app.js")).unwrap(), "js v2");
    assert_eq!(read(b.join("notes.md")).unwrap(), "md v1");
    assert!(eng2.report().jobs[0].rows.iter().all(|r| r.key != "notes.md"));
}

#[test]
fn pattern_depth_still_finds_files_in_named_subfolders() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("docs/guide.md"), "deep");
    write(a.join("docs/sub/deeper.md"), "deeper");
    write(a.join("top.md"), "top");

    // `docs/*.md` matches files directly inside docs and nothing deeper. top.md and docs/sub/deeper.md stay behind.
    let eng = engine(&tmp, &format!("{}      where: {{ path: \"docs/*.md\" }}\n", pair("g", &a, &b, "source <-> dest [edit]; source -> dest [create]")));
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("docs/guide.md")).unwrap(), "deep");
    assert_eq!(read(b.join("docs/sub/deeper.md")), None);
    assert_eq!(read(b.join("top.md")), None);
}

#[test]
fn new_files_take_the_donor_mode_and_overwrites_keep_the_destination_mode() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("secret.txt"), "v1");
    fs::set_permissions(a.join("secret.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    write(a.join("run.sh"), "#!/bin/sh");
    fs::set_permissions(a.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();

    let eng = engine(&tmp, &pair("g", &a, &b, "source <-> dest [edit]; source -> dest [create]"));
    eng.cycle(None).unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&b.join("secret.txt")), 0o600);
    assert_eq!(mode(&b.join("run.sh")), 0o755);

    // Like cp, an overwrite keeps the mode the destination already had.
    fs::set_permissions(b.join("run.sh"), fs::Permissions::from_mode(0o640)).unwrap();
    write(a.join("run.sh"), "#!/bin/sh\necho v2");
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("run.sh")).unwrap(), "#!/bin/sh\necho v2");
    assert_eq!(mode(&b.join("run.sh")), 0o640);
}

#[test]
fn an_edit_made_while_the_peer_is_unreadable_is_delivered_once_the_peer_returns() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");
    let (eng, events) = engine_with_events(&tmp, &pair("g", &a, &b, "source <-> dest [edit create]"));
    eng.cycle(None).unwrap();
    let seeded = count(&events, "synced");

    // Replace dest/f.txt with a directory to make dest unreadable. Meanwhile, the edit at source waits with its old record unchanged.
    fs::remove_file(b.join("f.txt")).unwrap();
    fs::create_dir_all(b.join("f.txt")).unwrap();
    write(a.join("f.txt"), "v2");
    eng.cycle(None).unwrap();
    eng.cycle(None).unwrap();
    assert!(events.lock().unwrap().iter().any(|l| l.contains("waiting on dest: unreadable")), "{:?}", events.lock().unwrap());
    assert_eq!(count(&events, "synced"), seeded, "no key syncs while the peer is unreadable: {:?}", events.lock().unwrap());

    // When the directory is replaced by the old file, the waiting edit is copied to it.
    fs::remove_dir(b.join("f.txt")).unwrap();
    write(b.join("f.txt"), "v1");
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v2");
    assert_eq!(read(a.join("f.txt")).unwrap(), "v2");
}

#[test]
fn an_edit_at_the_recovered_peer_conflicts_with_the_edit_made_while_it_was_unreadable() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");
    let eng = engine(&tmp, &pair("g", &a, &b, "source <-> dest [edit]"));
    eng.cycle(None).unwrap();

    fs::remove_file(b.join("f.txt")).unwrap();
    fs::create_dir_all(b.join("f.txt")).unwrap();
    write(a.join("f.txt"), "v2");
    eng.cycle(None).unwrap();
    // dest comes back with its own edit. Both sides changed since their records. Replica skips the key as a conflict.
    fs::remove_dir(b.join("f.txt")).unwrap();
    write(b.join("f.txt"), "v1-edited");
    eng.cycle(None).unwrap();
    assert_eq!(read(a.join("f.txt")).unwrap(), "v2");
    assert_eq!(read(b.join("f.txt")).unwrap(), "v1-edited");
    let report = eng.report();
    assert!(report.jobs[0].rows[0].note.as_deref().unwrap_or("").contains("conflict"));
}

#[test]
fn a_deletion_made_while_the_peer_is_unreadable_still_propagates_later() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");
    let eng = engine(&tmp, &pair("g", &a, &b, "source <-> dest [edit]; source -> dest [delete]"));
    eng.cycle(None).unwrap();

    fs::remove_file(b.join("f.txt")).unwrap();
    fs::create_dir_all(b.join("f.txt")).unwrap();
    fs::remove_file(a.join("f.txt")).unwrap();
    eng.cycle(None).unwrap();
    // At source, the record still lists the file. Once dest is readable again, the deletion is still waiting and goes through.
    fs::remove_dir(b.join("f.txt")).unwrap();
    write(b.join("f.txt"), "v1");
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")), None);
    assert_eq!(read(a.join("f.txt")), None);
}

#[test]
fn records_outside_a_narrowed_pattern_are_forgotten() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("app.js"), "js");
    write(a.join("notes.md"), "md v1");
    let flow = "source <-> dest [edit delete]; source -> dest [create]";
    let eng = engine(&tmp, &pair("g", &a, &b, flow));
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("notes.md")).unwrap(), "md v1");

    // Once the job is narrowed to *.js, notes.md is no longer a key and its records are dropped.
    let eng2 = engine(&tmp, &format!("{}      where: {{ path: \"*.js\" }}\n", pair("g", &a, &b, flow)));
    eng2.cycle(None).unwrap();
    assert!(eng2.store.records_for("g").unwrap().get(&Key::parse("path=notes.md").canonical()).is_none());
    // While the job is narrowed, notes.md is deleted on both sides and recreated at source. With the old records gone, the file at source counts as new once the job is widened again. It is then copied to dest.
    fs::remove_file(a.join("notes.md")).unwrap();
    fs::remove_file(b.join("notes.md")).unwrap();
    write(a.join("notes.md"), "md v2");
    eng2.cycle(None).unwrap();
    let eng3 = engine(&tmp, &pair("g", &a, &b, flow));
    eng3.cycle(None).unwrap();
    assert_eq!(read(a.join("notes.md")).unwrap(), "md v2");
    assert_eq!(read(b.join("notes.md")).unwrap(), "md v2");
}

#[test]
fn a_variable_on_one_side_against_a_literal_file_is_rejected_at_load() {
    // In this config, `{path}` appears only on source, since dest is a single file. Loading fails with an error suggesting a split entry or a matching variable.
    let err = load_error("jobs:\n    fx:\n      sides: { source: /conf.d/, dest: /Desktop/x.txt }\n      where: { path: \"*.conf\" }\n      flow: \"source <-> dest [edit]; source -> dest [create]\"\n");
    assert!(err.contains("split"), "unexpected error: {err}");
    assert!(err.contains("{path}"), "unexpected error: {err}");
}

#[test]
fn a_failed_write_is_an_error_with_context_and_leaves_no_journal_behind() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;  // root ignores directory permissions
    }
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(a.join("f.txt"), "v1");
    write(b.join("f.txt"), "v1");

    let (eng, events) = engine_with_events(&tmp, &pair("g", &a, &b, "source <-> dest [edit]"));
    eng.cycle(None).unwrap();

    // Take write permission away from the dest folder. Replica then fails to create the temporary file.
    fs::set_permissions(&b, fs::Permissions::from_mode(0o500)).unwrap();
    write(a.join("f.txt"), "v2");
    eng.cycle(None).unwrap();
    fs::set_permissions(&b, fs::Permissions::from_mode(0o755)).unwrap();
    let errors: Vec<String> = events.lock().unwrap().iter().filter(|l| l.starts_with("error g f.txt")).cloned().collect();
    assert_eq!(errors.len(), 1, "{:?}", events.lock().unwrap());
    assert!(errors[0].contains("creating temp file") && errors[0].contains("f.txt"), "{}", errors[0]);
    // After the failure, the journal row is cleared, no marker is left, and the records are unchanged. On the next cycle, replica retries the write.
    assert!(eng.store.unfinished_intents().unwrap().is_empty());
    assert!(fs::read_dir(&b).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains("replica")));
    assert_eq!(read(b.join("f.txt")).unwrap(), "v1");
    eng.cycle(None).unwrap();
    assert_eq!(read(b.join("f.txt")).unwrap(), "v2");
}
