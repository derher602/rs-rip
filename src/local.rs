//! The commands that work on music already on this computer. They need no Hiro, sign-in or
//! connection.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, ErrorKind, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::apple_library::{self, Playlist, Track};
use crate::args::LocalArgs;
use crate::check::{self, Checks, Damaged, Progress};
use crate::config::Paths;
use crate::download::Format;
use crate::library::{self, Library, Song, plain};
use crate::m3u::{self, Entry, Writer, Written, clock};

pub fn run(args: &LocalArgs, paths: &Paths, interrupted: &AtomicBool) -> Result<ExitCode, String> {
    if let Some(place) = &args.check_files {
        return check_files(args, place.as_deref(), paths, interrupted);
    }
    if let Some(file) = &args.export_damaged {
        return export_damaged(file, paths);
    }
    if let Some(folder) = &args.folder_playlist {
        let folder = folder.canonicalize().map_err(|e| format!("Cannot open {}: {e}", folder.display()))?;
        let mut entries = m3u::folder_entries(&folder);
        if entries.is_empty() {
            return Err(format!("No music in {}", folder.display()));
        }
        let damaged = damaged_files(args, std::slice::from_ref(&folder), paths)?;
        entries.retain(|entry| {
            let is_good = !damaged.contains(&entry.path);
            if !is_good {
                println!("Left out, as it's damaged: {}", entry.label);
            }
            is_good
        });
        let name = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut writer = Writer::new(&playlist_folder(args, paths)?)?;
        let (path, written) = writer.write(&name, &entries)?;
        println!("{} ({} songs): {}", verb(&written), entries.len(), path.display());
        return Ok(ExitCode::SUCCESS);
    }
    match &args.apple_library {
        Some(file) => apple_playlists(args, file, paths),
        None => Ok(ExitCode::SUCCESS),
    }
}

fn apple_playlists(args: &LocalArgs, file: &Path, paths: &Paths) -> Result<ExitCode, String> {
    let mut playlists = apple_library::read(file)?;
    if let Some(name) = &args.playlist {
        playlists.retain(|p| p.name.to_lowercase() == name.to_lowercase());
        if playlists.is_empty() {
            return Err(format!("No playlist called \"{name}\" in {}", file.display()));
        }
    }
    let library = local_library(paths);
    let damaged = damaged_files(args, &folders_only(paths), paths)?;
    let mut writer = match args.write_playlists {
        true => Some(Writer::new(&playlist_folder(args, paths)?)?),
        false => None,
    };
    let mut failed = false;
    for playlist in &playlists {
        let found: Vec<_> = playlist.tracks.iter().map(|t| (t, library.find(&t.artist, &t.name, &t.album, &damaged))).collect();
        let entries: Vec<Entry> = found.iter().filter_map(|(t, song)| Some(entry(t, (*song)?))).collect();
        println!("{}  ({} of {} songs here)", playlist.name, entries.len(), playlist.tracks.len());
        if !damaged.is_empty() {
            let is_left_out = |t: &Track| library.find(&t.artist, &t.name, &t.album, &HashSet::new()).is_some();
            for (track, _) in found.iter().filter(|(track, song)| song.is_none() && is_left_out(track)) {
                println!("    Left out, as it's damaged: {} - {}", track.artist, track.name);
            }
        }
        if args.playlist.is_some() {
            print_songs(playlist, &found);
        }
        let Some(writer) = writer.as_mut().filter(|_| !entries.is_empty()) else { continue };
        match writer.write(&playlist.name, &entries) {
            Ok((path, written)) => println!("    {}: {}", verb(&written), path.display()),
            Err(e) => {
                eprintln!("    {e}");
                failed = true;
            }
        }
    }
    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

fn print_songs(playlist: &Playlist, found: &[(&Track, Option<&Song>)]) {
    let digits = playlist.tracks.len().to_string().len();
    for (i, (track, song)) in found.iter().enumerate() {
        let mark = if song.is_some() { "✓" } else { " " };
        let length = track.length.map(|ms| format!("  {}", clock(ms as f64 / 1000.0))).unwrap_or_default();
        println!("  {mark} {:>digits$}. {} - {}{length}", i + 1, track.artist, track.name);
    }
}

fn entry(track: &Track, song: &Song) -> Entry {
    Entry {
        path: song.path.clone(),
        length: track.length.map(|ms| (ms / 1000) as u32),
        label: format!("{} - {}", song.artist, song.title),
    }
}

fn verb(written: &Written) -> &'static str {
    match written {
        Written::New => "Written",
        Written::Changed => "Updated",
        Written::Same => "Already up to date",
    }
}

