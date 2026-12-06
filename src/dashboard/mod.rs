//! Small HTTP server for the dashboard, listening on the loopback interface only. It serves the status page, `status.json`, job history, and downloads of archived files. It also handles the POST requests sent by the control buttons.
//!
//! When the engine is idle, pages read its current state. While a cycle runs, pages show the report saved at the end of the previous cycle and mark it as out of date.

pub mod http;
pub mod render;
pub mod status;

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local};

use crate::blobs::Blobs;
use crate::config::DashboardConfig;
use crate::engine::{Engine, ReadOnlyFlags, Report, STOP};
use crate::event::Stamped;
use crate::store::Intent;

use http::{Request, Response, post_allowed, is_loopback_host};

/// Requests from the dashboard to the main loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Sync,
    Pause,
    Resume,
    Stop,
    /// Save a change to a read-only switch in the database. By then, the dashboard has already set the shared flag.
    ReadOnly { job: Option<String>, on: bool },
}

/// Process state and counters, shared by the main loop and the dashboard.
pub struct Runtime {
    pub pid: u32,
    pub version: &'static str,
    pub started: SystemTime,
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    pub next_cycle: Mutex<Option<SystemTime>>,
    pub last_cycle: Mutex<Option<(SystemTime, Duration)>>,
    pub cycles: AtomicU64,
    pub ops_applied: AtomicU64,
    pub errors: AtomicU64,
    pub paused: AtomicBool,
    pub watching: AtomicBool,
    pub watched_roots: Mutex<Vec<PathBuf>>,
    /// Jobs with a change reported by the watcher. After the watch_delay period, the main loop empties this set and runs a cycle over those jobs ahead of schedule.
    pub dirty: Mutex<BTreeSet<String>>,
    /// Journal rows for interrupted plans, found and cleared at startup. They stay on the dashboard until the process exits.
    pub cleared_intents: Mutex<Vec<Intent>>,
    /// Snapshot taken at the end of the last cycle, for pages to show while a cycle is running.
    pub snapshot: Mutex<Option<Arc<Snapshot>>>,
    pub commands: Sender<Command>,
    /// Exit status to use once STOP is set: 0 for a stop and 1 for a restart. launchd starts replica again only after a nonzero exit.
    pub exit_code: std::sync::atomic::AtomicI32,
}

/// Engine state read at a single moment, for a page to display.
pub struct Snapshot {
    pub at: SystemTime,
    pub report: Report,
    pub db_stats: Result<(u64, u64), String>,
    pub intents: Result<Vec<Intent>, String>,
    pub blob_stats: Result<(u64, u64), String>,
}

/// Read the engine's report along with its database and archive statistics.
pub fn take_snapshot(eng: &Engine) -> Snapshot {
    Snapshot {
        at: SystemTime::now(),
        report: eng.report(),
        db_stats: eng.store.stats().map_err(|e| format!("{e:#}")),
        intents: eng.store.unfinished_intents().map_err(|e| format!("{e:#}")),
        blob_stats: eng.store.archive_stats().map_err(|e| format!("{e:#}")),
    }
}

/// Shared state for the request handlers.
pub struct Dashboard {
    pub engine: Arc<Mutex<Engine>>,
    /// Read-only flags shared with the engine. A switch from the dashboard takes effect right away, even in the middle of a cycle.
    pub read_only: Arc<ReadOnlyFlags>,
    pub events: Arc<Mutex<VecDeque<Stamped>>>,
    pub rt: Arc<Runtime>,
    pub config: DashboardConfig,
    pub blobs: Blobs,
    /// Check that the config still loads before a restart. If loading fails, the dashboard refuses the restart and replica keeps running with its current config.
    pub revalidate: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
}

/// Take a fresh snapshot if the engine is idle. While a cycle is running, return the snapshot from the end of the last cycle instead and mark it stale.
fn current_snapshot(ctx: &Dashboard) -> (Arc<Snapshot>, bool) {
    match ctx.engine.try_lock() {
        Ok(eng) => {
            let snap = Arc::new(take_snapshot(&eng));
            *ctx.rt.snapshot.lock().unwrap() = Some(snap.clone());
            (snap, false)
        }
        Err(std::sync::TryLockError::WouldBlock) => {
            // In the main loop, the lock order is engine first, then snapshot. This thread drops the snapshot lock before waiting on the engine, to avoid a deadlock.
            let published = ctx.rt.snapshot.lock().unwrap().clone();
            match published {
                Some(snap) => (snap, true),
                None => {
                    let eng = ctx.engine.lock().unwrap();
                    (Arc::new(take_snapshot(&eng)), false)
                }
            }
        }
        Err(std::sync::TryLockError::Poisoned(p)) => (Arc::new(take_snapshot(&p.into_inner())), false),
    }
}

