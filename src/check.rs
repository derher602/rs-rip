//! Looks for damaged music files, by decoding them whole with ffmpeg and comparing how much audio
//! comes out with the length the file states. Files are only read, never changed. Results are
//! remembered, so that a file is only decoded again when it changed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Encoders pad and trim a little, so small differences mean nothing.
const TOLERANCE: f64 = 2.0;
/// How many files are decoded at once, when nothing else is going on.
pub const WORKERS: usize = 4;
const SAVE_EVERY: Duration = Duration::from_secs(10);
const PAUSE: Duration = Duration::from_millis(100);
const EXTENSIONS: [&str; 9] = ["m4a", "mp4", "flac", "mp3", "opus", "ogg", "aac", "wav", "aiff"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Problem {
    /// Seconds of audio that could be decoded, and that there should be.
    Short { decoded: f64, stated: f64 },
    /// The whole length decodes, but with this many errors on the way. `at` is the second of the
    /// first one, when it could be found.
    Errors { count: usize, at: Option<f64>, first: String },
    Unreadable(String),
}

impl Problem {
    pub fn text(&self) -> String {
        let clock = |seconds: &f64| crate::m3u::clock(*seconds);
        match self {
            Problem::Short { decoded, stated } => format!("cut short: plays {} of {}", clock(decoded), clock(stated)),
            Problem::Errors { count, at, first } => {
                let plural = if *count == 1 { "" } else { "s" };
                match at {
                    Some(at) if *count == 1 => format!("1 error, at {}", clock(at)),
                    Some(at) => format!("{count} errors, first at {}", clock(at)),
                    None => format!("{count} error{plural}: {first}"),
                }
            }
            Problem::Unreadable(why) => format!("can't be read: {why}"),
        }
    }
}

/// Tells whether a file changed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stamp {
    size: u64,
    /// Seconds since 1970.
    modified: u64,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Stamp { size: meta.len(), modified: modified.as_secs() })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Checked {
    #[serde(flatten)]
    stamp: Stamp,
    problem: Option<Problem>,
    /// Said to play fine, so not listed as damaged, until the file changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ignored: bool,
}

impl Checked {
    /// Whether the file is damaged as it is now, and that wasn't waved through.
    fn damaged_now(&self, path: &Path) -> bool {
        self.problem.is_some() && !self.ignored && Stamp::of(path) == Some(self.stamp)
    }
}

/// A file with a problem.
#[derive(Debug, Clone, PartialEq)]
pub struct Damaged {
    pub path: PathBuf,
    pub problem: Problem,
}

/// The results so far, by where each file really is, whichever links led there.
#[derive(Debug, Default)]
pub struct Checks {
    files: BTreeMap<String, Checked>,
    /// Results that aren't saved yet.
    fresh: HashSet<String>,
}

impl Checks {
    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map(|files| Checks { files, fresh: HashSet::new() })
                .map_err(|e| format!("Cannot read {}, checking again: {e}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Checks::default()),
            Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
        }
    }

    /// Add the new results to the saved ones, which another rs-rip may have added to meanwhile.
    fn save(&mut self, path: &Path) -> Result<(), String> {
        let mut saved = Checks::load(path).unwrap_or_default().files;
        for name in self.fresh.drain() {
            if let Some(checked) = self.files.get(&name) {
                saved.insert(name, checked.clone());
            }
        }
        write(path, &saved)?;
        self.files = saved;
        Ok(())
    }

    fn known(&self, path: &Path) -> Option<&Checked> {
        self.files.get(&key(path)?).filter(|checked| Stamp::of(path) == Some(checked.stamp))
    }

    /// Returns whether the result is to be shown: not if the file was said to play fine.
    fn insert(&mut self, path: &Path, stamp: Stamp, problem: Option<Problem>) -> bool {
        let Some(name) = key(path) else { return true };
        // Checking an unchanged file again doesn't undo that.
        let ignored = problem.is_some() && self.files.get(&name).is_some_and(|c| c.ignored && c.stamp == stamp);
        self.files.insert(name.clone(), Checked { stamp, problem, ignored });
        self.fresh.insert(name);
        !ignored
    }

