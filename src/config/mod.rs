//! Configuration loading. After parsing the YAML, `load` merges in the included files. Then, for each job, it merges in the profiles, expands the variables, checks the result, and builds the job for the engine.
//!
//! ```yaml
//! state: ~/scripts/replica/live
//! interval: 1m
//! watch: true
//! vars: { projects: ~/Desktop/Projects }
//! profiles:
//!     default: { log: "${state}/logs/${job}.log" }
//!     two-way: { flow: "source <-> dest [edit create]" }
//! jobs:
//!     mylibrary:
//!         profile: two-way
//!         sides: { source: ~/Desktop/mylibrary/, dest: ~/scripts/desktop-library/ }
//!         where: { path: "*.js" }
//!     style-guide:
//!         sides: { source: ~/scripts/rules/main_style.md, dest: "${projects}/{project}/docs/style/main_style.md" }
//!         split: [project]
//!         flow: "source -> dest [edit create]"
//! ```
//!
//! Path variables in plain braces, such as `{project}`, are part of a pattern. Configuration variables carry a dollar sign, as in `${name}`. Replica expands them before it parses any pattern.

pub mod merge;
pub mod text;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_norway::{Mapping, Value};

use crate::action::{Actions, DEFAULT_TIMEOUT, Shell, Trigger};
use crate::engine::Job;
use crate::flow::{Kind, Policy, rule_sides};
use crate::pattern::{Constraint, Pattern};
use crate::side::{LabeledPattern, Side, compile_ignore, validate_vars};
use text::{CommandText, DashboardText, FileText, JobText, yaml_kind};

/// Default for `archive.max_size`, used when the config leaves it out.
const DEFAULT_ARCHIVE_MAX_SIZE: &str = "100MB";

/// Top-level settings from the config file, with defaults filled in.
#[derive(Clone, Debug)]
pub struct Settings {
    /// State folder for the database, the blob store, and the logs. It is None when the config leaves it out. `check` and `explain` work without it.
    pub state: Option<PathBuf>,
    pub interval: Duration,
    pub watch: bool,
    pub watch_delay: Duration,
    pub read_only: bool,
    pub ignore: Vec<String>,
    pub archive_max_size: u64,
    pub dashboard: Option<DashboardConfig>,
}

/// Dashboard settings.
#[derive(Clone, Debug)]
pub struct DashboardConfig {
    pub port: u16,
    pub recent_events: usize,
    pub refresh: u64,
}

impl Settings {
    /// Path of the database inside the state folder.
    pub fn db_path(&self) -> Option<PathBuf> {
        self.state.as_ref().map(|s| s.join("state.db"))
    }

    /// Folder of the blob store inside the state folder.
    pub fn blob_dir(&self) -> Option<PathBuf> {
        self.state.as_ref().map(|s| s.join("blobs"))
    }
}

/// Result of loading a config: its settings and the jobs built from it.
pub struct Loaded {
    pub settings: Settings,
    pub jobs: Vec<Job>,
    /// Profiles and expanded variables of each job, by job name. `explain` prints them.
    pub origin: BTreeMap<String, Origin>,
}

/// Sources of a job's settings: the profiles it lists, plus its variables with their expanded values. `explain` prints these.
#[derive(Clone, Debug, Default)]
pub struct Origin {
    pub profiles: Vec<String>,
    pub vars: BTreeMap<String, String>,
}

/// Expand a leading tilde and require an absolute path.
pub fn absolute_path(s: &str, what: &str) -> Result<PathBuf> {
    let p = PathBuf::from(shellexpand::tilde(s.trim()).into_owned());
    if !p.is_absolute() {
        bail!("{what}: {s:?} must be an absolute path or start with ~");
    }
    Ok(p)
}