/// Listen on the loopback interface and answer each connection on its own thread.
pub fn serve(ctx: Arc<Dashboard>) {
    std::thread::spawn(move || {
        let listener = match TcpListener::bind(("127.0.0.1", ctx.config.port)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("dashboard: failed to bind 127.0.0.1:{}: {e}", ctx.config.port);
                return;
            }
        };
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let ctx = ctx.clone();
            if let Err(e) = std::thread::Builder::new().spawn(move || handle(stream, &ctx)) {
                eprintln!("dashboard: failed to start a connection thread: {e}");
            }
        }
    });
}

/// Blob download to stream from disk. Other responses are built in memory.
struct Blob {
    path: PathBuf,
    name: String,
}

/// Read a request from the connection and write the response.
fn handle(mut stream: TcpStream, ctx: &Dashboard) {
    let Some(req) = Request::read(&mut stream) else {
        Response::text("400 Bad Request", "bad request").write(&mut stream);
        return;
    };
    match route(&req, ctx) {
        Ok(r) => r.write(&mut stream),
        Err(Blob { path, name }) => stream_blob(&mut stream, &path, &name),
    }
}

/// Send a blob as a download, streaming it from disk. An archived version can be as large as any synced file.
fn stream_blob(stream: &mut TcpStream, path: &Path, name: &str) {
    match fs::File::open(path).and_then(|f| f.metadata().map(|m| (f, m.len()))) {
        Ok((mut f, len)) => {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"{name}\"\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(head.as_bytes());
            let _ = std::io::copy(&mut f, stream);
        }
        Err(e) => Response::text("404 Not Found", format!("missing blob: {e}")).write(stream),
    }
}

/// Read the `to` parameter of `/read-only`: true for `on`, false for `off`, and None for anything else.
fn read_only_target(to: Option<&str>) -> Option<bool> {
    match to {
        Some("on") => Some(true),
        Some("off") => Some(false),
        _ => None,
    }
}

/// Build the response to a request. A blob download comes back as `Err`, for the caller to stream.
fn route(req: &Request, ctx: &Dashboard) -> Result<Response, Blob> {
    let rt = &ctx.rt;
    let method = req.method.as_str();
    let path = req.path.as_str();
    if let Some(h) = req.header("host") {
        if !is_loopback_host(h) {
            return Ok(Response::text("403 Forbidden", format!("refused: Host {h:?} must be a loopback address")));
        }
    }
    let is_post_route = matches!(path, "/read-only" | "/pause" | "/resume" | "/sync" | "/restart" | "/stop");
    if is_post_route {
        if method != "POST" {
            return Ok(Response::method_not_allowed("POST"));
        }
        if let Err(reason) = post_allowed(req, ctx.config.port) {
            eprintln!("dashboard: {reason}");
            return Ok(Response::text("403 Forbidden", reason));
        }
    }
    Ok(match (method, path) {
        ("POST", "/read-only") => {
            let Some(on) = read_only_target(req.param("to").as_deref()) else {
                return Ok(Response::text("400 Bad Request", "read-only needs to=on or to=off"));
            };
            let word = if on { "on" } else { "off" };
            // Set the shared flag right away. A running cycle checks it before each job. Later, once the main loop holds the engine again, it saves the change to the database.
            let job = req.param("job");
            match &job {
                Some(job) => {
                    ctx.read_only.set_job(job, on);
                    eprintln!("dashboard: read-only {word} for {job}");
                }
                None => {
                    ctx.read_only.set_global(on);
                    eprintln!("dashboard: read-only {word} for every job");
                }
            }
            let _ = rt.commands.send(Command::ReadOnly { job, on });
            Response::redirect_home()
        }
        ("POST", "/pause") => {
            rt.paused.store(true, Ordering::Relaxed);
            let _ = rt.commands.send(Command::Pause);
            Response::redirect_home()
        }
        ("POST", "/resume") => {
            rt.paused.store(false, Ordering::Relaxed);
            let _ = rt.commands.send(Command::Resume);
            Response::redirect_home()
        }
        ("POST", "/sync") => {
            let _ = rt.commands.send(Command::Sync);
            Response::redirect_home()
        }
        ("POST", "/restart") => match (ctx.revalidate)() {
            Err(e) => Response::html(render::notice_page("restart refused", &format!("Replica failed to load the config at {}. It keeps running with the config it started with. Fix the config and restart again. {e}", tilde(&rt.config_path)), false)),
            Ok(()) => {
                eprintln!("dashboard: restarting after the current file operation");
                rt.exit_code.store(1, Ordering::SeqCst);
                STOP.store(true, Ordering::SeqCst);
                let _ = rt.commands.send(Command::Stop);
                Response::html(render::notice_page("restarting", "Replica will restart after the current file operation. This page reloads in 5 seconds.", true))
            }
        },
        ("POST", "/stop") => {
            eprintln!("dashboard: stopping after the current file operation");
            rt.exit_code.store(0, Ordering::SeqCst);
            STOP.store(true, Ordering::SeqCst);
            let _ = rt.commands.send(Command::Stop);
            Response::html(render::notice_page("stopping", "Replica will stop after the current file operation. Run `replica start` to start it again.", false))
        }
        ("GET", "/history") => {
            let job = req.param("job").unwrap_or_default();
            let all = req.param("all").is_some();
            let entries = ctx.engine.lock().unwrap().store.archive_entries(&job).map_err(|e| format!("{e:#}"));
            if req.param("json").is_some() {
                Response::json(render::history_json(&job, entries, &ctx.blobs))
            } else {
                Response::html(render::history_page(&job, entries, &ctx.blobs, all))
            }
        }
        ("GET", "/blob") => {
            let hex = req.param("h").unwrap_or_default();
            let name = req.param("as").unwrap_or_else(|| format!("{hex}.bin"));
            match ctx.blobs.path_for_hex(&hex) {
                Ok(path) => return Err(Blob { path, name: name.replace(['"', '\r', '\n', '/', '\\'], "_") }),
                Err(e) => Response::text("404 Not Found", format!("missing blob: {e}")),
            }
        }
        ("GET", "/style.css") => Response::new("200 OK", "text/css; charset=utf-8", render::CSS),
        ("GET", "/favicon.svg") => Response::new("200 OK", "image/svg+xml", render::FAVICON),
        ("GET", "/status.json") => {
            let (snap, stale) = current_snapshot(ctx);
            Response::json(status::status_json(&snap, stale, rt))
        }
        ("GET", "/") => {
            let (snap, stale) = current_snapshot(ctx);
            let recent: Vec<Stamped> = ctx.events.lock().unwrap().iter().rev().cloned().collect();
            let show_all = req.param("all").and_then(|_| req.param("job"));
            Response::html(render::main_page(&render::PageData { snap: &snap, stale, recent: &recent, rt, dash: &ctx.config, blobs: &ctx.blobs, show_all }))
        }
        (_, "/" | "/history" | "/blob" | "/style.css" | "/favicon.svg" | "/status.json") => Response::method_not_allowed("GET"),
        _ => Response::not_found(),
    })
}

