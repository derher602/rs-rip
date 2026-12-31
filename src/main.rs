mod apple_library;
mod args;
mod check;
mod config;
mod download;
mod explain;
mod formats;
mod history;
mod import;
mod library;
mod local;
mod m3u;
mod permissions;
mod playlist;
mod link;
mod login;
mod search;
mod settings;
mod tui;
mod wrapper;

use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

use clap::Parser;

use args::Args;
use config::Paths;
use wrapper::Wrapper;

fn run_amdl(
    paths: &Paths,
    args: &[OsString],
    interrupted: &AtomicBool,
) -> Result<ExitCode, String> {
    // Run from the app dir so amdl finds config.yaml and its relative save folders.
    let mut child = Command::new(&paths.amdl_bin)
        .current_dir(&paths.app_dir)
        .args(args)
        .spawn()
        .map_err(|e| {
            format!(
                "Failed to start amdl at {}: {e} (override with AMDL_PATH)",
                paths.amdl_bin.display()
            )
        })?;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("Lost track of amdl: {e}"))? {
            // No code means it was stopped by a signal.
            let code = status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1);
            return Ok(ExitCode::from(code));
        }
        if interrupted.load(Ordering::Relaxed) {
            let _ = child.kill();
        }
        sleep(Duration::from_millis(50));
    }
}

fn run_requests(args: &Args, paths: &Paths, interrupted: &AtomicBool) -> Result<ExitCode, String> {
    let runs = args.amdl_runs(&paths.storefront())?;

    println!("Starting wrapper...");
    let _wrapper = Wrapper::start(paths)?;

    let mut result = ExitCode::SUCCESS;
    let started = std::time::SystemTime::now();
    let _make_readable = MakeReadable { paths, started };
    for amdl_args in &runs {
        if interrupted.load(Ordering::Relaxed) {
            return Ok(ExitCode::from(130));
        }
        let code = run_amdl(paths, amdl_args, interrupted)?;
        if code != ExitCode::SUCCESS {
            result = code;
        }
    }
    Ok(result)
}

/// Lets others read what amdl saved, however the run ends.
struct MakeReadable<'a> {
    paths: &'a Paths,
    started: std::time::SystemTime,
}

impl Drop for MakeReadable<'_> {
    fn drop(&mut self) {
        for format in [download::Format::Lossless, download::Format::Atmos] {
            if let Some(folder) = self.paths.save_dir(format) {
                permissions::fix_since(&folder, self.started);
            }
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let args = Args::parse();
    let paths = Paths::load()?;
    login::recover(&paths)?;

    // We outlive Ctrl+C and a closed terminal just long enough to shut the wrapper down.
    let interrupted = Arc::new(AtomicBool::new(false));
    let flag = interrupted.clone();
    ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed))
        .map_err(|e| format!("Cannot handle Ctrl+C: {e}"))?;

    if args.local.has_request() {
        return local::run(&args.local, &paths, &interrupted);
    }
    if args.has_request() {
        return run_requests(&args, &paths, &interrupted);
    }
    if args.has_options() {
        return Err("These options need a search or a link. See --help.".to_string());
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("Give a search or a link when not running in a terminal. See --help.".to_string());
    }
    tui::run(paths, &interrupted)?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    run().unwrap_or_else(|message| {
        eprintln!("Error: {message}");
        ExitCode::FAILURE
    })
}
