//! Runs Hiro for one job at a time and turns what it says into progress.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

use crate::config::Paths;
use crate::settings::Convert;
use crate::{convert, hiro, redownload, tags};

/// Separates an album's name from how many of its songs were picked.
pub const PICKED_MARK: &str = " · ";

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Format {
    Lossless,
    Atmos,
    Video,
    /// Apple's own AAC, in place of lossless.
    Aac,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Lossless => "Lossless",
            Format::Atmos => "Atmos",
            Format::Video => "Video",
            Format::Aac => "AAC",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: usize,
    pub title: String,
    pub url: String,
    /// Ids of the songs picked from an album, or their places in a playlist counting from 1, or
    /// empty for everything the link points at.
    pub picked: Vec<String>,
    pub format: Format,
    pub state: JobState,
    pub progress: Progress,
    /// How many times it was tried again after failing.
    pub attempt: u32,
    /// When a retry may start, and why the last try failed.
    pub retry: Option<(Instant, String)>,
    /// Damaged files that this downloads again. They are set aside while it runs, and deleted
    /// once their songs are saved again.
    pub replacing: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum JobState {
    Waiting,
    Running,
    Done(String),
    /// Some songs were saved, others were not.
    Partial(String),
    Unavailable(String),
    Failed(String),
    Cancelled,
}

/// How a job's songs are doing, in download order. The last one may still be running.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Progress {
    pub total: usize,
    pub songs: Vec<Song>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Song {
    pub name: String,
    pub quality: String,
    pub size: String,
    /// Set once Hiro moves on.
    pub result: Option<SongResult>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SongResult {
    Done,
    AlreadyExists,
    Unavailable,
    Failed(String),
}

impl Job {
    /// Whether running both at once could write the same files.
    pub fn conflicts_with(&self, other: &Job) -> bool {
        let album = |job: &Job| job.url.split('?').next().map(str::to_string);
        let title = |job: &Job| job.title.split(PICKED_MARK).next().map(str::to_string);
        // A song link doesn't say which album it will be saved in.
        let is_song = |job: &Job| job.url.contains("/song/");
        self.format == other.format
            && (album(self) == album(other)
                // Two editions of an album are saved in the same folder.
                || title(self) == title(other)
                || is_song(self)
                || is_song(other))
    }

    /// How many songs were asked for, or 0 if only Hiro can tell.
    fn expected(&self) -> usize {
        let is_one_song = self.url.contains("?i=") || self.url.contains("/song/");
        if is_one_song { 1 } else { self.picked.len() }
    }

    /// The links for Hiro: one per picked song, or just the one.
    pub fn links(&self) -> Vec<String> {
        if self.picked.is_empty() || self.selection().is_some() {
            return vec![self.url.clone()];
        }
        self.picked.iter().map(|song| format!("{}?i={song}", self.url)).collect()
    }

    /// Which songs of a playlist to get, as in "3,7,12". Their own links would save them with
    /// their albums rather than the playlist.
    fn selection(&self) -> Option<String> {
        (self.url.contains("/playlist/") && !self.picked.is_empty()).then(|| self.picked.join(","))
    }
}

impl JobState {
    pub fn is_running(&self) -> bool {
        *self == JobState::Running
    }

    /// Whether it went wrong in a way that deserves an explanation.
    pub fn is_problem(&self) -> bool {
        matches!(self, JobState::Failed(_) | JobState::Partial(_))
    }

    pub fn is_pending(&self) -> bool {
        matches!(self, JobState::Waiting | JobState::Running)
    }
}

impl Progress {
    /// The song being downloaded.
    pub fn current(&self) -> Option<&Song> {
        self.songs.last().filter(|song| song.result.is_none())
    }

    fn current_mut(&mut self) -> Option<&mut Song> {
        self.songs.last_mut().filter(|song| song.result.is_none())
    }

    pub fn finished(&self) -> usize {
        self.songs.iter().filter(|song| song.result.is_some()).count()
    }
}

/// What a running job reports back.
#[derive(Debug)]
pub enum Event {
    State(JobState),
    Progress(Progress),
    Output { line: String, is_problem: bool },
    /// Apple is refusing requests because there are too many.
    Throttled,
    /// What became of the damaged files it was to replace: the new files, and the damaged ones
    /// that are still there.
    Replaced { new: Vec<PathBuf>, kept: Vec<PathBuf> },
}

/// How long Hiro gets to tidy up after being asked to stop.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// A running job. Cancel it, then join it to wait for its cleanup.
pub struct Handle {
    group: Pid,
    cancelled: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Handle {
    /// Ask Hiro to stop, which lets it remove what it was writing, and make sure it does.
    pub fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::Relaxed) {
            return;
        }
        let _ = killpg(self.group, Signal::SIGINT);
        let (group, finished) = (self.group, self.finished.clone());
        thread::spawn(move || {
            let deadline = Instant::now() + STOP_GRACE;
            while Instant::now() < deadline && !finished.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50));
            }
            if !finished.load(Ordering::Relaxed) {
                let _ = killpg(group, Signal::SIGKILL);
            }
        });
    }

    pub fn join(self) {
        let _ = self.thread.join();
    }
}

