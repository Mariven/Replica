//! Build the body of `status.json`. It holds the process state, whether every job is read-only, the counters, the timing, the watch state, and an entry for each job.

use std::sync::atomic::Ordering;
use std::time::SystemTime;

use crate::engine::Report;
use crate::store::to_epoch_ms;

use super::http::json_str;
use super::{Runtime, Snapshot};

/// Seconds since the Unix epoch.
pub fn epoch_secs(t: SystemTime) -> i64 {
    to_epoch_ms(t) / 1000
}

/// Count the rows waiting for a sync and the rows blocked by read-only mode, summed over all jobs.
pub fn totals(report: &Report) -> (usize, usize) {
    report.jobs.iter().map(|r| r.counts(report.all_read_only)).fold((0, 0), |(a, h), (x, y)| (a + x, h + y))
}

/// Build `status.json` from a snapshot and the process counters. `stale` marks a report left over from the previous cycle.
pub fn status_json(snap: &Snapshot, stale: bool, rt: &Runtime) -> String {
    let report = &snap.report;
    let now = SystemTime::now();
    let last = *rt.last_cycle.lock().unwrap();
    let next = *rt.next_cycle.lock().unwrap();
    let all_read_only = report.all_read_only;
    let (waiting, blocked) = totals(report);
    let dirty: Vec<String> = rt.dirty.lock().unwrap().iter().map(|r| json_str(r)).collect();
    let watched: Vec<String> = rt.watched_roots.lock().unwrap().iter().map(|p| json_str(&p.display().to_string())).collect();
    let jobs: Vec<String> = report.jobs.iter().map(|r| {
        let state = r.state(all_read_only);
        let (waiting, blocked) = r.counts(all_read_only);
        format!(
            "{{\"name\":{},\"state\":{},\"waiting\":{waiting},\"blocked\":{blocked},\"read_only\":{},\"files\":{},\"locations\":{}}}",
            json_str(&r.name), json_str(state.word()), all_read_only || r.read_only, r.rows.len(), r.locations.len(),
        )
    }).collect();
    let opt = |v: Option<String>| v.unwrap_or_else(|| "null".into());
    format!(
        "{{\"state\":\"{}\",\"read_only\":{},\"pid\":{},\"version\":\"{}\",\"uptime_secs\":{},\
         \"last_sync\":{},\"last_sync_took_ms\":{},\"next_sync\":{},\"report_at\":{},\"report_stale\":{stale},\
         \"cycles\":{},\"ops_applied\":{},\"errors\":{},\"waiting\":{waiting},\"blocked\":{blocked},\
         \"watch\":{{\"enabled\":{},\"roots\":[{}],\"dirty\":[{}]}},\"jobs\":[{}]}}",
        if rt.paused.load(Ordering::Relaxed) { "paused" } else { "running" },
        all_read_only,
        rt.pid,
        rt.version,
        now.duration_since(rt.started).unwrap_or_default().as_secs(),
        opt(last.map(|(at, _)| epoch_secs(at).to_string())),
        opt(last.map(|(_, took)| took.as_millis().to_string())),
        opt(next.map(|at| epoch_secs(at).to_string())),
        epoch_secs(snap.at),
        rt.cycles.load(Ordering::Relaxed),
        rt.ops_applied.load(Ordering::Relaxed),
        rt.errors.load(Ordering::Relaxed),
        rt.watching.load(Ordering::Relaxed),
        watched.join(","),
        dirty.join(","),
        jobs.join(","),
    )
}
