//! New copies of damaged files. Hiro won't write over a file, so each damaged file is set aside
//! while its song downloads again. It is deleted once a new file is saved in its place, and put
//! back otherwise.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::check::{self, Checks};
use crate::config::Paths;
use crate::download::{Format, PICKED_MARK};
use crate::library::{Library, Song, plain};
use crate::local;
use crate::search::{self, Track};
use crate::cli;

/// Added to a damaged file's name while it is set aside.
const ASIDE: &str = ".damaged";
/// How long to wait when Apple limits lookups, before each try again.
const PATIENCE: [Duration; 2] = [Duration::from_secs(30), Duration::from_secs(60)];

/// Damaged songs of one album, to get again in one format.
#[derive(Debug, Clone, PartialEq)]
pub struct Album {
    pub id: u64,
    pub name: String,
    pub format: Format,
    pub songs: Vec<Song>,
}

/// A download that replaces damaged files.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub title: String,
    pub url: String,
    /// Apple's ids of the songs.
    pub picked: Vec<String>,
    pub format: Format,
    /// The damaged files, where the new ones are expected.
    pub files: Vec<PathBuf>,
}

/// Sort damaged files by album and format. The ones that can't be traced to an album on Apple
/// Music are left out, with why.
pub fn albums(files: &[PathBuf], library: &Library) -> (Vec<Album>, Vec<String>) {
    let mut albums: BTreeMap<(u64, &str), Album> = BTreeMap::new();
    let mut problems = Vec::new();
    for path in files {
        match library.song_at(path) {
            None => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                problems.push(format!("{name}: not in the library, so its album isn't known"));
            }
            Some(song) if song.album_id == 0 => {
                problems.push(format!("{}: its tags don't say which Apple Music album it is from", label(song)));
            }
            Some(song) => {
                let format = song.format();
                let album = albums.entry((song.album_id, format.label())).or_insert_with(|| Album {
                    id: song.album_id,
                    name: song.album_name().to_string(),
                    format,
                    songs: Vec::new(),
                });
                album.songs.push(song.clone());
            }
        }
    }
    (albums.into_values().collect(), problems)
}

/// Find the songs on Apple Music, one album at a time, waiting when Apple limits how fast it may be
/// asked. Songs that weren't found are left out, with why. `done` hears of each album.
pub fn plan(albums: &[Album], storefront: &str, stop: &AtomicBool, mut done: impl FnMut(usize)) -> (Vec<Plan>, Vec<String>) {
    let (mut plans, mut problems) = (Vec::new(), Vec::new());
    for (count, album) in albums.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match lookup(album.id, storefront, stop) {
            Ok(tracks) if tracks.is_empty() => {
                problems.push(format!("{}: the album isn't on Apple Music ({storefront}) any more", album.name));
            }
            Ok(tracks) => {
                let (plan, missing) = match_songs(album, &tracks, storefront);
                plans.extend(plan);
                problems.extend(missing.into_iter().map(|song| format!("{}: not on the album on Apple Music", label(song))));
            }
            Err(e) => problems.push(format!("{}: {e}", album.name)),
        }
        done(count + 1);
    }
    (plans, problems)
}

fn lookup(album_id: u64, storefront: &str, stop: &AtomicBool) -> Result<Vec<Track>, String> {
    let id = album_id.to_string();
    let mut found = search::album_songs(&id, storefront);
    for time in PATIENCE {
        match &found {
            Err(e) if e.contains("limiting") => {
                let until = Instant::now() + time;
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(100));
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                found = search::album_songs(&id, storefront);
            }
            _ => break,
        }
    }
    found
}

/// The download for an album's damaged songs, and the songs it doesn't have.
fn match_songs<'a>(album: &'a Album, tracks: &[Track], storefront: &str) -> (Option<Plan>, Vec<&'a Song>) {
    let (mut picked, mut files, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    for song in &album.songs {
        match find_track(song, tracks) {
            Some(track) => {
                if !picked.contains(&track.id) {
                    picked.push(track.id.clone());
                }
                files.push(song.path.clone());
            }
            None => missing.push(song),
        }
    }
    let plural = if files.len() == 1 { "" } else { "s" };
    let plan = (!picked.is_empty()).then(|| Plan {
        title: format!("{}{PICKED_MARK}{} damaged song{plural}", album.name, files.len()),
        url: format!("https://music.apple.com/{storefront}/album/{}", album.id),
        picked,
        format: album.format,
        files,
    });
    (plan, missing)
}

/// The song on Apple's album: at the same place with the same name, or else just by its name, or
/// else just by its place, as names can change a little.
fn find_track<'a>(song: &Song, tracks: &'a [Track]) -> Option<&'a Track> {
    let only = |mut found: Vec<&'a Track>| (found.len() == 1).then(|| found.remove(0));
    // Files without a disc number could be on any.
    let at_place = |t: &&Track| t.number == song.track && (song.disc == 0 || t.disc == song.disc);
    let same_name = |t: &&Track| plain(&t.name) == plain(&song.title);
    only(tracks.iter().filter(at_place).filter(same_name).collect())
        .or_else(|| only(tracks.iter().filter(same_name).collect()))
        .or_else(|| only(tracks.iter().filter(at_place).collect()))
}

