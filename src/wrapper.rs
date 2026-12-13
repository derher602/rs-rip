//! Starts, watches and stops the wrapper service that amdl talks to.

use std::fs::{self, File};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use crate::config::Paths;

/// Must match `lite-server` in config.yaml.
const PORT: u16 = 12340;
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// Starting normally takes 7 to 10 seconds.
const SLOW_START: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);
/// How often to check a service we didn't start, which we can only see through its port.
const REUSED_CHECK: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Starting,
    Ready,
    Failed(String),
}

/// The running service. Dropping this stops it, but only if we started it.
pub struct Wrapper {
    child: Option<Child>,
    /// Set until the port is free and the service can be launched.
    waiting: Option<Paths>,
    log_path: PathBuf,
    status: Status,
    started: Instant,
    last_check: Instant,
}

impl Wrapper {
    /// Reuse the running service, or launch it without waiting for it to be ready.
    pub fn spawn(paths: &Paths) -> Result<Self, String> {
        let now = Instant::now();
        let mut wrapper = Self {
            child: None,
            waiting: None,
            log_path: paths.wrapper_log(),
            status: Status::Starting,
            started: now,
            last_check: now,
        };
        if is_listening() {
            wrapper.status = Status::Ready;
        } else if is_port_held() {
            wrapper.waiting = Some(paths.clone());
        } else {
            wrapper.launch(paths)?;
        }
        Ok(wrapper)
    }

    fn launch(&mut self, paths: &Paths) -> Result<(), String> {
        let log_error = |e| format!("Cannot write {}: {e}", self.log_path.display());
        let log = File::create(&self.log_path).map_err(log_error)?;
        let log_copy = log.try_clone().map_err(log_error)?;

        let child = Command::new(&paths.wrapper_bin)
            .current_dir(&paths.app_dir)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log_copy)
            // Its own group, so we can signal the launcher and the service it forks together.
            .process_group(0)
            .spawn()
            .map_err(|e| {
                format!(
                    "Failed to start wrapper at {}: {e} (override with WRAPPER_PATH)",
                    paths.wrapper_bin.display()
                )
            })?;
        self.child = Some(child);
        self.started = Instant::now();
        Ok(())
    }

    /// Whether we started the service, and so may stop it.
    pub fn is_ours(&self) -> bool {
        self.child.is_some() || self.waiting.is_some()
    }

    /// What to say about a start that takes longer than the usual ten seconds or so.
    pub fn slow_note(&self) -> Option<String> {
        if self.status != Status::Starting {
            return None;
        }
        let seconds = self.started.elapsed().as_secs();
        if self.waiting.is_some() {
            return Some(format!("wrapper is waiting for its port, up to a minute ({seconds}s)"));
        }
        (self.started.elapsed() > SLOW_START)
            .then(|| format!("wrapper is taking longer than usual ({seconds}s)"))
    }

    /// Launch the service and wait until it is ready.
    pub fn start(paths: &Paths) -> Result<Self, String> {
        let mut wrapper = Self::spawn(paths)?;
        loop {
            match wrapper.poll() {
                Status::Ready => return Ok(wrapper),
                Status::Failed(reason) => return Err(reason),
                Status::Starting => sleep(POLL),
            }
        }
    }

    /// Check on the service. Cheap enough to call many times a second.
    pub fn poll(&mut self) -> Status {
        if self.waiting.is_some() && !is_port_held()
            && let Some(paths) = self.waiting.take()
            && let Err(e) = self.launch(&paths)
        {
            self.status = Status::Failed(e);
        }
        match &mut self.child {
            _ if matches!(self.status, Status::Failed(_)) => {}
            Some(child) => {
                if let Ok(Some(status)) = child.try_wait() {
                    self.fail(format!("Wrapper stopped ({status})"));
                } else if self.status == Status::Starting {
                    if is_listening() {
                        self.status = Status::Ready;
                    } else if self.started.elapsed() > START_TIMEOUT {
                        let seconds = START_TIMEOUT.as_secs();
                        self.fail(format!("Wrapper was not ready after {seconds} seconds"));
                    }
                }
            }
            None if self.waiting.is_some() => {}
            None if self.last_check.elapsed() > REUSED_CHECK => {
                self.last_check = Instant::now();
                if !is_listening() {
                    self.status = Status::Failed("The running wrapper stopped".to_string());
                }
            }
            None => {}
        }
        self.status.clone()
    }

    fn fail(&mut self, reason: String) {
        let hint = hint(&self.log_path);
        self.status = Status::Failed(format!("{reason}. See {}{hint}", self.log_path.display()));
    }
}