/// What to turn lossless downloads into, and whether to keep the downloaded file too. Also
/// whether Atmos albums are named "Album (Atmos)".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Conversion {
    pub to: Convert,
    pub keep_original: bool,
    pub atmos_album: bool,
}

impl Conversion {
    pub fn from_settings(settings: &crate::settings::Settings) -> Self {
        Conversion { to: settings.convert, keep_original: settings.keep_original, atmos_album: settings.atmos_album }
    }
}

/// The arguments for `hiro run`, after the links.
pub fn run_args(paths: &Paths, job: &Job) -> Vec<String> {
    let mut args: Vec<String> = ["--json", "--song-concurrency", "1", "--no-lyrics-sidecar"].map(String::from).into();
    // The folders and names amdl used before, so that the library stays the same.
    for (option, value) in [
        ("--dir-template", "{album_artist}/{album}"),
        ("--name-template", "{track:02d}. {title}"),
        ("--playlist-dir-template", "{playlist}"),
        ("--playlist-name-template", "{playlist_index:02d}. {title}"),
    ] {
        args.extend([option.to_string(), value.to_string()]);
    }
    if let Some(dir) = paths.save_dir(job.format) {
        args.extend(["--output-dir".to_string(), dir.to_string_lossy().into_owned()]);
    }
    let quality = match job.format {
        Format::Lossless => Some("alac"),
        Format::Atmos => Some("atmos"),
        Format::Aac => Some("aac"),
        Format::Video => None,
    };
    if let Some(quality) = quality {
        args.extend(["--quality".to_string(), quality.to_string()]);
    }
    if let Some(tracks) = job.selection() {
        args.extend(["--tracks".to_string(), tracks]);
    }
    args
}

/// Start a job, passing `extra` on to Hiro. `send` receives its events; the last one is a
/// finished state.
pub fn start(
    paths: &Paths,
    job: &Job,
    conversion: Conversion,
    extra: &[OsString],
    send: impl Fn(Event) + Send + 'static,
) -> Result<Handle, String> {
    // Otherwise songs would go to the usual folders instead of the chosen ones.
    if let Some(problem) = paths.config_problem() {
        return Err(problem);
    }
    let start_error = |e: io::Error| hiro::start_error(paths, &e);
    let (progress, progress_writer) = io::pipe().map_err(start_error)?;
    let (result, result_writer) = io::pipe().map_err(start_error)?;
    let mut command = hiro::command(paths, &["run"]);
    command
        .args(run_args(paths, job))
        .args(extra)
        .arg("--")
        .args(job.links())
        .stdin(Stdio::null())
        .stdout(result_writer)
        .stderr(progress_writer)
        .process_group(0);
    let job_started = SystemTime::now();
    // Otherwise Hiro would refuse to write over them.
    redownload::set_aside(&job.replacing)?;
    let mut child = command.spawn().map_err(|e| {
        redownload::settle(&job.replacing, false);
        start_error(e)
    })?;
    drop(command); // closes our copies of the pipes, so reading ends when Hiro does

    let group = Pid::from_raw(child.id() as i32);
    let cancelled = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let (was_cancelled, now_finished) = (cancelled.clone(), finished.clone());
    let save_dir = paths.save_dir(job.format);
    let mut log = OpenOptions::new().create(true).append(true).open(paths.downloads_log()).ok();
    let number = job.id + 1;
    let header = format!("--- {} ({})", job.url, job.format.label());
    let format = job.format.label();
    let (replacing, picked) = (job.replacing.clone(), job.picked.clone());
    let mut tracker = Tracker { picked: job.expected(), title: job.title.clone(), ..Tracker::default() };
    let mark_atmos = job.format == Format::Atmos && conversion.atmos_album;
    let conversion = if job.format == Format::Lossless { Some(conversion) } else { None };

    let thread = thread::spawn(move || {
        let mut write_log = |line: &str| {
            if let Some(log) = &mut log {
                // One write per line, because other jobs share the file.
                let _ = log.write_all(format!("[{number}] {line}\n").as_bytes());
            }
        };
        write_log(&header);
        let reader = thread::spawn(move || {
            let mut text = String::new();
            let _ = BufReader::new(result).read_to_string(&mut text);
            text
        });

        for_each_line(progress, |line| {
            let line = hiro::log_text(&line).to_string();
            let is_problem = tracker.feed(&line);
            if is_throttling(&line) {
                send(Event::Throttled);
            }
            write_log(&line);
            send(Event::Output { line, is_problem });
            send(Event::Progress(tracker.progress.clone()));
        });
        let status = child.wait();
        now_finished.store(true, Ordering::Relaxed);
        let summary = reader.join().unwrap_or_default();

        // Hiro saves through private files, which only we could read.
        if let Some(dir) = &save_dir {
            for path in crate::permissions::fix_since(dir, job_started) {
                write_log(&format!("made readable for other users: {}", path.display()));
            }
        }
        let stopped = was_cancelled.load(Ordering::Relaxed);
        if stopped {
            remove_unfinished(&tracker.folders, job_started);
        }
        tracker.read_summary(&summary);
        let mut state = if stopped {
            JobState::Cancelled
        } else {
            match tracker.outcome(status.map(|s| s.to_string()).unwrap_or_default()) {
                JobState::Unavailable(_) => JobState::Unavailable(format!("not available in {format}")),
                state => state,
            }
        };
        // Which damaged file each new one replaces, by the song's id.
        let replaces = replaced_files(&tracker, &picked, &replacing);
        if let Some(conversion) = conversion.filter(|_| !stopped) {
            let problems = convert_files(&mut tracker, &replaces, conversion, &was_cancelled, &mut write_log);
            if let Some(problem) = problems.first() {
                state = match state {
                    JobState::Done(text) | JobState::Partial(text) => JobState::Partial(format!("{text}, {problem}")),
                    other => other,
                };
            }
        }
        // Finished songs are kept when stopped too, so they are marked either way.
        if mark_atmos {
            for (_, path) in tracker.written.iter().filter(|(_, path)| path.is_file()) {
                match tags::mark_atmos(path) {
                    Ok(true) => write_log(&format!("album marked (Atmos): {}", path.display())),
                    Ok(false) => {}
                    Err(e) => write_log(&format!("[ERROR] album not marked (Atmos): {}: {e}", path.display())),
                }
            }
        }
        // Only now are new files where they belong.
        if !replacing.is_empty() {
            if !stopped {
                take_old_names(&tracker, &replaces, &mut write_log);
            }
            let (new, kept) = redownload::settle(&replacing, !stopped);
            for path in &new {
                write_log(&format!("replaced damaged file: {}", path.display()));
            }
            for path in &kept {
                write_log(&format!("not replaced, the damaged file is still there: {}", path.display()));
            }
            send(Event::Replaced { new, kept });
        }
        tracker.finish(stopped);
        send(Event::Progress(tracker.progress));
        send(Event::State(state));
    });

    Ok(Handle { group, cancelled, finished, thread })
}