fn label(song: &Song) -> String {
    format!("{} - {}", song.artist, song.title)
}

/// Where a damaged file waits while its song downloads again.
pub fn aside(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(ASIDE);
    PathBuf::from(name)
}

/// How long ago a damaged file must have been set aside to count as left over. Downloads of one
/// album end long before, and one may be running in another copy of rs-rip.
pub const LEFTOVER_AGE: Duration = Duration::from_secs(2 * 60 * 60);

/// Damaged files still set aside by a download that never ended, as when rs-rip was killed. Ones
/// whose song is missing are put back. Returns what was found, to be told.
pub fn recover(folders: &[PathBuf], age: Duration) -> Vec<String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let mut found = Vec::new();
    for folder in folders {
        find_leftovers(folder, &mut found);
    }
    // The Atmos folder may be inside the other one.
    found.sort();
    found.dedup();
    let now = SystemTime::now();
    let mut notes = Vec::new();
    for left in found {
        let Ok(meta) = fs::symlink_metadata(&left) else { continue };
        // Renaming changes the time the file's details last changed.
        let set_aside_at = UNIX_EPOCH + Duration::from_secs(meta.ctime().max(0) as u64);
        if now.duration_since(set_aside_at).unwrap_or_default() < age {
            continue;
        }
        let Some(name) = left.as_os_str().as_bytes().strip_suffix(ASIDE.as_bytes()) else { continue };
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(name));
        if fs::symlink_metadata(&path).is_err() {
            notes.push(match fs::rename(&left, &path) {
                Ok(()) => format!("Put back {}, which a download that didn't finish had set aside", path.display()),
                Err(e) => format!("Cannot put back {}: {e}", left.display()),
            });
        } else {
            notes.push(format!(
                "{} is the damaged copy of {}, left by an earlier download. Delete it once the new file plays",
                left.display(),
                path.display()
            ));
        }
    }
    notes
}

fn find_leftovers(folder: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() {
            find_leftovers(&path, found);
        } else if kind.is_file() && path.as_os_str().to_string_lossy().ends_with(ASIDE) {
            found.push(path);
        }
    }
}

/// Move the files out of Hiro's way. If one can't be moved, the others are put back. Files that
/// aren't there any more need nothing.
pub fn set_aside(files: &[PathBuf]) -> Result<(), String> {
    for (count, path) in files.iter().enumerate() {
        match fs::rename(path, aside(path)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                settle(&files[..count], false);
                return Err(format!("Cannot set {} aside to download it again: {e}", path.display()));
            }
        }
    }
    Ok(())
}

/// After the download: delete each damaged file whose song was saved again, and put back the
/// others. With `keep_new` false, new files are removed and every old one is put back. Returns
/// the new files, and the damaged ones that stay.
pub fn settle(files: &[PathBuf], keep_new: bool) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut replaced, mut kept) = (Vec::new(), Vec::new());
    for path in files {
        let old = aside(path);
        if fs::symlink_metadata(&old).is_err() {
            continue; // it wasn't there to set aside
        }
        let is_new = fs::symlink_metadata(path).is_ok();
        if is_new && keep_new {
            let _ = fs::remove_file(&old);
            replaced.push(path.clone());
            continue;
        }
        if is_new {
            let _ = fs::remove_file(path);
        }
        // Should that fail, the old file is still there under its other name.
        kept.push(if fs::rename(&old, path).is_ok() { path.clone() } else { old });
    }
    (replaced, kept)
}

/// The download of a plan, which replaces its files.
fn job(plan: &Plan) -> crate::download::Job {
    let mut job = cli::job(plan.title.clone(), plan.url.clone(), plan.picked.clone(), plan.format);
    job.replacing = plan.files.clone();
    job
}

