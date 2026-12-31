//! Hiro, the Python program that signs in to Apple Music and downloads. Nothing keeps running
//! between tasks: each download, check or sign-in runs it once.

use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use crate::config::{Paths, is_storefront};

/// Whether downloads can start.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// Not known yet.
    Starting,
    Ready,
    /// Hiro can't be run, and why.
    Failed(String),
}

/// `hiro <task> --state ...`, run from the app folder without a hiro.toml, so that only what
/// rs-rip asks for applies. Results go to stdout and progress to stderr, without colours.
pub fn command(paths: &Paths, task: &[&str]) -> Command {
    let mut command = Command::new(&paths.hiro_bin);
    command
        .current_dir(&paths.app_dir)
        .env("NO_COLOR", "1")
        .env("PYTHONUNBUFFERED", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .arg("--no-config")
        .args(task)
        .arg("--state")
        .arg(paths.hiro_state());
    command
}

/// Why Hiro couldn't be started.
pub fn start_error(paths: &Paths, error: &std::io::Error) -> String {
    format!(
        "Hiro can't be run at {}: {error}. Run install.sh to install it, or set HIRO_PATH",
        paths.hiro_bin.display()
    )
}

/// Run `hiro run --json <options> -- <url>` without downloading, and return what it printed.
/// `what` names the task in errors, as in "Checking for Atmos".
pub fn query(paths: &Paths, options: &[&str], url: &str, limit: Duration, what: &str) -> Result<serde_json::Value, String> {
    let mut child = command(paths, &["run"])
        .arg("--json")
        .args(options)
        .args(["--", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| start_error(paths, &e))?;
    let group = Pid::from_raw(child.id() as i32);
    let mut output = child.stdout.take().ok_or("Hiro's output went missing")?;
    let (sender, done) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut text = String::new();
        let _ = output.read_to_string(&mut text);
        let _ = sender.send(text);
    });
    let text = done.recv_timeout(limit);
    if text.is_err() {
        let _ = killpg(group, Signal::SIGKILL);
    }
    let _ = child.wait();
    let _ = reader.join();
    let text = text.map_err(|_| format!("{what} took too long"))?;
    if let Some(problem) = error(&text) {
        return Err(format!("{what} failed: {problem}"));
    }
    serde_json::from_str(text.trim()).map_err(|_| format!("{what} failed: Hiro gave no answer"))
}

/// Whether Hiro is there to be run.
pub fn status(paths: &Paths) -> Status {
    if paths.hiro_bin.is_file() {
        Status::Ready
    } else {
        Status::Failed(format!("Hiro isn't installed at {}. Run install.sh", paths.hiro_bin.display()))
    }
}

/// Whether Hiro has a device and a saved sign-in.
pub fn is_signed_in(paths: &Paths) -> bool {
    let state = paths.hiro_state();
    state.join("device.json").is_file() && state.join("store.json").is_file()
}

/// The country of the account that signed in, as in "us". The sign-in has it as a number, which
/// Hiro's own table turns into the country.
pub fn storefront(paths: &Paths) -> Option<String> {
    let raw = ["store.json", "session.json"].iter().find_map(|name| {
        let text = fs::read_to_string(paths.hiro_state().join(name)).ok()?;
        let session: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(session.get("storefront")?.as_str()?.trim().to_string())
    })?;
    if is_storefront(&raw.to_lowercase()) {
        return Some(raw.to_lowercase());
    }
    let python = paths.hiro_bin.with_file_name("python");
    let script = "import sys\nfrom hiro.live import storefront_country_code\nprint(storefront_country_code(sys.argv[1], ''))";
    let output = Command::new(python).args(["-c", script, &raw]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let code = String::from_utf8_lossy(&output.stdout).trim().to_lowercase();
    is_storefront(&code).then_some(code)
}

/// What a `--json` result says went wrong, if it failed.
pub fn error(json: &str) -> Option<String> {
    let result: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    if result.get("ok").and_then(serde_json::Value::as_bool) != Some(false) {
        return None;
    }
    let message = result.pointer("/error/message").and_then(serde_json::Value::as_str)?;
    Some(tidy(message))
}

/// Hiro's messages start with the stage they come from, as in "[config] ...".
pub fn tidy(message: &str) -> String {
    let message = message.trim();
    let without_stage = message.strip_prefix('[').and_then(|rest| rest.split_once("] ")).map(|(_, rest)| rest);
    without_stage.unwrap_or(message).to_string()
}

/// Whether `text` mentions `word`, ignoring case. A number only counts on its own, so that "403"
/// isn't found in a song id such as 1440340312.
pub fn mentions(text: &str, word: &str) -> bool {
    let (text, word) = (text.to_lowercase(), word.to_lowercase());
    let is_digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    text.match_indices(&word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        (!word.starts_with(|c: char| c.is_ascii_digit()) || !is_digit(before))
            && (!word.ends_with(|c: char| c.is_ascii_digit()) || !is_digit(after))
    })
}

/// A line of Hiro's progress on stderr, without its "[hiro]" prefix. Errors keep "[ERROR]".
pub fn log_text(line: &str) -> &str {
    let line = line.trim();
    let line = line.strip_prefix("[hiro]").map_or(line, str::trim_start);
    line.strip_prefix("[WARN]").map_or(line, str::trim_start)
}

/// Whether a path is a file Hiro was still writing when it stopped.
pub fn is_unfinished(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.starts_with(".hiro-") && name.ends_with(".part")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_results() {
        let failed = r#"{"ok": false, "status": "failed", "error": {"code": "ConfigError", "stage": "config",
            "message": "[config] Store state directory is missing device.json: state/device.json."}}"#;
        assert_eq!(error(failed).as_deref(), Some("Store state directory is missing device.json: state/device.json."));
        assert_eq!(error(r#"{"ok": true}"#), None);
        assert_eq!(error("not json"), None);
        assert_eq!(log_text("[hiro] track 1/2: id=5"), "track 1/2: id=5");
        assert_eq!(log_text("[hiro] [WARN] lyrics fetch skipped"), "lyrics fetch skipped");
        assert_eq!(log_text("[ERROR] track 1/2 failed"), "[ERROR] track 1/2 failed");
        assert!(mentions("HTTP 403 Forbidden", "403") && mentions("status=403", "403"));
        assert!(!mentions("track 1/12 failed (id=1440340312): reset", "403"));
        assert!(mentions("Too Many Requests", "too many"));
        assert!(is_unfinished(Path::new("/m/A/.hiro-abc123.part")));
        assert!(!is_unfinished(Path::new("/m/A/01. Song.m4a")));
    }
}
