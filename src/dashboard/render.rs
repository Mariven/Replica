//! Build the HTML for the dashboard pages. From top to bottom, the main page shows the header, the status strip, any interrupted plans, a section for each job, and the activity list.

use std::fs;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use crate::blobs::Blobs;
use crate::config::DashboardConfig;
use crate::engine::{JobReport, JobState, Report, RowView};
use crate::event::{Stamped, Tone};
use crate::observe::{Observation, Transition, hex, short_hash};
use crate::store::ArchiveEntry;

use super::http::{esc, json_str, url_encode};
use super::status::totals;
use super::{Runtime, Snapshot, fmt_ago, fmt_clock, fmt_dur, fmt_size, fmt_stamp, plural, tilde, tilde_str};

pub const CSS: &str = include_str!("style.css");
pub const FAVICON: &str = include_str!("favicon.svg");

const HEAD: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Replica</title>\
    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
    <link rel=\"icon\" type=\"image/svg+xml\" href=\"/favicon.svg\">\
    <link rel=\"stylesheet\" href=\"/style.css\">";

/// Rows shown in a job's table before the rest are hidden. Rows waiting for a sync and rows in sync each get this many.
const ROW_CAP: usize = 50;
/// Archived versions shown on the history page before the rest are hidden.
const HISTORY_CAP: usize = 100;

/// Inputs for building the main page.
pub struct PageData<'a> {
    pub snap: &'a Snapshot,
    /// True if a cycle is running and the snapshot is from the end of the previous one.
    pub stale: bool,
    pub recent: &'a [Stamped],
    pub rt: &'a Runtime,
    pub dash: &'a DashboardConfig,
    pub blobs: &'a Blobs,
    /// Job to show in full, taken from `?job=<name>&all=1`.
    pub show_all: Option<String>,
}

/// Wrap body markup in the page skeleton.
fn page(head_extra: &str, body: &str) -> String {
    format!("{HEAD}{head_extra}</head><body>{body}</body></html>")
}

/// Wrap text in a tag span, colored by its CSS class.
fn tag(class: &str, text: &str) -> String {
    format!("<span class=\"tag {class}\">{}</span>", esc(text))
}

/// Build a form with a single button posting to `action`. With `confirm`, the browser asks the user to confirm first.
fn button(action: &str, label: &str, class: &str, title: &str, confirm: Option<&str>) -> String {
    let onsubmit = confirm.map(|c| format!(" onsubmit=\"return confirm('{}')\"", esc(c))).unwrap_or_default();
    let class_attr = if class.is_empty() { String::new() } else { format!(" class=\"{class}\"") };
    format!("<form method=\"post\" action=\"{action}\"{onsubmit}><button{class_attr} title=\"{}\">{label}</button></form>", esc(title))
}

/// CSS class for a tone.
fn tone_class(t: Tone) -> &'static str {
    match t {
        Tone::Ok => "ok",
        Tone::Warn => "warn",
        Tone::Bad => "bad",
        Tone::Neutral => "",
    }
}

/// Build the switch between writing and read-only mode, for one job or for every job if `job` is None. It highlights the current mode as a label and shows the other mode as a button for switching to it. With `disabled_note`, the switch does nothing and shows the note on hover.
fn read_only_switch(job: Option<&str>, read_only: bool, disabled_note: Option<&str>) -> String {
    let target = |to: &str| match job {
        Some(job) => format!("/read-only?job={}&to={to}", url_encode(job)),
        None => format!("/read-only?to={to}"),
    };
    if let Some(note) = disabled_note {
        return format!("<span class=\"read-only-switch disabled\" title=\"{}\"><span class=\"read-only-state\">writing</span><span class=\"read-only-state\">read-only</span></span>", esc(note));
    }
    let (writing, read_only_seg) = if read_only {
        (
            format!("<form method=\"post\" action=\"{}\"><button class=\"read-only-button\" title=\"Allow changes to files again. The next sync makes the waiting changes.\">writing</button></form>", target("off")),
            "<span class=\"read-only-state current warn\">read-only</span>".to_string(),
        )
    } else {
        (
            "<span class=\"read-only-state current ok\">writing</span>".to_string(),
            format!("<form method=\"post\" action=\"{}\"><button class=\"read-only-button\" title=\"Stop changing files. Replica still checks for changes and shows what it would do.\">read-only</button></form>", target("on")),
        )
    };
    format!("<span class=\"read-only-switch\">{writing}{read_only_seg}</span>")
}

