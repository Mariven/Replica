//! Background service on macOS. Replica runs as a launchd agent, with a property list in ~/Library/LaunchAgents. `start` writes that file, loads it, and starts replica. `stop` unloads it and keeps launchd from loading it again at login.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::cli;

/// Label of the service in launchd.
pub const LABEL: &str = "com.mariven.replica";

/// Path of the property list that describes the service to launchd.
pub fn plist_path() -> PathBuf {
    PathBuf::from(shellexpand::tilde(&format!("~/Library/LaunchAgents/{LABEL}.plist")).into_owned())
}

/// Launchd domain of the logged-in user, as in `gui/501`.
fn domain() -> String {
    // SAFETY: getuid has no preconditions and cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// Launchd target for the service, as in `gui/501/com.mariven.replica`.
fn target() -> String {
    format!("{}/{LABEL}", domain())
}

/// Run launchctl with the given arguments and return its combined output. A nonzero exit is an error that carries the output.
fn launchctl(args: &[&str]) -> Result<String> {
    let out = Command::new("launchctl").args(args).output().context("running launchctl")?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if !out.status.success() {
        bail!("launchctl {} failed with status {}: {}", args.join(" "), out.status.code().unwrap_or(-1), text.trim());
    }
    Ok(text)
}

/// True when launchd has the service loaded, whether or not it is running.
fn loaded() -> bool {
    launchctl(&["print", &target()]).is_ok()
}

/// Pid of the running service. Returns None when the service is stopped, or when launchd has not loaded it.
fn running_pid() -> Option<u32> {
    let text = launchctl(&["print", &target()]).ok()?;
    text.lines().find_map(|l| l.trim().strip_prefix("pid = ")).and_then(|p| p.trim().parse().ok())
}

/// True while a process with this pid exists.
fn alive(pid: u32) -> bool {
    // SAFETY: kill with signal 0 only checks that the process exists and sends nothing.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// Unload the service and wait until launchd has let go of it and its process has exited. Replica finishes the file it is writing before it exits, so the wait can take a few seconds.
fn unload() -> Result<()> {
    let pid = running_pid();
    launchctl(&["bootout", &target()])?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while loaded() || pid.is_some_and(alive) {
        if Instant::now() > deadline {
            bail!("replica did not stop within a minute");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Escape text for a property list string.
fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Build the property list for the service. launchd runs `replica run` with the given config. It restarts replica after a crash or a restart request, and leaves replica stopped after a clean exit.
pub fn plist(program: &Path, config: &Path, logs: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>run</string>
        <string>--config</string>
        <string>{}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{}</string>
    <key>StandardErrorPath</key>
    <string>{}</string>
</dict>
</plist>
"#,
        xml(&program.display().to_string()),
        xml(&config.display().to_string()),
        xml(&logs.join("daemon.log").display().to_string()),
        xml(&logs.join("daemon.err").display().to_string()),
    )
}

/// Wait up to ten seconds for the service to answer on its dashboard port. Returns the pid it reports.
fn wait_until_answering(config: &Path) -> Option<String> {
    let port = cli::Port::FromConfig(config.to_path_buf());
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        // The process that answers must be the one launchd runs now, and an older process that is still exiting does not count.
        if let (Some(expected), Ok(text)) = (running_pid(), cli::status(&port, true)) {
            let answered = text.split("\"pid\":").nth(1).and_then(|s| s.split(',').next()).map(str::to_owned);
            if answered == Some(expected.to_string()) {
                return answered;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

/// Carry out `replica start`. Check the config, write the property list for this binary and config, and have launchd start replica now and at each login.
pub fn start(config: &Path) -> Result<String> {
    let config = config.canonicalize().with_context(|| format!("no config at {}. Copy config.example.yaml there, or pass --config PATH", config.display()))?;
    let (loaded_config, problems) = cli::load_checked(&config)?;
    if !problems.is_empty() {
        bail!("replica was not started. Fix these problems in the config first:\n{}", problems.join("\n"));
    }
    let state = loaded_config.settings.state.clone().context("the config sets no state folder. Add a top-level state entry with the folder for replica's database and logs")?;
    let logs = state.join("logs");
    std::fs::create_dir_all(&logs).with_context(|| format!("creating {}", logs.display()))?;
    let program = std::env::current_exe().context("finding the replica binary")?.canonicalize()?;
    let text = plist(&program, &config, &logs);
    let path = plist_path();
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    if current != text {
        // launchd reads the file only when it loads the service. After a change to the file, the service has to be unloaded and loaded again.
        if loaded() {
            unload()?;
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &text).with_context(|| format!("writing {}", path.display()))?;
    }
    launchctl(&["enable", &target()])?;
    if !loaded() {
        launchctl(&["bootstrap", &domain(), &path.display().to_string()])?;
    }
    if running_pid().is_none() {
        launchctl(&["kickstart", &target()])?;
    }
    match wait_until_answering(&config) {
        Some(pid) => Ok(format!("replica is running (pid {pid}) with {}", crate::dashboard::tilde(&config))),
        None => bail!("launchd started replica, but it does not answer yet. Its errors go to {}", crate::dashboard::tilde(&logs.join("daemon.err"))),
    }
}

/// Carry out `replica stop`. launchd unloads the service and sends replica SIGTERM. Replica finishes the file it is writing, then exits. Until the next `replica start`, the service stays off, even at login.
pub fn stop() -> Result<String> {
    if !loaded() {
        return Ok("replica is not running".into());
    }
    unload()?;
    launchctl(&["disable", &target()])?;
    Ok("replica is stopped. It stays stopped until you run `replica start`".into())
}

/// Carry out `replica restart`. launchd stops replica and starts it again with the same property list.
pub fn restart() -> Result<String> {
    if !loaded() {
        bail!("replica is not running. Run `replica start` to start it");
    }
    launchctl(&["kickstart", "-k", &target()])?;
    Ok("replica restarted".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_property_list_runs_this_binary_with_the_config() {
        let text = plist(Path::new("/bin/replica"), Path::new("/c/a&b.yaml"), Path::new("/s/logs"));
        assert!(text.contains("<string>/bin/replica</string>\n        <string>run</string>"));
        assert!(text.contains("<string>/c/a&amp;b.yaml</string>"));
        assert!(text.contains("<string>/s/logs/daemon.err</string>"));
        assert!(text.contains(&format!("<string>{LABEL}</string>")));
    }
}
