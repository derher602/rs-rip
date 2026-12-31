//! Signs in to Apple Music with Hiro: `hiro device new` the first time, then `hiro login`.
//!
//! The password only travels through a named pipe. It is never written to disk, put on a
//! command line or logged.

use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;
use nix::sys::signal::{Signal, killpg};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};
use zeroize::Zeroizing;

use crate::config::Paths;
use crate::download::strip_controls;
use crate::hiro;

/// How long a two-factor code is waited for.
pub const CODE_TIMEOUT: Duration = Duration::from_secs(120);
pub const CODE_LENGTH: usize = 6;
/// How long Hiro gets to read the password, and to make a device.
const START_TIMEOUT: Duration = Duration::from_secs(30);
const DEVICE_TIMEOUT: Duration = Duration::from_secs(120);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(180);
const POLL: Duration = Duration::from_millis(50);
/// What Hiro asks for the code with. It doesn't end the line.
const CODE_PROMPT: &str = "verification code:";

/// Text that is wiped from memory when dropped and never shown in debug output.
#[derive(Clone, PartialEq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    const CAPACITY: usize = 256;

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Ignores anything beyond the space reserved, as growing would leave a copy behind.
    pub fn push_str(&mut self, text: &str) {
        if self.0.len() + text.len() <= Self::CAPACITY {
            self.0.push_str(text);
        }
    }

    pub fn pop(&mut self) {
        self.0.pop();
    }
}

impl Default for Secret {
    fn default() -> Self {
        Self(Zeroizing::new(String::with_capacity(Self::CAPACITY)))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("<hidden>")
    }
}

#[derive(Debug, PartialEq)]
pub enum Event {
    NeedsCode,
    Finished(Result<(), String>),
}

/// Why these credentials can't be passed on to Hiro, if they can't.
pub fn check(user: &str, password: &Secret) -> Result<(), String> {
    let password = password.as_str();
    let problem = if user.is_empty() || password.is_empty() {
        "Enter your Apple ID and password"
    } else if user.contains(|c: char| c.is_whitespace() || c.is_control()) || user.starts_with('-') {
        "An Apple ID can't contain spaces"
    } else if password.contains(char::is_control) {
        "The password contains characters that can't be passed on"
    } else {
        return Ok(());
    };
    Err(problem.to_string())
}

