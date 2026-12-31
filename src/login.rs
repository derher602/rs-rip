//! Signs in to Apple through the wrapper's login mode.
//!
//! The password only travels through a named pipe. It is never written to disk, put on a
//! command line or logged.

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;
use nix::sys::signal::{Signal, killpg};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};
use zeroize::Zeroizing;

use crate::config::Paths;
use crate::download::for_each_line;
use crate::wrapper::Wrapper;

/// How long the wrapper waits for a two-factor code.
pub const CODE_TIMEOUT: Duration = Duration::from_secs(60);
pub const CODE_LENGTH: usize = 6;
/// The wrapper keeps the password and code together in a 64 byte buffer.
const MAX_PASSWORD: usize = 63 - CODE_LENGTH;
const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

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

/// Why these credentials can't be passed on to the wrapper, if they can't.
pub fn check(user: &str, password: &Secret) -> Result<(), String> {
    let password = password.as_str();
    let problem = if user.is_empty() || password.is_empty() {
        "Enter your Apple ID and password"
    } else if user.contains(|c: char| c == ':' || c.is_whitespace() || c.is_control()) {
        "An Apple ID can't contain spaces or colons"
    } else if password.contains(char::is_control) {
        "The password contains characters the wrapper can't handle"
    } else if password.trim() != password {
        "The wrapper can't handle passwords that start or end with a space"
    } else if password.len() > MAX_PASSWORD {
        return Err(format!("The wrapper can't handle passwords longer than {MAX_PASSWORD} bytes"));
    } else {
        return Ok(());
    };
    Err(problem.to_string())
}

/// Why this can't be a media-user-token, if it can't. The real ones are a few hundred
/// characters of letters, digits and "+/=.".
pub fn check_token(token: &Secret) -> Result<(), String> {
    let token = token.as_str();
    if token.is_empty() {
        Err("Paste your media-user-token first".to_string())
    } else if token.contains(|c: char| c.is_whitespace() || c.is_control() || "\"'\\#".contains(c)) {
        Err("That doesn't look like a media-user-token: it has spaces, quotes or other odd characters".to_string())
    } else if token.len() < 100 {
        Err("That is too short for a media-user-token. Copy the whole value of the cookie".to_string())
    } else {
        Ok(())
    }
}

/// Whether there is a wrapper installed that nobody has signed in to.
pub fn is_missing(paths: &Paths) -> bool {
    let data = paths.login_data();
    data.is_dir() && !data.join("MUSIC_TOKEN").is_file()
}

