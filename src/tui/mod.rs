//! The full screen app: connects the state in `app` to the terminal and background work.

mod app;
mod art;
mod ui;

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event as TerminalEvent, KeyEventKind,
};
use ratatui::crossterm::execute;

use crate::apple_library;
use crate::check::{self, Checks};
use crate::config::{self, Paths};
use crate::download::{self, Conversion, Format, JobState};
use crate::formats;
use crate::hiro::{self, Status};
use crate::history::History;
use crate::import;
use crate::library::{self, Library};
use crate::login;
use crate::playlist;
use crate::redownload;
use crate::search;
use crate::tags;
use crate::settings::Settings;
use app::{Action, App, FormatCheck, Update, Wanted, Window};
use art::Art;

const TICK: Duration = Duration::from_millis(100);
const LOG_REFRESH: Duration = Duration::from_millis(500);
/// How long the highlight must rest on a result before checking it for Atmos.
const ATMOS_DELAY: Duration = Duration::from_millis(700);

/// Puts the terminal back to normal, even after a panic.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        ratatui::restore();
    }
}

struct Worker {
    paths: Paths,
    /// Running downloads, by job id.
    active: HashMap<usize, download::Handle>,
    sign_in: Option<login::Handle>,
    /// The library scan that is running.
    scan: Option<JoinHandle<()>>,
    /// Set when the music folders may have changed.
    rescan: bool,
    /// Whether damaged files left set aside were looked for.
    recovered: bool,
    /// The Atmos check that is running.
    atmos: Option<JoinHandle<()>>,
    /// The album the highlight is on, and since when.
    atmos_wish: Option<(u64, Instant)>,
    /// Stops the running search for a playlist's albums.
    album_search: Option<Arc<AtomicBool>>,
    /// The check for damaged files that is running, and what stops it.
    file_check: Option<(JoinHandle<()>, Arc<AtomicBool>)>,
    /// How many files it may decode at once.
    check_limit: Arc<AtomicUsize>,
    sender: Sender<Update>,
}

/// Run the app, searching for `search` first if it is given.
pub fn run(paths: Paths, interrupted: &AtomicBool, search: Option<String>) -> Result<(), String> {
    // A fresh log each session, so it can't grow forever.
    let _ = fs::write(paths.downloads_log(), "");

    let (sender, updates) = mpsc::channel();
    let history_path = paths.history();
    let (history, history_error) = match History::load(&history_path) {
        Ok(history) => (history, None),
        Err(e) => (History::default(), Some(e)),
    };
    let mut app = App::new(paths.storefront(), history);
    if let Some(error) = history_error {
        app.add_error(error);
    }
    match Settings::load(&paths.settings()) {
        Ok(settings) => app.settings = settings,
        Err(e) => app.add_error(e),
    }
    app.folders = folders(&paths);
    if let Some(problem) = paths.config_problem() {
        app.add_error(problem);
        app.notice = "Your music folders can't be read. Ctrl+L says why".to_string();
    }
    match Library::load(&paths.library()) {
        Ok(library) => app.library = Arc::new(library),
        Err(e) => app.add_error(e),
    }
    app.signed_in = hiro::is_signed_in(&paths);
    app.set_hiro(hiro::status(&paths));
    let mut worker = Worker {
        paths,
        active: HashMap::new(),
        sign_in: None,
        scan: None,
        rescan: true,
        recovered: false,
        atmos: None,
        atmos_wish: None,
        album_search: None,
        file_check: None,
        check_limit: Arc::new(AtomicUsize::new(check::WORKERS)),
        sender,
    };
    app.file_check.missing_tool = check::missing_tool();
    worker.load_checks(&mut app);
    if let Some(text) = search {
        let action = app.search(text);
        worker.perform(action, &mut app);
    } else if !app.signed_in && !app.settings.skip_sign_in && app.hiro == Status::Ready {
        app.open(Window::SignIn);
    }

    let result = {
        let mut terminal =
            ratatui::try_init().map_err(|e| format!("Cannot set up the terminal: {e}"))?;
        let _guard = TerminalGuard;
        let mut art = Art::new(app.settings.covers);
        let _ = execute!(io::stdout(), EnableBracketedPaste);
        worker.event_loop(&mut terminal, &mut app, &mut art, &updates, interrupted)
    };

    println!("Stopping...");
    for active in worker.active.values() {
        active.cancel();
    }
    for (_, active) in worker.active.drain() {
        active.join();
    }
    if let Some(sign_in) = worker.sign_in.take() {
        sign_in.cancel();
        sign_in.join();
    }
    // It saves what it found so far.
    if let Some((check, stop)) = worker.file_check.take() {
        stop.store(true, Ordering::Relaxed);
        let _ = check.join();
    }
    // Take in how the last job ended before calling the rest unfinished.
    for update in updates.try_iter() {
        app.update(update);
    }
    app.cancel_pending();
    if let Err(e) = app.history.save_if_changed(&history_path) {
        eprintln!("{e}");
    }
    drop(worker);
    result.map_err(|e| format!("Terminal error: {e}"))
}