pub fn folders_only(paths: &Paths) -> Vec<PathBuf> {
    music_folders(paths).into_iter().map(|(folder, _)| folder).collect()
}

fn music_folders(paths: &Paths) -> Vec<(PathBuf, Format)> {
    [Format::Lossless, Format::Atmos, Format::Aac]
        .into_iter()
        .filter_map(|format| Some((paths.save_dir(format)?, format)))
        .collect()
}

/// The app's index, with what changed since. It isn't saved, as the app may be running.
pub fn local_library(paths: &Paths) -> Library {
    let old = Library::load(&paths.library()).unwrap_or_default();
    let (songs, _) = library::scan(&music_folders(paths), &old.songs, |_| {});
    Library::new(songs)
}

/// "Playlists" in the lossless folder, unless another was given.
fn playlist_folder(args: &LocalArgs, paths: &Paths) -> Result<PathBuf, String> {
    if let Some(folder) = &args.playlist_dir {
        return Ok(folder.clone());
    }
    let music = paths.save_dir(Format::Lossless).filter(|dir| dir.is_dir());
    music.map(|dir| dir.join("Playlists")).ok_or_else(|| "The music folder isn't there. Use --playlist-dir".to_string())
}

fn check_files(args: &LocalArgs, place: Option<&Path>, paths: &Paths, stop: &AtomicBool) -> Result<ExitCode, String> {
    let places = match place {
        Some(place) => vec![place.canonicalize().map_err(|e| format!("Cannot open {}: {e}", place.display()))?],
        None => folders_only(paths),
    };
    let saved = paths.checks();
    let limit = AtomicUsize::new(check::WORKERS);
    let request = check::Request { places: &places, saved: &saved, again: args.recheck, stop, limit: &limit };
    let show_progress = io::stderr().is_terminal();
    let (mut done, mut all) = (0, 0);
    check::run(&request, |progress| {
        if show_progress {
            eprint!("\r\x1b[K");
        }
        match progress {
            Progress::Started { known, total } => {
                (done, all) = (known, total);
                if known > 0 && !args.recheck {
                    println!("{known} of {total} files didn't change since they were last checked");
                }
            }
            Progress::Checked { path, problem } => {
                done += 1;
                if let Some(problem) = problem {
                    println!("{}: {}", path.display(), problem.text());
                }
            }
        }
        if show_progress {
            eprint!("{done} of {all} checked");
            let _ = io::stderr().flush();
        }
    })?;
    if show_progress {
        eprintln!();
    }
    // All of them, as earlier ones may have scrolled away or be from an earlier check.
    let (_, damaged) = Checks::load(&saved)?.within(&places);
    println!("{done} of {all} files checked, {} damaged", damaged.len());
    for file in &damaged {
        println!("  {}: {}", file.path.display(), file.problem.text());
    }
    if stop.load(Ordering::Relaxed) {
        println!("Stopped. Run it again to carry on");
        return Ok(ExitCode::from(130));
    }
    Ok(if damaged.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// Save the damaged files as a list, such as for finding replacements. This checks nothing itself.
fn export_damaged(file: &Path, paths: &Paths) -> Result<ExitCode, String> {
    let (count, damaged) = Checks::load(&paths.checks())?.within(&folders_only(paths));
    if count == 0 {
        return Err("No files were checked yet. Run --check-files first".to_string());
    }
    let library = local_library(paths);
    if count < library.songs.len() {
        println!("Only {count} of {} files were checked so far. --check-files checks the rest", library.songs.len());
    }
    if damaged.is_empty() {
        println!("No damaged files found, so there is nothing to save");
        return Ok(ExitCode::SUCCESS);
    }
    let is_table = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("csv"));
    let list = damaged_list(&damaged, &library, is_table);
    let mut output = File::create_new(file).map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists => format!("{} is already there. Pick another name or remove it first", file.display()),
        _ => format!("Cannot create {}: {e}", file.display()),
    })?;
    output.write_all(list.as_bytes()).map_err(|e| format!("Cannot write {}: {e}", file.display()))?;
    println!("Saved {} damaged files to {}", damaged.len(), file.display());
    Ok(ExitCode::SUCCESS)
}