/// Tag markup for a job state.
fn state_tag(state: &JobState) -> String {
    match state {
        JobState::Error => tag("bad", "failed"),
        JobState::Unavailable => tag("warn", "unavailable"),
        JobState::Waiting(n) => tag("warn", &format!("{n} waiting")),
        JobState::Blocked(n) => tag("warn", &format!("{n} blocked by read-only mode")),
        JobState::Degraded => tag("warn", "partly unreadable"),
        JobState::FolderMissing => tag("warn", "folder missing"),
        JobState::InSync => tag("ok", "in sync"),
    }
}

/// Build tags for the counts of waiting and blocked rows. When both counts are zero, fall back to the state tag.
fn count_tags(waiting: usize, blocked: usize, fallback: &JobState) -> String {
    let mut parts = Vec::new();
    if waiting > 0 {
        parts.push(tag("warn", &format!("{waiting} waiting")));
    }
    if blocked > 0 {
        parts.push(tag("warn", &format!("{blocked} blocked by read-only mode")));
    }
    if parts.is_empty() { state_tag(fallback) } else { parts.join(" ") }
}

/// Build the page header with the process controls.
fn header(rt: &Runtime, all_read_only: bool) -> String {
    let paused = rt.paused.load(Ordering::Relaxed);
    let pause = if paused { button("/resume", "resume", "", "Start syncing again, beginning with a sync now.", None) } else { button("/pause", "pause", "", "Stop syncing until you resume. The dashboard keeps working.", None) };
    format!(
        "<header><span class=\"app-name\">Replica</span><span class=\"text-light\">{}</span>{}{}\
         <div class=\"daemon-controls\"><span class=\"read-only-label\">every job</span>{}{}{pause}{}{}</div></header>",
        rt.version,
        if paused { format!(" {}", tag("warn", "paused")) } else { String::new() },
        if all_read_only { " <span class=\"tag warn\" title=\"Replica changes no files until you switch back to writing.\">read-only</span>".to_string() } else { String::new() },
        read_only_switch(None, all_read_only, None),
        button("/sync", "sync now", "", "Sync every job now.", None),
        button("/restart", "restart", "", "Restart replica so that it reads the config again.", None),
        button("/stop", "stop", "bad", "Stop replica.", Some("Stop replica? It stays stopped until you run replica start.")),
    )
}

/// Build a cell of the status strip.
fn stat(label: &str, value: String) -> String {
    format!("<div class=\"stat\"><div class=\"stat-label\">{label}</div><div class=\"stat-value\">{value}</div></div>")
}

