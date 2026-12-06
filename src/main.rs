//! Entry point of the program. Most subcommands go to the cli module. `run` stays here: it loads the configuration, opens the state folder, and serves the dashboard. After that it runs a cycle at each interval, or sooner when the watcher reports a change, until a signal or a dashboard command stops it.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local as LocalTime};

use replica::blobs::Blobs;
use replica::cli::{self, Command};
use replica::config;
use replica::dashboard::{self, Dashboard, Runtime, take_snapshot};
use replica::engine::{Engine, STOP};
use replica::event::{Event, Hook, Stamped};
use replica::disk::Local;
use replica::store::Store;
use replica::watch::{Notice, Watch};

/// Signal handler. It sets an atomic flag and returns, since atomic stores are safe inside a signal handler. Between keys, the engine checks the flag and stops.
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Catch SIGTERM and SIGINT. Replica then finishes the key it is applying before it exits.
fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores an atomic. Atomic stores are async-signal-safe. signal() is documented to take a plain function pointer like this one.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}

/// Format an event as a log line stamped with the local time.
fn render_line(e: &Event) -> String {
    let stamp = DateTime::<LocalTime>::from(SystemTime::now()).format("%Y-%m-%d %H:%M:%S");
    let key = e.key();
    let job = e.job();
    match (job.is_empty(), key.is_empty()) {
        (true, _) => format!("{stamp} {}", e.text()),
        (false, true) => format!("{stamp} {job} {}", e.text()),
        (false, false) => format!("{stamp} {job} {key} {}", e.text()),
    }
}

/// Message for the main loop: a dashboard command or a watcher notice.
enum Msg {
    Command(dashboard::Command),
    Notice(Notice),
}

/// Entry point: run the command line and exit with its status.
fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&argv) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("replica: {e:#}");
            2
        }
    };
    std::process::exit(code);
}

/// Dispatch the command line. Returns the exit status.
fn run(argv: &[String]) -> Result<i32> {
    match cli::parse(argv)? {
        Command::Help => { println!("{}", cli::USAGE); Ok(0) }
        Command::Version => { println!("replica {}", env!("CARGO_PKG_VERSION")); Ok(0) }
        Command::Check { config } => cli::check(&config),
        Command::Explain { config, job } => { print!("{}", cli::explain(&config, job.as_deref())?); Ok(0) }
        Command::Plan { config, job } => { print!("{}", cli::plan(&config, job.as_deref())?); Ok(0) }
        Command::Forget { config, job, location } => { println!("{}", cli::forget(&config, &job, &location)?); Ok(0) }
        Command::Status { port, json } => { print!("{}", cli::status(&port, json)?); Ok(0) }
        Command::History { port, job, json } => { print!("{}", cli::history(&port, &job, json)?); Ok(0) }
        Command::Control { port, action } => { println!("{}", cli::control(&port, &format!("/{action}"))?); Ok(0) }
        Command::Start { config } => { println!("{}", replica::service::start(&config)?); Ok(0) }
        Command::Stop => { println!("{}", replica::service::stop()?); Ok(0) }
        Command::Restart => { println!("{}", replica::service::restart()?); Ok(0) }
        Command::ReadOnly { port, on, job } => {
            let mut path = format!("/read-only?to={}", if on { "on" } else { "off" });
            if let Some(job) = job {
                path.push_str(&format!("&job={}", replica::dashboard::http::url_encode(&job)));
            }
            println!("{}", cli::control(&port, &path)?);
            Ok(0)
        }
        Command::Run { config, once, read_only } => run_daemon(&config, once, read_only),
    }
}

/// Build the event hooks. Events go to standard error, to the runtime counters, to the log file of each job configured with one, and to the dashboard's activity list.
fn build_hooks(loaded: &config::Loaded, runtime: &Arc<Runtime>, events: &Arc<Mutex<VecDeque<Stamped>>>, cap: usize) -> Result<Vec<Hook>> {
    let mut hooks: Vec<Hook> = vec![Box::new(|e: &Event| {
        // Skip the log line for a cycle with no operations and no errors, since such a cycle is routine.
        if !matches!(e, Event::Cycle { ops: 0, errors: 0, .. }) {
            eprintln!("{}", render_line(e));
        }
    })];
    let rt = runtime.clone();
    hooks.push(Box::new(move |e: &Event| match e {
        Event::Synced { ops, .. } => { rt.ops_applied.fetch_add(*ops as u64, Ordering::Relaxed); }
        Event::Errored { .. } | Event::Interrupted { .. } => { rt.errors.fetch_add(1, Ordering::Relaxed); }
        _ => {}
    }));
    for job in &loaded.jobs {
        let Some(path) = &job.log else { continue };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = Mutex::new(fs::OpenOptions::new().create(true).append(true).open(path).with_context(|| format!("opening log {}", path.display()))?);
        let name = job.name.clone();
        hooks.push(Box::new(move |e: &Event| {
            if e.job() == name {
                let _ = writeln!(file.lock().unwrap(), "{}", render_line(e));
            }
        }));
    }
    let sink = events.clone();
    hooks.push(Box::new(move |e: &Event| {
        if matches!(e, Event::Cycle { .. }) {
            return;
        }
        let mut q = sink.lock().unwrap();
        if q.len() == cap.max(1) {
            q.pop_front();
        }
        q.push_back(Stamped::now(e));
    }));
    Ok(hooks)
}