/// The damaged file each saved song replaces, by the song's place in the job. Songs are told
/// apart by their Apple id, as Apple may have renamed one since.
fn replaced_files(tracker: &Tracker, picked: &[String], replacing: &[PathBuf]) -> HashMap<usize, PathBuf> {
    let mut replaces = HashMap::new();
    for (index, _) in &tracker.written {
        let id = tracker.ids.get(*index);
        let place = picked.iter().position(|song| Some(song) == id);
        if let Some(old) = place.and_then(|place| replacing.get(place)) {
            replaces.insert(*index, old.clone());
        }
    }
    // One song can only be the one damaged file.
    if replaces.is_empty() && tracker.written.len() == 1 && replacing.len() == 1 {
        replaces.insert(tracker.written[0].0, replacing[0].clone());
    }
    replaces
}

/// Convert what was saved. A song whose converted file is already there was had before: the new
/// download goes, unless originals are kept. Returns what went wrong.
fn convert_files(
    tracker: &mut Tracker,
    replaces: &HashMap<usize, PathBuf>,
    conversion: Conversion,
    stop: &AtomicBool,
    write_log: &mut impl FnMut(&str),
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut written = Vec::new();
    for (index, path) in std::mem::take(&mut tracker.written) {
        let to = conversion_for(replaces.get(&index).map(PathBuf::as_path), conversion.to);
        let Some(extension) = to.extension() else {
            written.push((index, path));
            continue;
        };
        let song = tracker.progress.songs.get_mut(index);
        let target = path.with_extension(extension);
        if fs::symlink_metadata(&target).is_ok() {
            if !conversion.keep_original {
                let _ = fs::remove_file(&path);
            }
            write_log(&format!("already there as {}: {}", to.label(), target.display()));
            if let Some(song) = song {
                song.result = Some(SongResult::AlreadyExists);
            }
            continue;
        }
        match convert::convert(&path, to, conversion.keep_original, stop) {
            Ok(converted) => {
                write_log(&format!("converted to {}: {}", to.label(), converted.display()));
                written.push((index, converted));
            }
            Err(problem) => {
                write_log(&format!("[ERROR] {problem}"));
                if let Some(song) = song {
                    song.result = Some(SongResult::Failed(problem.clone()));
                }
                problems.push(format!("not converted: {problem}"));
                written.push((index, path));
            }
        }
    }
    tracker.written = written;
    problems
}

/// A damaged file is replaced in the format it was in, whatever the setting says now.
fn conversion_for(replaces: Option<&Path>, setting: Convert) -> Convert {
    let extension = replaces.and_then(|old| old.extension()).and_then(|e| e.to_str());
    match extension {
        Some(extension) => Convert::from_extension(extension),
        None => setting,
    }
}

/// Give new files the names of the damaged ones they replace, where Apple's name for the song
/// changed since, so that the library keeps its names and the damaged file can go.
fn take_old_names(tracker: &Tracker, replaces: &HashMap<usize, PathBuf>, write_log: &mut impl FnMut(&str)) {
    for (index, path) in &tracker.written {
        let Some(old) = replaces.get(index) else { continue };
        let same_format = path.extension() == old.extension();
        if path == old || !same_format || fs::symlink_metadata(old).is_ok() || !path.is_file() {
            continue;
        }
        match fs::rename(path, old) {
            Ok(()) => write_log(&format!("saved under the old name: {} -> {}", path.display(), old.display())),
            Err(e) => write_log(&format!("[ERROR] cannot give {} its old name: {e}", path.display())),
        }
    }
}