/// Build the status strip below the header. It has cells for the process, the configuration path, the database, sync timing, the watch state, this run's counters, the archive, and the overall state.
fn status_strip(v: &PageData, states: &[JobState]) -> String {
    let (rt, report) = (v.rt, &v.snap.report);
    let now = SystemTime::now();
    let db_path = rt.state_dir.join("state.db");
    let db_size = fs::metadata(&db_path).map(|m| fmt_size(m.len())).unwrap_or_else(|_| "?".into());
    let uptime = now.duration_since(rt.started).unwrap_or_default();
    let ops = rt.ops_applied.load(Ordering::Relaxed);
    let errors = rt.errors.load(Ordering::Relaxed);
    let last = *rt.last_cycle.lock().unwrap();
    let next = *rt.next_cycle.lock().unwrap();
    let paused = rt.paused.load(Ordering::Relaxed);
    let worst = states.iter().min().cloned().unwrap_or(JobState::InSync);
    let (total_waiting, total_blocked) = totals(report);
    let mut h = String::from("<div class=\"status-strip\">");
    h.push_str(&stat("Process", format!("pid {}, up {}", rt.pid, fmt_dur(uptime))));
    h.push_str(&stat("Configuration", esc(&tilde(&rt.config_path))));
    let db_detail = match &v.snap.db_stats {
        Ok((records, intents)) => {
            let note = if *intents > 0 { format!(", <span class=\"bad\">{}</span>", plural(*intents as usize, "interrupted plan")) } else { String::new() };
            format!("{db_size}, {}{note}", plural(*records as usize, "record"))
        }
        Err(e) => format!("<span class=\"bad\">unreadable: {}</span>", esc(e)),
    };
    h.push_str(&stat("Database", format!("{}, {db_detail}", esc(&tilde(&db_path)))));
    h.push_str(&stat("Last sync", match last {
        Some((at, took)) => format!("{}, took {}", fmt_clock(at), fmt_dur(took)),
        None => "none yet".into(),
    }));
    h.push_str(&stat("Next sync", match next {
        Some(at) if !paused => format!("{} <span class=\"text-medium\">(in {})</span>", fmt_clock(at), at.duration_since(now).map(fmt_dur).unwrap_or_else(|_| "0s".into())),
        _ => if paused { "<span class=\"warn\">paused</span>".into() } else { "running now".into() },
    }));
    let watch = if rt.watching.load(Ordering::Relaxed) {
        let dirty = rt.dirty.lock().unwrap();
        if dirty.is_empty() { "watching, quiet".to_string() } else { format!("watching, changes in {}", dirty.iter().cloned().collect::<Vec<_>>().join(", ")) }
    } else {
        "on schedule only".to_string()
    };
    h.push_str(&stat("Watch", esc(&watch)));
    let error_note = if errors > 0 { format!(", <span class=\"bad\">{}</span>", plural(errors as usize, "error")) } else { String::new() };
    h.push_str(&stat("This run", format!("{}{error_note}", plural(ops as usize, "file operation"))));
    h.push_str(&stat("Archive", match &v.snap.blob_stats {
        Ok((rows, bytes)) => format!("{}, {} of {}", plural(*rows as usize, "saved version"), fmt_size(*bytes), fmt_size(v.blobs.max_size)),
        Err(e) => format!("<span class=\"bad\">unreadable: {}</span>", esc(e)),
    }));
    h.push_str(&stat("State", match worst {
        JobState::Waiting(_) | JobState::Blocked(_) => count_tags(total_waiting, total_blocked, &worst),
        JobState::InSync => tag("ok", "everything in sync"),
        other => state_tag(&other),
    }));
    h.push_str("</div>");
    if v.stale {
        h.push_str(&format!("<div class=\"text-medium\" style=\"margin-top:6px\">A sync is running. This report is from {}, at the end of the previous sync.</div>", fmt_clock(v.snap.at)));
    }
    h
}

/// Build the section for interrupted plans, or an empty string if there are none. It lists the journal rows cleared at startup and any rows still in the database. A row still in the database means a plan failed partway through during this run.
fn unfinished(v: &PageData) -> String {
    let cleared = v.rt.cleared_intents.lock().unwrap();
    let live = v.snap.intents.as_ref().map(|i| i.as_slice()).unwrap_or(&[]);
    if cleared.is_empty() && live.is_empty() && v.snap.intents.is_ok() {
        return String::new();
    }
    let mut h = String::from("<section><div class=\"section-header\"><b class=\"bad\">Interrupted plans</b><span class=\"text-medium\">Replica stopped partway through these plans. The next sync plans them again from the last records.</span></div>");
    if let Err(e) = &v.snap.intents {
        h.push_str(&format!("<div class=\"bad\">journal unreadable: {}</div>", esc(e)));
    }
    for i in cleared.iter() {
        h.push_str(&format!("<div class=\"bad\">{} {}: {} <span class=\"text-light\">(found at startup)</span></div>", esc(&i.job), esc(&i.key.to_string()), esc(&i.detail)));
    }
    for i in live {
        h.push_str(&format!("<div class=\"bad\">{} {}: {}</div>", esc(&i.job), esc(&i.key.to_string()), esc(&i.detail)));
    }
    h.push_str("</section>");
    h
}