/// Parse a duration like `30s`, `1m`, `2h`, or `500ms`. Zero is rejected.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().ok().with_context(|| format!("duration {s:?} must be a whole number with an optional unit of ms, s, m, or h, as in \"30s\""))?;
    let secs = |mult: u64| n.checked_mul(mult).map(Duration::from_secs).with_context(|| format!("duration {s:?} is too large"));
    let d = match unit.trim() {
        "ms" => Duration::from_millis(n),
        "s" | "" => secs(1)?,
        "m" => secs(60)?,
        "h" => secs(3600)?,
        _ => bail!("duration {s:?} has an unknown unit {unit:?}. Use ms, s, m, or h"),
    };
    if d.is_zero() {
        bail!("duration {s:?} must be greater than zero");
    }
    Ok(d)
}

/// Parse a size like `100MB`, `1.5G`, or a byte count.
pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok().with_context(|| format!("size {s:?} must be a number with an optional unit, as in \"100MB\" or \"1.5G\""))?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "KB" | "K" => 1 << 10,
        "MB" | "M" => 1 << 20,
        "GB" | "G" => 1 << 30,
        "TB" | "T" => 1 << 40,
        _ => bail!("size {s:?} has an unknown unit {:?}. Use B, KB, MB, GB, or TB", unit.trim()),
    };
    Ok((n * mult as f64) as u64)
}

/// Parse YAML text into the typed file form, applying merge keys first.
fn parse_file(yaml: &str, what: &Path) -> Result<FileText> {
    if yaml.trim().is_empty() {
        return Ok(FileText::default());
    }
    // Serde reports the field path and position of a type error only when it reads the YAML straight into the struct. In that mode it ignores merge keys. For a file with `<<`, the text goes into a Value first, where `apply_merge` can resolve the merge keys.
    if !yaml.contains("<<") {
        return serde_norway::from_str(yaml).with_context(|| format!("parsing {}", what.display()));
    }
    let mut value: Value = serde_norway::from_str(yaml).with_context(|| format!("parsing {}", what.display()))?;
    value.apply_merge().with_context(|| format!("parsing {}", what.display()))?;
    serde_norway::from_value(value).with_context(|| format!("parsing {}", what.display()))
}

/// Load a configuration file from disk.
pub fn load_file(path: &Path) -> Result<Loaded> {
    let yaml = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    load(&yaml, path)
}

/// Load configuration text read from `path`. Relative includes are resolved against the folder of `path`. Error messages give `path` as the file at fault.
pub fn load(yaml: &str, path: &Path) -> Result<Loaded> {
    let mut file = parse_file(yaml, path)?;
    let base = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    for entry in std::mem::take(&mut file.include) {
        for included in merge::included_files(&entry, &base)? {
            let text = std::fs::read_to_string(&included).with_context(|| format!("reading {}", included.display()))?;
            let other = parse_file(&text, &included)?;
            merge::merge_included(&mut file, other, path, &included)?;
        }
    }
    let settings = Settings {
        state: file.state.as_deref().map(|s| absolute_path(s, "state")).transpose()?,
        interval: parse_duration(file.interval.as_deref().unwrap_or("30s")).context("interval")?,
        watch: file.watch.unwrap_or(true),
        watch_delay: parse_duration(file.watch_delay.as_deref().unwrap_or("2s")).context("watch_delay")?,
        read_only: file.read_only.unwrap_or(false),
        ignore: file.ignore.clone(),
        archive_max_size: parse_size(file.archive.as_ref().and_then(|a| a.max_size.as_deref()).unwrap_or(DEFAULT_ARCHIVE_MAX_SIZE)).context("archive.max_size")?,
        dashboard: file.dashboard.as_ref().map(|d: &DashboardText| DashboardConfig { port: d.port, recent_events: d.recent_events, refresh: d.refresh }),
    };
    compile_ignore(&settings.ignore).context("ignore")?;
    check_profiles(&file.profiles)?;
    let mut scope = file.vars.clone();
    if let Some(state) = &settings.state {
        scope.entry("state".into()).or_insert_with(|| state.display().to_string());
    }
    let mut jobs = Vec::new();
    let mut origin = BTreeMap::new();
    for (key, value) in &file.jobs {
        let name = key.as_str().with_context(|| format!("a job name is {}. Write job names as strings", yaml_kind(key)))?;
        let Value::Mapping(body) = value else { bail!("job {name:?} must be a mapping of job fields, such as sides and flow") };
        for (copy_name, copy_body, each_vars) in merge::stamp(name, body)? {
            if jobs.iter().any(|r: &Job| r.name == copy_name) {
                bail!("job {copy_name:?} is defined twice");
            }
            let (job, origin_of) = build_job(&copy_name, &copy_body, &file.profiles, &scope, &each_vars, &settings).with_context(|| format!("job {copy_name:?}"))?;
            origin.insert(copy_name, origin_of);
            jobs.push(job);
        }
    }
    Ok(Loaded { settings, jobs, origin })
}