/// A sign-in in progress.
pub struct Handle {
    code_path: PathBuf,
    cancelled: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Handle {
    pub fn submit_code(&self, code: &str) -> Result<(), String> {
        // Renamed into place, so the wrapper can't read half a code.
        let unfinished = self.code_path.with_extension("new");
        write_private(&unfinished, code.as_bytes())
            .and_then(|()| fs::rename(&unfinished, &self.code_path))
            .map_err(|e| format!("Cannot pass on the code: {e}"))
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Wait until the old login is back in place, or the new one is.
    pub fn join(self) {
        let _ = self.thread.join();
    }
}

/// Sign in, after stopping `service`. The last event sent is `Finished`.
pub fn start(
    paths: &Paths,
    service: Option<Wrapper>,
    user: String,
    password: Secret,
    send: impl Fn(Event) + Send + Sync + 'static,
) -> Handle {
    let paths = paths.clone();
    let code_path = paths.login_data().join("2fa.txt");
    let cancelled = Arc::new(AtomicBool::new(false));
    let was_cancelled = cancelled.clone();
    let thread = thread::spawn(move || {
        drop(service);
        let result = replace_login(&paths, || sign_in(&paths, &user, password, &was_cancelled, &send));
        send(Event::Finished(result));
    });
    Handle { code_path, cancelled, thread }
}

/// Run `attempt`, putting the old login back if it fails. The wrapper deletes it first thing.
fn replace_login(
    paths: &Paths,
    attempt: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let _lock = lock(paths)?.ok_or("Another copy of the app is signing in")?;
    let data = paths.login_data();
    let unfinished = data.with_file_name("data.unfinished");
    let backup = backup_path(paths);

    let backup_error = |e| format!("Cannot back up the current login: {e}");
    remove_dir(&unfinished).map_err(backup_error)?;
    copy_dir(&data, &unfinished).map_err(backup_error)?;
    fs::rename(&unfinished, &backup).map_err(backup_error)?;

    match attempt() {
        Ok(()) => {
            // Renamed first, so that a half deleted backup is never restored.
            let _ = fs::rename(&backup, &unfinished).and_then(|()| remove_dir(&unfinished));
            Ok(())
        }
        Err(e) => {
            restore(paths)?;
            Err(e)
        }
    }
}

/// Put the login back if a sign-in was interrupted, for example by a power cut.
pub fn recover(paths: &Paths) -> Result<(), String> {
    if !backup_path(paths).exists() {
        return Ok(());
    }
    match lock(paths)? {
        Some(_lock) => restore(paths),
        None => Ok(()), // another copy of the app is signing in right now
    }
}

fn restore(paths: &Paths) -> Result<(), String> {
    let data = paths.login_data();
    remove_dir(&data)
        .and_then(|()| fs::rename(backup_path(paths), &data))
        .map_err(|e| {
            format!("Cannot put the old login back: {e}. It is in {}", backup_path(paths).display())
        })
}

fn backup_path(paths: &Paths) -> PathBuf {
    paths.login_data().with_file_name("data.backup")
}

/// Held for as long as the returned file is open.
fn lock(paths: &Paths) -> Result<Option<File>, String> {
    let path = paths.app_dir.join("login.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(format!("Cannot lock {}: {e}", path.display())),
    }
}

fn remove_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Copy files and folders, readable by the owner only until the permissions are copied too.
fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file =
        OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(path)?;
    file.write_all(contents)
}

/// Deletes the pipe however the sign-in ends.
struct Pipe(PathBuf);

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn sign_in(
    paths: &Paths,
    user: &str,
    password: Secret,
    cancelled: &AtomicBool,
    send: &(impl Fn(Event) + Sync),
) -> Result<(), String> {
    let data = paths.login_data();
    let _ = fs::remove_file(data.join("2fa.txt"));
    let pipe = Pipe(data.join("login.args"));
    let _ = fs::remove_file(&pipe.0);
    mkfifo(&pipe.0, Mode::S_IRUSR | Mode::S_IWUSR)
        .map_err(|e| format!("Cannot create a pipe for the password: {e}"))?;

    let start_error = |e: io::Error| {
        format!("Failed to start wrapper at {}: {e}", paths.wrapper_bin.display())
    };
    let (output, output_writer) = io::pipe().map_err(start_error)?;
    let mut command = Command::new(&paths.wrapper_bin);
    command
        .current_dir(&paths.app_dir)
        // As seen from inside the wrapper's own root folder.
        .env("LITE_ARGS_FILE", "/data/login.args")
        .stdin(Stdio::null())
        .stdout(output_writer.try_clone().map_err(start_error)?)
        .stderr(output_writer)
        .process_group(0);
    let mut child = command.spawn().map_err(start_error)?;
    drop(command); // closes our copies of the pipe, so reading ends when the wrapper does
    let group = Pid::from_raw(child.id() as i32);

    let mut log = Log::default();
    let ended = AtomicBool::new(false);
    let sent = thread::scope(|scope| {
        // Reading blocks, so stopping early is up to another thread.
        scope.spawn(|| {
            while !ended.load(Ordering::Relaxed) {
                if cancelled.load(Ordering::Relaxed) {
                    let _ = killpg(group, Signal::SIGKILL);
                    break;
                }
                sleep(POLL);
            }
        });
        let sending = scope.spawn(|| {
            let sent = send_credentials(&pipe.0, user, password, &ended);
            if sent.is_err() {
                let _ = killpg(group, Signal::SIGKILL);
            }
            sent
        });
        for_each_line(output, |line| match log.read(&line) {
            Some(Step::NeedsCode) => send(Event::NeedsCode),
            Some(Step::WrongCode) => {
                let _ = killpg(group, Signal::SIGKILL);
            }
            None => {}
        });
        ended.store(true, Ordering::Relaxed);
        sending.join().expect("sending thread panicked")
    });
    stop(&mut child, group);
    let _ = fs::remove_file(data.join("2fa.txt"));

    if cancelled.load(Ordering::Relaxed) {
        return Err("Sign-in cancelled".to_string());
    }
    log.result()?;
    sent?;
    if data.join("MUSIC_TOKEN").is_file() {
        Ok(())
    } else {
        Err("The wrapper did not save a login".to_string())
    }
}

/// Write the wrapper's arguments once it opens the pipe. Opening it any sooner would block.
fn send_credentials(
    pipe: &Path,
    user: &str,
    password: Secret,
    ended: &AtomicBool,
) -> Result<(), String> {
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline && !ended.load(Ordering::Relaxed) {
        let opened =
            OpenOptions::new().write(true).custom_flags(OFlag::O_NONBLOCK.bits()).open(pipe);
        if let Ok(mut opened) = opened {
            let mut arguments = Zeroizing::new(String::with_capacity(1024));
            for part in ["--code-from-file\n--login\n", user, ":", password.as_str(), "\n"] {
                arguments.push_str(part);
            }
            return opened
                .write_all(arguments.as_bytes())
                .map_err(|e| format!("Cannot pass on the password: {e}"));
        }
        sleep(POLL);
    }
    Err("The wrapper did not ask for the password".to_string())
}

/// Make sure nothing is left that could still write to the login folder.
fn stop(child: &mut Child, group: Pid) {
    let _ = killpg(group, Signal::SIGKILL);
    let _ = child.wait();
    let deadline = Instant::now() + STOP_TIMEOUT;
    while killpg(group, None).is_ok() && Instant::now() < deadline {
        sleep(POLL);
    }
}

#[derive(Debug, PartialEq)]
enum Step {
    NeedsCode,
    WrongCode,
}

/// What the wrapper's output says about the sign-in.
#[derive(Default)]
struct Log {
    asked_for_code: bool,
    wrong_code: bool,
    complete: bool,
    server_message: Option<String>,
    last_problem: Option<String>,
}

impl Log {
    fn read(&mut self, line: &str) -> Option<Step> {
        if line.contains("Enter your 2FA code into") {
            if self.asked_for_code {
                self.wrong_code = true;
                return Some(Step::WrongCode);
            }
            self.asked_for_code = true;
            return Some(Step::NeedsCode);
        }
        if line.contains("login complete") {
            self.complete = true;
        } else if let Some((_, message)) = line.split_once("server message: ") {
            self.server_message = Some(message.to_string());
        } else if line.contains("2FA code timeout") {
            self.last_problem = Some("No code was entered in time".to_string());
        } else if let Some((_, message)) = line.split_once("auth error: ") {
            self.last_problem = Some(format!("Apple refused the sign-in ({message})"));
        } else if line.contains("uid_map: Operation not permitted") {
            self.last_problem = Some("AppArmor is blocking the wrapper, see the logs".to_string());
        } else if self.last_problem.is_none()
            && let Some((_, message)) = line.split_once("[ERROR] ")
        {
            self.last_problem = Some(message.to_string());
        }
        None
    }

