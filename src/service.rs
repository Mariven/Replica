//! Starting and stopping replica as a background service on macOS. The service is a launchd agent with a property list in ~/Library/LaunchAgents. `start` writes that file, loads it, and starts replica. `stop` unloads it and keeps launchd from loading it again at login.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::cli;

/// The launchd label of the service.
pub const LABEL: &str = "com.mariven.replica";

/// Path of the property list that describes the service to launchd.
pub fn plist_path() -> PathBuf {
    PathBuf::from(shellexpand::tilde(&format!("~/Library/LaunchAgents/{LABEL}.plist")).into_owned())
}

/// The launchd domain of the logged-in user, as in `gui/501`.
fn domain() -> String {
    // SAFETY: getuid has no preconditions and cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// The service target, as in `gui/501/com.mariven.replica`.
fn target() -> String {
    format!("{}/{LABEL}", domain())
}

/// Run launchctl with the given arguments and return its combined output. A nonzero exit is an error that carries the output.
fn launchctl(args: &[&str]) -> Result<String> {
    let out = Command::new("launchctl").args(args).output().context("running launchctl")?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if !out.status.success() {
        bail!("launchctl {} failed: {}", args.join(" "), text.trim());
    }
    Ok(text)
}

/// True when launchd has the service loaded, whether or not it is running.
fn loaded() -> bool {
    launchctl(&["print", &target()]).is_ok()
}

/// The pid of the running service, or None when launchd has it loaded but stopped, or does not have it at all.
fn running_pid() -> Option<u32> {
    let text = launchctl(&["print", &target()]).ok()?;
    text.lines().find_map(|l| l.trim().strip_prefix("pid = ")).and_then(|p| p.trim().parse().ok())
}

/// Escape text for a property list string.
fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The property list for the service. launchd runs `replica run` with the given config and restarts it after a crash or a restart request. After a clean stop it leaves replica stopped.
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
        if let Ok(text) = cli::status(&port, true) {
            return text.split("\"pid\":").nth(1).and_then(|s| s.split(',').next()).map(str::to_owned);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

/// The start command. It checks the config, writes the property list for this binary and config, and has launchd start replica now and at each login.
pub fn start(config: &Path) -> Result<String> {
    let config = config.canonicalize().with_context(|| format!("no config at {}. Copy config.example.yaml there, or pass --config PATH", config.display()))?;
    let (loaded_config, problems) = cli::load_checked(&config)?;
    if !problems.is_empty() {
        bail!("the config has problems, so replica was not started:\n{}", problems.join("\n"));
    }
    let state = loaded_config.settings.state.clone().context("the config needs a top-level `state` folder")?;
    let logs = state.join("logs");
    std::fs::create_dir_all(&logs).with_context(|| format!("creating {}", logs.display()))?;
    let program = std::env::current_exe().context("finding the replica binary")?.canonicalize()?;
    let text = plist(&program, &config, &logs);
    let path = plist_path();
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    if current != text {
        // launchd reads the file only when it loads the service, so a changed file needs an unload first.
        if loaded() {
            launchctl(&["bootout", &target()])?;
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

/// The stop command. launchd unloads the service, which sends replica SIGTERM, and replica finishes the file it is writing before it exits. The service stays off at login until the next `replica start`.
pub fn stop() -> Result<String> {
    if !loaded() {
        return Ok("replica is not running".into());
    }
    launchctl(&["bootout", &target()])?;
    launchctl(&["disable", &target()])?;
    Ok("replica is stopped, and it stays stopped until you run `replica start`".into())
}

/// The restart command. launchd stops replica and starts it again with the same property list.
pub fn restart() -> Result<String> {
    if !loaded() {
        bail!("replica is not running. Run `replica start` to start it");
    }
    launchctl(&["kickstart", "-k", &target()])?;
    Ok("replica is restarting".into())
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