/// Fail if a profile has an unknown field. Profiles get this check before any job is built. A typo in a profile is then reported against the profile itself, instead of against the first job that uses it.
fn check_profiles(profiles: &Mapping) -> Result<()> {
    for (k, v) in profiles {
        let name = k.as_str().with_context(|| format!("a profile name is {}. Write profile names as strings", yaml_kind(k)))?;
        let Value::Mapping(body) = v else { bail!("profile {name:?} must be a mapping of job fields") };
        let unknown = merge::unknown_fields(body, &text::JOB_FIELDS);
        if let Some(field) = unknown.iter().next() {
            bail!("profile {name:?}: unknown field {field:?} (jobs accept {})", text::JOB_FIELDS.join(", "));
        }
    }
    Ok(())
}

/// Merge a job's profiles into its body, expand its variables, then check and build the job. For `explain`, return the job's profiles and variables as well.
fn build_job(name: &str, body: &Mapping, profiles: &Mapping, scope: &BTreeMap<String, String>, each: &BTreeMap<String, String>, settings: &Settings) -> Result<(Job, Origin)> {
    let assembled = merge::assemble(body, profiles)?;
    // Read the job's own `vars` from the assembled body, where a profile may have supplied them. Their values may refer to variables from the outer scope.
    let mut vars = scope.clone();
    vars.insert("job".into(), name.to_owned());
    vars.extend(each.iter().map(|(k, v)| (k.clone(), v.clone())));
    if let Some(Value::Mapping(own)) = assembled.get("vars") {
        for (k, v) in own {
            let (Some(k), Some(v)) = (k.as_str(), v.as_str()) else { bail!("vars must map each name to a string value, as in `projects: ~/Projects`") };
            vars.insert(k.to_owned(), v.to_owned());
        }
    }
    let mut expanded = match merge::expand_value(&Value::Mapping(assembled), &vars)? {
        Value::Mapping(m) => m,
        _ => unreachable!(),
    };
    text::rename_where(&mut expanded);
    let profiles_used: Vec<String> = match body.get("profile") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Sequence(v)) => v.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    };
    let text: JobText = serde_norway::from_value(Value::Mapping(expanded)).map_err(|e| anyhow::anyhow!("{}", e.to_string().replace("where_", "where")))?;
    let job = assemble_job(name, text, settings)?;
    let mut shown = BTreeMap::new();
    for (k, v) in &vars {
        if !scope.contains_key(k) || k == "state" {
            shown.insert(k.clone(), merge::expand_vars(v, &vars)?);
        }
    }
    let origin_of = Origin { profiles: profiles_used, vars: shown };
    Ok((job, origin_of))
}

