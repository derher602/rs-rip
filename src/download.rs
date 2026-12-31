//! Runs amdl for one job at a time and turns its output into progress.

use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

use crate::config::Paths;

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
    pub speed: String,
    pub percent: Option<u8>,
    /// Set once amdl moves on.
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

    /// How many songs were asked for, or 0 if only amdl can tell.
    fn expected(&self) -> usize {
        let is_one_song = self.url.contains("?i=") || self.url.contains("/song/");
        if is_one_song { 1 } else { self.picked.len() }
    }

    /// The links for amdl: one per picked song, or just the one.
    fn links(&self) -> Vec<String> {
        if self.picked.is_empty() || self.selection().is_some() {
            return vec![self.url.clone()];
        }
        self.picked.iter().map(|song| format!("{}?i={song}", self.url)).collect()
    }

    /// What to answer amdl's selective mode with, as in "3,7,12", for songs picked from a
    /// playlist. Their links would save them with their albums rather than the playlist.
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
}

/// A running job. Cancel it, then join it to wait for its cleanup.
pub struct Handle {
    group: Pid,
    cancelled: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Handle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let _ = killpg(self.group, Signal::SIGKILL);
    }

    pub fn join(self) {
        let _ = self.thread.join();
    }
}

/// Start a job. `send` receives its events; the last one is a finished state.
pub fn start(
    paths: &Paths,
    job: &Job,
    send: impl Fn(Event) + Send + 'static,
) -> Result<Handle, String> {
    let start_error = |e: io::Error| {
        format!(
            "Failed to start amdl at {}: {e} (override with AMDL_PATH)",
            paths.amdl_bin.display()
        )
    };
    let (output, output_writer) = io::pipe().map_err(start_error)?;
    let mut command = Command::new(&paths.amdl_bin);
    command
        .current_dir(&paths.app_dir)
        // Left open but never written to: on a closed stdin, amdl retries errors forever.
        .stdin(Stdio::piped())
        .stdout(output_writer.try_clone().map_err(start_error)?)
        .stderr(output_writer)
        .process_group(0);
    match job.format {
        Format::Atmos => drop(command.arg("--atmos")),
        Format::Aac => drop(command.arg("--aac")),
        Format::Lossless | Format::Video => {}
    }
    let selection = job.selection();
    if selection.is_some() {
        command.arg("--select");
    }
    let job_started = SystemTime::now();
    let mut child = command.arg("--").args(job.links()).spawn().map_err(start_error)?;
    drop(command); // closes our copies of the pipe, so reading ends when amdl does
    if let (Some(selection), Some(input)) = (selection, child.stdin.as_mut()) {
        let _ = input.write_all(format!("{selection}\n").as_bytes());
    }

    let group = Pid::from_raw(child.id() as i32);
    let cancelled = Arc::new(AtomicBool::new(false));
    let was_cancelled = cancelled.clone();
    let save_dir = paths.save_dir(job.format);
    let mut log = OpenOptions::new().create(true).append(true).open(paths.amdl_log()).ok();
    let number = job.id + 1;
    let picked = job.expected();
    let header = format!("--- {} ({})", job.url, job.format.label());

    let thread = thread::spawn(move || {
        let mut write_log = |line: &str| {
            if let Some(log) = &mut log {
                // One write per line, because other jobs share the file.
                let _ = log.write_all(format!("[{number}] {line}\n").as_bytes());
            }
        };
        write_log(&header);

        let mut tracker = Tracker { picked, ..Tracker::default() };
        // amdl writes straight to the final name, and would later skip a broken file as done.
        let clean_up = |tracker: &Tracker| {
            if let Some(dir) = &save_dir {
                remove_unfinished(dir, &tracker.folders, tracker.song_name(), job_started);
            }
        };

        for_each_line(output, |line| {
            let broken = tracker.track_broken;
            let parsed = parse_line(&line);
            if broken && matches!(parsed, Line::Queue | Line::Track { .. } | Line::Summary { .. }) {
                clean_up(&tracker);
            }
            let is_percent = matches!(parsed, Line::Percent { .. });
            let is_problem = tracker.feed(&line, parsed);
            if !is_percent && is_throttling(&line) {
                send(Event::Throttled);
            }
            if tracker.wants_retry {
                let _ = killpg(group, Signal::SIGKILL);
            }
            if !is_percent {
                write_log(&line);
                send(Event::Output { line, is_problem });
            }
            send(Event::Progress(tracker.progress.clone()));
        });

        let status = child.wait();
        // amdl saves through temporary files, which only we could read.
        if let Some(dir) = &save_dir {
            for path in crate::permissions::fix_since(dir, job_started) {
                write_log(&format!("made readable for other users: {}", path.display()));
            }
        }
        let state = if was_cancelled.load(Ordering::Relaxed) {
            JobState::Cancelled
        } else {
            tracker.outcome(status.map(|s| s.to_string()).unwrap_or_default())
        };
        if tracker.track_broken || tracker.summary.is_none() {
            clean_up(&tracker);
        }
        if tracker.summary.is_none() {
            tracker.song_problem.get_or_insert("stopped before it was finished".to_string());
            tracker.finish_song();
        }
        send(Event::Progress(tracker.progress));
        send(Event::State(state));
    });

    Ok(Handle { group, cancelled, thread })
}