    /// How many damaged files in these folders were said to play fine.
    pub fn ignored(&self, folders: &[PathBuf]) -> usize {
        let real: Vec<PathBuf> = folders.iter().filter_map(|f| f.canonicalize().ok()).collect();
        let inside = |name: &str| real.iter().any(|folder| Path::new(name).starts_with(folder));
        let ignored = self.files.iter().filter(|(name, c)| c.ignored && inside(name));
        ignored.filter(|(name, c)| Stamp::of(Path::new(name)) == Some(c.stamp)).count()
    }

    /// How many files in these folders were checked, and the damaged ones that didn't change
    /// since. Their paths start with the folders as given.
    pub fn within(&self, folders: &[PathBuf]) -> (usize, Vec<Damaged>) {
        let real: Vec<_> = folders.iter().filter_map(|f| Some((f, f.canonicalize().ok()?))).collect();
        let (mut count, mut damaged) = (0, Vec::new());
        for (name, checked) in &self.files {
            let inside = real.iter().find_map(|(folder, real)| Some((folder, Path::new(name).strip_prefix(real).ok()?)));
            let Some((folder, rest)) = inside else { continue };
            count += 1;
            if let Some(problem) = &checked.problem
                && checked.damaged_now(Path::new(name))
            {
                // Joining nothing would add a slash to a file.
                let path = if rest.as_os_str().is_empty() { folder.to_path_buf() } else { folder.join(rest) };
                damaged.push(Damaged { path, problem: problem.clone() });
            }
        }
        damaged.sort_by(|a, b| a.path.cmp(&b.path));
        (count, damaged)
    }
}

/// Keep the results for files whose tags were changed, which leaves their audio as it was. Each is
/// given as it was before: path, size and seconds since 1970.
pub fn restamp(checks: &Path, changed: &[(PathBuf, u64, u64)]) -> Result<(), String> {
    let mut saved = Checks::load(checks)?;
    for (file, size, modified) in changed {
        let (Some(name), Some(now)) = (key(file), Stamp::of(file)) else { continue };
        if let Some(checked) = saved.files.get_mut(&name)
            && checked.stamp == (Stamp { size: *size, modified: *modified })
        {
            checked.stamp = now;
            saved.fresh.insert(name);
        }
    }
    if saved.fresh.is_empty() {
        return Ok(());
    }
    saved.save(checks)
}

/// Say that damaged files play fine after all, so they aren't listed, or with `ignored` false,
/// list again every one in these places that was. Returns how many changed.
pub fn set_ignored(checks: &Path, places: &[PathBuf], ignored: bool) -> Result<usize, String> {
    let mut saved = Checks::load(checks)?;
    let places: Vec<PathBuf> = places.iter().filter_map(|p| p.canonicalize().ok()).collect();
    let mut changed = 0;
    for (name, checked) in saved.files.iter_mut() {
        let wanted = places.iter().any(|place| Path::new(name).starts_with(place));
        if wanted && checked.problem.is_some() && checked.ignored != ignored {
            checked.ignored = ignored;
            saved.fresh.insert(name.clone());
            changed += 1;
        }
    }
    if changed > 0 {
        saved.save(checks)?;
    }
    Ok(changed)
}

fn key(path: &Path) -> Option<String> {
    path.canonicalize().ok()?.into_os_string().into_string().ok()
}

fn write(path: &Path, files: &BTreeMap<String, Checked>) -> Result<(), String> {
    let json = serde_json::to_string(files).map_err(|e| e.to_string())?;
    let copy = path.with_extension("json.new");
    fs::write(&copy, json)
        .and_then(|()| fs::rename(&copy, path))
        .map_err(|e| format!("Cannot save {}: {e}", path.display()))
}