impl Drop for Wrapper {
    fn drop(&mut self) {
        let Some(child) = &mut self.child else { return };
        let group = Pid::from_raw(child.id() as i32);

        // SIGTERM lets the service save its login cache. An error means the group is gone.
        if killpg(group, Signal::SIGTERM).is_ok() {
            let deadline = Instant::now() + STOP_TIMEOUT;
            while Instant::now() < deadline {
                let _ = child.try_wait(); // reap the launcher so the group can empty
                if killpg(group, None).is_err() {
                    break;
                }
                sleep(POLL);
            }
            let _ = killpg(group, Signal::SIGKILL);
        }
        let _ = child.wait();
    }
}

/// Advice for startup failures with a known fix.
fn hint(log_path: &Path) -> &'static str {
    let log = fs::read_to_string(log_path).unwrap_or_default();
    if log.contains("uid_map: Operation not permitted") {
        "\n\nAppArmor is blocking the wrapper. From the project folder, run this once:\n  \
         sed \"s|@APP_DIR@|$PWD/app|\" apparmor/rs-rip-wrapper | sudo tee /etc/apparmor.d/rs-rip-wrapper >/dev/null\n  \
         sudo apparmor_parser -r /etc/apparmor.d/rs-rip-wrapper"
    } else {
        ""
    }
}

/// A wrapper process that nothing looks after any more.
#[derive(Debug, PartialEq)]
pub struct Stray {
    pub pid: i32,
    pub warning: String,
}

struct Process {
    pid: i32,
    name: String,
    state: char,
    parent: i32,
    group: i32,
    command: String,
}

/// Find this user's abandoned wrappers. They are only reported, as they may not be ours.
pub fn find_strays() -> Vec<Stray> {
    let own_user = nix::unistd::getuid().as_raw();
    let Ok(entries) = fs::read_dir("/proc") else { return Vec::new() };
    let processes: Vec<Process> = entries
        .flatten()
        .filter(|entry| entry.metadata().is_ok_and(|m| m.uid() == own_user))
        .filter_map(|entry| {
            let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
            let command = fs::read(entry.path().join("cmdline")).unwrap_or_default();
            parse_process(&stat, &String::from_utf8_lossy(&command))
        })
        .collect();
    strays(&processes, std::process::id() as i32)
}

/// Read /proc/PID/stat, where the name is in brackets and may itself contain any character.
fn parse_process(stat: &str, command: &str) -> Option<Process> {
    let (pid, rest) = stat.split_once(" (")?;
    let (name, rest) = rest.rsplit_once(") ")?;
    let mut fields = rest.split_whitespace();
    Some(Process {
        pid: pid.parse().ok()?,
        name: name.to_string(),
        state: fields.next()?.chars().next()?,
        parent: fields.next()?.parse().ok()?,
        group: fields.next()?.parse().ok()?,
        command: command.split('\0').next().unwrap_or_default().to_string(),
    })
}