/// Split on both line ends: amdl redraws its progress bar with `\r`.
pub fn for_each_line(output: impl Read, mut handle: impl FnMut(String)) {
    let mut line = Vec::new();
    let mut finish = |line: &mut Vec<u8>| {
        let text = strip_controls(&String::from_utf8_lossy(line));
        line.clear();
        let (bar, rest) = split_after_bar(text.trim());
        for text in [bar, rest] {
            if !text.is_empty() {
                handle(text.to_string());
            }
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
/// amdl's progress bars don't end their line, so whatever it prints next follows a finished bar,
/// as in "Decrypting... 100% (37/37 MB, 9.3 MB/s) [2s]Track 2 of 14: songs". Split that off.
fn split_after_bar(text: &str) -> (&str, &str) {
    if !(text.starts_with("Decrypting...") || text.starts_with("Downloading...")) {
        return (text, "");
    }
    // The bar ends with its sizes in brackets, then maybe the time taken.
    let Some(sizes) = text.find(')') else { return (text, "") };
    let mut end = sizes + 1;
    let after = &text[end..];
    let spaces = after.len() - after.trim_start().len();
    if after.trim_start().starts_with('[')
        && let Some(close) = after.find(']')
    {
        end += close + 1;
    } else {
        end += spaces;
    }
    (text[..end].trim_end(), text[end..].trim())
}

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

/// Delete one song if it was written since `since`. Other jobs may be saving to the same
/// artist, so nothing else is touched.
fn remove_unfinished(save_dir: &Path, folders: &[String], song: &str, since: SystemTime) {
    let Some(album) = folders.last().filter(|_| !song.is_empty()) else { return };
    let mut candidates: Vec<PathBuf> = vec![save_dir.join(folder_name(album))];
    if let [.., artist, _] = folders {
        candidates.push(save_dir.join(file_name(artist)).join(folder_name(album)));
    }
    let song = file_name(song);
    for folder in candidates {
        for extension in ["m4a", "m4a.part"] {
            let path = folder.join(format!("{song}.{extension}"));
            let is_new = fs::metadata(&path)
                .and_then(|m| m.modified())
                .is_ok_and(|modified| modified >= since);
            if is_new {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Replace the same characters that amdl does.
fn file_name(name: &str) -> String {
    name.replace(['/', '\\', '<', '>', ':', '"', '|', '?', '*'], "_")
}

fn folder_name(name: &str) -> String {
    file_name(name.strip_suffix('.').unwrap_or(name).trim())
}

fn is_throttling(line: &str) -> bool {
    ["Too Many Requests", "429 Too Many", "503 Service Unavailable"].iter().any(|t| line.contains(t))
}

#[derive(Debug, PartialEq)]
enum Line {
    /// The start of one link.
    Queue,
    Track { total: u32 },
    Percent { percent: u8, size: String, speed: String },
    Quality(String),
    AlreadyExists,
    Unavailable,
    Summary { done: u32, total: u32, warnings: u32, errors: u32 },
    RetryPrompt,
    /// Something went wrong. `broken` means the song's file can't be trusted, and `failed`
    /// that amdl gave up on the song.
    Problem { broken: bool, failed: bool },
    Other,
}

fn parse_line(line: &str) -> Line {
    if line.starts_with("=======")
        && let [done, total, warnings, errors] = numbers(line)[..]
    {
        return Line::Summary { done, total, warnings, errors };
    }
    if line.starts_with("Queue ") && line.contains(": ") && numbers(line).len() >= 2 {
        return Line::Queue;
    }
    if line.starts_with("Track ") {
        if line.ends_with("already exists locally.") {
            return Line::AlreadyExists;
        }
        if let [_, total] = numbers(line)[..] {
            return Line::Track { total };
        }
    }
    if line.ends_with("already exists locally.") {
        return Line::AlreadyExists;
    }
    if line.starts_with("Decrypting...") || line.starts_with("Downloading...") {
        let percent = line.split('%').next().and_then(|s| s.split_whitespace().last()?.parse().ok());
        // As in "57%  (21/37 MB, 10 MB/s)".
        let details = line.split_once('(').and_then(|(_, rest)| rest.split(')').next());
        let (size, speed) = details.and_then(|d| d.split_once(", ")).unwrap_or_default();
        let size = size.rsplit('/').next().unwrap_or_default().to_string();
        return percent.map_or(Line::Other, |p: u8| Line::Percent {
            percent: p.min(100),
            size,
            speed: speed.to_string(),
        });
    }
    if line.starts_with("Unavailable, trying to dl aac") {
        return Line::Quality("AAC, no lossless version".to_string());
    }
    if line == "Unavailable"
        || line.ends_with("no codec found")
        || (line.starts_with("Failed to dl aac-lc") && line.ends_with(": Unavailable"))
    {
        return Line::Unavailable;
    }
    if line.ends_with(" Hz") && line.contains("-bit / ") {
        return Line::Quality(line.to_string());
    }
    if line.contains("press Enter to try again") {
        return Line::RetryPrompt;
    }
    let broken = ["Failed to run v4", "Failed to dl aac-lc", "Defragment failed", "Failed to fix ALAC", "Failed to write tags"]
        .iter()
        .any(|text| line.contains(text));
    let starts_badly = ["Failed", "Error", "Invalid", "load Config failed", "proxy config error"]
        .iter()
        .any(|text| line.trim_start_matches(['⚠', ' ']).starts_with(text));
    if broken || starts_badly || line.starts_with("aac-lc download requires") || line.contains(" failed: ") {
        let failed = broken
            || ["Failed to extract quality", "Failed to get album data for", "Failed to dl MV", "aac-lc download requires"]
                .iter()
                .any(|text| line.contains(text));
        return Line::Problem { broken, failed };
    }
    Line::Other
}

fn numbers(line: &str) -> Vec<u32> {
    line.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect()
}

#[derive(Default)]
struct Tracker {
    progress: Progress,
    /// How many songs were asked for, or 0 for everything.
    picked: usize,
    /// Names printed before a link's first track. They end with the artist and album folders.
    folders: Vec<String>,
    past_folders: bool,
    last_problem: Option<String>,
    /// Why amdl gave up on the current song.
    song_problem: Option<String>,
    track_broken: bool,
    wants_retry: bool,
    expecting_name: bool,
    /// The current song reached 100%, so it is done once amdl moves on.
    downloaded: bool,
    /// Completed, total, warnings, errors.
    summary: Option<(u32, u32, u32, u32)>,
}

impl Tracker {
    fn song_name(&self) -> &str {
        self.progress.songs.last().map_or("", |song| &song.name)
    }

    /// Settle how the current song went, if that isn't known yet.
    fn finish_song(&mut self) {
        let problem = self.song_problem.take();
        if let Some(song) = self.progress.songs.last_mut().filter(|song| song.result.is_none()) {
            song.result = Some(match problem {
                Some(problem) => SongResult::Failed(problem),
                None => SongResult::Done,
            });
        }
    }

    /// Returns whether the line is a problem worth showing.
    fn feed(&mut self, line: &str, parsed: Line) -> bool {
        let is_heading = matches!(parsed, Line::Queue | Line::Track { .. } | Line::Summary { .. });
        if is_heading {
            self.finish_song();
            self.track_broken = false;
        } else if !self.past_folders && !line.starts_with("Failed to ") {
            self.folders.push(line.to_string());
        }
        // A song really can be called "Failed" or "Error".
        if self.expecting_name && !is_heading && !line.starts_with("Failed to ") {
            self.expecting_name = false;
            if let Some(song) = self.progress.songs.last_mut() {
                song.name = line.to_string();
            }
            return false;
        }
        // Past 100%, the next thing amdl says means the song was saved. Counting it now rather
        // than at the next song keeps "1 of 1 finished" from waiting until the very end.
        let is_percent = matches!(parsed, Line::Percent { .. });
        if !is_percent
            && std::mem::take(&mut self.downloaded)
            && !matches!(parsed, Line::Problem { failed: true, .. })
            && let Some(song) = self.progress.songs.last_mut().filter(|s| s.result.is_none())
        {
            song.result = Some(SongResult::Done);
        }
        let song = self.progress.songs.last_mut();
        match parsed {
            Line::Queue => {
                // For a song, the artist follows on the same line.
                self.folders = line.split_once("Song->").map(|(_, a)| a.to_string()).into_iter().collect();
                self.past_folders = false;
            }
            Line::Track { total } => {
                self.past_folders = true;
                self.expecting_name = true;
                // The numbers are from the album, even for picked songs.
                self.progress.total = if self.picked > 0 { self.picked } else { total as usize };
                self.progress.songs.push(Song::default());
            }
            Line::Percent { percent, size, speed } => {
                self.downloaded = percent == 100;
                if let Some(song) = song {
                    (song.percent, song.size, song.speed) = (Some(percent), size, speed);
                }
                return false;
            }
            Line::Quality(quality) => {
                if let Some(song) = song {
                    song.quality = quality;
                }
            }
            Line::AlreadyExists => {
                if let Some(song) = song {
                    song.result = Some(SongResult::AlreadyExists);
                }
            }
            Line::Unavailable => {
                if let Some(song) = song {
                    song.result = Some(SongResult::Unavailable);
                }
            }
            Line::Summary { done, total, warnings, errors } => {
                self.summary = Some((done, total, warnings, errors));
            }
            Line::RetryPrompt => self.wants_retry = true,
            Line::Problem { broken, failed } => {
                self.track_broken |= broken;
                if failed {
                    self.song_problem = Some(line.to_string());
                    // It may have looked finished already.
                    if let Some(song) = song.filter(|s| s.result == Some(SongResult::Done)) {
                        song.result = Some(SongResult::Failed(line.to_string()));
                    }
                }
                self.last_problem = Some(line.to_string());
                return true;
            }
            Line::Other => {}
        }
        false
    }

    fn outcome(&self, exit_status: String) -> JobState {
        let problem = || self.last_problem.clone();
        let Some((done, total, warnings, errors)) = self.summary else {
            return JobState::Failed(problem().unwrap_or(format!("amdl stopped early ({exit_status})")));
        };
        let count = |result: SongResult| {
            self.progress.songs.iter().filter(|s| s.result == Some(result.clone())).count() as u32
        };
        // amdl says nothing about a picked song that isn't on the album.
        let total = total.max(self.picked as u32);
        if errors > 0 {
            let reason = problem().unwrap_or_else(|| "see the logs".to_string());
            let text = format!("{done}/{total} tracks: {reason}");
            return if done > 0 { JobState::Partial(text) } else { JobState::Failed(text) };
        }
        if total == 0 {
            return JobState::Failed(problem().unwrap_or_else(|| "nothing was found".to_string()));
        }
        if done == 0 {
            return if count(SongResult::Unavailable) > 0 {
                JobState::Unavailable("not available in this format".to_string())
            } else {
                JobState::Failed(problem().unwrap_or_else(|| "nothing was downloaded".to_string()))
            };
        }
        let plural = if total == 1 { "" } else { "s" };
        let text = format!("{done}/{total} track{plural}");
        if warnings > 0 {
            return JobState::Partial(format!("{text}, {warnings} not available"));
        }
        if done < total {
            return JobState::Partial(format!("{text}, {} not found", total - done));
        }
        let existing = count(SongResult::AlreadyExists) >= total;
        JobState::Done(if existing { format!("{text}, already downloaded") } else { text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn run(output: &str) -> (Tracker, Vec<Progress>) {
        let mut tracker = Tracker::default();
        let mut seen = Vec::new();
        for_each_line(output.as_bytes(), |line| {
            let parsed = parse_line(&line);
            tracker.feed(&line, parsed);
            seen.push(tracker.progress.clone());
        });
        (tracker, seen)
    }

    #[test]
    fn real_download() {
        let (tracker, seen) = run(concat!(
            "Warning: config.yaml.example not found, using config.yaml only\n",
            "lite-server regions: [us]\nQueue 1 of 1: Album\nArtist\nAlbum\n",
            "Track 1 of 2: songs\n01. Song\n24-bit / 48000 Hz\n",
            "\rDecrypting...   0%  (1.0 kB/37 MB, 62 MB/s) \r                    \r",
            "\rDecrypting...  57%  (21/37 MB, 10 MB/s) \r                    \r",
            "\rDecrypting... 100%  (37/37 MB, 11 MB/s) [3s] Decrypted\nRepaired 205 affected packets\n",
            "Track 2 of 2: songs\n02. Failed\nlite-server /lyrics returned code=404 msg=lyrics not found\n",
            "=======  [✔ ] Completed: 2/2  |  [⚠ ] Warnings: 0  |  [✖ ] Errors: 0  =======\n",
        ));
        let running = Song {
            name: "01. Song".into(),
            quality: "24-bit / 48000 Hz".into(),
            size: "37 MB".into(),
            speed: "10 MB/s".into(),
            percent: Some(57),
            result: None,
        };
        assert!(seen.contains(&Progress { total: 2, songs: vec![running] }));
        let last = seen.last().unwrap();
        assert_eq!(last.songs[1].name, "02. Failed");
        assert_eq!(last.songs.iter().map(|s| s.result.clone()).collect::<Vec<_>>(), vec![Some(SongResult::Done); 2]);
        assert_eq!(tracker.outcome(String::new()), JobState::Done("2/2 tracks".into()));
    }

    #[test]
    fn picked_songs() {
        let output = "Queue 1 of 3: Album\nArtist\nAlbum.\nTrack 7 of 12: songs\n07. One\n\
             Failed to run v4: 429 Too Many Requests\n\
             Queue 2 of 3: Album\nArtist\nAlbum.\nTrack 9 of 12: songs\n09. Two\nUnavailable\n\
             Queue 3 of 3: Album\nArtist\nAlbum.\nTrack 10 of 12: songs\n10. Three\n";
        let mut tracker = Tracker { picked: 3, ..Tracker::default() };
        let mut broken_before_next_link = false;
        for_each_line(output.as_bytes(), |line| {
            let parsed = parse_line(&line);
            broken_before_next_link |= tracker.track_broken && parsed == Line::Queue;
            tracker.feed(&line, parsed);
        });
        assert!(broken_before_next_link, "the broken file is removed while its folder is known");
        assert_eq!(tracker.folders, ["Artist", "Album."]);
        assert_eq!((tracker.progress.total, tracker.progress.finished()), (3, 2));
        assert_eq!(tracker.progress.current().unwrap().name, "10. Three");
        assert!(matches!(&tracker.progress.songs[0].result, Some(SongResult::Failed(e)) if e.contains("429")));
        assert_eq!(tracker.progress.songs[1].result, Some(SongResult::Unavailable));

        let summary = "======= [✔ ] Completed: 2/2 | [⚠ ] Warnings: 0 | [✖ ] Errors: 0 =======";
        tracker.feed(summary, parse_line(summary));
        assert_eq!(tracker.outcome(String::new()), JobState::Partial("2/3 tracks, 1 not found".into()));
    }

    #[test]
    fn one_song_is_not_counted_as_its_album() {
        for path in ["album/11?i=33", "song/33"] {
            let picked = job("Song", path, Format::Lossless).expected();
            let mut tracker = Tracker { picked, ..Tracker::default() };
            for line in ["Queue 1 of 1: Album", "Artist", "Album", "Track 9 of 14: songs", "09. Song"] {
                tracker.feed(line, parse_line(line));
            }
            assert_eq!(tracker.progress.total, 1, "{path}");
        }
        assert_eq!(job("Album", "album/11", Format::Lossless).expected(), 0);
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
    fn already_downloaded() {
        let (tracker, _) = run(
            "Track 1 of 1: songs\n01. Song\nTrack already exists locally.\n\
             =======  [✔ ] Completed: 1/1  |  [⚠ ] Warnings: 0  |  [✖ ] Errors: 0  =======",
        );
        assert_eq!(tracker.outcome(String::new()), JobState::Done("1/1 track, already downloaded".into()));
    }

    #[test]
    fn no_atmos() {
        let (tracker, _) = run(
            "Track 1 of 1: songs\n01. Song\n⚠ Failed to extract info from manifest: no codec found\n\
             =======  [✔ ] Completed: 0/1  |  [⚠ ] Warnings: 1  |  [✖ ] Errors: 0  =======",
        );
        assert!(matches!(tracker.outcome(String::new()), JobState::Unavailable(_)));
        assert_eq!(tracker.last_problem, None);
    }

    #[test]
    fn errors_stop_at_the_retry_prompt() {
        let (tracker, _) = run(
            "Track 1 of 1: songs\n01. Song\nFailed to run v4: connection refused\n\
             =======  [✔ ] Completed: 0/1  |  [⚠ ] Warnings: 0  |  [✖ ] Errors: 1  =======\n\
             Error detected, press Enter to try again...\n",
        );
        assert!(tracker.wants_retry);
        assert_eq!(
            tracker.outcome(String::new()),
            JobState::Failed("0/1 tracks: Failed to run v4: connection refused".into())
        );
    }

    #[test]
    fn missing_album_is_a_failure() {
        let (tracker, _) = run(
            "Queue 1 of 1: Album\nFailed to get album response.\nFailed to rip album: 404 Not Found\n\
             =======  [✔ ] Completed: 0/0  |  [⚠ ] Warnings: 0  |  [✖ ] Errors: 0  =======",
        );
        assert_eq!(tracker.outcome(String::new()), JobState::Failed("Failed to rip album: 404 Not Found".into()));
    }

    #[test]
    fn dying_early_is_a_failure() {
        let (tracker, _) = run("Track 1 of 1: songs\n01. Song\n");
        assert!(matches!(tracker.outcome("signal: 9".into()), JobState::Failed(_)));
    }

    #[test]
    fn colour_codes_are_removed() {
        assert_eq!(strip_controls("\x1b[1;31mred\x1b[0m\tplain"), "red plain");
    }

    #[test]
    fn only_the_unfinished_song_is_removed() {
        let dir = std::env::temp_dir().join(format!("rs-rip-test-{}", std::process::id()));
        let (mine, other) = (dir.join("A_B/Album"), dir.join("A_B/Other"));
        fs::create_dir_all(&mine).unwrap();
        fs::create_dir_all(&other).unwrap();
        let files = [mine.join("01. So_ng.m4a"), mine.join("02. Next.m4a"), other.join("01. So_ng.m4a")];
        for file in &files {
            fs::write(file, "x").unwrap();
        }
        let (tracker, _) =
            run("Queue 1 of 1: Song->A/B\nAlbum.\nTrack 1 of 2: songs\n01. So?ng\nDecrypting... 50% x\n");
        let remove = |since| {
            remove_unfinished(&dir, &tracker.folders, tracker.song_name(), since);
            files.each_ref().map(|f| f.exists())
        };
        let finished_earlier = remove(SystemTime::now() + Duration::from_secs(60));
        let unfinished = remove(SystemTime::now() - Duration::from_secs(60));
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(finished_earlier, [true, true, true]);
        assert_eq!(unfinished, [false, true, true]);
    }

    #[test]
    fn folders_of_an_album() {
        let (tracker, _) = run(
            "Warning: x\nlite-server regions: [us]\nQueue 1 of 1: Album\nArtist\nFailed\n\
             Failed to write cover.\nTrack 1 of 1: songs\n01. Song\n24-bit / 48000 Hz\n",
        );
        assert_eq!(tracker.folders, ["Artist", "Failed"]);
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
        }
    }

    #[test]
    fn lines_after_a_bar() {
        let mut lines = Vec::new();
        let output = "Track 1 of 2: songs\n01. One\n\rDecrypting...  50% (18/37 MB, 9 MB/s) \
            \rDecrypting... 100% (37/37 MB, 9.3 MB/s) [2s]Track 2 of 2: songs\n02. Two\n\
            \rDecrypting... 100% (37/37 MB, 9.3 MB/s) =======  [✔ ] Completed: 2/2  |  [⚠ ] Warnings: 0  |  [✖ ] Errors: 0  =======\n";
        for_each_line(output.as_bytes(), |line| lines.push(line));
        assert_eq!(lines[3], "Decrypting... 100% (37/37 MB, 9.3 MB/s) [2s]");
        assert_eq!(lines[4], "Track 2 of 2: songs");
        assert!(lines[7].starts_with("======="));
        let mut tracker = Tracker::default();
        for line in &lines {
            tracker.feed(line, parse_line(line));
        }
        assert_eq!((tracker.progress.songs.len(), tracker.progress.finished()), (2, 2));
        assert_eq!(tracker.summary, Some((2, 2, 0, 0)));
        assert_eq!(split_after_bar("Downloading... 1.2 MB (300 kB/s)"), ("Downloading... 1.2 MB (300 kB/s)", ""));
        // As the current amdl prints it.
        let real = "Decrypting... 100%  (50/50 MB, 10 MB/s) [4s] Decrypted";
        assert_eq!(split_after_bar(real), ("Decrypting... 100%  (50/50 MB, 10 MB/s) [4s]", "Decrypted"));
    }

    #[test]
    fn songs_count_once_saved() {
        let mut tracker = Tracker::default();
        let feed = |tracker: &mut Tracker, line: &str| {
            tracker.feed(line, parse_line(line));
        };
        for line in ["Queue 1 of 1: Album", "Artist", "Single", "Track 1 of 1: songs", "01. Song"] {
            feed(&mut tracker, line);
        }
        feed(&mut tracker, "Downloading...  100% |████| (37/37 MB, 9.3 MB/s)");
        feed(&mut tracker, "Decrypting...  40% |████| (15/37 MB, 90 MB/s)");
        assert_eq!(tracker.progress.finished(), 0, "still decrypting");
        feed(&mut tracker, "Decrypting...  100% |████| (37/37 MB, 90 MB/s)");
        assert_eq!(tracker.progress.finished(), 0, "not saved yet");
        let saved = tracker.progress.clone();
        feed(&mut tracker, "Decrypted");
        assert_eq!(tracker.progress.finished(), 1);
        // A problem after that still counts against it.
        let mut later = Tracker { progress: saved, downloaded: true, ..Tracker::default() };
        feed(&mut later, "Decrypted");
        feed(&mut later, "Failed to write tags: disk full");
        assert!(matches!(later.progress.songs[0].result, Some(SongResult::Failed(_))));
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
        assert!(is_throttling("Failed to rip album: 429 Too Many Requests"));
        assert!(!is_throttling("429. Song"));
    }
}