fn damaged_list(damaged: &[Damaged], library: &Library, is_table: bool) -> String {
    let mut list = String::new();
    if is_table {
        list.push_str("Artist,Title,Album,Format,Problem,File\r\n");
    }
    for file in damaged {
        let song = library.songs.binary_search_by(|song| song.path.cmp(&file.path)).ok().map(|at| &library.songs[at]);
        let problem = file.problem.text();
        // Files that aren't in the library, such as FLAC, only have a name.
        let name = file.path.file_stem().unwrap_or_default().to_string_lossy();
        if is_table {
            let [artist, title, album, format] = match song {
                Some(song) => [&song.artist, &song.title, &song.album, song.format().label()],
                None => ["", &name, "", ""],
            };
            let path = file.path.display().to_string();
            let fields = [artist, title, album, format, &problem, &path].map(csv_field);
            list.push_str(&format!("{}\r\n", fields.join(",")));
        } else {
            match song {
                Some(song) => {
                    let format = song.format().label();
                    list.push_str(&format!("{} - {} ({}) [{format}]: {problem}\n", song.artist, song.title, song.album));
                }
                None => list.push_str(&format!("{name}: {problem}\n")),
            }
        }
    }
    list
}

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) { format!("\"{}\"", text.replace('"', "\"\"")) } else { text.to_string() }
}

/// The files in these folders that are known to be damaged, if those are to be skipped.
fn damaged_files(args: &LocalArgs, folders: &[PathBuf], paths: &Paths) -> Result<HashSet<PathBuf>, String> {
    if !args.skip_damaged {
        return Ok(HashSet::new());
    }
    let (count, damaged) = Checks::load(&paths.checks())?.within(folders);
    if count == 0 {
        return Err("None of these files were checked yet. Run --check-files first".to_string());
    }
    Ok(damaged.into_iter().map(|file| file.path).collect())
}

impl Library {
    /// The file of a song, from this album if possible, and in lossless rather than AAC or Atmos,
    /// which fewer players can play. Files in `skip` don't count.
    fn find(&self, artist: &str, title: &str, album: &str, skip: &HashSet<PathBuf>) -> Option<&Song> {
        let album = plain(album);
        self.songs_called(artist, title).filter(|song| !skip.contains(&song.path)).min_by_key(|song| {
            let format = match song.format() {
                Format::Lossless => 0,
                Format::Aac => 1,
                _ => 2,
            };
            (plain(song.album_name()) != album, format)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::song;

    #[test]
    fn listing_damaged_files() {
        let library = Library::new(vec![song("Say \"One\", Two", "Album", 1, false)]);
        let problem = check::Problem::Short { decoded: 30.0, stated: 200.0 };
        let known = Damaged { path: library.songs[0].path.clone(), problem: problem.clone() };
        let other = Damaged { path: "/x/Other.flac".into(), problem };
        let damaged = [known, other];
        let table = damaged_list(&damaged, &library, true);
        let rows: Vec<&str> = table.split("\r\n").collect();
        assert_eq!(rows.len(), 4, "a header, two files and the end: {table}");
        assert!(rows[1].starts_with("Artist,\"Say \"\"One\"\", Two\",Album,Lossless,cut short: plays 0:30 of 3:20,"), "{table}");
        assert_eq!(rows[2], ",Other,,,cut short: plays 0:30 of 3:20,/x/Other.flac");
        let text = damaged_list(&damaged, &library, false);
        assert!(text.starts_with("Artist - Say \"One\", Two (Album) [Lossless]: cut short"), "{text}");
        assert!(text.ends_with("\nOther: cut short: plays 0:30 of 3:20\n"), "{text}");
    }

    #[test]
    fn finding_files() {
        let library = Library::new(vec![
            song("One", "Album", 1, true),
            song("One", "Album", 1, false),
            song("One", "Hits", 2, false),
            song("???", "Album", 1, false),
        ]);
        let none = HashSet::new();
        let found = library.find("artist", "ONE", "album", &none).unwrap();
        assert_eq!((found.album.as_str(), found.atmos), ("Album", false));
        assert_eq!(library.find("Artist", "One", "Hits", &none).unwrap().album, "Hits");
        assert!(library.find("Artist", "One", "Elsewhere", &none).is_some(), "any album will do");
        let skip = HashSet::from([found.path.clone()]);
        let other = library.find("artist", "one", "album", &skip).unwrap();
        assert!(other.atmos, "the good file of the same song");
        assert!(library.find("Other", "One", "Album", &none).is_none());
        assert!(library.find("Artist", "!!!", "Album", &none).is_none(), "not the one called ???");
        assert!(library.find("Artist", "???", "Album", &none).is_some());
    }
}
