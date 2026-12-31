//! Downloads from the command line: one job at a time, with Hiro's progress on the terminal.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use crate::args::Args;
use crate::config::Paths;
use crate::download::{self, Conversion, Event, Format, Job, JobState, Progress};
use crate::hiro;
use crate::settings::Settings;

/// How a job ended, and what became of the damaged files it was to replace.
pub struct Finished {
    pub state: JobState,
    pub new: Vec<PathBuf>,
    pub kept: Vec<PathBuf>,
}

/// A job for a link, or for songs picked from it.
pub fn job(title: String, url: String, picked: Vec<String>, format: Format) -> Job {
    Job {
        id: 0,
        title,
        url,
        picked,
        format,
        state: JobState::Waiting,
        progress: Progress::default(),
        attempt: 0,
        retry: None,
        replacing: Vec::new(),
    }
}

/// Run a job until it ends, or until `stop` is set.
pub fn download(paths: &Paths, job: &Job, extra: &[OsString], stop: &AtomicBool) -> Result<Finished, String> {
    let settings = Settings::load(&paths.settings()).unwrap_or_default();
    let conversion = Conversion { to: settings.convert, keep_original: settings.keep_original };
    let (sender, events) = mpsc::channel();
    let handle = download::start(paths, job, conversion, extra, move |event| {
        let _ = sender.send(event);
    })?;
    let mut finished = Finished { state: JobState::Cancelled, new: Vec::new(), kept: Vec::new() };
    let mut asked_to_stop = false;
    loop {
        if stop.load(Ordering::Relaxed) && !asked_to_stop {
            asked_to_stop = true;
            eprintln!("Stopping...");
            handle.cancel();
        }
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Output { line, .. }) => eprintln!("{line}"),
            Ok(Event::Replaced { new, kept }) => (finished.new, finished.kept) = (new, kept),
            Ok(Event::State(state)) => {
                finished.state = state;
                break;
            }
            Ok(Event::Progress(_) | Event::Throttled) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    handle.join();
    Ok(finished)
}

/// What a finished state says, for the terminal.
pub fn describe(state: &JobState) -> String {
    match state {
        JobState::Waiting | JobState::Running => "not finished".to_string(),
        JobState::Done(text) => format!("done, {text}"),
        JobState::Partial(text) => format!("partly done, {text}"),
        JobState::Unavailable(text) => text.clone(),
        JobState::Failed(text) => format!("failed: {text}"),
        JobState::Cancelled => "stopped".to_string(),
    }
}

/// Download the links given on the command line.
pub fn run(args: &Args, paths: &Paths, stop: &AtomicBool) -> Result<ExitCode, String> {
    if !hiro::is_signed_in(paths) {
        return Err("Hiro isn't signed in yet. Run rs-rip without arguments and sign in with Ctrl+S".to_string());
    }
    let links = args.links(&paths.storefront())?;
    let stereo = Settings::load(&paths.settings()).unwrap_or_default().stereo_format();
    let mut result = ExitCode::SUCCESS;
    for link in links {
        if stop.load(Ordering::Relaxed) {
            return Ok(ExitCode::from(130));
        }
        let format = match () {
            _ if args.atmos => Format::Atmos,
            _ if args.aac => Format::Aac,
            _ if link.kind == "music-video" => Format::Video,
            _ => stereo,
        };
        eprintln!("--- {} ({})", link.url, format.label());
        let finished = download(paths, &job(link.url.clone(), link.url.clone(), Vec::new(), format), &args.extra, stop)?;
        println!("{}: {}", link.url, describe(&finished.state));
        if !matches!(finished.state, JobState::Done(_)) {
            result = ExitCode::FAILURE;
        }
    }
    if stop.load(Ordering::Relaxed) {
        return Ok(ExitCode::from(130));
    }
    Ok(result)
}
