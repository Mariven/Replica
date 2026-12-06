//! Command-line parsing, plus the code for most subcommands. Check, explain, plan, and forget need no running replica. Status, history, and the control commands talk to the running replica over its dashboard port.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::blobs::Blobs;
use crate::config::{self, Loaded};
use crate::decide::describe_plan;
use crate::engine::{self, Engine, JobState};
use crate::flow::Kind;
use crate::disk::Local;
use crate::side::display_names;
use crate::store::Store;

pub const USAGE: &str = "usage: replica <command> [options]

Start and stop:
    start                      start replica in the background, now and at each login
    stop                       stop replica until you start it again
    restart                    stop replica and start it again, for example after you edit the config
    status [--json]            show whether replica is running and what each job is doing

While it runs:
    sync                       sync every job now
    pause                      stop syncing until you run resume
    resume                     start syncing again
    read-only on|off [JOB]     turn read-only mode on or off for all jobs, or for JOB alone
    history JOB [--json]       list the archived versions of a job's files

Config:
    check                      check the config for mistakes
    explain [JOB]              show each job as replica reads it from the config
    plan [JOB]                 show what the next sync would do, without changing anything

Other:
    forget JOB LOCATION        delete the records of a location after you replace its folder
    run                        run replica in this terminal instead of in the background

Options:
    --config PATH              use this config file instead of config.yaml in the replica folder
    --port N                   connect to the running replica on port N instead of the dashboard port in the config
    --once                     with run: sync once, then exit
    --read-only                with run: start with read-only mode on
    --help, --version          show this help, or the version number";

/// Default config file, used when --config is absent.
pub fn default_config() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/config.yaml"))
}

/// Parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Run { config: PathBuf, once: bool, read_only: bool },
    Check { config: PathBuf },
    Explain { config: PathBuf, job: Option<String> },
    Plan { config: PathBuf, job: Option<String> },
    Start { config: PathBuf },
    Stop,
    Restart,
    Status { port: Port, json: bool },
    Control { port: Port, action: &'static str },
    ReadOnly { port: Port, on: bool, job: Option<String> },
    History { port: Port, job: String, json: bool },
    Forget { config: PathBuf, job: String, location: String },
    Help,
    Version,
}

/// Port for talking to the running replica: a number from --port, or the dashboard port set in a config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Port {
    Number(u16),
    FromConfig(PathBuf),
}

impl Port {
    /// Get the port number. For a config path, load the file and take its dashboard port.
    pub fn resolve(&self) -> Result<u16> {
        match self {
            Port::Number(n) => Ok(*n),
            Port::FromConfig(path) => {
                let loaded = config::load_file(path)?;
                loaded.settings.dashboard.map(|d| d.port).with_context(|| format!("{} sets no dashboard port. Add a dashboard section with a port, such as `dashboard: {{ port: 18516 }}`, or pass --port", path.display()))
            }
        }
    }
}

/// Expand `~` in a command-line path.
fn path_arg(s: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(s).into_owned())
}

