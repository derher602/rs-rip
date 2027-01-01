mod apple_library;
mod args;
mod check;
mod cli;
mod config;
mod convert;
mod download;
mod explain;
mod formats;
mod hiro;
mod history;
mod import;
mod library;
mod local;
mod m3u;
mod permissions;
mod playlist;
mod redownload;
mod link;
mod login;
mod search;
mod settings;
mod tags;
mod tui;

use std::io::{self, IsTerminal};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;

use args::Args;
use config::Paths;

fn run() -> Result<ExitCode, String> {
    let args = Args::parse();
    let paths = Paths::load()?;

    // We outlive Ctrl+C and a closed terminal just long enough to stop Hiro.
    let interrupted = Arc::new(AtomicBool::new(false));
    let flag = interrupted.clone();
    ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed))
        .map_err(|e| format!("Cannot handle Ctrl+C: {e}"))?;

    if let Some(place) = &args.local.redownload_damaged {
        return redownload::run(place.as_deref(), &paths, &interrupted);
    }
    if args.local.has_request() {
        return local::run(&args.local, &paths, &interrupted);
    }
    let search = args.search();
    if args.has_request() && search.is_none() {
        return cli::run(&args, &paths, &interrupted);
    }
    if args.has_options() {
        return Err("These options need a search or a link. See --help.".to_string());
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("Give a search or a link when not running in a terminal. See --help.".to_string());
    }
    tui::run(paths, &interrupted, search)?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    run().unwrap_or_else(|message| {
        eprintln!("Error: {message}");
        ExitCode::FAILURE
    })
}