fn strays(processes: &[Process], own_pid: i32) -> Vec<Stray> {
    let find = |pid: i32| processes.iter().find(|p| p.pid == pid);
    // Linux cuts process names at 15 characters. The service itself has a vague name.
    let is_launcher = |p: &Process| p.name.starts_with("wrapper-lite");
    let is_wrapper = |p: &Process| {
        is_launcher(p)
            || p.command.ends_with("/system/bin/lite")
            || (p.name == "lite" && find(p.parent).is_some_and(is_launcher))
    };
    let is_own = |p: &Process| {
        p.parent == own_pid || find(p.parent).is_some_and(|parent| parent.parent == own_pid)
    };
    let mut found = Vec::new();
    for process in processes.iter().filter(|p| is_wrapper(p) && !is_own(p)) {
        let Process { pid, parent, group, .. } = process;
        // Processes whose parent is gone are handed to init, or to the user's systemd.
        let is_abandoned = *parent == 1 || find(*parent).is_some_and(|p| p.name == "systemd");
        let warning = if process.state == 'Z' {
            let name = find(*parent).map_or("unknown", |p| &p.name);
            format!(
                "Zombie wrapper: process {pid} has ended but its parent {parent} ({name}) never cleaned it up. \
                 It does no harm, and goes away when {parent} is closed"
            )
        } else if is_abandoned {
            // The launcher leads a group with the service in it.
            let target = if pid == group { format!("-- -{group}") } else { pid.to_string() };
            format!(
                "A wrapper from an earlier session is still running (process {pid}). \
                 If downloads misbehave, stop it with: kill {target}"
            )
        } else {
            continue;
        };
        found.push(Stray { pid: *pid, warning });
    }
    found
}

/// The country of the signed in account.
pub fn region() -> Option<String> {
    let agent: ureq::Agent =
        ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(5))).build().into();
    let mut response = agent.get(format!("http://127.0.0.1:{PORT}/status")).call().ok()?;
    let status: serde_json::Value = response.body_mut().read_json().ok()?;
    let region = status["data"]["regions"][0].as_str()?.to_lowercase();
    (region.len() == 2).then_some(region)
}

/// Linux keeps a port for a minute after the service closes a connection first, for example
/// an idle one. The service can't listen until then, and would stop right after starting.
fn is_port_held() -> bool {
    fs::read_to_string("/proc/net/tcp").is_ok_and(|table| has_held_port(&table))
}

fn has_held_port(table: &str) -> bool {
    const TIME_WAIT: &str = "06";
    let local = format!(":{PORT:04X}");
    table.lines().skip(1).any(|line| {
        let mut fields = line.split_whitespace().skip(1);
        fields.next().is_some_and(|address| address.ends_with(&local))
            && fields.nth(1) == Some(TIME_WAIT)
    })
}

fn is_listening() -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, PORT));
    TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_port() {
        let table = |local: &str, remote: &str, state: &str| {
            format!("  sl  local_address rem_address   st\n  27: 0100007F:{local} 0100007F:{remote} {state} 0:0\n")
        };
        assert!(has_held_port(&table("3034", "CE24", "06")));
        assert!(!has_held_port(&table("CE24", "3034", "06")), "our side closed first");
        assert!(!has_held_port(&table("3034", "0000", "0A")), "listening");
    }

    #[test]
    fn abandoned_wrappers() {
        let service = "/system/bin/lite\0--port\0";
        let processes: Vec<Process> = [
            ("50 (systemd) S 1 50 50 0", ""),
            ("60 (rs-rip-proto) S 50 60 60 0", ""),
            ("61 (wrapper-lite-ro) S 60 61 60 0", "./wrapper-lite-rootless"),
            ("62 (lite) S 61 61 60 0", service),
            ("70 (wrapper-lite-ro) S 50 70 60 0", "./wrapper-lite-rootless"),
            ("71 (lite) S 70 70 60 0", service),
            ("80 (od) d (x) S 1 80 80 0", ""),
            ("81 (wrapper-lite-ro) Z 80 81 80 0", ""),
            ("90 (lite) S 1 89 80 0", service),
            ("95 (lite) S 1 95 95 0", "/usr/bin/lite"),
            ("97 (zsh) S 1 97 97 0", ""),
            ("98 (wrapper-lite-ro) S 97 98 97 0", "./wrapper-lite-rootless"),
        ]
        .iter()
        .map(|(stat, command)| parse_process(stat, command).unwrap())
        .collect();
        let found = strays(&processes, 60);
        assert_eq!(found.iter().map(|s| s.pid).collect::<Vec<_>>(), [70, 81, 90]);
        assert!(found[0].warning.ends_with("kill -- -70"));
        assert!(found[1].warning.contains("parent 80 (od) d (x)"));
        assert!(found[2].warning.ends_with("kill 90"));
    }
}