/// Parse the command line after the program name.
pub fn parse(args: &[String]) -> Result<Command> {
    let Some(first) = args.first() else { bail!("{USAGE}") };
    let mut config: Option<PathBuf> = None;
    let mut port: Option<u16> = None;
    let mut once = false;
    let mut read_only = false;
    let mut json = false;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--config" => {
                i += 1;
                config = Some(path_arg(args.get(i).with_context(|| format!("--config needs a path\n{USAGE}"))?));
            }
            _ if arg.starts_with("--config=") => config = Some(path_arg(&arg["--config=".len()..])),
            "--port" => {
                i += 1;
                port = Some(args.get(i).with_context(|| format!("--port needs a number\n{USAGE}"))?.parse().context("--port must be a number")?);
            }
            _ if arg.starts_with("--port=") => port = Some(arg["--port=".len()..].parse().context("--port must be a number")?),
            "--once" => once = true,
            "--read-only" => read_only = true,
            "--json" => json = true,
            _ if arg.starts_with("--") => bail!("unknown option {arg:?}\n{USAGE}"),
            _ => positional.push(arg.to_owned()),
        }
        i += 1;
    }
    let config = config.unwrap_or_else(default_config);
    let port = match port {
        Some(n) => Port::Number(n),
        None => Port::FromConfig(config.clone()),
    };
    let extra = |n: usize| -> Result<()> {
        if positional.len() > n {
            bail!("unexpected argument {:?}\n{USAGE}", positional[n]);
        }
        Ok(())
    };
    Ok(match first.as_str() {
        "--help" | "-h" | "help" => Command::Help,
        "--version" | "-V" | "version" => Command::Version,
        "run" => { extra(0)?; Command::Run { config, once, read_only } }
        "check" => { extra(0)?; Command::Check { config } }
        "explain" => { extra(1)?; Command::Explain { config, job: positional.first().cloned() } }
        "plan" => { extra(1)?; Command::Plan { config, job: positional.first().cloned() } }
        "start" => { extra(0)?; Command::Start { config } }
        "stop" => { extra(0)?; Command::Stop }
        "restart" => { extra(0)?; Command::Restart }
        "status" => { extra(0)?; Command::Status { port, json } }
        "sync" => { extra(0)?; Command::Control { port, action: "sync" } }
        "pause" => { extra(0)?; Command::Control { port, action: "pause" } }
        "resume" => { extra(0)?; Command::Control { port, action: "resume" } }
        "read-only" => {
            extra(2)?;
            let on = match positional.first().map(String::as_str) {
                Some("on") => true,
                Some("off") => false,
                _ => bail!("read-only needs on or off\n{USAGE}"),
            };
            Command::ReadOnly { port, on, job: positional.get(1).cloned() }
        }
        "history" => {
            extra(1)?;
            let job = positional.first().cloned().with_context(|| format!("history needs a job name\n{USAGE}"))?;
            Command::History { port, job, json }
        }
        "forget" => {
            extra(2)?;
            let [job, location] = positional.as_slice() else { bail!("forget needs a job name and a location id, as explain shows it in brackets\n{USAGE}") };
            Command::Forget { config, job: job.clone(), location: location.clone() }
        }
        other => bail!("unknown command {other:?}\n{USAGE}"),
    })
}

/// Load the configuration and run the static checks, as startup does. A problem with a reserved path is fatal. Any other problems come back as messages for the caller to print.
pub fn load_checked(path: &Path) -> Result<(Loaded, Vec<String>)> {
    let loaded = config::load_file(path)?;
    engine::ensure_jobs(&loaded.jobs)?;
    let reserved = config::reserved_paths(&loaded.settings, &loaded.jobs);
    let (fatal, problems): (Vec<_>, Vec<_>) = engine::check(&loaded.jobs, &reserved, &Local).into_iter().partition(|p| p.reserved);
    if !fatal.is_empty() {
        bail!("{}", fatal.into_iter().map(|p| p.message).collect::<Vec<_>>().join("\n"));
    }
    Ok((loaded, problems.into_iter().map(|p| p.message).collect()))
}

/// Run the check subcommand. Print each problem to standard error, and return exit status 1 if there were problems, or 0 if there were none.
pub fn check(path: &Path) -> Result<i32> {
    let (loaded, problems) = load_checked(path)?;
    for p in &problems {
        eprintln!("{p}");
    }
    if problems.is_empty() {
        println!("ok: {} from {}", crate::dashboard::plural(loaded.jobs.len(), "job"), path.display());
        return Ok(0);
    }
    Ok(1)
}

/// Pick the jobs for a subcommand: all of them, or the single named one.
fn select<'a>(loaded: &'a Loaded, job: Option<&str>) -> Result<Vec<&'a engine::Job>> {
    match job {
        None => Ok(loaded.jobs.iter().collect()),
        Some(name) => {
            let found: Vec<&engine::Job> = loaded.jobs.iter().filter(|r| r.name == name).collect();
            if found.is_empty() {
                bail!("no job named {name:?} (configured: {})", loaded.jobs.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", "));
            }
            Ok(found)
        }
    }
}