/// Build a job's section header. It shows the job's name, its file and location counts, its state tags, a link to its history, and its read-only switch.
fn job_header(job: &JobReport, state: &JobState, all_read_only: bool) -> String {
    let (waiting, blocked) = job.counts(all_read_only);
    let tags = match state {
        JobState::Waiting(_) | JobState::Blocked(_) => count_tags(waiting, blocked, state),
        other => state_tag(other),
    };
    let controls = format!(
        "<span class=\"section-controls\"><a href=\"/history?job={}\" title=\"Overwritten and deleted versions kept in the archive.\">history</a>{}</span>",
        url_encode(&job.name),
        read_only_switch(Some(&job.name), job.read_only, all_read_only.then_some("Read-only mode is on for every job. Turn it off in the header first.")),
    );
    format!(
        "<div class=\"section-header\"><b>{}</b><span class=\"text-medium\">{} across {}</span>{tags}{controls}</div>",
        esc(&job.name), plural(job.rows.len(), "file"), plural(job.locations.len(), "location"),
    )
}

/// List a job's sides, each followed by the patterns of its locations. A location with a missing root folder gets a warning.
fn patterns(job: &JobReport) -> String {
    let mut h = String::from("<div class=\"patterns\">");
    for side in &job.sides {
        let note = if side.notes.is_empty() { String::new() } else { format!(" <span class=\"text-light\">({})</span>", esc(&side.notes.join(", "))) };
        let paths: Vec<String> = job.locations.iter().filter(|r| r.side == side.name).map(|r| {
            format!("{}{}", esc(&tilde_str(&r.pattern)), if r.root_exists { "" } else { " <span class=\"warn\">(folder missing)</span>" })
        }).collect();
        h.push_str(&format!("<span class=\"location\"><b>{}</b>{note} <span class=\"path\">{}</span></span>", esc(&side.name), paths.join(", ")));
    }
    h.push_str("</div>");
    h
}

/// Build a file table cell. It shows what replica observed for a key at a location and how that changed.
fn cell(observation: &Observation, transition: Transition) -> String {
    match observation {
        Observation::Present(snap) => {
            let (word, cls) = match transition {
                Transition::Unchanged => ("in sync", "ok"),
                Transition::Edited => ("edited", "warn"),
                Transition::Appeared => ("new", "warn"),
                Transition::Recreated => ("recreated", "warn"),
                _ => ("changed", "warn"),
            };
            format!("<td title=\"content hash {}\">{}<div class=\"file-meta\">{}, {}</div></td>", short_hash(&snap.hash), tag(cls, word), fmt_size(snap.size), fmt_stamp(snap.mtime))
        }
        Observation::Missing if transition == Transition::Disappeared => format!("<td>{}</td>", tag("bad", "deleted")),
        Observation::Missing => "<td><span class=\"text-light\">absent</span></td>".to_string(),
        Observation::Unreadable(e) => format!("<td>{}<div class=\"file-meta\">{}</div></td>", tag("bad", "unreadable"), esc(e)),
    }
}

/// Build a row of the file table: the key with its plan or note, then a cell per location.
fn row(r: &RowView, read_only: bool) -> String {
    let plan = if !r.plan.is_empty() {
        let verb = if read_only { "blocked" } else { "next sync" };
        format!("<div class=\"plan {}\"><span class=\"plan-label\">{verb}</span>{}</div>", if read_only { "warn" } else { "" }, esc(&r.plan_text))
    } else if let Some(note) = &r.note {
        format!("<div class=\"plan\"><span class=\"plan-label\">skipped</span>{}</div>", esc(note))
    } else {
        String::new()
    };
    let mut h = format!("<tr><td>{}{plan}</td>", esc(&r.key));
    for c in &r.cells {
        h.push_str(&cell(&c.observation, c.transition));
    }
    h.push_str("</tr>");
    h
}

/// Build a job's file table. Rows waiting for a sync come first, then rows in sync. Each group stops at ROW_CAP unless `show_all` is set, as it is when the request carries `all=1` for this job.
fn file_table(job: &JobReport, read_only: bool, show_all: bool) -> String {
    if job.rows.is_empty() {
        return "<div class=\"text-light\" style=\"margin-top:6px\">no files yet</div>".to_string();
    }
    let mut h = String::from("<table><tr><th>file</th>");
    for r in &job.locations {
        h.push_str(&format!("<th>{}</th>", esc(&r.name)));
    }
    h.push_str("</tr>");
    let cap = if show_all { usize::MAX } else { ROW_CAP };
    let (pending, in_sync): (Vec<&RowView>, Vec<&RowView>) = job.rows.iter().partition(|r| r.needs_attention());
    for r in pending.iter().take(cap).chain(in_sync.iter().take(cap)) {
        h.push_str(&row(r, read_only));
    }
    h.push_str("</table>");
    let hidden_pending = pending.len().saturating_sub(cap);
    let hidden_synced = in_sync.len().saturating_sub(cap);
    if hidden_pending + hidden_synced > 0 {
        let mut parts = Vec::new();
        if hidden_pending > 0 {
            parts.push(format!("{hidden_pending} more waiting"));
        }
        if hidden_synced > 0 {
            parts.push(format!("{hidden_synced} more in sync"));
        }
        h.push_str(&format!("<div class=\"more-files\">and {} (<a href=\"/?job={}&all=1\">show all</a>)</div>", parts.join(" and "), url_encode(&job.name)));
    }
    h
}