/// Build the sides of a job from its `sides` mapping. Each entry is a pattern, a list of patterns, or a map from labels to patterns.
fn build_sides(sides: &Mapping) -> Result<Vec<Side>> {
    let mut out = Vec::new();
    for (k, v) in sides {
        let side = k.as_str().with_context(|| format!("a side name is {}. Write side names as strings", yaml_kind(k)))?;
        let parse = |s: &str| Pattern::parse(s).with_context(|| format!("side {side:?}"));
        let patterns = match v {
            Value::String(s) => vec![LabeledPattern { label: None, pattern: parse(s)? }],
            Value::Sequence(items) => {
                if items.is_empty() {
                    bail!("side {side:?} lists no patterns. Give it at least one folder or file");
                }
                items.iter().map(|item| {
                    let s = item.as_str().with_context(|| format!("side {side:?}: a pattern in the list is {}. Write each pattern as a string", yaml_kind(item)))?;
                    Ok(LabeledPattern { label: Some(s.trim().to_owned()), pattern: parse(s)? })
                }).collect::<Result<Vec<_>>>()?
            }
            Value::Mapping(m) => {
                if m.is_empty() {
                    bail!("side {side:?} lists no patterns. Give it at least one folder or file");
                }
                m.iter().map(|(label, item)| {
                    let label = label.as_str().with_context(|| format!("side {side:?}: location names must be strings"))?;
                    let s = item.as_str().with_context(|| format!("side {side:?}: location {label:?} is {}. Write its pattern as a string", yaml_kind(item)))?;
                    Ok(LabeledPattern { label: Some(label.to_owned()), pattern: parse(s)? })
                }).collect::<Result<Vec<_>>>()?
            }
            other => bail!("side {side:?} is {}. Write a pattern, a list of patterns, or a map of names to patterns", yaml_kind(other)),
        };
        let mut seen = BTreeSet::new();
        for loc in &patterns {
            if !seen.insert(loc.pattern.text().to_owned()) {
                bail!("side {side:?} lists {} twice", loc.pattern.text());
            }
        }
        out.push(Side { name: side.to_owned(), patterns });
    }
    if out.len() < 2 {
        bail!("a job needs at least two sides, such as source and dest, but this one has {}", crate::dashboard::plural(out.len(), "side"));
    }
    Ok(out)
}

/// Apply the `where` block. Each entry constrains its variable in each pattern that has that variable.
fn apply_where(sides: &mut [Side], where_: &BTreeMap<String, Value>) -> Result<()> {
    for (var, spec) in where_ {
        let texts: Vec<String> = match spec {
            Value::String(s) => vec![s.clone()],
            Value::Sequence(items) => items.iter().map(|v| v.as_str().map(str::to_owned).with_context(|| format!("where.{var}: constraints must be strings"))).collect::<Result<_>>()?,
            other => bail!("where.{var} is {}. Write a glob, a ~regex~, or a list of them", yaml_kind(other)),
        };
        let mut applied = false;
        for text in texts {
            let constraint = Constraint::parse(&text).with_context(|| format!("where.{var}"))?;
            for side in sides.iter_mut() {
                for loc in &mut side.patterns {
                    if loc.pattern.var_names().contains(var.as_str()) {
                        loc.pattern.constrain(var, constraint.clone())?;
                        applied = true;
                    }
                }
            }
        }
        if !applied {
            bail!("where.{var}: no side has a variable {{{var}}}");
        }
    }
    Ok(())
}