/// The music files in a folder and the ones in it, or just the file itself.
pub fn music_files(place: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if place.is_file() {
        files.push(place.to_path_buf());
    } else {
        collect(place, &mut files);
        files.sort();
    }
    files
}

fn collect(folder: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
        if kind.is_dir() {
            collect(&path, files);
        } else if kind.is_file() && EXTENSIONS.contains(&extension.as_str()) {
            files.push(path);
        }
    }
}

/// The first program that checking needs and that isn't installed.
pub fn missing_tool() -> Option<&'static str> {
    let folders: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
    ["ffmpeg", "ffprobe"].into_iter().find(|tool| !folders.iter().any(|folder| folder.join(tool).is_file()))
}

/// How a check is going.
pub enum Progress {
    /// This many files don't need checking again, of all there are.
    Started { known: usize, total: usize },
    Checked { path: PathBuf, problem: Option<Problem> },
}

pub struct Request<'a> {
    pub places: &'a [PathBuf],
    /// Where results are remembered.
    pub saved: &'a Path,
    /// Also check files that didn't change.
    pub again: bool,
    pub stop: &'a AtomicBool,
    /// How many files to decode at once, which may change while it runs.
    pub limit: &'a AtomicUsize,
}

/// Check the music in some places. When stopped, what was checked so far is remembered.
pub fn run(request: &Request, mut progress: impl FnMut(Progress)) -> Result<(), String> {
    if let Some(tool) = missing_tool() {
        return Err(format!("Checking files needs {tool}, which isn't installed"));
    }
    // One place can be inside another.
    let mut files: Vec<PathBuf> = request.places.iter().flat_map(|place| music_files(place)).collect();
    files.sort();
    files.dedup();
    if files.is_empty() {
        return Err("No music files to check".to_string());
    }
    let mut checks = Checks::load(request.saved).unwrap_or_default();
    let total = files.len();
    let pending: Vec<PathBuf> =
        files.iter().filter(|path| request.again || checks.known(path).is_none()).cloned().collect();
    progress(Progress::Started { known: total - pending.len(), total });

    let mut saved_at = Instant::now();
    let mut result = Ok(());
    decode_all(&pending, request, |path, stamp, problem| {
        let shown = stamp.is_none_or(|stamp| checks.insert(path, stamp, problem.clone()));
        let problem = problem.filter(|_| shown);
        progress(Progress::Checked { path: path.to_path_buf(), problem });
        if saved_at.elapsed() > SAVE_EVERY {
            result = checks.save(request.saved);
            saved_at = Instant::now();
        }
    });
    result.and(checks.save(request.saved))?;
    if !request.stop.load(Ordering::Relaxed) {
        forget_missing(request, &files, checks.files)?;
    }
    Ok(())
}

/// Drop results of files that are no longer in the places that were checked.
fn forget_missing(request: &Request, files: &[PathBuf], mut saved: BTreeMap<String, Checked>) -> Result<(), String> {
    let there: HashSet<String> = files.iter().filter_map(|path| key(path)).collect();
    let places: Vec<PathBuf> = request.places.iter().filter_map(|place| place.canonicalize().ok()).collect();
    let before = saved.len();
    saved.retain(|name, _| there.contains(name) || !places.iter().any(|place| Path::new(name).starts_with(place)));
    if saved.len() == before { Ok(()) } else { write(request.saved, &saved) }
}

/// `found` gets each file's result, without a stamp when it changed meanwhile and so means nothing.
fn decode_all(files: &[PathBuf], request: &Request, mut found: impl FnMut(&Path, Option<Stamp>, Option<Problem>)) {
    let next = AtomicUsize::new(0);
    let (sender, results) = mpsc::channel();
    thread::scope(|scope| {
        for worker in 0..WORKERS {
            let (next, sender) = (&next, sender.clone());
            scope.spawn(move || {
                loop {
                    if request.stop.load(Ordering::Relaxed) || next.load(Ordering::Relaxed) >= files.len() {
                        break;
                    }
                    if worker >= request.limit.load(Ordering::Relaxed) {
                        thread::sleep(PAUSE);
                        continue;
                    }
                    let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                    let stamp = Stamp::of(path);
                    let Some(problem) = check_file(path, request.stop) else { break };
                    // It may still be being written, or have been replaced.
                    let is_same = stamp.is_some() && Stamp::of(path) == stamp;
                    let _ = sender.send(if is_same { (path, stamp, problem) } else { (path, None, None) });
                }
            });
        }
        drop(sender);
        for (path, stamp, problem) in results {
            found(path, stamp, problem);
        }
    });
}