/// Build a job's section: its header, its patterns, any warnings, then its file table. If the job failed or is unavailable, the section ends early with a message in place of the table.
fn job_section(job: &JobReport, state: &JobState, all_read_only: bool, show_all: bool) -> String {
    let mut h = format!("<section>{}", job_header(job, state, all_read_only));
    if let Some(e) = &job.error {
        h.push_str(&format!("<div class=\"bad\">{}</div></section>", esc(e)));
        return h;
    }
    h.push_str(&patterns(job));
    if let Some(reason) = &job.unavailable {
        h.push_str(&format!("<div class=\"warn\" style=\"margin-top:6px\">{} Nothing is planned until the folder is back.</div></section>", esc(reason)));
        return h;
    }
    for w in &job.warnings {
        h.push_str(&format!("<div class=\"warn\" style=\"margin-top:6px\">{}</div>", esc(w)));
    }
    h.push_str(&file_table(job, all_read_only || job.read_only, show_all));
    h.push_str("</section>");
    h
}

/// Build the activity list of recent events.
fn activity(recent: &[Stamped]) -> String {
    let mut h = String::from("<section><div class=\"section-header\"><b>Activity</b></div>");
    if recent.is_empty() {
        h.push_str("<div class=\"text-light\" style=\"margin-top:4px\">nothing yet</div>");
    }
    for s in recent {
        let e = &s.event;
        let text = if e.key().is_empty() { e.text() } else { format!("{}: {}", e.key(), e.text()) };
        h.push_str(&format!(
            "<div class=\"event\"><span class=\"event-age\">{}</span><span class=\"event-kind tag {}\">{}</span><span class=\"event-job\">{}</span><span class=\"text-medium\">{}</span></div>",
            esc(&fmt_ago(s.at)), tone_class(e.tone()), esc(e.kind()), esc(e.job()), esc(&text)
        ));
    }
    h.push_str("</section>");
    h
}

/// Build a script to reload the page body every `seconds` seconds without a full page load. It skips an update while the tab is hidden or text is selected. If a fetch fails, it shows a banner saying the page is out of date.
fn refresh_script(seconds: u64) -> String {
    format!(
        "<div id=\"unreachable\" class=\"banner bad\" hidden>Replica stopped answering. This page is out of date.</div>\
         <script>setInterval(async()=>{{\
         if(document.hidden)return;\
         const sel=window.getSelection();if(sel&&!sel.isCollapsed)return;\
         try{{\
         const r=await fetch(location.pathname+location.search,{{cache:'no-store'}});\
         if(!r.ok)throw new Error(r.status);\
         const d=new DOMParser().parseFromString(await r.text(),'text/html');\
         document.body.innerHTML=d.body.innerHTML;\
         }}catch(e){{const b=document.getElementById('unreachable');if(b)b.hidden=false;}}}},{});</script>",
        seconds.max(1) * 1000
    )
}

/// Build the main page from a snapshot and the recent events.
pub fn main_page(v: &PageData) -> String {
    let report: &Report = &v.snap.report;
    let states: Vec<JobState> = report.jobs.iter().map(|r| r.state(report.all_read_only)).collect();
    let mut h = header(v.rt, report.all_read_only);
    h.push_str(&status_strip(v, &states));
    h.push_str(&unfinished(v));
    for (job, state) in report.jobs.iter().zip(&states) {
        let show_all = v.show_all.as_deref() == Some(job.name.as_str());
        h.push_str(&job_section(job, state, report.all_read_only, show_all));
    }
    h.push_str(&activity(v.recent));
    h.push_str(&refresh_script(v.dash.refresh));
    page("", &h)
}