impl Worker {
    fn event_loop(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        app: &mut App,
        art: &mut Art,
        updates: &Receiver<Update>,
        interrupted: &AtomicBool,
    ) -> io::Result<()> {
        let mut log_read: Option<Instant> = None;
        while !interrupted.load(Ordering::Relaxed) {
            for update in updates.try_iter() {
                let signed_in = matches!(update, Update::SignIn(login::Event::Finished(_)));
                // Files may have been replaced, and other folders chosen.
                let checks_changed = matches!(update, Update::Library { .. } | Update::FileCheckEnded(_));
                app.update(update);
                if checks_changed && app.file_check.running.is_none() {
                    self.load_checks(app);
                }
                if signed_in {
                    if let Some(sign_in) = self.sign_in.take() {
                        sign_in.join();
                    }
                    app.signed_in = hiro::is_signed_in(&self.paths);
                    // The country of the account that signed in.
                    app.storefront = self.paths.storefront();
                }
            }
            if let Err(e) = app.history.save_if_changed(&self.paths.history()) {
                app.add_error(e);
            }
            if !app.file_check.verify.is_empty() && app.file_check.running.is_none() {
                let files = std::mem::take(&mut app.file_check.verify);
                if app.file_check.missing_tool.is_none() {
                    self.check_files(files, true, app);
                }
            }
            self.start_jobs(app);
            if self.rescan && self.scan.as_ref().is_none_or(JoinHandle::is_finished) {
                self.scan_library(app);
            }
            self.check_atmos(app);
            // Downloads need the disk more.
            let limit = if self.active.is_empty() { check::WORKERS } else { 1 };
            self.check_limit.store(limit, Ordering::Relaxed);
            art.set_mode(app.settings.covers);
            if app.window() == Some(Window::Logs) && log_read.is_none_or(|at| at.elapsed() > LOG_REFRESH) {
                app.hiro_log = tail(&self.paths.hiro_log(), ui::LOG_LINES);
                log_read = Some(Instant::now());
            }

            app.cover_note = art.note();
            let cover = art.get(app.wanted_cover());
            terminal.draw(|frame| ui::draw(frame, app, cover))?;

            if !event::poll(TICK)? {
                continue;
            }
            // Take everything that's waiting, so fast typing doesn't redraw per key.
            loop {
                let action = match event::read()? {
                    TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
                    TerminalEvent::Paste(text) => app.paste(&text),
                    _ => None,
                };
                if let Some(action) = action {
                    if action == Action::Quit {
                        return Ok(());
                    }
                    self.perform(action, app);
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        Ok(())
    }

    fn perform(&mut self, action: Action, app: &mut App) {
        match action {
            Action::Quit => {}
            Action::Search { request, text } => {
                let storefront = app.storefront.clone();
                self.in_background(move || {
                    let (items, errors) = search::search(&text, &storefront);
                    Update::Results { request, artist: None, items, errors }
                });
            }
            Action::Artist { request, artist_id, storefront } => {
                self.in_background(move || {
                    let (name, items, errors) = search::artist_page(&artist_id, &storefront);
                    Update::Results { request, artist: Some(name), items, errors }
                });
            }
            Action::FetchTitles(links) => {
                self.in_background(move || {
                    let titles = links
                        .into_iter()
                        .filter_map(|link| Some((search::title(&link)?, link.url)))
                        .collect();
                    Update::Titles(titles)
                });
            }
            Action::Songs { request, album_id, storefront } => {
                self.in_background(move || Update::Songs {
                    request,
                    songs: search::album_songs(&album_id, &storefront),
                });
            }
            Action::Playlist { request, url } => {
                let paths = self.paths.clone();
                self.in_background(move || Update::Playlist { request, result: playlist::list(&paths, &url) });
            }
            Action::FindAlbums { request, songs, storefront, .. } => {
                self.cancel_album_search();
                let cancelled = Arc::new(AtomicBool::new(false));
                self.album_search = Some(cancelled.clone());
                let sender = self.sender.clone();
                thread::spawn(move || find_albums(request, &songs, &storefront, &sender, &cancelled));
            }
            Action::CancelAlbums => self.cancel_album_search(),
            Action::CancelDownloads(ids) => {
                for active in ids.iter().filter_map(|id| self.active.get(id)) {
                    active.cancel();
                }
            }
            Action::SaveSettings { folders: new, settings } => {
                let result = match new {
                    Some([lossless, atmos]) => {
                        self.rescan = true;
                        self.paths.set_save_dirs(&lossless, &atmos)
                    }
                    None => Ok(()),
                };
                let result = result.and_then(|()| settings.save(&self.paths.settings()));
                app.settings_saved(result, settings, folders(&self.paths));
            }
            Action::CheckFiles { again, folders: new } => {
                if let Some([lossless, atmos]) = new {
                    let result = self.paths.set_save_dirs(&lossless, &atmos);
                    self.rescan = true;
                    if !app.check_folders_saved(result, folders(&self.paths)) {
                        return;
                    }
                }
                self.check_files(self.music_folders(), again, app);
            }
            Action::Redownload { albums, storefront } => {
                self.in_background(move || {
                    let (plans, problems) = redownload::plan(&albums, &storefront, &AtomicBool::new(false), |_| {});
                    Update::Redownload { plans, problems }
                });
            }
            Action::IgnoreDamaged { files, ignored } => {
                let places = if files.is_empty() { self.music_folders() } else { files };
                if let Err(e) = check::set_ignored(&self.paths.checks(), &places, ignored) {
                    app.add_error(e);
                }
                self.load_checks(app);
            }
            Action::StopCheck => {
                if let Some((_, stop)) = &self.file_check {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            Action::CheckHiro => app.set_hiro(hiro::status(&self.paths)),
            Action::SignIn { user, password } => {
                if let Status::Failed(reason) = hiro::status(&self.paths) {
                    app.update(Update::SignIn(login::Event::Finished(Err(reason))));
                    return;
                }
                let sender = self.sender.clone();
                let send = move |event| {
                    let _ = sender.send(Update::SignIn(event));
                };
                self.sign_in = Some(login::start(&self.paths, user, password, send));
            }
            Action::SubmitCode(code) => {
                if let Some(Err(e)) = self.sign_in.as_ref().map(|s| s.submit_code(&code)) {
                    app.add_error(e);
                }
            }
            Action::CancelSignIn => {
                if let Some(sign_in) = &self.sign_in {
                    sign_in.cancel();
                }
            }
            Action::Import(path) => {
                let storefront = app.storefront.clone();
                self.in_background(move || read_import(&path, &storefront));
            }
        }
    }

    fn music_folders(&self) -> Vec<PathBuf> {
        let formats = [Format::Lossless, Format::Atmos, Format::Aac];
        formats.into_iter().filter_map(|format| self.paths.save_dir(format)).collect()
    }

    /// Show what earlier checks for damaged files found.
    fn load_checks(&self, app: &mut App) {
        match Checks::load(&self.paths.checks()) {
            Ok(checks) => {
                let (count, damaged) = checks.within(&self.music_folders());
                app.file_check.ignored = checks.ignored(&self.music_folders());
                app.file_check.set_known(count, damaged);
            }
            Err(e) => app.add_error(e),
        }
    }

    /// Look for damaged files in the background. This only reads the files that are there.
    fn check_files(&mut self, places: Vec<PathBuf>, again: bool, app: &mut App) {
        if app.file_check.running.is_some() {
            return;
        }
        app.file_check.running = Some((0, 0));
        let stop = Arc::new(AtomicBool::new(false));
        let saved = self.paths.checks();
        let (stop_it, limit, sender) = (stop.clone(), self.check_limit.clone(), self.sender.clone());
        let check = thread::spawn(move || {
            let request = check::Request { places: &places, saved: &saved, again, stop: &stop_it, limit: &limit };
            let result = check::run(&request, |progress| {
                let _ = sender.send(Update::FileCheck(progress));
            });
            let _ = sender.send(Update::FileCheckEnded(result));
        });
        self.file_check = Some((check, stop));
    }

    /// Ask Hiro which songs have Atmos, for the album the highlight rests on. One at a time, and
    /// only once signed in, as Hiro needs that to see the formats.
    fn check_atmos(&mut self, app: &mut App) {
        let wanted = app.atmos_wanted();
        let album_id = wanted.as_ref().map(|(id, _)| *id);
        if self.atmos_wish.map(|(id, _)| id) != album_id {
            self.atmos_wish = album_id.map(|id| (id, Instant::now()));
        }
        let is_free = self.atmos.as_ref().is_none_or(JoinHandle::is_finished);
        if !is_free || app.hiro != Status::Ready || !app.signed_in {
            return;
        }
        let is_due = app.window() == Some(Window::Songs)
            || self.atmos_wish.is_some_and(|(_, since)| since.elapsed() >= ATMOS_DELAY);
        // The rest of the results are checked in the background, but not while downloading, as
        // both ask Apple for a lot.
        let is_downloading = app.jobs.iter().any(|job| job.state.is_running());
        let target = match wanted {
            Some(wanted) if is_due => Some(wanted),
            Some(_) => None,
            None if is_downloading => None,
            None => app.next_unchecked(),
        };
        let Some((album_id, url)) = target else { return };
        app.checks.insert(album_id, FormatCheck::Checking);
        let (paths, sender) = (self.paths.clone(), self.sender.clone());
        self.atmos = Some(thread::spawn(move || {
            let result = formats::check(&paths, &url);
            let _ = sender.send(Update::Formats { album_id, result });
        }));
    }

    fn cancel_album_search(&mut self) {
        if let Some(cancelled) = self.album_search.take() {
            cancelled.store(true, Ordering::Relaxed);
        }
    }

    fn in_background(&self, work: impl FnOnce() -> Update + Send + 'static) {
        let sender = self.sender.clone();
        thread::spawn(move || {
            let _ = sender.send(work());
        });
    }

    /// Look through the music folders again in the background. Only new and changed files are
    /// read, so after the first time this takes a moment.
    fn scan_library(&mut self, app: &App) {
        self.rescan = false;
        let folders: Vec<_> = [Format::Lossless, Format::Atmos, Format::Aac]
            .into_iter()
            .filter_map(|format| Some((self.paths.save_dir(format)?, format)))
            .collect();
        let (old, path, sender) = (app.library.clone(), self.paths.library(), self.sender.clone());
        let (mark_atmos, checks) = (app.settings.atmos_album, self.paths.checks());
        let recover = !std::mem::replace(&mut self.recovered, true);
        self.scan = Some(thread::spawn(move || {
            if recover {
                let dirs: Vec<PathBuf> = folders.iter().map(|(dir, _)| dir.clone()).collect();
                let notes = redownload::recover(&dirs, redownload::LEFTOVER_AGE);
                if !notes.is_empty() {
                    let _ = sender.send(Update::Leftovers(notes));
                }
            }
            let (songs, problems) = library::scan(&folders, &old.songs, |found| {
                let _ = sender.send(Update::Indexing(found));
            });
            let mut songs = songs;
            let library = Library::new(songs.clone());
            let mut problems = problems;
            if library.songs != old.songs
                && let Err(e) = library.save(&path)
            {
                problems.push(e);
            }
            let _ = sender.send(Update::Library { library: Arc::new(library), problems });
            if !mark_atmos {
                return;
            }
            // Atmos songs from before their albums were marked, once.
            let (marked, mut problems, changed) = tags::mark_library(&mut songs, |_| {});
            if marked == 0 && problems.is_empty() {
                return;
            }
            if let Err(e) = check::restamp(&checks, &changed) {
                problems.push(e);
            }
            let library = Library::new(songs);
            if let Err(e) = library.save(&path) {
                problems.push(e);
            }
            if marked > 0 {
                let plural = if marked == 1 { "" } else { "s" };
                problems.push(format!("named the albums of {marked} Atmos song{plural} \"Album (Atmos)\""));
            }
            let _ = sender.send(Update::Library { library: Arc::new(library), problems });
        }));
    }

    fn start_jobs(&mut self, app: &mut App) {
        let ended: Vec<usize> =
            self.active.keys().copied().filter(|id| !app.jobs[*id].state.is_running()).collect();
        for id in ended {
            if let Some(handle) = self.active.remove(&id) {
                handle.join();
                self.rescan = true;
            }
        }
        while let Some(job) = app.next_job() {
            let id = job.id;
            let sender = self.sender.clone();
            let send = move |event| {
                let _ = sender.send(Update::Download { id, event });
            };
            let conversion = Conversion::from_settings(&app.settings);
            match download::start(&self.paths, job, conversion, &[], send) {
                Ok(handle) => {
                    self.active.insert(id, handle);
                    app.set_job_state(id, JobState::Running);
                }
                Err(e) => app.set_job_state(id, JobState::Failed(e)),
            }
        }
    }
}

/// Look up each song and its album, one at a time, as Apple limits how fast it may be asked.
fn find_albums(
    request: usize,
    songs: &[Wanted],
    storefront: &str,
    sender: &Sender<Update>,
    cancelled: &AtomicBool,
) {
    const PATIENCE: [Duration; 2] = [Duration::from_secs(30), Duration::from_secs(60)];
    // Waits, unless the search is called off meanwhile.
    let wait = |time: Duration| {
        let until = Instant::now() + time;
        while Instant::now() < until && !cancelled.load(Ordering::Relaxed) {
            thread::sleep(TICK);
        }
        !cancelled.load(Ordering::Relaxed)
    };
    let (mut albums, mut missing, mut errors) = (Vec::new(), Vec::new(), Vec::new());
    for (done, Wanted { name, artist, album }) in songs.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        let mut found = search::find_song(name, artist, album, storefront);
        for time in PATIENCE {
            match &found {
                Err(e) if e.contains("limiting") => {
                    if !wait(time) {
                        return;
                    }
                    found = search::find_song(name, artist, album, storefront);
                }
                _ => break,
            }
        }
        match found {
            Ok(Some(album)) => albums.push(album),
            Ok(None) => missing.push(format!("{name} by {artist}")),
            Err(e) => {
                missing.push(format!("{name} by {artist}"));
                if !errors.contains(&e) {
                    errors.push(e);
                }
            }
        }
        if sender.send(Update::FindingAlbums { request, done: done + 1 }).is_err() {
            return;
        }
    }
    let _ = sender.send(Update::Albums { request, found: albums, missing, errors });
}

/// A file of links, or the library Apple's Music app exports, with its playlists.
fn read_import(path: &str, storefront: &str) -> Update {
    let path = match config::expand(path) {
        Ok(path) => path,
        Err(e) => return Update::Imported(Err(e)),
    };
    let mut start = [0u8; 512];
    let read = File::open(&path).and_then(|mut file| file.read(&mut start)).unwrap_or(0);
    let start = String::from_utf8_lossy(&start[..read]);
    if start.trim_start().starts_with("<?xml") && start.contains("<plist") {
        return Update::LibraryPlaylists(apple_library::read(&path));
    }
    Update::Imported(import::read(&path, storefront))
}

/// Where music is saved, as shown in the settings.
fn folders(paths: &Paths) -> [String; 2] {
    [Format::Lossless, Format::Atmos]
        .map(|format| paths.save_dir(format).map(|dir| dir.display().to_string()).unwrap_or_default())
}

/// The last few lines of a file, without reading all of it.
fn tail(path: &Path, lines: usize) -> VecDeque<String> {
    const MAX_BYTES: u64 = 16 * 1024;
    let mut bytes = Vec::new();
    if let Ok(mut file) = File::open(path) {
        let length = file.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = file.seek(SeekFrom::Start(length.saturating_sub(MAX_BYTES)));
        let _ = file.read_to_end(&mut bytes);
    }
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..]
        .iter()
        .copied()
        .map(download::strip_controls)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_exports_are_told_from_lists_of_links() {
        let dir = std::env::temp_dir().join(format!("rs-rip-import-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (export, list) = (dir.join("Library.xml"), dir.join("list.txt"));
        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Tracks</key><dict>
<key>7</key><dict><key>Track ID</key><integer>7</integer><key>Name</key><string>One</string><key>Artist</key><string>A</string></dict>
</dict><key>Playlists</key><array>
<dict><key>Name</key><string>Mix</string><key>Playlist Items</key><array><dict><key>Track ID</key><integer>7</integer></dict></array></dict>
</array></dict></plist>"#;
        fs::write(&export, plist).unwrap();
        fs::write(&list, "https://music.apple.com/us/album/name/1234567\n").unwrap();
        let from_export = read_import(export.to_str().unwrap(), "us");
        let from_list = read_import(list.to_str().unwrap(), "us");
        fs::remove_dir_all(&dir).unwrap();

        let Update::LibraryPlaylists(Ok(playlists)) = from_export else { panic!() };
        assert_eq!((playlists[0].name.as_str(), playlists[0].tracks[0].name.as_str()), ("Mix", "One"));
        let Update::Imported(Ok((links, _))) = from_list else { panic!() };
        assert_eq!(links.len(), 1);
    }
}