/// Run the explain subcommand. Return a description of each job as loaded, with its profiles, variables, patterns, locations, and flow.
pub fn explain(path: &Path, job: Option<&str>) -> Result<String> {
    let loaded = config::load_file(path)?;
    let mut out = String::new();
    let s = &loaded.settings;
    out.push_str(&format!("config: {}\n", path.display()));
    out.push_str(&format!("state: {}\n", s.state.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(not set, but run needs one)".into())));
    out.push_str(&format!("interval: {:?}, watch: {}, watch_delay: {:?}, read_only: {}\n", s.interval, s.watch, s.watch_delay, s.read_only));
    if !s.ignore.is_empty() {
        out.push_str(&format!("ignore: {}\n", s.ignore.join(", ")));
    }
    for job in select(&loaded, job)? {
        out.push('\n');
        out.push_str(&format!("job {}\n", job.name));
        if let Some(origin_of) = loaded.origin.get(&job.name) {
            if !origin_of.profiles.is_empty() {
                out.push_str(&format!("    profiles: {}\n", origin_of.profiles.join(", ")));
            }
            for (k, v) in &origin_of.vars {
                out.push_str(&format!("    ${{{k}}} = {v}\n"));
            }
        }
        let identity: Vec<&str> = job.identity.iter().map(String::as_str).collect();
        out.push_str(&format!("    key: {}\n", if identity.is_empty() { "(one file)".to_string() } else { format!("{{{}}}", identity.join("}, {")) }));
        if !job.split.is_empty() {
            out.push_str(&format!("    split: {}\n", job.split.iter().cloned().collect::<Vec<_>>().join(", ")));
        }
        for side in &job.sides {
            for loc in &side.patterns {
                let depth = loc.pattern.depth().map(|d| d.to_string()).unwrap_or_else(|| "unbounded".into());
                out.push_str(&format!("    side {}: {}  (root {}, depth {depth})\n", side.name, loc.pattern, loc.pattern.root().display()));
                for v in loc.pattern.vars() {
                    for c in &v.constraints {
                        out.push_str(&format!("        {{{}}} must match {}\n", v.name, c.text()));
                    }
                }
            }
        }
        match engine::expand(job, &Local) {
            Ok(locations) => {
                let names = display_names(&locations);
                for (r, name) in locations.iter().zip(&names) {
                    let exists = if Local::default().is_dir_path(r.root()) { "" } else { "  (folder missing)" };
                    out.push_str(&format!("    location {} [{}]: {}{exists}\n", name, r.id(), r.pattern));
                }
            }
            Err(e) => out.push_str(&format!("    locations: cannot expand: {e:#}\n")),
        }
        for kind in Kind::ALL {
            let closure = job.policy.flow.closure(kind);
            if closure.is_empty() {
                continue;
            }
            let parts: Vec<String> = closure.iter().filter(|(_, to)| !to.is_empty()).map(|(from, to)| format!("{from} -> {}", to.iter().cloned().collect::<Vec<_>>().join(", "))).collect();
            out.push_str(&format!("    {} travels: {}\n", kind.word(), parts.join("; ")));
        }
        if job.policy.resolve.is_empty() {
            out.push_str("    resolve: (no rules: replica skips conflicting files)\n");
        } else {
            out.push_str(&format!("    resolve: {}\n", job.policy.resolve.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("; ")));
        }
        if !job.ignore_text.is_empty() {
            out.push_str(&format!("    ignore: {}\n", job.ignore_text.join(", ")));
        }
        for ((a, b), shell) in &job.transforms {
            out.push_str(&format!("    transform {a} -> {b}: {}\n", shell.text));
        }
        for (trigger, shell) in &job.actions.on {
            out.push_str(&format!("    on {}: {}\n", trigger.word(), shell.text));
        }
        if let Some(log) = &job.log {
            out.push_str(&format!("    log: {}\n", log.display()));
        }
        out.push_str(&format!("    copy_times: {}, watch: {}, read_only: {}\n", job.copy_times, job.watch, job.read_only_default));
    }
    Ok(out)
}

/// Open an engine over the configured state folder, for plan and forget. Unlike `run`, it takes no lock on the state folder.
fn open_engine(loaded: Loaded) -> Result<Engine> {
    let state = loaded.settings.state.clone().context("the config sets no state folder. Add a top-level state entry with the folder for replica's database and logs")?;
    let store = Store::open(&state.join("state.db"))?;
    let blobs = Blobs { dir: state.join("blobs"), max_size: loaded.settings.archive_max_size };
    let mut eng = Engine::new(store, blobs, Box::new(Local), loaded.jobs, Vec::new(), state.clone());
    eng.reserved = config::reserved_paths(&loaded.settings, &eng.jobs);
    Ok(eng)
}

/// Run the plan subcommand. Return the waiting operations of each job, as listed in the engine's report, without applying any of them.
pub fn plan(path: &Path, job: Option<&str>) -> Result<String> {
    let loaded = config::load_file(path)?;
    let only: Option<BTreeSet<String>> = job.map(|r| BTreeSet::from([r.to_owned()]));
    if let Some(name) = job {
        select(&loaded, Some(name))?;
    }
    let eng = open_engine(loaded)?;
    let report = eng.report();
    let mut out = String::new();
    for job in report.jobs.iter().filter(|r| only.as_ref().is_none_or(|o| o.contains(&r.name))) {
        let state = job.state(report.all_read_only);
        out.push_str(&format!("{}: {}\n", job.name, state.word()));
        if let Some(e) = &job.error {
            out.push_str(&format!("    error: {e}\n"));
        }
        if let Some(u) = &job.unavailable {
            out.push_str(&format!("    {u}\n"));
        }
        for w in &job.warnings {
            out.push_str(&format!("    warning: {w}\n"));
        }
        let read_only = report.all_read_only || job.read_only;
        for row in job.rows.iter().filter(|r| r.needs_attention()) {
            if !row.plan.is_empty() {
                let names: std::collections::BTreeMap<&str, &str> = job.locations.iter().map(|r| (r.id.as_str(), r.name.as_str())).collect();
                out.push_str(&format!("    {}: {} {}\n", row.key, if read_only { "blocked:" } else { "next:" }, describe_plan(&names, &row.plan)));
            }
            if let Some(note) = &row.note {
                out.push_str(&format!("    {}: waiting: {note}\n", row.key));
            }
        }
        if matches!(state, JobState::InSync) {
            out.push_str(&format!("    {} in sync\n", crate::dashboard::plural(job.rows.len(), "file")));
        }
    }
    Ok(out)
}

/// Run the forget subcommand: delete the stored records of a location.
pub fn forget(path: &Path, job: &str, location: &str) -> Result<String> {
    let loaded = config::load_file(path)?;
    select(&loaded, Some(job))?;
    let eng = open_engine(loaded)?;
    let known = eng.store.locations_with_records(job)?;
    if !known.contains(location) {
        bail!("job {job:?} has no records for location {location:?} (locations with records: {})", known.into_iter().collect::<Vec<_>>().join(", "));
    }
    let n = eng.store.forget_location(job, location)?;
    Ok(format!("forgot {} of {job}/{location}", crate::dashboard::plural(n, "record")))
}

/// Send an HTTP request to the running replica, and return the status code and the body.
fn request(port: u16, method: &str, path: &str) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(3)).map_err(|_| anyhow::anyhow!("not running, since nothing answers on port {port}. Run `replica start` to start it"))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n")?;
    let mut text = String::new();
    stream.read_to_string(&mut text)?;
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    Ok((status, body.to_owned()))
}

