//! The full screen app: connects the state in `app` to the terminal and background work.

mod app;
mod art;
mod ui;

use std::collections::{HashMap, HashSet, VecDeque};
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

use crate::check::{self, Checks};
use crate::config::{self, Paths};
use crate::download::{self, Format, JobState};
use crate::formats;
use crate::history::History;
use crate::import;
use crate::library::{self, Library};
use crate::login;
use crate::playlist;
use crate::search;
use crate::settings::{Convert, Settings};
use crate::wrapper::{self, Status, Wrapper};
use app::{Action, App, FormatCheck, Update, Window};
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
    wrapper: Option<Wrapper>,
    /// Running downloads, by job id.
    active: HashMap<usize, download::Handle>,
    sign_in: Option<login::Handle>,
    /// Abandoned wrapper processes that were already pointed out.
    reported: HashSet<i32>,
    was_slow: bool,
    /// The library scan that is running.
    scan: Option<JoinHandle<()>>,
    /// Set when the music folders may have changed.
    rescan: bool,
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

pub fn run(paths: Paths, interrupted: &AtomicBool) -> Result<(), String> {
    // A fresh log each session, so it can't grow forever.
    let _ = fs::write(paths.amdl_log(), "");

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
    // config.yaml has the last say on what amdl converts to. AAC is only known to us.
    let (convert, keep_original) = paths.conversion();
    app.keep_original = keep_original;
    if convert != Convert::Off || app.settings.convert != Convert::Aac {
        app.settings.convert = convert;
    }
    match Library::load(&paths.library()) {
        Ok(library) => app.library = Arc::new(library),
        Err(e) => app.add_error(e),
    }
    app.signed_in = !login::is_missing(&paths);
    app.has_token = paths.has_media_user_token();
    let mut worker = Worker {
        paths,
        wrapper: None,
        active: HashMap::new(),
        sign_in: None,
        reported: HashSet::new(),
        was_slow: false,
        scan: None,
        rescan: true,
        atmos: None,
        atmos_wish: None,
        album_search: None,
        file_check: None,
        check_limit: Arc::new(AtomicUsize::new(check::WORKERS)),
        sender,
    };
    app.file_check.missing_tool = check::missing_tool();
    worker.load_checks(&mut app);
    worker.start_wrapper(&mut app);
    if !app.signed_in && !app.settings.skip_sign_in {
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
            if let Some(wrapper) = &mut self.wrapper {
                let status = wrapper.poll();
                if status == Status::Ready && app.wrapper != Status::Ready {
                    let sender = self.sender.clone();
                    thread::spawn(move || {
                        wrapper::region().map(|region| sender.send(Update::Region(region)))
                    });
                }
                app.wrapper_note = wrapper.slow_note();
                let is_slow = app.wrapper_note.is_some();
                app.set_wrapper(status);
                if is_slow && !self.was_slow {
                    self.report_strays(app);
                }
                self.was_slow = is_slow;
            }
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
                    app.signed_in = !login::is_missing(&self.paths);
                    self.start_wrapper(app);
                }
            }
            if let Err(e) = app.history.save_if_changed(&self.paths.history()) {
                app.add_error(e);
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
                app.wrapper_log = tail(&self.paths.wrapper_log(), ui::LOG_LINES);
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
            Action::FindAlbums { request, songs, storefront } => {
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
            Action::SaveSettings { folders: new, settings, conversion } => {
                let result = match new {
                    Some([lossless, atmos]) => {
                        self.rescan = true;
                        self.paths.set_save_dirs(&lossless, &atmos)
                    }
                    None => Ok(()),
                };
                let result = result.and_then(|()| match conversion {
                    Some((convert, keep)) => self.paths.set_conversion(convert, keep),
                    None => Ok(()),
                });
                let result = result.and_then(|()| settings.save(&self.paths.settings()));
                let keep_original = self.paths.conversion().1;
                app.settings_saved(result, settings, folders(&self.paths), keep_original);
            }
            Action::CheckFiles { again, folders: new } => {
                if let Some([lossless, atmos]) = new {
                    let result = self.paths.set_save_dirs(&lossless, &atmos);
                    self.rescan = true;
                    if !app.check_folders_saved(result, folders(&self.paths)) {
                        return;
                    }
                }
                self.check_files(again, app);
            }
            Action::StopCheck => {
                if let Some((_, stop)) = &self.file_check {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            Action::RestartWrapper => self.start_wrapper(app),
            Action::SignIn { user, password } => {
                // A service from elsewhere would keep using the old login.
                let is_foreign = self.wrapper.as_mut().is_some_and(|w| {
                    !w.is_ours() && !matches!(w.poll(), Status::Failed(_))
                });
                if is_foreign {
                    let reason = "Another program started the wrapper. Close it first".to_string();
                    app.update(Update::SignIn(login::Event::Finished(Err(reason))));
                    return;
                }
                app.set_wrapper(Status::Starting);
                let sender = self.sender.clone();
                let send = move |event| {
                    let _ = sender.send(Update::SignIn(event));
                };
                let service = self.wrapper.take();
                self.sign_in = Some(login::start(&self.paths, service, user, password, send));
            }
            Action::SaveToken(token) => app.token_saved(self.paths.set_media_user_token(token.as_str())),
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
                self.in_background(move || {
                    Update::Imported(config::expand(&path).and_then(|path| import::read(&path, &storefront)))
                });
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
                app.file_check.set_known(count, damaged);
            }
            Err(e) => app.add_error(e),
        }
    }

    /// Look for damaged files in the background. This only reads the files that are there.
    fn check_files(&mut self, again: bool, app: &mut App) {
        if app.file_check.running.is_some() {
            return;
        }
        app.file_check.running = Some((0, 0));
        let stop = Arc::new(AtomicBool::new(false));
        let (places, saved) = (self.music_folders(), self.paths.checks());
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

    /// Ask amdl which songs have Atmos, for the album the highlight rests on. One at a time,
    /// and only with the wrapper ready, as amdl needs it to see the formats.
    fn check_atmos(&mut self, app: &mut App) {
        let wanted = app.atmos_wanted();
        let album_id = wanted.as_ref().map(|(id, _)| *id);
        if self.atmos_wish.map(|(id, _)| id) != album_id {
            self.atmos_wish = album_id.map(|id| (id, Instant::now()));
        }
        let is_free = self.atmos.as_ref().is_none_or(JoinHandle::is_finished);
        if !is_free || app.wrapper != Status::Ready || !app.signed_in {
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

    fn start_wrapper(&mut self, app: &mut App) {
        self.wrapper = None; // stop the old one before its replacement starts
        app.wrapper_note = None;
        self.was_slow = false;
        self.report_strays(app);
        if !app.signed_in {
            return; // it can't do anything yet
        }
        match Wrapper::spawn(&self.paths) {
            Ok(wrapper) => {
                self.wrapper = Some(wrapper);
                app.set_wrapper(Status::Starting);
            }
            Err(e) => app.set_wrapper(Status::Failed(e)),
        }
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
        self.scan = Some(thread::spawn(move || {
            let (songs, problems) = library::scan(&folders, &old.songs, |found| {
                let _ = sender.send(Update::Indexing(found));
            });
            let library = Library::new(songs);
            let mut problems = problems;
            if library.songs != old.songs
                && let Err(e) = library.save(&path)
            {
                problems.push(e);
            }
            let _ = sender.send(Update::Library { library: Arc::new(library), problems });
        }));
    }

    fn report_strays(&mut self, app: &mut App) {
        for stray in wrapper::find_strays() {
            if self.reported.insert(stray.pid) {
                app.add_error(stray.warning);
                app.notice = "Found an abandoned wrapper process. Ctrl+L explains".to_string();
            }
        }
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
            match download::start(&self.paths, job, send) {
                Ok(handle) => {
                    self.active.insert(id, handle);
                    app.set_job_state(id, JobState::Running);
                }
                Err(e) => app.set_job_state(id, JobState::Failed(e)),
            }
        }
    }
}

/// Look up the album of each song, one at a time, as Apple limits how fast it may be asked.
fn find_albums(
    request: usize,
    songs: &[(String, String)],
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
    for (done, (name, artist)) in songs.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        let mut found = search::song_album(name, artist, storefront);
        for time in PATIENCE {
            match &found {
                Err(e) if e.contains("limiting") => {
                    if !wait(time) {
                        return;
                    }
                    found = search::song_album(name, artist, storefront);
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
    let _ = sender.send(Update::Albums { request, albums, missing, errors });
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
        .map(|line| hide_tokens(&download::strip_controls(line)))
        .collect()
}

/// The wrapper logs the start of its login tokens. Keep them off the screen.
fn hide_tokens(line: &str) -> String {
    line.split(' ')
        .map(|word| {
            let name = word.split('=').next().unwrap_or_default();
            if word.contains('=') && matches!(name.trim_start_matches('('), "dev" | "music") {
                format!("{name}=<hidden>")
            } else {
                word.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_hidden() {
        assert_eq!(
            hide_tokens("[INFO ] token cache loaded (dev=abc... music=def...)"),
            "[INFO ] token cache loaded (dev=<hidden> music=<hidden>"
        );
        assert_eq!(hide_tokens("request: GET /key?id=1"), "request: GET /key?id=1");
    }
}