/// Download the damaged files in the music folders again, or the ones in this folder or file. The
/// new files are checked after.
pub fn run(place: Option<&Path>, paths: &Paths, stop: &AtomicBool) -> Result<ExitCode, String> {
    let folders = local::folders_only(paths);
    for note in recover(&folders, LEFTOVER_AGE) {
        println!("{note}");
    }
    let (count, mut damaged) = Checks::load(&paths.checks())?.within(&folders);
    if let Some(place) = place {
        // The files are named by the music folders, which `place` may reach another way.
        let place = place.canonicalize().map_err(|e| format!("Cannot open {}: {e}", place.display()))?;
        damaged.retain(|file| file.path.canonicalize().is_ok_and(|path| path.starts_with(&place)));
    }
    if count == 0 {
        return Err("No files were checked yet. Run --check-files first".to_string());
    }
    if damaged.is_empty() {
        println!("No damaged files found, so there is nothing to download again");
        return Ok(ExitCode::SUCCESS);
    }

    let files: Vec<PathBuf> = damaged.into_iter().map(|file| file.path).collect();
    let (albums, mut problems) = albums(&files, &local::local_library(paths));
    for problem in &problems {
        println!("Skipping {problem}");
    }
    if albums.is_empty() {
        return Err("None of the damaged files can be downloaded again".to_string());
    }
    let plural = if albums.len() == 1 { "" } else { "s" };
    println!("Looking up {} album{plural} on Apple Music...", albums.len());
    let (plans, missing) = plan(&albums, &paths.storefront(), stop, |_| {});
    for problem in &missing {
        println!("Skipping {problem}");
    }
    problems.extend(missing);
    if stop.load(Ordering::Relaxed) {
        return Ok(ExitCode::from(130));
    }
    if plans.is_empty() {
        return Err("None of the damaged songs were found on Apple Music".to_string());
    }

    if !crate::hiro::is_signed_in(paths) {
        return Err("Hiro isn't signed in yet. Run rs-rip without arguments and sign in with Ctrl+S".to_string());
    }
    let (mut new, mut kept) = (Vec::new(), Vec::new());
    for plan in &plans {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        eprintln!("--- {}", plan.title);
        match cli::download(paths, &job(plan), &[], stop) {
            // Which files came back says more than how the download went.
            Ok(finished) => {
                new.extend(finished.new);
                kept.extend(finished.kept);
            }
            Err(e) => {
                println!("{e}");
                kept.extend(plan.files.iter().cloned());
            }
        }
    }

    for path in &kept {
        println!("Not replaced, so the damaged file is still there: {}", path.display());
    }
    let still_damaged = check_new(&new, paths, stop)?;
    let plural = if new.len() == 1 { "" } else { "s" };
    println!("{} damaged file{plural} replaced, {} still damaged", new.len(), still_damaged + kept.len());
    if stop.load(Ordering::Relaxed) {
        println!("Stopped. Run it again to carry on");
        return Ok(ExitCode::from(130));
    }
    let is_complete = problems.is_empty() && kept.is_empty() && still_damaged == 0;
    Ok(if is_complete { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// Check the new files as --check-files would. Returns how many are damaged.
fn check_new(files: &[PathBuf], paths: &Paths, stop: &AtomicBool) -> Result<usize, String> {
    if files.is_empty() || stop.load(Ordering::Relaxed) {
        return Ok(0);
    }
    if let Some(tool) = check::missing_tool() {
        println!("The new files weren't checked, as that needs {tool}, which isn't installed");
        return Ok(0);
    }
    let (saved, limit) = (paths.checks(), AtomicUsize::new(check::WORKERS));
    let request = check::Request { places: files, saved: &saved, again: true, stop, limit: &limit };
    let show_progress = io::stderr().is_terminal();
    let (mut done, mut damaged) = (0, 0);
    check::run(&request, |progress| {
        if let check::Progress::Checked { path, problem } = progress {
            done += 1;
            if show_progress {
                eprint!("\r\x1b[K");
            }
            if let Some(problem) = problem {
                damaged += 1;
                println!("Still damaged: {}: {}", path.display(), problem.text());
            }
            if show_progress {
                eprint!("Checking the new files: {done} of {}", files.len());
                let _ = io::stderr().flush();
            }
        }
    })?;
    if show_progress {
        eprintln!();
    }
    Ok(damaged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::song;

    fn track(id: &str, disc: u32, number: u32, name: &str) -> Track {
        Track { id: id.into(), disc, number, name: name.into(), ..Track::default() }
    }

    #[test]
    fn sorting_files_by_album() {
        let songs = vec![
            song("One", "Album", 7, false),
            song("Two", "Album", 7, false),
            song("One", "Album", 7, true),
            song("Old", "Ripped", 0, false),
        ];
        let library = Library::new(songs.clone());
        let mut files: Vec<PathBuf> = songs.iter().map(|s| s.path.clone()).collect();
        files.push("/m/elsewhere.flac".into());
        let (albums, problems) = albums(&files, &library);
        let sorted: Vec<(Format, usize)> = albums.iter().map(|a| (a.format, a.songs.len())).collect();
        assert_eq!(sorted, [(Format::Atmos, 1), (Format::Lossless, 2)], "one download per format");
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("Artist - Old: its tags don't say"), "{problems:?}");
        assert!(problems[1].starts_with("elsewhere.flac: not in the library"), "{problems:?}");
    }

    #[test]
    fn finding_songs_on_the_album() {
        let tracks = [
            track("101", 1, 1, "Intro"),
            track("102", 1, 2, "Song (Remastered)"),
            track("201", 2, 1, "Intro"),
            track("202", 2, 2, "Other"),
        ];
        let at = |disc, number, title: &str| Song { disc, track: number, title: title.into(), ..Song::default() };
        let id = |song: Song| find_track(&song, &tracks).map(|t| t.id.clone());
        assert_eq!(id(at(2, 1, "Intro")), Some("201".into()), "the same name on two discs");
        assert_eq!(id(at(0, 1, "Intro")), None, "no disc number, and two of each");
        assert_eq!(id(at(1, 9, "Other")), Some("202".into()), "moved");
        assert_eq!(id(at(1, 2, "Song")), Some("102".into()), "renamed");
        assert_eq!(id(at(3, 1, "Missing")), None);

        let mut album = Album { id: 55, name: "Album".into(), format: Format::Atmos, songs: Vec::new() };
        album.songs = vec![at(1, 2, "Song"), at(2, 2, "Other"), at(3, 3, "Gone")];
        album.songs[0].path = "/m/a.m4a".into();
        album.songs[1].path = "/m/b.m4a".into();
        let (plan, missing) = match_songs(&album, &tracks, "jp");
        let plan = plan.unwrap();
        assert_eq!(plan.title, format!("Album{PICKED_MARK}2 damaged songs"));
        assert_eq!(plan.picked, ["102", "202"]);
        assert_eq!(plan.files, [PathBuf::from("/m/a.m4a"), PathBuf::from("/m/b.m4a")]);
        assert_eq!(missing.len(), 1);
        let job = job(&plan);
        assert_eq!((job.format, job.replacing.len()), (Format::Atmos, 2));
        assert_eq!(job.links(), ["https://music.apple.com/jp/album/55?i=102", "https://music.apple.com/jp/album/55?i=202"]);
    }

    #[test]
    fn leftovers_are_put_back() {
        let dir = std::env::temp_dir().join(format!("rs-rip-leftovers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("A/B")).unwrap();
        let (lost, replaced) = (dir.join("A/B/01. One.m4a"), dir.join("A/B/02. Two.m4a"));
        fs::write(aside(&lost), "old").unwrap();
        fs::write(aside(&replaced), "old").unwrap();
        fs::write(&replaced, "new").unwrap();
        let too_new = recover(std::slice::from_ref(&dir), LEFTOVER_AGE);
        let notes = recover(&[dir.clone(), dir.join("A")], Duration::ZERO);
        let state = (fs::read_to_string(&lost).ok(), aside(&replaced).exists(), fs::read_to_string(&replaced).ok());
        fs::remove_dir_all(&dir).unwrap();

        assert!(too_new.is_empty(), "may still be downloading");
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes.iter().any(|n| n.starts_with("Put back")));
        assert_eq!(state, (Some("old".to_string()), true, Some("new".to_string())), "the new file is never touched");
    }

    #[test]
    fn old_files_go_once_new_ones_are_there() {
        let dir = std::env::temp_dir().join(format!("rs-rip-redownload-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let [saved, failed, missing] = ["saved.m4a", "failed.m4a", "missing.m4a"].map(|name| dir.join(name));
        for path in [&saved, &failed] {
            fs::write(path, "damaged").unwrap();
        }
        let files = vec![saved.clone(), failed.clone(), missing.clone()];
        set_aside(&files).unwrap();
        assert!(!saved.exists() && aside(&saved).exists(), "out of Hiro's way");
        fs::write(&saved, "new").unwrap();
        let (replaced, kept) = settle(&files, true);
        assert_eq!((replaced, kept), (vec![saved.clone()], vec![failed.clone()]));
        assert_eq!(fs::read_to_string(&saved).unwrap(), "new");
        assert_eq!(fs::read_to_string(&failed).unwrap(), "damaged", "put back");
        assert!(!aside(&saved).exists() && !aside(&failed).exists() && !missing.exists());

        // Stopped while downloading.
        set_aside(std::slice::from_ref(&failed)).unwrap();
        fs::write(&failed, "cut off").unwrap();
        assert_eq!(settle(std::slice::from_ref(&failed), false), (vec![], vec![failed.clone()]));
        assert_eq!(fs::read_to_string(&failed).unwrap(), "damaged");
        fs::remove_dir_all(&dir).unwrap();
    }
}