/// What is wrong with a file, if anything. None when stopped.
fn check_file(path: &Path, stop: &AtomicBool) -> Option<Option<Problem>> {
    match examine(path, stop) {
        Ok(result) => result,
        Err(e) => Some(Some(Problem::Unreadable(e.to_string()))),
    }
}

fn examine(path: &Path, stop: &AtomicBool) -> io::Result<Option<Option<Problem>>> {
    let mut probe = Command::new("ffprobe");
    probe
        .args(["-v", "error", "-select_streams", "a:0", "-show_entries", "stream=duration:format=duration"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(file_url(path));
    let Some((lengths, errors)) = output(&mut probe, stop)? else { return Ok(None) };
    // The stream's length comes first, and is "N/A" in formats that only have the file's.
    let Some(stated) = lengths.lines().find_map(|line| line.trim().parse::<f64>().ok()) else {
        let why = errors.lines().next().unwrap_or("no audio with a known length");
        return Ok(Some(Some(Problem::Unreadable(tidy(why, path)))));
    };

    let mut decode = Command::new("ffmpeg");
    decode
        .args(["-nostdin", "-nostats", "-v", "error", "-i"])
        .arg(file_url(path))
        .args(["-map", "0:a:0", "-f", "null", "-progress", "pipe:1", "/dev/null"]);
    let Some((progress, errors)) = output(&mut decode, stop)? else { return Ok(None) };
    let mut problem = judge(stated, decoded_seconds(&progress), &errors);
    if let Some(Problem::Errors { at, .. }) = &mut problem {
        let mut frames = Command::new("ffprobe");
        frames
            .args(["-v", "quiet", "-select_streams", "a:0", "-show_entries", "frame=pts_time,duration_time"])
            .args(["-of", "compact=p=0"])
            .arg(file_url(path));
        let Some((frames, _)) = output(&mut frames, stop)? else { return Ok(None) };
        *at = first_gap(&frames, stated);
    }
    Ok(Some(problem))
}

/// What a program prints and its errors. None when stopped, which ends the program too.
fn output(command: &mut Command, stop: &AtomicBool) -> io::Result<Option<(String, String)>> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let mut stderr = child.stderr.take().expect("it is piped");
    // Read aside, as the program waits when nobody does.
    let errors = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let mut text = String::new();
    let mut lines = BufReader::new(child.stdout.take().expect("it is piped"));
    // ffmpeg reports its progress twice a second, so this notices soon enough.
    while lines.read_line(&mut text).is_ok_and(|n| n > 0) {
        if stop.load(Ordering::Relaxed) {
            let _ = child.kill();
            break;
        }
    }
    drop(lines);
    child.wait()?;
    let errors = errors.join().unwrap_or_default();
    // Ctrl+C in a terminal stops the program as well, which would look like a damaged file.
    Ok((!stop.load(Ordering::Relaxed)).then_some((text, errors)))
}

/// Keeps ffmpeg from reading a name such as "a: b.m4a" as a protocol.
pub fn file_url(path: &Path) -> OsString {
    let mut url = OsString::from("file:");
    url.push(path);
    url
}

/// An error without the file's name, which is shown next to it anyway.
fn tidy(error: &str, path: &Path) -> String {
    error.strip_prefix(&format!("file:{}: ", path.display())).unwrap_or(error).to_string()
}

/// How far ffmpeg got, from its last progress report.
fn decoded_seconds(progress: &str) -> f64 {
    let times = progress.lines().filter_map(|line| line.strip_prefix("out_time_us="));
    times.filter_map(|time| time.trim().parse::<f64>().ok()).next_back().unwrap_or(0.0) / 1_000_000.0
}

fn judge(stated: f64, decoded: f64, errors: &str) -> Option<Problem> {
    if decoded < stated - TOLERANCE {
        return Some(Problem::Short { decoded, stated });
    }
    let lines: Vec<&str> =
        errors.lines().filter(|l| !l.trim().is_empty() && !l.contains("Last message repeated")).collect();
    // Each error is reported by the decoder, and then once more by what called it.
    let is_echo = |line: &&&str| line.contains("Error submitting packet to decoder");
    let echoes = lines.iter().filter(is_echo).count();
    let count = if echoes == lines.len() { echoes } else { lines.len() - echoes };
    let first = lines.first()?;
    // Without "[alac @ 0x5953680d0d00] ".
    let first = first.rsplit_once("] ").map_or(*first, |(_, text)| text);
    Some(Problem::Errors { count, at: None, first: first.to_string() })
}

/// The second at which audio is first missing, from ffprobe's list of what it decoded.
fn first_gap(frames: &str, stated: f64) -> Option<f64> {
    const SLACK: f64 = 0.005;
    let mut end = None;
    for line in frames.lines() {
        let values: HashMap<&str, f64> = line
            .split('|')
            .filter_map(|part| part.split_once('='))
            .filter_map(|(name, value)| Some((name, value.parse().ok()?)))
            .collect();
        let (Some(start), Some(length)) = (values.get("pts_time"), values.get("duration_time")) else { continue };
        if let Some(end) = end.filter(|end| start - end > SLACK) {
            return Some(end);
        }
        end = Some(start + length);
    }
    end.filter(|end| stated - end > SLACK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rs-rip-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn files_that_play_fine() {
        let dir = std::env::temp_dir().join(format!("rs-rip-ignore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (song, other, saved) = (dir.join("song.m4a"), dir.join("other.m4a"), dir.join("checks.json"));
        let problem = || Some(Problem::Errors { count: 1, at: Some(86.0), first: "invalid element channel count".into() });
        let mut checks = Checks::default();
        for path in [&song, &other] {
            fs::write(path, "audio").unwrap();
            checks.insert(path, Stamp::of(path).unwrap(), problem());
        }
        checks.save(&saved).unwrap();
        let listed = |what: &str| {
            let checks = Checks::load(&saved).unwrap();
            let names: Vec<String> = checks.within(std::slice::from_ref(&dir)).1.iter().map(|d| d.path.display().to_string()).collect();
            (names.len(), checks.ignored(std::slice::from_ref(&dir)), what.to_string())
        };

        assert_eq!(set_ignored(&saved, std::slice::from_ref(&song), true), Ok(1));
        let ignored = listed("ignored");
        // Checking it again finds the same, and it stays ignored.
        let mut again = Checks::load(&saved).unwrap();
        let shown = again.insert(&song, Stamp::of(&song).unwrap(), problem());
        again.save(&saved).unwrap();
        let rechecked = listed("rechecked");
        // A new file is damaged again until said otherwise.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        fs::File::options().write(true).open(&song).unwrap().set_modified(later).unwrap();
        let mut again = Checks::load(&saved).unwrap();
        let shown_when_changed = again.insert(&song, Stamp::of(&song).unwrap(), problem());
        again.save(&saved).unwrap();
        let changed = listed("changed");
        set_ignored(&saved, std::slice::from_ref(&dir), true).unwrap();
        let all = listed("all");
        assert_eq!(set_ignored(&saved, std::slice::from_ref(&dir), false), Ok(2));
        let back = listed("listed again");
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(ignored, (1, 1, "ignored".into()));
        assert!(!shown);
        assert_eq!(rechecked, (1, 1, "rechecked".into()));
        assert!(shown_when_changed);
        assert_eq!(changed, (2, 0, "changed".into()));
        assert_eq!(all, (0, 2, "all".into()));
        assert_eq!(back, (2, 0, "listed again".into()));
    }

    #[test]
    fn results_outlive_changed_tags() {
        let dir = std::env::temp_dir().join(format!("rs-rip-restamp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (song, saved) = (dir.join("song.m4a"), dir.join("checks.json"));
        fs::write(&song, "audio").unwrap();
        let before = Stamp::of(&song).unwrap();
        let mut checks = Checks::default();
        checks.insert(&song, before, Some(Problem::Unreadable("x".into())));
        checks.save(&saved).unwrap();
        // The tags change, and with them the time.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        fs::File::options().write(true).open(&song).unwrap().set_modified(later).unwrap();
        let damaged = |checks: &Checks| checks.within(std::slice::from_ref(&dir)).1.len();
        let stale = damaged(&Checks::load(&saved).unwrap());
        restamp(&saved, &[(song.clone(), before.size, before.modified)]).unwrap();
        let kept = damaged(&Checks::load(&saved).unwrap());
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!((stale, kept), (0, 1));
    }

    #[test]
    fn judging() {
        assert_eq!(judge(200.0, 199.5, ""), None);
        assert_eq!(judge(200.0, 30.0, "x"), Some(Problem::Short { decoded: 30.0, stated: 200.0 }));
        assert_eq!(judge(200.0, 30.0, "").unwrap().text(), "cut short: plays 0:30 of 3:20");
        let errors = "[alac @ 0x1] invalid element\n[aist#0:0/alac @ 0x2] [dec:alac @ 0x3] Error submitting packet to \
                      decoder: Invalid data\n    Last message repeated 1 times\n[alac @ 0x1] invalid element\n";
        let found = judge(9.0, 9.0, errors);
        assert_eq!(found, Some(Problem::Errors { count: 2, at: None, first: "invalid element".into() }));
        assert_eq!(found.unwrap().text(), "2 errors: invalid element");
        let at = |count| Problem::Errors { count, at: Some(54.4), first: String::new() }.text();
        assert_eq!((at(1).as_str(), at(4).as_str()), ("1 error, at 0:54", "4 errors, first at 0:54"));
    }

    #[test]
    fn reading_ffmpeg() {
        assert_eq!(decoded_seconds("out_time_us=N/A\nout_time_us=1500000\nout_time_us=2500000\nprogress=end\n"), 2.5);
        assert_eq!(decoded_seconds(""), 0.0);
        let frames = "pts_time=0.0|duration_time=0.5\npts_time=0.5|duration_time=0.5\n\npts_time=1.5|duration_time=0.5\n";
        assert_eq!(first_gap(frames, 2.0), Some(1.0));
        assert_eq!(first_gap("pts_time=0.0|duration_time=0.5\n", 0.5), None);
        assert_eq!(first_gap("pts_time=0.0|duration_time=0.5\n", 0.9), Some(0.5), "the end is missing");
        assert_eq!(first_gap("pts_time=N/A\n", 0.9), None);
    }

    #[test]
    fn remembers_until_a_file_changes() {
        let dir = folder("checks");
        let (saved, music) = (dir.join("checks.json"), dir.join("music"));
        fs::create_dir(&music).unwrap();
        let (good, bad) = (music.join("good.m4a"), music.join("bad.m4a"));
        fs::write(&good, "good").unwrap();
        fs::write(&bad, "bad").unwrap();
        let mut checks = Checks::load(&saved).unwrap();
        assert!(checks.files.is_empty());
        checks.insert(&good, Stamp::of(&good).unwrap(), None);
        checks.save(&saved).unwrap();

        // Another one that started from the same place adds to it.
        let mut other = Checks::default();
        let problem = Problem::Short { decoded: 30.0, stated: 200.5 };
        other.insert(&bad, Stamp::of(&bad).unwrap(), Some(problem.clone()));
        other.save(&saved).unwrap();
        let checks = Checks::load(&saved).unwrap();
        assert!(checks.known(&good).is_some() && checks.known(&bad).is_some());

        // Folders reached through a link keep their names.
        let link = dir.join("link");
        std::os::unix::fs::symlink(&music, &link).unwrap();
        let damaged = vec![Damaged { path: link.join("bad.m4a"), problem: problem.clone() }];
        assert_eq!(checks.within(std::slice::from_ref(&link)), (2, damaged));
        assert_eq!(checks.within(std::slice::from_ref(&bad)).1[0].path, bad, "a single file");
        assert_eq!(checks.within(&[dir.join("elsewhere")]), (0, Vec::new()));

        fs::write(&bad, "replaced").unwrap();
        assert!(checks.known(&bad).is_none());
        assert!(checks.within(&[music]).1.is_empty());
        fs::write(&saved, "nonsense").unwrap();
        assert!(Checks::load(&saved).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    /// Runs a check and returns how many files were known, and the results.
    fn run_in(dir: &Path, again: bool, stop_after: usize) -> (usize, Vec<(String, Option<Problem>)>) {
        let (stop, limit) = (AtomicBool::new(false), AtomicUsize::new(1));
        let (places, saved) = ([dir.join("music")], dir.join("checks.json"));
        let request = Request { places: &places, saved: &saved, again, stop: &stop, limit: &limit };
        let (mut start, mut found) = (0, Vec::new());
        run(&request, |progress| match progress {
            Progress::Started { known, .. } => start = known,
            Progress::Checked { path, problem } => {
                found.push((path.file_name().unwrap().to_string_lossy().into_owned(), problem));
                if found.len() == stop_after {
                    stop.store(true, Ordering::Relaxed);
                }
            }
        })
        .unwrap();
        (start, found)
    }

    #[test]
    fn checks_real_files_and_carries_on() {
        if missing_tool().is_some() {
            return;
        }
        let dir = folder("decode");
        let music = dir.join("music");
        fs::create_dir(&music).unwrap();
        let good = music.join("good.m4a");
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "anoisesrc=d=20:r=44100:seed=1", "-c:a", "alac"])
            .args(["-movflags", "+faststart"])
            .arg(&good)
            .status()
            .unwrap();
        assert!(made.success());
        let bytes = fs::read(&good).unwrap();
        fs::write(music.join("cut: short.m4a"), &bytes[..bytes.len() / 2]).unwrap();
        let mut broken = bytes.clone();
        let middle = bytes.len() / 2;
        broken[middle..middle + 30_000].fill(0xff);
        fs::write(music.join("broken.m4a"), broken).unwrap();
        fs::write(music.join("junk.flac"), "junk").unwrap();

        let (known, first) = run_in(&dir, false, 2);
        assert_eq!(known, 0);
        assert!((2..4).contains(&first.len()), "stopped early: {first:?}");
        let (known, rest) = run_in(&dir, false, 0);
        assert_eq!((known, rest.len()), (first.len(), 4 - first.len()), "carries on");
        let all: HashMap<String, Option<Problem>> = first.into_iter().chain(rest).collect();
        assert_eq!(all["good.m4a"], None);
        assert!(matches!(all["cut: short.m4a"], Some(Problem::Short { .. })), "{all:?}");
        assert!(matches!(all["junk.flac"], Some(Problem::Unreadable(_))), "{all:?}");
        let Some(Problem::Errors { at: Some(at), .. }) = all["broken.m4a"] else { panic!("{all:?}") };
        assert!((9.0..11.0).contains(&at), "in the middle: {at}");

        assert_eq!(run_in(&dir, false, 0), (4, Vec::new()), "nothing changed");
        assert_eq!(run_in(&dir, true, 0).1.len(), 4);
        fs::remove_file(music.join("junk.flac")).unwrap();
        run_in(&dir, false, 0);
        let checks = Checks::load(&dir.join("checks.json")).unwrap();
        assert_eq!(checks.within(&[music]).0, 3, "deleted files are forgotten");
        fs::remove_dir_all(dir).unwrap();
    }
}