/// Carry out `replica run`: open the state folder and run cycles until replica stops. With --once, run a single cycle and return 1 if it had errors.
fn run_daemon(config_path: &Path, once: bool, read_only_flag: bool) -> Result<i32> {
    let (loaded, problems) = cli::load_checked(config_path)?;
    let state = loaded.settings.state.clone().context("the config sets no state folder. Add a top-level state entry with the folder for replica's database and logs")?;
    fs::create_dir_all(&state).with_context(|| format!("creating {}", state.display()))?;
    install_signal_handlers();

    // Lock the state folder to keep a second replica process off the same database.
    let lock_path = state.join("replica.lock");
    let lock = fs::File::create(&lock_path).with_context(|| format!("creating {}", lock_path.display()))?;
    if let Err(e) = lock.try_lock() {
        bail!("replica is already running with the state folder {} ({e}). Run `replica stop` first", state.display());
    }
    let _lock = lock;

    let (tx, rx) = mpsc::channel::<Msg>();
    let (cmd_tx, cmd_rx) = mpsc::channel::<dashboard::Command>();
    let runtime = Arc::new(Runtime {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION"),
        started: SystemTime::now(),
        config_path: config_path.to_path_buf(),
        state_dir: state.clone(),
        next_cycle: Mutex::new(None),
        last_cycle: Mutex::new(None),
        cycles: AtomicU64::new(0),
        ops_applied: AtomicU64::new(0),
        errors: AtomicU64::new(0),
        paused: AtomicBool::new(false),
        watching: AtomicBool::new(false),
        watched_roots: Mutex::new(Vec::new()),
        dirty: Mutex::new(BTreeSet::new()),
        cleared_intents: Mutex::new(Vec::new()),
        snapshot: Mutex::new(None),
        commands: cmd_tx,
        exit_code: AtomicI32::new(0),
    });
    // Forward dashboard commands from their own channel into the main loop's channel. That way the dashboard code stays separate from the watcher and its notice type.
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for cmd in cmd_rx {
                if tx.send(Msg::Command(cmd)).is_err() {
                    return;
                }
            }
        });
    }
    let events: Arc<Mutex<VecDeque<Stamped>>> = Arc::default();
    let hooks = build_hooks(&loaded, &runtime, &events, loaded.settings.dashboard.as_ref().map(|d| d.recent_events).unwrap_or(200))?;

    let settings = loaded.settings.clone();
    let store = Store::open(&state.join("state.db"))?;
    let blobs = Blobs { dir: state.join("blobs"), max_size: settings.archive_max_size };
    let mut eng = Engine::new(store, blobs.clone(), Box::new(Local), loaded.jobs, hooks, state.clone());
    eng.reserved = config::reserved_paths(&settings, &eng.jobs);
    if settings.read_only || read_only_flag {
        eng.set_all_read_only(true);
    }
    let n_jobs = eng.jobs.len();
    let all_read_only = eng.read_only.all_read_only();
    // Keep the watcher in this binding until the loop ends, since dropping it stops the notifications.
    let _watch = if settings.watch {
        let (ntx, nrx) = mpsc::channel::<Notice>();
        let tx = tx.clone();
        std::thread::spawn(move || {
            for n in nrx {
                if tx.send(Msg::Notice(n)).is_err() {
                    return;
                }
            }
        });
        match Watch::start(&eng.jobs, &Local, ntx) {
            Ok(w) => {
                runtime.watching.store(true, Ordering::Relaxed);
                *runtime.watched_roots.lock().unwrap() = w.roots();
                Some(w)
            }
            Err(e) => {
                eprintln!("watch: disabled: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let read_only = eng.read_only.clone();
    let engine = Arc::new(Mutex::new(eng));
    eprintln!(
        "replica {} pid {}: {} from {}, state in {}, {}, watch {}{}",
        runtime.version, runtime.pid, dashboard::plural(n_jobs, "job"), dashboard::tilde(config_path), dashboard::tilde(&state),
        if all_read_only { "read-only" } else { "writing" },
        if _watch.is_some() { "on" } else { "off" },
        match &settings.dashboard {
            Some(d) => format!(", dashboard at http://localhost:{}", d.port),
            None => String::new(),
        },
    );
    for p in &problems {
        eprintln!("startup: {p}");
    }
    if let Some(dash) = &settings.dashboard {
        let revalidate_path = config_path.to_path_buf();
        dashboard::serve(Arc::new(Dashboard {
            engine: engine.clone(),
            read_only: read_only.clone(),
            events,
            rt: runtime.clone(),
            config: dash.clone(),
            blobs,
            revalidate: Box::new(move || cli::load_checked(&revalidate_path).map(|_| ()).map_err(|e| format!("{e:#}"))),
        }));
    }
    let cleared = engine.lock().unwrap().recover()?;
    *runtime.cleared_intents.lock().unwrap() = cleared;

    let interval = settings.interval;
    let watch_delay = settings.watch_delay;
    let has_dashboard = settings.dashboard.is_some();
    let exit = |rt: &Runtime| -> i32 {
        let code = rt.exit_code.load(Ordering::SeqCst);
        eprintln!("replica pid {}: stopping with status {code}", rt.pid);
        code
    };
    // Run a cycle over all jobs, or over the dirty ones alone. Afterwards publish a snapshot for the dashboard and log a summary if the cycle applied an operation or hit an error.
    let run_cycle = |only: Option<&BTreeSet<String>>, paused: bool| -> Result<u64> {
        let begun = SystemTime::now();
        let timer = Instant::now();
        let (ops_before, errors_before) = (runtime.ops_applied.load(Ordering::Relaxed), runtime.errors.load(Ordering::Relaxed));
        let eng = engine.lock().unwrap();
        eng.cycle(only)?;
        let n = runtime.cycles.fetch_add(1, Ordering::Relaxed) + 1;
        let took = timer.elapsed();
        *runtime.last_cycle.lock().unwrap() = Some((begun, took));
        if only.is_none() {
            *runtime.next_cycle.lock().unwrap() = if paused || once { None } else { Some(SystemTime::now() + interval) };
        }
        if has_dashboard && !once {
            *runtime.snapshot.lock().unwrap() = Some(Arc::new(take_snapshot(&eng)));
        }
        drop(eng);
        let ops = runtime.ops_applied.load(Ordering::Relaxed) - ops_before;
        let errors = runtime.errors.load(Ordering::Relaxed) - errors_before;
        if ops > 0 || errors > 0 {
            eprintln!("sync {n} done in {}: {} and {}", dashboard::fmt_dur(took), dashboard::plural(ops as usize, "file operation"), dashboard::plural(errors as usize, "error"));
        }
        Ok(errors)
    };

    let mut paused = false;
    let mut deadline = Instant::now();
    let mut dirty_deadline: Option<Instant> = None;
    loop {
        if STOP.load(Ordering::SeqCst) {
            return Ok(exit(&runtime));
        }
        let now = Instant::now();
        // Run a full cycle once the schedule is due. Otherwise, once the watch_delay period after the last notice has passed, run an early cycle over the dirty jobs alone.
        if !paused && now >= deadline {
            let errors = run_cycle(None, false)?;
            runtime.dirty.lock().unwrap().clear();
            dirty_deadline = None;
            if once {
                if errors > 0 {
                    eprintln!("replica: the sync ended with {}", dashboard::plural(errors as usize, "error"));
                    return Ok(1);
                }
                return Ok(0);
            }
            deadline = Instant::now() + interval;
            continue;
        }
        if !paused && dirty_deadline.is_some_and(|d| now >= d) {
            let dirty: BTreeSet<String> = std::mem::take(&mut *runtime.dirty.lock().unwrap());
            dirty_deadline = None;
            if !dirty.is_empty() {
                run_cycle(Some(&dirty), false)?;
            }
            continue;
        }
        // Sleep until the nearest deadline or the next message. A signal sets STOP without waking this thread. To notice the signal in time, the sleep lasts at most a second.
        let mut wait = Duration::from_secs(1);
        if !paused {
            wait = wait.min(deadline.saturating_duration_since(now));
            if let Some(d) = dirty_deadline {
                wait = wait.min(d.saturating_duration_since(now));
            }
        }
        match rx.recv_timeout(wait) {
            Ok(Msg::Command(dashboard::Command::Sync)) => {
                eprintln!("dashboard: sync requested");
                if paused {
                    run_cycle(None, true)?;
                } else {
                    deadline = Instant::now();
                }
            }
            Ok(Msg::Command(dashboard::Command::Pause)) => {
                paused = true;
                runtime.paused.store(true, Ordering::Relaxed);
                *runtime.next_cycle.lock().unwrap() = None;
                eprintln!("dashboard: paused");
            }
            Ok(Msg::Command(dashboard::Command::Resume)) => {
                paused = false;
                runtime.paused.store(false, Ordering::Relaxed);
                deadline = Instant::now();
                eprintln!("dashboard: resumed");
            }
            Ok(Msg::Command(dashboard::Command::ReadOnly { job, on })) => {
                let eng = engine.lock().unwrap();
                match job {
                    Some(job) => eng.set_job_read_only(&job, on),
                    None => eng.set_all_read_only(on),
                }
            }
            Ok(Msg::Command(dashboard::Command::Stop)) | Err(RecvTimeoutError::Disconnected) => return Ok(exit(&runtime)),
            Ok(Msg::Notice(Notice::Changed { jobs, .. })) => {
                runtime.dirty.lock().unwrap().extend(jobs);
                dirty_deadline = Some(Instant::now() + watch_delay);
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}