/// Sort the job's variables into identity variables and split variables. A variable on all sides is part of the file identity. A variable on some of the sides must be listed under `split`. Any other case is an error with a suggested fix.
fn classify(sides: &[Side], declared: &[String]) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let per_side: Vec<(&str, BTreeSet<String>)> = sides.iter().map(|s| (s.name.as_str(), s.var_names())).collect();
    let all: BTreeSet<String> = per_side.iter().flat_map(|(_, v)| v.iter().cloned()).collect();
    let split: BTreeSet<String> = declared.iter().cloned().collect();
    for f in &split {
        if !all.contains(f) {
            bail!("split lists {{{f}}}, but no side has that variable. Remove it from split, or add it to a side pattern");
        }
        if per_side.iter().all(|(_, v)| v.contains(f)) {
            bail!("split lists {{{f}}}, but it appears on every side. A variable on all sides is part of the file identity. Remove it from split, or list its values under each to get a separate job per value");
        }
    }
    let mut identity = BTreeSet::new();
    for var in &all {
        if split.contains(var) {
            continue;
        }
        let with: Vec<&str> = per_side.iter().filter(|(_, v)| v.contains(var)).map(|(n, _)| *n).collect();
        let without: Vec<&str> = per_side.iter().filter(|(_, v)| !v.contains(var)).map(|(n, _)| *n).collect();
        if without.is_empty() {
            identity.insert(var.clone());
            continue;
        }
        let hint = if var == "path" {
            format!(" If {} should be a folder, add a trailing slash to its pattern.", without.join(" and "))
        } else {
            String::new()
        };
        bail!(
            "variable {{{var}}} appears on {} but not on {}. Add it to every side to make it part of the file identity, or list it under split to give {} one location per value.{hint}",
            with.join(", "), without.join(", "), with.join(", ")
        );
    }
    validate_vars(sides, &identity, &split)?;
    Ok((identity, split))
}

/// Build the shell command for an `on` or `transform` entry, with its own timeout or the default.
fn shell_of(cmd: &CommandText, what: &str) -> Result<Shell> {
    let timeout = match &cmd.timeout {
        Some(t) => parse_duration(t).with_context(|| format!("{what}: timeout"))?,
        None => DEFAULT_TIMEOUT,
    };
    if cmd.run.trim().is_empty() {
        bail!("{what}: the command is empty. Give a shell command to run");
    }
    Ok(Shell { text: cmd.run.clone(), timeout })
}

/// Check the expanded text of a job and build it.
fn assemble_job(name: &str, text: JobText, settings: &Settings) -> Result<Job> {
    let mut sides = build_sides(&text.sides)?;
    apply_where(&mut sides, &text.where_)?;
    let (identity, split) = classify(&sides, &text.split)?;
    let policy = Policy::parse(&text.flow, &text.resolve).context("flow")?;
    if policy.flow.is_empty() {
        bail!("flow carries nothing between the sides. Write at least one edge, such as \"source <-> dest\"");
    }
    let declared: BTreeSet<&str> = sides.iter().map(|s| s.name.as_str()).collect();
    for side in policy.flow.sides().iter().chain(rule_sides(&policy.resolve).iter()) {
        if !declared.contains(side) {
            bail!("flow or resolve refers to undeclared side {side:?} (declared: {})", declared.iter().cloned().collect::<Vec<_>>().join(", "));
        }
    }
    let mut transforms = BTreeMap::new();
    for (edge, cmd) in &text.transform {
        let (from, to) = edge.split_once("->").with_context(|| format!("transform {edge:?}: write the edge as \"from -> to\""))?;
        let (from, to) = (from.trim(), to.trim());
        for s in [from, to] {
            if !declared.contains(s) {
                bail!("transform {edge:?} refers to undeclared side {s:?}");
            }
        }
        if Kind::ALL.iter().any(|k| policy.flow.has_outgoing(*k, to)) {
            bail!("transform {edge:?}: side {to:?} receives transformed content and must have no outgoing edges in flow. Remove the flow edges that start at {to:?}");
        }
        transforms.insert((from.to_owned(), to.to_owned()), shell_of(cmd, &format!("transform {edge:?}"))?);
    }
    let mut actions = Actions::default();
    for (word, cmd) in &text.on {
        let trigger = Trigger::parse(word).with_context(|| format!("on.{word}: unknown event (use changed, synced, blocked, conflict, or error)"))?;
        actions.on.insert(trigger, shell_of(cmd, &format!("on.{word}"))?);
    }
    let mut ignore_text = settings.ignore.clone();
    ignore_text.extend(text.ignore.iter().cloned());
    let ignore = compile_ignore(&ignore_text).context("ignore")?;
    let log = text.log.as_deref().map(|l| absolute_path(l, "log")).transpose()?;
    Ok(Job {
        name: name.to_owned(),
        sides,
        identity,
        split,
        policy,
        ignore,
        ignore_text,
        copy_times: text.copy_times,
        read_only_default: text.read_only,
        watch: text.watch,
        actions,
        transforms,
        log,
    })
}