    fn result(self) -> Result<(), String> {
        if self.wrong_code {
            return Err("That code was not accepted. Sign in again to get a new one".to_string());
        }
        if self.complete {
            return Ok(());
        }
        Err(self
            .server_message
            .or(self.last_problem)
            .unwrap_or_else(|| "The wrapper stopped before signing in".to_string()))
    }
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
    fn credentials_the_wrapper_cannot_take() {
        assert!(check("me@example.com", &secret("pass: word")).is_ok());
        assert!(check("me@example.com", &secret(&"x".repeat(57))).is_ok());
        for (user, password) in [
            ("", "x"),
            ("me", ""),
            ("me:you", "x"),
            ("me", " x"),
            ("me", "x "),
            ("me", "x\ny"),
            ("me", &"x".repeat(58)),
        ] {
            assert!(check(user, &secret(password)).is_err(), "{user:?} {password:?}");
        }
    }

    #[test]
    fn media_user_tokens() {
        let real = "0.Ab+/=".to_string() + &"x".repeat(200);
        assert!(check_token(&secret(&real)).is_ok());
        for token in ["", "short", &format!("{real} x"), &format!("\"{real}\""), &format!("{real}#")] {
            assert!(check_token(&secret(token)).is_err(), "{token:?}");
        }
    }