/// Post to a control route such as /pause. Fail if replica refuses the request.
pub fn control(port: &Port, path: &str) -> Result<String> {
    let port = port.resolve()?;
    let (status, body) = request(port, "POST", path)?;
    if status >= 400 {
        bail!("replica refused {path}: {status} {}", body.trim());
    }
    Ok(format!("ok: {path}"))
}

/// Fetch status.json from the running replica. Return it raw with --json, or as a summary for the terminal.
pub fn status(port: &Port, json: bool) -> Result<String> {
    let port = port.resolve()?;
    let (status, body) = request(port, "GET", "/status.json")?;
    if status != 200 {
        bail!("status {status}: {body}");
    }
    if json {
        return Ok(body);
    }
    // Find the fields with plain string search. With fixed names and simple values, the fields need no JSON parser.
    let field = |name: &str| -> String {
        let needle = format!("\"{name}\":");
        body.find(&needle).map(|i| {
            let rest = &body[i + needle.len()..];
            let end = rest.find([',', '}']).unwrap_or(rest.len());
            rest[..end].trim_matches('"').to_owned()
        }).unwrap_or_default()
    };
    let mode = if field("read_only") == "true" { "read-only" } else { "writing files" };
    let mut out = format!("replica {} is {} (pid {}), {mode}. {} waiting, {} blocked.\n", field("version"), field("state"), field("pid"), field("waiting"), field("blocked"));
    let count = |name: &str, noun: &str| crate::dashboard::plural(field(name).parse().unwrap_or(0), noun);
    out.push_str(&format!("{}, {}, and {} since it started.\n", count("cycles", "sync"), count("ops_applied", "file operation"), count("errors", "error")));
    if let Some(start) = body.find("\"jobs\":[") {
        for item in body[start..].split("{\"name\":").skip(1) {
            let name = item.split('"').nth(1).unwrap_or("?");
            let state = item.split("\"state\":\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("?");
            out.push_str(&format!("    {name}: {state}\n"));
        }
    }
    Ok(out)
}

/// Fetch the archived versions of a job's files. Return them raw with --json, or with a line per version.
pub fn history(port: &Port, job: &str, json: bool) -> Result<String> {
    let port = port.resolve()?;
    let path = format!("/history?job={}&json=1", crate::dashboard::http::url_encode(job));
    let (status, body) = request(port, "GET", &path)?;
    if status != 200 {
        bail!("status {status}: {body}");
    }
    if json {
        return Ok(body);
    }
    let mut out = String::new();
    for item in body.split("{\"at\":").skip(1) {
        let key = item.split("\"key\":\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("?");
        let location = item.split("\"location\":\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("?");
        let reason = item.split("\"reason\":\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("?");
        let hash = item.split("\"hash\":\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("?");
        let available = item.contains("\"available\":true");
        out.push_str(&format!("{key} at {location}: {reason}, {}{}\n", &hash[..hash.len().min(8)], if available { "" } else { " (no longer in the archive)" }));
    }
    if out.is_empty() {
        out.push_str("nothing archived\n");
    }
    Ok(out)
}

/// Directory check on the local disk, for the explain output.
trait DirCheck {
    fn is_dir_path(&self, p: &Path) -> bool;
}

impl DirCheck for Local {
    fn is_dir_path(&self, p: &Path) -> bool {
        crate::disk::Disk::is_dir(self, p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Turn string literals into owned arguments for parse.
    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn commands_parse_with_their_options() {
        let default = default_config();
        assert_eq!(parse(&args(&["run", "--config", "/c.yaml", "--once", "--read-only"])).unwrap(), Command::Run { config: "/c.yaml".into(), once: true, read_only: true });
        assert_eq!(parse(&args(&["run"])).unwrap(), Command::Run { config: default.clone(), once: false, read_only: false });
        assert_eq!(parse(&args(&["check", "--config=/c.yaml"])).unwrap(), Command::Check { config: "/c.yaml".into() });
        assert_eq!(parse(&args(&["explain", "--config", "/c.yaml", "lib"])).unwrap(), Command::Explain { config: "/c.yaml".into(), job: Some("lib".into()) });
        assert_eq!(parse(&args(&["start"])).unwrap(), Command::Start { config: default.clone() });
        assert_eq!(parse(&args(&["stop"])).unwrap(), Command::Stop);
        assert_eq!(parse(&args(&["restart"])).unwrap(), Command::Restart);
        assert_eq!(parse(&args(&["status"])).unwrap(), Command::Status { port: Port::FromConfig(default.clone()), json: false });
        assert_eq!(parse(&args(&["status", "--port", "18516", "--json"])).unwrap(), Command::Status { port: Port::Number(18516), json: true });
        assert_eq!(parse(&args(&["read-only", "on", "lib", "--config", "/c.yaml"])).unwrap(), Command::ReadOnly { port: Port::FromConfig("/c.yaml".into()), on: true, job: Some("lib".into()) });
        assert_eq!(parse(&args(&["read-only", "off"])).unwrap(), Command::ReadOnly { port: Port::FromConfig(default.clone()), on: false, job: None });
        assert_eq!(parse(&args(&["history", "lib", "--port=1"])).unwrap(), Command::History { port: Port::Number(1), job: "lib".into(), json: false });
        assert_eq!(parse(&args(&["forget", "lib", "dest"])).unwrap(), Command::Forget { config: default, job: "lib".into(), location: "dest".into() });
        assert_eq!(parse(&args(&["pause", "--port", "2"])).unwrap(), Command::Control { port: Port::Number(2), action: "pause" });
        assert_eq!(parse(&args(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["version"])).unwrap(), Command::Version);
        assert!(parse(&args(&["read-only", "sideways"])).unwrap_err().to_string().contains("on or off"));
        assert!(parse(&args(&["bogus"])).unwrap_err().to_string().contains("unknown command"));
        assert!(parse(&args(&[])).unwrap_err().to_string().contains("usage:"));
        assert!(parse(&args(&["check", "extra"])).unwrap_err().to_string().contains("unexpected argument"));
    }
}