/// Build a page with a single notice. With `reload`, the browser goes back to the main page after five seconds.
pub fn notice_page(title: &str, text: &str, reload: bool) -> String {
    page(
        if reload { "<meta http-equiv=\"refresh\" content=\"5;url=/\">" } else { "" },
        &format!("<header><a href=\"/\">&larr; back</a><span class=\"app-name\">Replica</span><span class=\"text-medium\">{}</span></header><section>{}</section>", esc(title), esc(text)),
    )
}

/// Build a job's history page, with archived versions listed newest first. Each version gets a download link while its blob is still on disk.
pub fn history_page(job: &str, entries: Result<Vec<ArchiveEntry>, String>, blobs: &Blobs, all: bool) -> String {
    let mut h = format!("<header><a href=\"/\">&larr; back</a><span class=\"app-name\">Replica</span><span class=\"text-medium\">history of</span><b>{}</b></header>", esc(job));
    let entries = match entries {
        Ok(e) => e,
        Err(e) => {
            h.push_str(&format!("<section><div class=\"bad\">Failed to read the archive index: {}</div></section>", esc(&e)));
            return page("", &h);
        }
    };
    if entries.is_empty() {
        h.push_str("<section><div class=\"text-light\">Nothing archived for this job yet. Versions appear here when a sync overwrites or deletes a file.</div></section>");
        return page("", &h);
    }
    let shown = if all { entries.len() } else { entries.len().min(HISTORY_CAP) };
    h.push_str(&format!(
        "<section><div class=\"section-header\"><b>Saved versions</b><span class=\"text-medium\">{}, newest first. To restore a version, download it and copy it back into place. In a one-way job, the next sync overwrites a file restored on the receiving side.</span></div>",
        plural(entries.len(), "version"),
    ));
    h.push_str("<table><tr><th>when</th><th>file</th><th>location</th><th>path</th><th>reason</th><th>content</th><th></th></tr>");
    for e in &entries[..shown] {
        let digest = hex(&e.hash);
        let download = if blobs.has(&e.hash) {
            let name = e.path.rsplit('/').next().unwrap_or(&e.key);
            format!("<a href=\"/blob?h={digest}&as={}\">download</a>", url_encode(name))
        } else {
            "<span class=\"text-light\">evicted</span>".to_string()
        };
        h.push_str(&format!(
            "<tr><td title=\"{}\">{}</td><td>{}</td><td>{}</td><td class=\"text-medium\">{}</td><td>{}</td><td class=\"text-medium\" title=\"content hash {digest}\">{}, {}</td><td>{download}</td></tr>",
            fmt_ago(e.at), fmt_stamp(e.at), esc(&e.key), esc(&e.location), esc(&tilde_str(&e.path)),
            tag(if e.reason == "deleted" { "bad" } else { "warn" }, &e.reason), fmt_size(e.size), &digest[..8],
        ));
    }
    h.push_str("</table>");
    if shown < entries.len() {
        h.push_str(&format!("<div class=\"more-files\">and {} older (<a href=\"/history?job={}&all=1\">show all</a>)</div>", entries.len() - shown, url_encode(job)));
    }
    h.push_str("</section>");
    page("", &h)
}

/// Build a job's history as JSON, for the command line.
pub fn history_json(job: &str, entries: Result<Vec<ArchiveEntry>, String>, blobs: &Blobs) -> String {
    match entries {
        Err(e) => format!("{{\"job\":{},\"error\":{}}}", json_str(job), json_str(&e)),
        Ok(entries) => {
            let items: Vec<String> = entries.iter().map(|e| format!(
                "{{\"at\":{},\"key\":{},\"location\":{},\"path\":{},\"reason\":{},\"size\":{},\"hash\":{},\"available\":{}}}",
                super::status::epoch_secs(e.at), json_str(&e.key), json_str(&e.location), json_str(&e.path), json_str(&e.reason), e.size, json_str(&hex(&e.hash)), blobs.has(&e.hash),
            )).collect();
            format!("{{\"job\":{},\"versions\":[{}]}}", json_str(job), items.join(","))
        }
    }
}