/// A sign-in in progress.
pub struct Handle {
    codes: Sender<String>,
    cancelled: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Handle {
    pub fn submit_code(&self, code: &str) -> Result<(), String> {
        self.codes.send(code.to_string()).map_err(|_| "The sign-in has already ended".to_string())
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Wait until Hiro has stopped and the old sign-in is back, if this one failed.
    pub fn join(self) {
        let _ = self.thread.join();
    }
}

/// Sign in. The last event sent is `Finished`.
pub fn start(paths: &Paths, user: String, password: Secret, send: impl Fn(Event) + Send + Sync + 'static) -> Handle {
    let paths = paths.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let was_cancelled = cancelled.clone();
    let (codes, code) = mpsc::channel();
    let thread = thread::spawn(move || {
        let result = sign_in(&paths, &user, password, &code, &was_cancelled, &send);
        if let Err(problem) = &result {
            log(&paths, &format!("sign-in failed: {problem}"));
        }
        send(Event::Finished(result));
    });
    Handle { codes, cancelled, thread }
}

fn log(paths: &Paths, line: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(paths.hiro_log()) {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

fn sign_in(
    paths: &Paths,
    user: &str,
    password: Secret,
    code: &Receiver<String>,
    cancelled: &AtomicBool,
    send: &(impl Fn(Event) + Sync),
) -> Result<(), String> {
    let state = paths.hiro_state();
    // Hiro makes the folder itself, and would set aside one that is there already.
    if !state.join("device.json").is_file() {
        new_device(paths, user, cancelled)?;
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)
        .map_err(|e| format!("Cannot create {}: {e}", state.display()))?;
    // Hiro keeps tokens of the last sign-in there, and wouldn't replace them.
    let cache = state.join("session.json");
    let old_cache = state.join("session.json.before-sign-in");
    if cache.is_file() {
        fs::rename(&cache, &old_cache).map_err(|e| format!("Cannot set the old sign-in aside: {e}"))?;
    }
    let result = log_in(paths, user, password, code, cancelled, send);
    if result.is_ok() || !old_cache.is_file() {
        let _ = fs::remove_file(&old_cache);
    } else {
        let _ = fs::rename(&old_cache, &cache);
    }
    result
}

/// Make the device that Apple sees this computer as. It is kept for later sign-ins.
fn new_device(paths: &Paths, user: &str, cancelled: &AtomicBool) -> Result<(), String> {
    log(paths, "--- making a device");
    let mut child = hiro::command(paths, &["--json", "device", "new", "--username", user])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| hiro::start_error(paths, &e))?;
    let output = finish(paths, &mut child, DEVICE_TIMEOUT, cancelled, |_| {})?;
    if let Some(problem) = hiro::error(&output) {
        return Err(format!("Cannot make a device for signing in: {problem}"));
    }
    if !paths.hiro_state().join("device.json").is_file() {
        return Err("Hiro did not make a device for signing in. See app/hiro.log".to_string());
    }
    Ok(())
}

/// Deletes the pipe however the sign-in ends.
struct Pipe(PathBuf);

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn log_in(
    paths: &Paths,
    user: &str,
    password: Secret,
    code: &Receiver<String>,
    cancelled: &AtomicBool,
    send: &(impl Fn(Event) + Sync),
) -> Result<(), String> {
    log(paths, "--- signing in");
    let pipe = Pipe(paths.hiro_state().join("password.pipe"));
    let _ = fs::remove_file(&pipe.0);
    mkfifo(&pipe.0, Mode::S_IRUSR | Mode::S_IWUSR).map_err(|e| format!("Cannot create a pipe for the password: {e}"))?;
    let pipe_path = pipe.0.to_string_lossy().into_owned();
    let task = ["--json", "login", "--email", user, "--password-file", &pipe_path, "--no-library-init"];
    let mut child = hiro::command(paths, &task)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| hiro::start_error(paths, &e))?;
    let input = Mutex::new(child.stdin.take());

    let ended = AtomicBool::new(false);
    let asked = AtomicBool::new(false);
    let (result, sent) = thread::scope(|scope| {
        let sender = scope.spawn(|| send_password(&pipe.0, password, &ended));
        let result = finish(paths, &mut child, SIGN_IN_TIMEOUT, cancelled, |prompt| {
            if asked.swap(true, Ordering::Relaxed) {
                return; // Hiro asks once. Anything else is not for us.
            }
            send(Event::NeedsCode);
            let answer = wait_for_code(code, cancelled);
            let mut input = input.lock().unwrap_or_else(|e| e.into_inner());
            match (answer, input.as_mut()) {
                (Some(code), Some(input)) => {
                    let _ = input.write_all(format!("{code}\n").as_bytes());
                }
                // Hiro gives up on an empty answer.
                _ => drop(input.take()),
            }
            let _ = prompt;
        });
        ended.store(true, Ordering::Relaxed);
        (result, sender.join().unwrap_or_else(|_| Err("Cannot pass on the password".to_string())))
    });
    if cancelled.load(Ordering::Relaxed) {
        return Err("Sign-in cancelled".to_string());
    }
    let output = result?;
    if let Some(problem) = hiro::error(&output) {
        return Err(explain(&problem, asked.load(Ordering::Relaxed)));
    }
    sent?;
    if !hiro::is_signed_in(paths) {
        return Err("Hiro did not save a sign-in. See app/hiro.log".to_string());
    }
    if let Some(storefront) = hiro::storefront(paths) {
        let _ = paths.set_storefront(&storefront);
    }
    Ok(())
}

fn wait_for_code(code: &Receiver<String>, cancelled: &AtomicBool) -> Option<String> {
    let deadline = Instant::now() + CODE_TIMEOUT;
    while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
        match code.recv_timeout(POLL) {
            Ok(code) => return Some(code),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
    None
}

/// What went wrong, in words that say what to do.
fn explain(problem: &str, asked_for_code: bool) -> String {
    let lower = problem.to_lowercase();
    if lower.contains("2fa requires a code") || lower.contains("must contain exactly six digits") {
        "No code was entered in time".to_string()
    } else if asked_for_code && (lower.contains("code") || lower.contains("verification")) {
        format!("That code was not accepted. Sign in again to get a new one ({problem})")
    } else if lower.contains("slot") {
        format!("{problem}. Apple allows only so many devices: remove one with `hiro device slots` and `hiro device unbind`")
    } else {
        problem.to_string()
    }
}

/// Write the password once Hiro opens the pipe. Opening it any sooner would block.
fn send_password(pipe: &Path, password: Secret, ended: &AtomicBool) -> Result<(), String> {
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline && !ended.load(Ordering::Relaxed) {
        let opened = OpenOptions::new().write(true).custom_flags(OFlag::O_NONBLOCK.bits()).open(pipe);
        if let Ok(mut opened) = opened {
            let mut line = Zeroizing::new(String::with_capacity(Secret::CAPACITY + 1));
            line.push_str(password.as_str());
            line.push('\n');
            return opened.write_all(line.as_bytes()).map_err(|e| format!("Cannot pass on the password: {e}"));
        }
        sleep(POLL);
    }
    Err("Hiro did not ask for the password".to_string())
}

/// Log what Hiro says until it ends, calling `on_prompt` when it asks for the code, and return
/// what it printed on stdout. It is stopped once `limit` has passed or the sign-in is cancelled.
fn finish(
    paths: &Paths,
    child: &mut Child,
    limit: Duration,
    cancelled: &AtomicBool,
    mut on_prompt: impl FnMut(&str),
) -> Result<String, String> {
    let group = Pid::from_raw(child.id() as i32);
    let (mut output, progress) = (child.stdout.take(), child.stderr.take());
    let reader = thread::spawn(move || {
        let mut text = String::new();
        if let Some(output) = &mut output {
            let _ = output.read_to_string(&mut text);
        }
        text
    });
    // Lines come as they are, and a prompt as soon as it is printed.
    let (lines, said) = mpsc::channel();
    let listener = thread::spawn(move || {
        let Some(mut progress) = progress else { return };
        let mut pending = Vec::new();
        let mut buffer = [0u8; 4096];
        while let Ok(read) = progress.read(&mut buffer) {
            if read == 0 {
                break;
            }
            pending.extend_from_slice(&buffer[..read]);
            while let Some(end) = pending.iter().position(|b| *b == b'\n' || *b == b'\r') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                let _ = lines.send((strip_controls(&String::from_utf8_lossy(&line)), false));
            }
            let partial = strip_controls(&String::from_utf8_lossy(&pending));
            if partial.trim_end().ends_with(CODE_PROMPT) {
                pending.clear();
                let _ = lines.send((partial, true));
            }
        }
        if !pending.is_empty() {
            let _ = lines.send((strip_controls(&String::from_utf8_lossy(&pending)), false));
        }
    });

    let deadline = Instant::now() + limit;
    let mut timed_out = false;
    loop {
        if cancelled.load(Ordering::Relaxed) || Instant::now() > deadline {
            timed_out = !cancelled.load(Ordering::Relaxed);
            let _ = killpg(group, Signal::SIGKILL);
            break;
        }
        match said.recv_timeout(POLL) {
            Ok((line, is_prompt)) => {
                let line = line.trim();
                if !line.is_empty() {
                    log(paths, line);
                }
                if is_prompt {
                    on_prompt(line);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.wait();
    let _ = killpg(group, Signal::SIGKILL);
    let _ = listener.join();
    let output = reader.join().unwrap_or_default();
    if timed_out {
        return Err("Signing in took too long".to_string());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(text: &str) -> Secret {
        let mut secret = Secret::default();
        secret.push_str(text);
        secret
    }

    #[test]
    fn credentials_that_cannot_be_passed_on() {
        assert!(check("me@example.com", &secret("pass: word ")).is_ok());
        assert!(check("me@example.com", &secret(&"x".repeat(200))).is_ok());
        for (user, password) in [("", "x"), ("me", ""), ("me you", "x"), ("--help", "x"), ("me", "x\ny")] {
            assert!(check(user, &secret(password)).is_err(), "{user:?} {password:?}");
        }
    }

    #[test]
    fn secrets_are_not_printed() {
        assert_eq!(format!("{:?}", secret("password")), "<hidden>");
    }

    #[test]
    fn explaining_problems() {
        assert_eq!(explain("2FA requires a code; use --two-factor", true), "No code was entered in time");
        assert!(explain("verification failed", true).contains("not accepted"));
        assert_eq!(explain("Your Apple ID or password was incorrect", false), "Your Apple ID or password was incorrect");
    }

    /// A pretend Hiro: reads the password from the pipe, asks for a code, and saves a sign-in.
    #[test]
    fn signing_in() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rs-rip-login-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hiro");
        fs::write(
            &script,
            r#"#!/bin/sh
for last; do :; done
state=$last
case "$*" in
  *"device new"*) echo '{}' > "$state/device.json"; echo '{"ok": true}' ;;
  *login*)
    while [ "$1" != --password-file ]; do shift; done
    read -r password < "$2"
    printf '[hiro] login: starting\nSix-digit verification code: ' >&2
    read -r code
    if [ "$password" = "pass word" ] && [ "$code" = 123456 ]; then
      echo '{"storefront": "143441-1,29"}' > "$state/store.json"; echo '{"ok": true}'
    else
      echo '{"ok": false, "error": {"message": "[auth] verification failed"}}'
    fi ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = Paths { app_dir: dir.clone(), hiro_bin: script };
        fs::create_dir_all(paths.hiro_state()).unwrap();
        fs::write(paths.hiro_state().join("session.json"), "old").unwrap();

        let attempt = |code: &'static str| {
            let (events, received) = mpsc::channel();
            let handle = start(&paths, "me@example.com".into(), secret("pass word"), move |event| {
                let _ = events.send(event);
            });
            assert_eq!(received.recv_timeout(Duration::from_secs(10)).unwrap(), Event::NeedsCode);
            handle.submit_code(code).unwrap();
            let finished = received.recv_timeout(Duration::from_secs(10)).unwrap();
            handle.join();
            finished
        };
        let wrong = attempt("654321");
        let old_kept = fs::read_to_string(paths.hiro_state().join("session.json")).ok();
        let right = attempt("123456");
        let signed_in = hiro::is_signed_in(&paths);
        let cache_gone = !paths.hiro_state().join("session.json").exists();
        let log = fs::read_to_string(paths.hiro_log()).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert!(matches!(wrong, Event::Finished(Err(e)) if e.contains("not accepted")));
        assert_eq!(old_kept.as_deref(), Some("old"), "a failed sign-in keeps the old one");
        assert_eq!(right, Event::Finished(Ok(())));
        assert!(signed_in && cache_gone);
        assert!(!log.contains("pass word"));
    }
}