/// Display a path with `$HOME` replaced by `~`.
pub fn tilde(p: &Path) -> String {
    tilde_str(&p.display().to_string())
}

/// Display a path string with `$HOME` replaced by `~`. Only whole path components match. For example, `/Users/home2` stays as it is.
pub fn tilde_str(s: &str) -> String {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() => match Path::new(s).strip_prefix(&h) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => s.into(),
        },
        _ => s.into(),
    }
}

/// Format a count with its word, as in `1 file` or `2 files`.
pub fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}

/// Local clock time, `HH:MM:SS`.
pub fn fmt_clock(t: SystemTime) -> String {
    DateTime::<Local>::from(t).format("%H:%M:%S").to_string()
}

/// Local date and time, `Mon D, HH:MM`.
pub fn fmt_stamp(t: SystemTime) -> String {
    DateTime::<Local>::from(t).format("%b %-d, %H:%M").to_string()
}

/// Format a duration in short form, as in `2d 3h`, `4m 12s`, or `800ms`.
pub fn fmt_dur(d: Duration) -> String {
    let s = d.as_secs();
    let two = |big: u64, big_u: &str, small: u64, small_u: &str| if small > 0 { format!("{big}{big_u} {small}{small_u}") } else { format!("{big}{big_u}") };
    if s >= 86400 {
        two(s / 86400, "d", (s % 86400) / 3600, "h")
    } else if s >= 3600 {
        two(s / 3600, "h", (s % 3600) / 60, "m")
    } else if s >= 60 {
        two(s / 60, "m", s % 60, "s")
    } else if s > 0 {
        format!("{s}s")
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// Format the time since `t`, as in `5m ago`, or `now` for a future time.
pub fn fmt_ago(t: SystemTime) -> String {
    match SystemTime::now().duration_since(t) {
        Ok(d) => format!("{} ago", fmt_dur(d)),
        Err(_) => "now".into(),
    }
}

/// Format a byte count in binary units, as in `512 B` or `1.5 KB`.
pub fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_matches_whole_components() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(tilde_str(&format!("{home}/x/y")), "~/x/y");
        assert_eq!(tilde_str(&home), "~");
        assert_eq!(tilde_str(&format!("{home}2/x")), format!("{home}2/x"));
        assert_eq!(tilde_str("/etc/nginx"), "/etc/nginx");
    }

    #[test]
    fn durations_and_sizes_format() {
        assert_eq!(fmt_dur(Duration::from_millis(800)), "800ms");
        assert_eq!(fmt_dur(Duration::from_secs(5)), "5s");
        assert_eq!(fmt_dur(Duration::from_secs(252)), "4m 12s");
        assert_eq!(fmt_dur(Duration::from_secs(3600)), "1h");
        assert_eq!(fmt_dur(Duration::from_secs(2 * 86400 + 3 * 3600)), "2d 3h");
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(1536), "1.5 KB");
        assert_eq!(fmt_size(3 << 20), "3.0 MB");
        assert_eq!(plural(1, "file"), "1 file");
        assert_eq!(plural(2, "file"), "2 files");
        assert_eq!(read_only_target(Some("on")), Some(true));
        assert_eq!(read_only_target(Some("off")), Some(false));
        assert_eq!(read_only_target(Some("closed")), None);
    }
}