/// Paths replica writes to: the state folder and the log file of each job. A side's root may neither contain one of these paths nor lie inside one.
pub fn reserved_paths(settings: &Settings, jobs: &[Job]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = settings.state.iter().cloned().collect();
    out.extend(jobs.iter().filter_map(|r| r.log.clone()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_text(yaml: &str) -> Result<Loaded> {
        load(yaml, Path::new("/cfg/config.yaml"))
    }

    fn load_err(yaml: &str) -> String {
        match load_text(yaml) {
            Err(e) => format!("{e:#}"),
            Ok(_) => panic!("config was accepted:\n{yaml}"),
        }
    }

    const PAIR: &str = "jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    flow: \"source <-> dest\"\n";

    #[test]
    fn a_plain_pair_loads_with_defaults() {
        let loaded = load_text(PAIR).unwrap();
        assert_eq!(loaded.settings.interval, Duration::from_secs(30));
        assert!(loaded.settings.watch);
        let r = &loaded.jobs[0];
        assert_eq!(r.identity, BTreeSet::from(["path".to_string()]));
        assert!(r.split.is_empty());
        assert!(r.policy.flow.carries(Kind::Create, "source", "dest"));
        assert!(!r.policy.flow.carries(Kind::Delete, "source", "dest"));
        assert!(r.copy_times && r.watch && !r.read_only_default);
    }

    #[test]
    fn settings_are_resolved() {
        let loaded = load_text(&format!("state: /var/replica\ninterval: 2m\nwatch_delay: 500ms\nread_only: true\nignore: [\"**/.DS_Store\"]\narchive: {{ max_size: 10M }}\ndashboard: {{ port: 1 }}\n{PAIR}")).unwrap();
        let s = &loaded.settings;
        assert_eq!(s.db_path().unwrap(), PathBuf::from("/var/replica/state.db"));
        assert_eq!(s.blob_dir().unwrap(), PathBuf::from("/var/replica/blobs"));
        assert_eq!(s.interval, Duration::from_secs(120));
        assert_eq!(s.watch_delay, Duration::from_millis(500));
        assert!(s.read_only);
        assert_eq!(s.archive_max_size, 10 << 20);
        assert_eq!(s.dashboard.as_ref().unwrap().port, 1);
        assert_eq!(loaded.jobs[0].ignore_text, vec!["**/.DS_Store"]);
        assert!(load_err(&format!("interval: 0\n{PAIR}")).starts_with("interval:"));
        assert!(load_err(&format!("archive: {{ max_size: 10 parsecs }}\n{PAIR}")).starts_with("archive.max_size:"));
        assert!(load_err(&format!("dashboard: {{ port: abc }}\n{PAIR}")).contains("dashboard.port"));
        assert!(load_err(&format!("state: live\n{PAIR}")).contains("absolute"));
    }

    #[test]
    fn profiles_variables_and_each_compose() {
        let yaml = "state: /live\nvars: { projects: /p }\nprofiles:\n  default: { log: \"${state}/logs/${job}.log\" }\n  mirror: { flow: \"source -> dest [all]\", resolve: newer }\njobs:\n  rules:\n    profile: mirror\n    each: { project: [alpha, beta] }\n    sides: { source: /rules/, dest: \"${projects}/${project}/docs/\" }\n    vars: { extra: \"${project}-x\" }\n";
        let loaded = load_text(yaml).unwrap();
        let names: Vec<&str> = loaded.jobs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["rules-alpha", "rules-beta"]);
        let r = &loaded.jobs[1];
        assert_eq!(r.sides[1].patterns[0].pattern.text(), "/p/beta/docs/{path...}");
        assert_eq!(r.log.as_deref(), Some(Path::new("/live/logs/rules-beta.log")));
        assert!(r.policy.flow.carries(Kind::Delete, "source", "dest"));
        let origin_of = &loaded.origin["rules-beta"];
        assert_eq!(origin_of.profiles, vec!["mirror"]);
        assert_eq!(origin_of.vars["extra"], "beta-x");
    }

    #[test]
    fn errors_name_the_job_side_and_field() {
        let err = load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    flow: \"source <-> dest\"\n    patern: x\n");
        assert!(err.contains("job \"r\"") && err.contains("unknown field `patern`"), "{err}");
        let err = load_err("profiles:\n  p: { patern: x }\njobs:\n  r:\n    profile: p\n    sides: { source: /a/, dest: /b/ }\n    flow: \"source <-> dest\"\n");
        assert!(err.contains("profile \"p\"") && err.contains("patern"), "{err}");
        let err = load_err("jobs:\n  r:\n    profile: nope\n    sides: { source: /a/, dest: /b/ }\n    flow: \"source <-> dest\"\n");
        assert!(err.contains("profile \"nope\" is not defined"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    flow: \"source <-> other\"\n");
        assert!(err.contains("undeclared side \"other\""), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    flow: \"\"\n");
        assert!(err.contains("carries nothing"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    flow: \"source <-> dest\"\n    log: logs/r.log\n");
        assert!(err.contains("log") && err.contains("absolute"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: relative/, dest: /b/ }\n    flow: \"source <-> dest\"\n");
        assert!(err.contains("side \"source\"") && err.contains("absolute"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: /a/ }\n    flow: \"source <-> dest\"\n");
        assert!(err.contains("at least two"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    flow: \"source <-> dest\"\n    on: { lunch: echo }\n");
        assert!(err.contains("on.lunch"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    flow: \"source <-> dest\"\n    log: \"${nope}/x.log\"\n");
        assert!(err.contains("undefined variable"), "{err}");
    }

    #[test]
    fn variables_on_some_sides_must_be_declared_split() {
        let err = load_err("jobs:\n  r:\n    sides: { source: /rules/main.md, dest: \"/p/{project}/docs/main.md\" }\n    flow: \"source -> dest\"\n");
        assert!(err.contains("{project}") && err.contains("split"), "{err}");
        let ok = load_text("jobs:\n  r:\n    sides: { source: /rules/main.md, dest: \"/p/{project}/docs/main.md\" }\n    split: [project]\n    flow: \"source -> dest\"\n").unwrap();
        assert!(ok.jobs[0].identity.is_empty());
        assert_eq!(ok.jobs[0].split, BTreeSet::from(["project".to_string()]));
        // With a file pattern on one side and a folder pattern on the other, the error includes the trailing-slash hint.
        let err = load_err("jobs:\n  r:\n    sides: { source: /a, dest: /b/ }\n    flow: \"source <-> dest\"\n");
        assert!(err.contains("trailing slash"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    split: [zzz]\n    flow: \"source <-> dest\"\n");
        assert!(err.contains("no side has that variable"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { source: \"/a/{p}/\", dest: \"/b/{p}/\" }\n    split: [p]\n    flow: \"source <-> dest\"\n");
        assert!(err.contains("every side"), "{err}");
        let err = load_err("jobs:\n  r:\n    sides: { a: \"/x/{name}.md\", b: \"/y/{other}/f.md\" }\n    flow: \"a <-> b\"\n");
        assert!(err.contains("{name}") || err.contains("{other}"), "{err}");
    }

    #[test]
    fn where_constrains_variables_and_lists_are_locations() {
        let loaded = load_text("jobs:\n  r:\n    sides:\n      source: /a/\n      dest: [/b/, /c/]\n      named: { x: /d/, y: /e/ }\n    where: { path: [\"*.js\", \"!*.min.js\"] }\n    flow: \"source -> {dest, named}\"\n").unwrap();
        let r = &loaded.jobs[0];
        assert_eq!(r.sides[1].patterns.iter().map(|l| l.label.clone().unwrap()).collect::<Vec<_>>(), vec!["/b/", "/c/"]);
        assert_eq!(r.sides[2].patterns[0].label.as_deref(), Some("x"));
        assert!(r.sides[0].patterns[0].pattern.matches(Path::new("/a/app.js")).is_some());
        assert!(r.sides[0].patterns[0].pattern.matches(Path::new("/a/app.min.js")).is_none());
        assert!(load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    where: { nope: \"*\" }\n    flow: \"source <-> dest\"\n").contains("no side has a variable {nope}"));
        assert!(load_err("jobs:\n  r:\n    sides: { source: /a/, dest: /b/ }\n    where: { path: \"[\" }\n    flow: \"source <-> dest\"\n").contains("where.path"));
    }

    #[test]
    fn transforms_need_a_sink_side() {
        let yaml = "jobs:\n  r:\n    sides: { src: /a/, out: /b/ }\n    flow: \"src -> out [edit create]\"\n    transform: { \"src -> out\": \"sassc ${in} ${out}\" }\n";
        let loaded = load_text(yaml).unwrap();
        assert_eq!(loaded.jobs[0].transforms[&("src".to_string(), "out".to_string())].text, "sassc ${in} ${out}");
        let err = load_err("jobs:\n  r:\n    sides: { src: /a/, out: /b/ }\n    flow: \"src <-> out\"\n    transform: { \"src -> out\": \"cmd\" }\n");
        assert!(err.contains("no outgoing edges"), "{err}");
    }

    #[test]
    fn includes_merge_and_refuse_duplicates() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("config.yaml");
        std::fs::create_dir_all(tmp.path().join("job")).unwrap();
        std::fs::write(tmp.path().join("job/a.yaml"), "jobs:\n  a:\n    sides: { s: /a/, d: /b/ }\n    flow: \"s <-> d\"\n").unwrap();
        std::fs::write(&main, "include: [\"job/*.yaml\"]\njobs:\n  b:\n    sides: { s: /c/, d: /d/ }\n    flow: \"s <-> d\"\n").unwrap();
        let loaded = load_file(&main).unwrap();
        let mut names: Vec<&str> = loaded.jobs.iter().map(|r| r.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["a", "b"]);
        std::fs::write(&main, "include: [\"job/*.yaml\"]\njobs:\n  a:\n    sides: { s: /c/, d: /d/ }\n    flow: \"s <-> d\"\n").unwrap();
        let err = match load_file(&main) {
            Err(e) => format!("{e:#}"),
            Ok(_) => panic!("a duplicate job was accepted"),
        };
        assert!(err.contains("defined in both"), "{err}");
    }

    #[test]
    fn merge_keys_and_file_order_are_kept() {
        let yaml = "jobs:\n  base: &base\n    sides: { a: /a/, b: /b/ }\n    flow: \"a <-> b\"\n  other:\n    <<: *base\n    where: { path: \"*.md\" }\n  zeta:\n    sides: { a: /z/, b: /y/ }\n    flow: \"a <-> b\"\n";
        let loaded = load_text(yaml).unwrap();
        let names: Vec<&str> = loaded.jobs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["base", "other", "zeta"]);
        assert!(loaded.jobs[1].sides[0].patterns[0].pattern.matches(Path::new("/a/x.md")).is_some());
    }

    #[test]
    fn durations_and_sizes_parse() {
        assert!(parse_duration("0").is_err());
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_size("1.5G").unwrap(), (1.5 * (1u64 << 30) as f64) as u64);
        assert_eq!(parse_size("42").unwrap(), 42);
    }
}