/// Split on both line ends, as progress bars redraw themselves with `\r`.
pub fn for_each_line(output: impl Read, mut handle: impl FnMut(String)) {
    let mut line = Vec::new();
    let mut finish = |line: &mut Vec<u8>| {
        let text = strip_controls(&String::from_utf8_lossy(line));
        line.clear();
        let text = text.trim();
        if !text.is_empty() {
            handle(text.to_string());
        }
    };
    for byte in BufReader::new(output).bytes() {
        match byte {
            Ok(b'\r' | b'\n') => finish(&mut line),
            Ok(byte) => line.push(byte),
            Err(_) => break,
        }
    }
    finish(&mut line);
}

/// Remove colour codes and other control characters.
pub fn strip_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.next_if_eq(&'[').is_some() {
            // An escape sequence ends at its first letter.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if c == '\t' {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Hiro removes what it was writing when asked to stop, but not when it is killed. Other jobs
/// may be writing elsewhere, so only this job's folders are looked at.
fn remove_unfinished(folders: &HashSet<PathBuf>, since: SystemTime) {
    for folder in folders {
        let Ok(entries) = fs::read_dir(folder) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_new = entry.metadata().and_then(|m| m.modified()).is_ok_and(|modified| modified >= since);
            if hiro::is_unfinished(&path) && is_new {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn is_throttling(line: &str) -> bool {
    ["Too Many Requests", "HTTP 429", "status 429", "429 Too Many", "503 Service Unavailable"]
        .iter()
        .any(|t| line.contains(t))
}

/// What a failed song's error says about it.
fn song_result(error: &str) -> SongResult {
    if error.contains("already exists") {
        SongResult::AlreadyExists
    } else if error.contains("no variant matches") {
        SongResult::Unavailable
    } else {
        SongResult::Failed(hiro::tidy(error))
    }
}

/// The value of `key=` in a log line, as in "id=123". Hiro quotes titles the way Python does.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let label = format!("{key}=");
    let start = line
        .match_indices(&label)
        .find(|(at, _)| matches!(line[..*at].chars().last(), Some(' ' | '(')))
        .map(|(at, _)| at + label.len())?;
    let rest = &line[start..];
    if let Some(quote) = rest.chars().next().filter(|c| *c == '\'' || *c == '"') {
        let inner = &rest[1..];
        let mut escaped = false;
        for (at, c) in inner.char_indices() {
            match c {
                '\\' if !escaped => escaped = true,
                c if c == quote && !escaped => return Some(&inner[..at]),
                _ => escaped = false,
            }
        }
        return Some(inner);
    }
    Some(rest.split([' ', ')', ',']).next().unwrap_or(rest))
}

fn python_text(text: &str) -> String {
    text.replace("\\'", "'").replace("\\\"", "\"").replace("\\\\", "\\")
}

/// "audio-alac-stereo-96000-24" as "24-bit / 96000 Hz", or "atmos ... 768 kbps" as "Atmos 768 kbps".
fn quality(line: &str) -> Option<String> {
    let rest = line.strip_prefix("master: selected ")?;
    let (kind, details) = rest.split_once(" (")?;
    let (stream, speed) = details.trim_end_matches(')').rsplit_once(", ")?;
    let numbers: Vec<u32> = stream.split('-').filter_map(|part| part.parse().ok()).collect();
    if (kind == "alac" || kind == "hi-res")
        && let [.., rate, bits] = numbers[..]
        && rate > 1000
    {
        return Some(format!("{bits}-bit / {rate} Hz"));
    }
    let kind = match kind {
        "atmos" => "Atmos".to_string(),
        "aac" => "AAC".to_string(),
        other => other.to_uppercase(),
    };
    Some(format!("{kind} {speed}"))
}

#[derive(Default)]
struct Tracker {
    progress: Progress,
    /// How many songs were asked for, or 0 for everything.
    picked: usize,
    /// The job's title, for a single song that Hiro doesn't name.
    title: String,
    /// Apple's id of each song in `progress`.
    ids: Vec<String>,
    /// Files saved, by their song's place in `progress`.
    written: Vec<(usize, PathBuf)>,
    /// Where this job saves.
    folders: HashSet<PathBuf>,
    last_problem: Option<String>,
    /// What Hiro printed on stdout at the end, if it did.
    summary: Option<serde_json::Value>,
}

impl Tracker {
    fn song(&mut self, id: &str) -> Option<&mut Song> {
        let index = self.ids.iter().position(|known| known == id)?;
        self.progress.songs.get_mut(index)
    }

    fn add_song(&mut self, id: &str, name: String) {
        if self.ids.iter().any(|known| known == id) {
            return;
        }
        self.ids.push(id.to_string());
        self.progress.songs.push(Song { name, ..Song::default() });
    }

    /// Returns whether the line is a problem worth showing.
    fn feed(&mut self, line: &str) -> bool {
        // A song that failed, as in "[ERROR] track 2/12 failed (id=1440340312): reason".
        let line = line.strip_prefix("[ERROR] ").filter(|rest| rest.starts_with("track ")).unwrap_or(line);
        if let Some(rest) = line.strip_prefix("link: ") {
            // One song: nothing else names it.
            if !rest.ends_with("(collection)")
                && let Some(id) = field(line, "id")
            {
                self.progress.total = 1;
                let title = self.title.split(PICKED_MARK).next().unwrap_or_default().to_string();
                self.add_song(id, title);
            }
        } else if line.starts_with("catalog: ") {
            // As in "-> 3/12 tracks via ...".
            let counts = line.rsplit_once(" -> ").and_then(|(_, rest)| rest.split_once(' ')).map(|(counts, _)| counts);
            if let Some((chosen, _)) = counts.and_then(|c| c.split_once('/'))
                && let Ok(chosen) = chosen.parse::<usize>()
            {
                self.progress.total += chosen;
            }
        } else if let Some(rest) = line.strip_prefix("track ") {
            let Some((counts, details)) = rest.split_once([':', ' ']) else { return false };
            let total = counts.split_once('/').and_then(|(_, total)| total.parse::<usize>().ok());
            if let Some(id) = field(line, "id") {
                if details.starts_with("failed") {
                    let error = line.split_once("): ").map_or(line, |(_, error)| error).to_string();
                    let result = song_result(&error);
                    let failed = matches!(result, SongResult::Failed(_));
                    match self.song(id) {
                        Some(song) => song.result = Some(result),
                        None => {
                            self.add_song(id, id.to_string());
                            if let Some(song) = self.progress.songs.last_mut() {
                                song.result = Some(result);
                            }
                        }
                    }
                    if failed {
                        self.last_problem = Some(hiro::tidy(&error));
                    }
                    return failed;
                }
                let name = field(line, "title").map_or_else(|| id.to_string(), python_text);
                self.add_song(id, name);
                // Picked album songs come as links of their own, one song each.
                if self.progress.total < self.progress.songs.len() {
                    self.progress.total = total.unwrap_or(0).max(self.progress.songs.len());
                }
            }
        } else if let Some(quality) = quality(line) {
            if let Some(song) = self.progress.current_mut() {
                song.quality = quality;
            }
        } else if let Some(rest) = line.strip_prefix("done: wrote ") {
            // As in "done: wrote /music/A/B/01. C.m4a (9.1 MB, 9534122 bytes)".
            let (path, size) = rest.rsplit_once(" (").unwrap_or((rest, ""));
            let path = PathBuf::from(path);
            if let Some(folder) = path.parent() {
                self.folders.insert(folder.to_path_buf());
            }
            let index = self.progress.songs.iter().position(|song| song.result.is_none());
            if let Some(index) = index {
                let song = &mut self.progress.songs[index];
                song.size = size.split(',').next().unwrap_or_default().to_string();
                song.result = Some(SongResult::Done);
                self.written.push((index, path));
            }
        } else if let Some(problem) = line.strip_prefix("[ERROR] ") {
            // A song that isn't there in this format, or was saved before, is not a problem.
            let result = song_result(problem);
            if !matches!(result, SongResult::Failed(_)) {
                if let Some(song) = self.progress.songs.iter_mut().find(|song| song.result.is_none()) {
                    song.result = Some(result);
                }
                return false;
            }
            self.last_problem = Some(hiro::tidy(problem));
            return true;
        }
        false
    }

    /// Read the result Hiro printed at the end.
    fn read_summary(&mut self, text: &str) {
        let Ok(summary) = serde_json::from_str::<serde_json::Value>(text.trim()) else { return };
        if let Some(error) = hiro::error(text) {
            self.last_problem = Some(error);
        }
        for failed in summary.get("failed").and_then(|f| f.as_array()).into_iter().flatten() {
            let id = failed.get("adam_id").and_then(|i| i.as_str()).unwrap_or_default().to_string();
            let error = failed.get("error").and_then(|e| e.as_str()).unwrap_or_default();
            let title = failed.get("title").and_then(|t| t.as_str()).unwrap_or(&id).to_string();
            self.add_song(&id, title);
            let result = song_result(error);
            if let SongResult::Failed(problem) = &result {
                self.last_problem.get_or_insert_with(|| problem.clone());
            }
            if let Some(song) = self.song(&id).filter(|song| song.result.is_none()) {
                song.result = Some(result);
            }
        }
        self.summary = Some(summary);
    }

    /// Songs that never got anywhere count as failed.
    fn finish(&mut self, stopped: bool) {
        let reason = if stopped { "stopped before it was finished" } else { "Hiro said nothing about it" };
        for song in &mut self.progress.songs {
            song.result.get_or_insert_with(|| SongResult::Failed(reason.to_string()));
        }
    }

    fn outcome(&self, exit_status: String) -> JobState {
        let problem = || self.last_problem.clone();
        let Some(summary) = &self.summary else {
            return JobState::Failed(problem().unwrap_or(format!("Hiro stopped early ({exit_status})")));
        };
        if summary.get("ok").and_then(|ok| ok.as_bool()) == Some(false) {
            let error = summary.pointer("/error/message").and_then(|m| m.as_str()).unwrap_or_default();
            return match song_result(error) {
                SongResult::AlreadyExists => JobState::Done("1/1 track, already downloaded".to_string()),
                SongResult::Unavailable => JobState::Unavailable("not available in this format".to_string()),
                _ => JobState::Failed(problem().unwrap_or_else(|| "nothing was downloaded".to_string())),
            };
        }
        if summary.get("mode").and_then(|m| m.as_str()) != Some("batch") {
            return JobState::Done("1/1 track".to_string());
        }
        let count = |key: &str| summary.get(key).and_then(|n| n.as_u64()).unwrap_or(0) as usize;
        let (succeeded, total) = (count("succeeded_count"), count("total").max(self.picked));
        let results: Vec<SongResult> = summary
            .get("failed")
            .and_then(|f| f.as_array())
            .into_iter()
            .flatten()
            .map(|failed| song_result(failed.get("error").and_then(|e| e.as_str()).unwrap_or_default()))
            .collect();
        let existing = results.iter().filter(|r| **r == SongResult::AlreadyExists).count();
        let unavailable = results.iter().filter(|r| **r == SongResult::Unavailable).count();
        let errors = results.len() - existing - unavailable;
        let done = succeeded + existing;
        if total == 0 {
            return JobState::Failed(problem().unwrap_or_else(|| "nothing was found".to_string()));
        }
        if errors > 0 {
            let reason = problem().unwrap_or_else(|| "see the logs".to_string());
            let text = format!("{done}/{total} tracks: {reason}");
            return if done > 0 { JobState::Partial(text) } else { JobState::Failed(text) };
        }
        if done == 0 {
            return JobState::Unavailable("not available in this format".to_string());
        }
        let plural = if total == 1 { "" } else { "s" };
        let text = format!("{done}/{total} track{plural}");
        if unavailable > 0 {
            return JobState::Partial(format!("{text}, {unavailable} not available"));
        }
        if done < total {
            return JobState::Partial(format!("{text}, {} not found", total - done));
        }
        JobState::Done(if existing >= total { format!("{text}, already downloaded") } else { text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &str, summary: &str) -> Tracker {
        let mut tracker = Tracker::default();
        for_each_line(lines.as_bytes(), |line| {
            tracker.feed(hiro::log_text(&line));
        });
        tracker.read_summary(summary);
        tracker
    }

    const ALBUM: &str = "\
        [hiro] link: kind=album id=11 quality=alac source=subplayback (collection)\n\
        [hiro] catalog: album 11 (Album) -> 2/2 tracks via amp\n\
        [hiro] track 1/2: id=33 title='Don\\'t Go'\n\
        [hiro] master: selected alac (audio-alac-stereo-96000-24, 2345 kbps)\n\
        [hiro] done: wrote /m/Artist/Album/01. Don't Go.m4a (61.2 MB, 64175300 bytes)\n\
        [hiro] track 2/2: id=44 title=\"It's\"\n\
        [ERROR] track 2/2 failed (id=44): [media] output file already exists; refusing to overwrite (remove it)\n\
        [hiro] batch done: 1/2 succeeded, 1 failed (dir=/m)\n";

    #[test]
    fn real_download() {
        let summary = r#"{"mode": "batch", "total": 2, "succeeded_count": 1, "failed_count": 1, "succeeded": [],
            "failed": [{"adam_id": "44", "title": "It's", "error": "[media] output file already exists; refusing to overwrite"}]}"#;
        let tracker = run(ALBUM, summary);
        let songs = &tracker.progress.songs;
        assert_eq!(tracker.progress.total, 2);
        assert_eq!(songs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Don't Go", "It's"]);
        assert_eq!(songs[0].quality, "24-bit / 96000 Hz");
        assert_eq!(songs[0].size, "61.2 MB");
        assert_eq!(songs[0].result, Some(SongResult::Done));
        assert_eq!(songs[1].result, Some(SongResult::AlreadyExists));
        assert_eq!(tracker.last_problem, None, "not a problem");
        assert_eq!(tracker.written, [(0, PathBuf::from("/m/Artist/Album/01. Don't Go.m4a"))]);
        assert!(tracker.folders.contains(Path::new("/m/Artist/Album")));
        assert_eq!(tracker.outcome(String::new()), JobState::Done("2/2 tracks".into()));
    }

    #[test]
    fn results_of_a_batch() {
        let outcome = |failed: &str, succeeded: u32, total: u32| {
            let summary = format!(r#"{{"mode": "batch", "total": {total}, "succeeded_count": {succeeded}, "failed": [{failed}]}}"#);
            run("", &summary).outcome(String::new())
        };
        let exists = r#"{"adam_id": "1", "error": "output file already exists; refusing to overwrite"}"#;
        let no_atmos = r#"{"adam_id": "2", "error": "[playlist] no variant matches the requested quality"}"#;
        let broken = r#"{"adam_id": "3", "error": "[fps] key retrieval failed"}"#;
        assert_eq!(outcome(exists, 0, 1), JobState::Done("1/1 track, already downloaded".into()));
        assert_eq!(outcome(no_atmos, 0, 1), JobState::Unavailable("not available in this format".into()));
        assert_eq!(outcome(no_atmos, 1, 2), JobState::Partial("1/2 tracks, 1 not available".into()));
        assert_eq!(outcome(broken, 1, 2), JobState::Partial("1/2 tracks: key retrieval failed".into()));
        assert_eq!(outcome(broken, 0, 1), JobState::Failed("0/1 tracks: key retrieval failed".into()));
        assert!(matches!(outcome("", 0, 0), JobState::Failed(_)));
    }

    #[test]
    fn one_song() {
        let mut tracker = Tracker { title: "Song".into(), ..Tracker::default() };
        tracker.feed("link: kind=song id=33 quality=alac source=subplayback");
        tracker.feed("master: selected alac (audio-alac-stereo-44100-16, 1000 kbps)");
        assert_eq!(tracker.progress.current().map(|s| s.name.as_str()), Some("Song"));
        tracker.feed("done: wrote /m/A/B/09. Song.m4a (30 MB, 31457280 bytes)");
        tracker.read_summary(r#"{"output": "/m/A/B/09. Song.m4a", "bytes": 31457280}"#);
        assert_eq!((tracker.progress.total, tracker.progress.finished()), (1, 1));
        assert_eq!(tracker.progress.songs[0].quality, "16-bit / 44100 Hz");
        assert_eq!(tracker.outcome(String::new()), JobState::Done("1/1 track".into()));

        let mut missing = Tracker { title: "Song".into(), ..Tracker::default() };
        missing.feed("link: kind=song id=33 quality=atmos source=subplayback");
        let is_problem = missing.feed("[ERROR] [playlist] no variant matches the requested quality (quality=atmos)");
        assert!(!is_problem, "not an error, just not there in Atmos");
        assert_eq!((missing.last_problem.as_ref(), missing.progress.songs[0].result.as_ref()), (None, Some(&SongResult::Unavailable)));
        assert!(missing.feed("[ERROR] [net] connection reset"), "real problems still are");
        missing.last_problem = None;
        missing.read_summary(r#"{"ok": false, "error": {"message": "[playlist] no variant matches the requested quality"}}"#);
        assert!(matches!(missing.outcome(String::new()), JobState::Unavailable(_)));
    }

    #[test]
    fn reasons_leave_out_song_ids() {
        let tracker = run("[ERROR] track 1/1 failed (id=1440340312): [net] connection reset\n", "");
        assert_eq!(tracker.last_problem.as_deref(), Some("connection reset"));
        assert!(matches!(&tracker.progress.songs[0].result, Some(SongResult::Failed(e)) if e == "connection reset"));
    }

    #[test]
    fn dying_early_is_a_failure() {
        let mut tracker = run("[hiro] track 1/1: id=5 title='Song'\n", "");
        assert!(matches!(tracker.outcome("signal: 9".into()), JobState::Failed(_)));
        tracker.finish(true);
        assert!(matches!(&tracker.progress.songs[0].result, Some(SongResult::Failed(e)) if e.contains("stopped")));
    }

    #[test]
    fn picked_album_songs() {
        let lines = "[hiro] track 1/2: id=33 title='One' -> /m/A/B/03. One.m4a\n\
             [hiro] done: wrote /m/A/B/03. One.m4a (1 MB, 1 bytes)\n\
             [hiro] track 2/2: id=44 title='Two' -> /m/A/B/07. Two.m4a\n";
        let mut tracker = Tracker { picked: 2, ..Tracker::default() };
        for_each_line(lines.as_bytes(), |line| {
            tracker.feed(hiro::log_text(&line));
        });
        assert_eq!((tracker.progress.total, tracker.progress.finished()), (2, 1));
        assert_eq!(tracker.progress.current().map(|s| s.name.as_str()), Some("Two"));
    }

    #[test]
    fn colour_codes_are_removed() {
        assert_eq!(strip_controls("\x1b[1;31mred\x1b[0m\tplain"), "red plain");
    }

    #[test]
    fn only_unfinished_files_of_the_job_are_removed() {
        let dir = std::env::temp_dir().join(format!("rs-rip-test-{}", std::process::id()));
        let (mine, other) = (dir.join("A/Album"), dir.join("A/Other"));
        fs::create_dir_all(&mine).unwrap();
        fs::create_dir_all(&other).unwrap();
        let files = [mine.join(".hiro-ab12.part"), mine.join("01. Song.m4a"), other.join(".hiro-cd34.part")];
        for file in &files {
            fs::write(file, "x").unwrap();
        }
        let folders = HashSet::from([mine.clone()]);
        let remove = |since| {
            remove_unfinished(&folders, since);
            files.each_ref().map(|f| f.exists())
        };
        let older = remove(SystemTime::now() + Duration::from_secs(60));
        let newer = remove(SystemTime::now() - Duration::from_secs(60));
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(older, [true, true, true]);
        assert_eq!(newer, [false, true, true]);
    }

    #[test]
    fn converting_in_the_damaged_files_format() {
        assert_eq!(conversion_for(None, Convert::Mp3), Convert::Mp3);
        assert_eq!(conversion_for(Some(Path::new("/m/A/B/01. Song.flac")), Convert::Mp3), Convert::Flac);
        assert_eq!(conversion_for(Some(Path::new("/m/A/B/01. Song.m4a")), Convert::Mp3), Convert::Off);
    }

    #[test]
    fn new_files_replace_damaged_ones_by_song() {
        let dir = std::env::temp_dir().join(format!("rs-rip-renamed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Apple renamed the second song since; the first is in a format of its own.
        let old = [dir.join("01. One.flac"), dir.join("02. Two.m4a")];
        let new = [dir.join("01. One.m4a"), dir.join("02. Two (Remastered).m4a")];
        for path in &new {
            fs::write(path, "new").unwrap();
        }
        let mut tracker = Tracker::default();
        tracker.add_song("11", "One".into());
        tracker.add_song("22", "Two (Remastered)".into());
        tracker.written = vec![(1, new[1].clone()), (0, new[0].clone())];
        let picked = ["11".to_string(), "22".to_string()];
        let replaces = replaced_files(&tracker, &picked, &old);
        take_old_names(&tracker, &replaces, &mut |_| {});
        let names: Vec<bool> = [&old[1], &new[1], &new[0]].iter().map(|p| p.exists()).collect();
        let one = replaced_files(&Tracker { written: vec![(0, new[0].clone())], ..Tracker::default() }, &[], &old[..1]);
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(replaces.get(&0), Some(&old[0]));
        assert_eq!(replaces.get(&1), Some(&old[1]));
        assert_eq!(names, [true, false, true], "only a song in the same format takes the old name");
        assert_eq!(one.get(&0), Some(&old[0]), "a single song needs no id");
    }

    #[test]
    fn songs_converted_before_are_not_failures() {
        let dir = std::env::temp_dir().join(format!("rs-rip-had-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (song, had) = (dir.join("01. One.m4a"), dir.join("01. One.flac"));
        fs::write(&song, "again").unwrap();
        fs::write(&had, "before").unwrap();
        let mut tracker = Tracker::default();
        tracker.add_song("11", "One".into());
        tracker.written = vec![(0, song.clone())];
        let conversion = Conversion { to: Convert::Flac, keep_original: false, atmos_album: true };
        let problems = convert_files(&mut tracker, &HashMap::new(), conversion, &AtomicBool::new(false), &mut |_| {});
        let left = (song.exists(), fs::read_to_string(&had).unwrap());
        fs::remove_dir_all(&dir).unwrap();

        assert!(problems.is_empty());
        assert_eq!(tracker.progress.songs[0].result, Some(SongResult::AlreadyExists));
        assert_eq!(left, (false, "before".to_string()), "the new copy goes, the converted one stays");
        assert!(tracker.written.is_empty(), "not a new file");
    }

    fn job(title: &str, path: &str, format: Format) -> Job {
        Job {
            id: 0,
            title: title.into(),
            url: format!("https://music.apple.com/us/{path}"),
            picked: vec![],
            format,
            state: JobState::Waiting,
            progress: Progress::default(),
            attempt: 0,
            retry: None,
            replacing: Vec::new(),
        }
    }

    #[test]
    fn links_for_picked_songs() {
        let mut job = job("Album", "album/11", Format::Lossless);
        assert_eq!(job.links(), ["https://music.apple.com/us/album/11"]);
        job.picked = vec!["33".into(), "44".into()];
        assert_eq!(job.links()[1], "https://music.apple.com/us/album/11?i=44");
        assert_eq!((job.expected(), job.selection()), (2, None));

        let mut playlist = self::job("Mix", "playlist/pl.abc", Format::Lossless);
        assert_eq!(playlist.selection(), None, "the whole playlist");
        playlist.picked = vec!["3".into(), "12".into()];
        assert_eq!(playlist.links(), ["https://music.apple.com/us/playlist/pl.abc"]);
        assert_eq!((playlist.selection().as_deref(), playlist.expected()), (Some("3,12"), 2));
    }

    #[test]
    fn hiro_is_asked_for_amdls_layout() {
        let paths = Paths { app_dir: PathBuf::from("/nonexistent-app"), hiro_bin: PathBuf::from("hiro") };
        let mut playlist = job("Mix", "playlist/pl.abc", Format::Atmos);
        playlist.picked = vec!["3".into()];
        let args = run_args(&paths, &playlist).join(" ");
        assert!(args.contains("--name-template {track:02d}. {title}"), "{args}");
        assert!(args.contains("--quality atmos") && args.contains("--tracks 3"), "{args}");
        assert!(!run_args(&paths, &job("Video", "music-video/1", Format::Video)).contains(&"--quality".to_string()));
    }

    #[test]
    fn jobs_that_share_files() {
        let album = job("Album", "album/11", Format::Lossless);
        assert!(!album.conflicts_with(&job("Album", "album/11", Format::Atmos)));
        assert!(!album.conflicts_with(&job("Other", "album/22", Format::Lossless)));
        assert!(album.conflicts_with(&job("Song", "album/11?i=33", Format::Lossless)));
        assert!(album.conflicts_with(&job("Album", "album/22", Format::Lossless)));
        assert!(album.conflicts_with(&job("Album · 2 songs", "album/22", Format::Lossless)));
        assert!(album.conflicts_with(&job("Song", "song/33", Format::Lossless)));
    }

    #[test]
    fn throttling() {
        assert!(is_throttling("[ERROR] track 1/2 failed (id=1): HTTP 429 Too Many Requests"));
        assert!(!is_throttling("429. Song"));
    }
}