    #[test]
    fn secrets_are_not_printed() {
        assert_eq!(format!("{:?}", secret("password")), "<hidden>");
    }

    fn read(lines: &[&str]) -> (Vec<Step>, Result<(), String>) {
        let mut log = Log::default();
        let steps = lines.iter().filter_map(|line| log.read(line)).collect();
        (steps, log.result())
    }

    #[test]
    fn reading_the_wrapper() {
        let code = "2026 [WARN ] Enter your 2FA code into data/2fa.txt";
        assert_eq!(read(&["[INFO ] login complete, exiting"]), (vec![], Ok(())));
        assert_eq!(read(&[code, "[INFO ] login complete, exiting"]), (vec![Step::NeedsCode], Ok(())));

        let (steps, result) = read(&[code, code]);
        assert_eq!(steps, [Step::NeedsCode, Step::WrongCode]);
        assert!(result.unwrap_err().contains("not accepted"));

        let (_, result) =
            read(&["[WARN ] server message: Wrong password.", "[WARN ] auth error: code=-5000, message=x"]);
        assert_eq!(result, Err("Wrong password.".to_string()));
        let (_, result) = read(&[code, "[WARN ] 2FA code timeout (60s), aborting login", "[ERROR] other"]);
        assert_eq!(result, Err("No code was entered in time".to_string()));
        assert!(read(&[]).1.is_err());
    }

    #[test]
    fn a_failed_attempt_keeps_the_old_login() {
        let app_dir = std::env::temp_dir().join(format!("rs-rip-login-{}", std::process::id()));
        let paths = Paths {
            amdl_bin: app_dir.join("amdl"),
            wrapper_bin: app_dir.join("wrapper"),
            app_dir: app_dir.clone(),
        };
        let token = paths.login_data().join("MUSIC_TOKEN");
        let nested = paths.login_data().join("mpl_db/kvs");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&token, "old").unwrap();
        fs::write(&nested, "old").unwrap();
        let state = || (fs::read_to_string(&token).ok(), fs::read_to_string(&nested).ok());
        let old = (Some("old".to_string()), Some("old".to_string()));

        let failed = replace_login(&paths, || {
            fs::remove_file(&token).unwrap();
            fs::write(&nested, "broken").unwrap();
            assert!(replace_login(&paths, || Ok(())).is_err(), "only one sign-in at a time");
            assert_eq!(recover(&paths), Ok(()), "another copy starting up leaves it alone");
            assert!(backup_path(&paths).exists());
            Err("refused".to_string())
        });
        let after_failure = state();

        let succeeded = replace_login(&paths, || {
            fs::write(&token, "new").unwrap();
            Ok(())
        });
        let after_success = state();
        let backup_left = backup_path(&paths).exists();

        // As if the power went out halfway through.
        copy_dir(&paths.login_data(), &backup_path(&paths)).unwrap();
        fs::remove_file(&token).unwrap();
        let recovered = recover(&paths).and_then(|()| fs::read_to_string(&token).map_err(|e| e.to_string()));
        fs::remove_dir_all(&app_dir).unwrap();

        assert_eq!(failed, Err("refused".to_string()));
        assert_eq!(after_failure, old);
        assert_eq!(succeeded, Ok(()));
        assert_eq!(after_success.0.as_deref(), Some("new"));
        assert!(!backup_left);
        assert_eq!(recovered.as_deref(), Ok("new"));
    }
}
