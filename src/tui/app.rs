//! What the app knows and how it reacts to keys. No drawing and no I/O.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::ui::LOG_LINES;
use crate::apple_library::Playlist;
use crate::check::{self, Damaged, Problem};
use crate::formats;
use crate::download::{self, Format, Job, JobState, PICKED_MARK, Progress, SongResult};
use crate::history::{History, Record};
use crate::library::{self, AlbumHave, Have, Library};
use crate::link::{self, Link};
use crate::playlist;
use crate::redownload;
use crate::login::{self, CODE_LENGTH, CODE_TIMEOUT, Secret};
use crate::search::{Item, Kind, Track};
use crate::settings::{Convert, Covers, Settings};
use crate::hiro::Status;

/// How many downloads run at once, with parallel downloads on.
pub const MAX_RUNNING: usize = 3;
/// How long after Apple last limited requests downloads stay one at a time.
const RELAX: Duration = Duration::from_secs(5 * 60);
/// How many results are checked for Atmos by themselves.
const CHECKED_RESULTS: usize = 25;
/// Queuing this many downloads at once is a big batch, worth a warning.
pub const BIG_BATCH: usize = 10;
/// How long to wait before trying a failed download again, and how many times.
const RETRY_WAITS: [Duration; RETRIES as usize] = [Duration::from_secs(10), Duration::from_secs(30)];
pub const RETRIES: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Choice {
    Lossless,
    Atmos,
    Both,
}

impl Choice {
    pub const ALL: [(Choice, &str); 3] =
        [(Choice::Lossless, "Lossless"), (Choice::Atmos, "Atmos"), (Choice::Both, "Both")];

    fn next(self) -> Self {
        match self {
            Choice::Lossless => Choice::Atmos,
            Choice::Atmos => Choice::Both,
            Choice::Both => Choice::Lossless,
        }
    }

    /// Like `next`, but stopping at the ends, as for keys that point a way.
    fn step(self, forward: bool) -> Self {
        match (self, forward) {
            (Choice::Lossless, true) | (Choice::Both, false) => Choice::Atmos,
            (Choice::Atmos, true) | (Choice::Both, true) => Choice::Both,
            (Choice::Atmos, false) | (Choice::Lossless, false) => Choice::Lossless,
        }
    }

    /// `stereo` is what stands in for lossless: Lossless itself, or AAC.
    fn formats(self, stereo: Format) -> Vec<Format> {
        match self {
            Choice::Lossless => vec![stereo],
            Choice::Atmos => vec![Format::Atmos],
            Choice::Both => vec![stereo, Format::Atmos],
        }
    }
}

/// Work for the event loop to carry out.
#[derive(Debug, PartialEq)]
pub enum Action {
    Quit,
    Search { request: usize, text: String },
    Artist { request: usize, artist_id: String, storefront: String },
    FetchTitles(Vec<Link>),
    /// List the songs on an album.
    Songs { request: usize, album_id: String, storefront: String },
    /// List the songs of a playlist.
    Playlist { request: usize, url: String },
    /// Find these songs and their albums. `whole` gets the whole albums, otherwise the songs.
    FindAlbums { request: usize, songs: Vec<Wanted>, storefront: String, whole: bool },
    /// Stop finding them.
    CancelAlbums,
    /// Cancel the running jobs with these ids.
    CancelDownloads(Vec<usize>),
    /// The folders are for lossless and Atmos, if they were edited.
    SaveSettings { folders: Option<[String; 2]>, settings: Settings },
    /// See whether Hiro can be run now.
    CheckHiro,
    SignIn { user: String, password: Secret },
    SubmitCode(String),
    CancelSignIn,
    /// Read a list of links from this file.
    Import(String),
    /// Look for damaged files in the music folders, after saving these folders if they changed.
    /// `again` includes files that didn't change since they were checked.
    CheckFiles { again: bool, folders: Option<[String; 2]> },
    StopCheck,
    /// Find damaged songs on Apple Music, to download them again.
    Redownload { albums: Vec<redownload::Album>, storefront: String },
    /// Stop listing these damaged files, as they play fine, or with `ignored` false, list again
    /// all that were.
    IgnoreDamaged { files: Vec<PathBuf>, ignored: bool },
}

/// A song to find on Apple Music, by its name, artist and, if known, album.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Wanted {
    pub name: String,
    pub artist: String,
    pub album: String,
}

/// The playlists of a library that Apple's Music app exported, to choose from.
#[derive(Debug, Default)]
pub struct MyPlaylists {
    pub playlists: Vec<Playlist>,
    /// Only playlists whose names have this in them are listed.
    pub filter: String,
    /// Of the listed ones.
    pub selected: usize,
}

impl MyPlaylists {
    /// The listed playlists, by their place among all of them.
    pub fn listed(&self) -> Vec<usize> {
        let filter = library::plain(&self.filter);
        let names = self.playlists.iter().map(|p| library::plain(&p.name));
        names.enumerate().filter(|(_, name)| name.contains(&filter)).map(|(i, _)| i).collect()
    }
}

/// Something that happened in the background.
pub enum Update {
    Results {
        request: usize,
        /// Set when these are one artist's songs and albums.
        artist: Option<String>,
        items: Vec<Item>,
        errors: Vec<String>,
    },
    Songs { request: usize, songs: Result<Vec<Track>, String> },
    /// A playlist's name and songs.
    Playlist { request: usize, result: Result<(String, Vec<playlist::Song>), String> },
    /// How many songs' albums were looked for so far.
    FindingAlbums { request: usize, done: usize },
    /// The albums of a playlist's songs with each song's id, the songs that weren't found, and
    /// what went wrong.
    Albums { request: usize, found: Vec<(Item, String)>, missing: Vec<String>, errors: Vec<String> },
    /// The playlists in an exported library.
    LibraryPlaylists(Result<Vec<Playlist>, String>),
    /// Names for pasted links, with their URLs.
    Titles(Vec<(String, String)>),
    Download { id: usize, event: download::Event },
    SignIn(login::Event),
    /// How many songs were found so far by the library scan.
    Indexing(usize),
    /// The scan finished. Files it couldn't read are listed.
    Library { library: Arc<Library>, problems: Vec<String> },
    /// The links in a list file, and the lines that weren't links.
    Imported(Result<(Vec<Link>, Vec<String>), String>),
    /// Which songs of an album have Atmos, and their resolutions.
    Formats { album_id: u64, result: Result<Vec<formats::Track>, String> },
    FileCheck(check::Progress),
    /// The check for damaged files ended or was stopped.
    FileCheckEnded(Result<(), String>),
    /// Downloads that replace damaged files, and the songs that can't be got again.
    Redownload { plans: Vec<redownload::Plan>, problems: Vec<String> },
    /// Damaged files left set aside by downloads that never ended.
    Leftovers(Vec<String>),
}

/// The check for damaged files.
#[derive(Debug, Default)]
pub struct FileCheck {
    /// How many files are done, of how many, while it runs.
    pub running: Option<(usize, usize)>,
    pub stopping: bool,
    /// How many files in the music folders were ever checked.
    pub checked: usize,
    /// Sorted by path.
    pub damaged: Vec<Damaged>,
    pub selected: usize,
    pub error: String,
    /// A program it needs that isn't installed.
    pub missing_tool: Option<&'static str>,
    /// New files that replaced damaged ones, to check once nothing else is being checked.
    pub verify: Vec<PathBuf>,
    /// How many damaged files were said to play fine, so they aren't listed.
    pub ignored: usize,
}

impl FileCheck {
    /// Take in the result of one file, which replaces what was known about it.
    fn add(&mut self, path: PathBuf, problem: Option<Problem>) {
        match (self.damaged.binary_search_by(|d| d.path.cmp(&path)), problem) {
            (Ok(at), Some(problem)) => self.damaged[at].problem = problem,
            (Ok(at), None) => {
                self.damaged.remove(at);
                if at < self.selected || self.selected == self.damaged.len() {
                    self.selected = self.selected.saturating_sub(1);
                }
            }
            (Err(at), Some(problem)) => {
                // The highlight stays on its file, unless it's still at the top.
                if at <= self.selected && self.selected > 0 {
                    self.selected += 1;
                }
                self.damaged.insert(at, Damaged { path, problem });
            }
            (Err(_), None) => {}
        }
    }

    pub fn is_damaged(&self, path: &Path) -> bool {
        self.damaged.binary_search_by(|d| d.path.as_path().cmp(path)).is_ok()
    }

    /// What was saved about the music folders.
    pub fn set_known(&mut self, checked: usize, damaged: Vec<Damaged>) {
        self.checked = checked;
        self.damaged = damaged;
        self.selected = self.selected.min(self.damaged.len().saturating_sub(1));
    }
}

/// What is known about the formats of an album's songs.
#[derive(Debug, Clone, PartialEq)]
pub enum FormatCheck {
    Checking,
    Known(Vec<formats::Track>),
    Failed,
}

/// What to get of an artist with Ctrl+A.
#[derive(Debug, Clone, PartialEq)]
pub struct Discography {
    /// Albums, singles and EPs, skipping clean versions, skipping what's in the library.
    pub options: [bool; 4],
    pub focus: usize,
}

impl Default for Discography {
    fn default() -> Self {
        Self { options: [true; 4], focus: 0 }
    }
}

/// What of a result is in the library already.
#[derive(Debug, PartialEq)]
pub enum Owned {
    Nothing,
    Song(Have),
    /// How many songs of how many.
    Album(AlbumHave, usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Window {
    Results,
    /// The songs on an album.
    Songs,
    /// Every song of one download.
    Details,
    Settings,
    /// Asks about pasted links.
    Confirm,
    /// Running downloads with all their songs, then the history.
    Downloads,
    /// Asks for a file of links.
    Import,
    /// The playlists of an exported library.
    MyPlaylists,
    /// Asks what to get of an artist.
    Discography,
    /// Explains that few players can play Atmos, after getting only Atmos.
    AtmosOnly,
    /// Suggests downloading one at a time, after queuing a lot at once.
    BigBatch,
    Logs,
    /// The damaged files that were found, and how looking for more is going.
    Damaged,
    SignIn,
}

#[derive(Debug, PartialEq)]
pub enum Stage {
    Form,
    Working(&'static str),
    /// Waiting for a two-factor code since this time.
    Code(Instant),
    Done,
}

/// A field of the sign-in form.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Field {
    User,
    Password,
}

impl Field {
    fn other(self) -> Self {
        match self {
            Field::User => Field::Password,
            Field::Password => Field::User,
        }
    }
}

pub struct SignIn {
    pub stage: Stage,
    pub user: String,
    pub password: Secret,
    pub field: Field,
    pub code: String,
    pub error: String,
}

impl SignIn {
    fn new() -> Self {
        Self {
            stage: Stage::Form,
            user: String::new(),
            password: Secret::default(),
            field: Field::User,
            code: String::new(),
            error: String::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self.stage, Stage::Working(_) | Stage::Code(_))
    }

    /// Time left to enter the code.
    pub fn time_left(&self) -> Duration {
        match self.stage {
            Stage::Code(since) => CODE_TIMEOUT.saturating_sub(since.elapsed()),
            _ => Duration::ZERO,
        }
    }

    fn insert(&mut self, text: &str) {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        match self.stage {
            Stage::Form if self.field == Field::Password => self.password.push_str(&text),
            Stage::Form => self.user.push_str(text.trim()),
            Stage::Code(_) => {
                self.code.extend(text.chars().filter(char::is_ascii_digit));
                self.code.truncate(CODE_LENGTH);
            }
            _ => {}
        }
    }

    fn backspace(&mut self) {
        match self.stage {
            Stage::Form if self.field == Field::Password => self.password.pop(),
            Stage::Form => drop(self.user.pop()),
            Stage::Code(_) => drop(self.code.pop()),
            _ => {}
        }
    }

    fn enter(&mut self) -> Option<Action> {
        match self.stage {
            Stage::Form if self.field == Field::User && self.password.as_str().is_empty() => {
                self.field = Field::Password;
                None
            }
            Stage::Form => {
                if let Err(e) = login::check(&self.user, &self.password) {
                    self.error = e;
                    return None;
                }
                self.error.clear();
                self.stage = Stage::Working("Signing in...");
                let password = std::mem::take(&mut self.password);
                Some(Action::SignIn { user: self.user.clone(), password })
            }
            Stage::Code(_) if self.code.len() == CODE_LENGTH => {
                self.stage = Stage::Working("Checking the code...");
                Some(Action::SubmitCode(std::mem::take(&mut self.code)))
            }
            _ => None,
        }
    }
}

/// Choosing songs from an album or a playlist.
pub struct SongPicker {
    pub album: Item,
    link: Link,
    pub songs: Vec<Track>,
    pub ticked: Vec<bool>,
    /// Which formats of each song are in the library.
    pub have: Vec<Have>,
    pub selected: usize,
    pub loading: bool,
    pub problem: String,
    /// How many of how many songs' albums were looked for, while that's going on.
    pub finding: Option<(usize, usize)>,
    /// Whether that is to get whole albums, rather than the songs.
    pub whole_albums: bool,
    /// For a playlist from an exported library, each song's album. These have no link, so
    /// their songs are found on Apple Music one by one.
    pub from_file: Option<Vec<String>>,
}

impl SongPicker {
    pub fn is_playlist(&self) -> bool {
        self.link.kind == "playlist"
    }

    pub fn ticked_count(&self) -> usize {
        self.ticked.iter().filter(|t| **t).count()
    }

    /// Whether to get the whole album, including anything Apple didn't list.
    pub fn is_whole_album(&self) -> bool {
        self.ticked.iter().all(|t| *t)
    }
}

/// A pasted link waiting for an answer.
pub struct Pasted {
    pub link: Link,
    pub title: Option<String>,
}

pub struct SettingsForm {
    pub folders: [String; 2],
    pub confirm_paste: bool,
    pub covers: Covers,
    pub parallel: bool,
    pub atmos_album: bool,
    pub convert: Convert,
    pub keep_original: bool,
    /// The folders, then checking files, the toggle, the covers, parallel downloads, marking Atmos
    /// albums, what to convert to and keeping originals.
    pub focus: usize,
    pub error: String,
}

impl SettingsForm {
    pub const CHECK_FILES: usize = 2;
    pub const CONFIRM_PASTE: usize = 3;
    pub const COVERS: usize = 4;
    pub const PARALLEL: usize = 5;
    pub const ATMOS_ALBUM: usize = 6;
    pub const CONVERT: usize = 7;
    pub const KEEP_ORIGINAL: usize = 8;
    const FIELDS: usize = 9;
}

/// Which download a row is about: its link and any songs picked from it.
pub type Key = (String, Vec<String>);

/// One line in the downloads list, covering every format of the same thing.
pub struct Row<'a> {
    pub title: &'a str,
    /// Only the ones that are running or waiting.
    pub jobs: Vec<&'a Job>,
    /// Finished formats, newest first.
    pub records: Vec<&'a Record>,
    url: &'a str,
    picked: &'a [String],
}

/// A part of the opened downloads list that takes up one line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Part {
    Download,
    /// Why it went wrong.
    Reason,
    /// One format of a running download.
    Heading(Format),
    Song(Format, usize),
    /// How many songs haven't started.
    Left(Format),
}

/// The highlighted line in the downloads window.
struct Place {
    key: Key,
    part: Part,
    /// Where it was last, in case it disappears.
    line: usize,
}

impl Row<'_> {
    fn parts(&self) -> Vec<Part> {
        let mut parts = vec![Part::Download];
        if self.jobs.is_empty() && self.records.iter().any(|r| r.state.is_problem()) {
            parts.push(Part::Reason);
        }
        // Every format that is still to come, with the songs of running ones under it.
        for job in &self.jobs {
            parts.push(Part::Heading(job.format));
            if !job.state.is_running() {
                continue;
            }
            let listed = job.progress.songs.len();
            parts.extend((0..listed).map(|song| Part::Song(job.format, song)));
            if job.progress.total > listed {
                parts.push(Part::Left(job.format));
            }
        }
        parts
    }

    /// The lines drawn in front of a part to show where it is in the tree: under the download,
    /// and for songs, under their format.
    pub fn branches(&self, part: Part) -> String {
        let parts = self.parts();
        let Some(at) = parts.iter().position(|p| *p == part) else { return String::new() };
        let format_of = |part: &Part| match part {
            Part::Heading(f) | Part::Song(f, _) | Part::Left(f) => Some(*f),
            Part::Download | Part::Reason => None,
        };
        let is_last_heading = |format: Format| {
            let heading = parts.iter().position(|p| *p == Part::Heading(format));
            !parts.iter().skip(heading.map_or(0, |h| h + 1)).any(|p| matches!(p, Part::Heading(_)))
        };
        match part {
            Part::Download => String::new(),
            Part::Reason => "└─ ".to_string(),
            Part::Heading(format) => (if is_last_heading(format) { "└─ " } else { "├─ " }).to_string(),
            Part::Song(format, _) | Part::Left(format) => {
                let trunk = if is_last_heading(format) { "   " } else { "│  " };
                let is_last = parts.get(at + 1).is_none_or(|next| format_of(next) != Some(format) || *next == Part::Heading(format));
                format!("{trunk}{}", if is_last { "└─ " } else { "├─ " })
            }
        }
    }

    pub fn key(&self) -> Key {
        (self.url.to_string(), self.picked.to_vec())
    }

    fn is_for(&self, (url, picked): &Key) -> bool {
        self.url == url && self.picked == picked
    }

    pub fn state(&self, format: Format) -> Option<&JobState> {
        let job = self.jobs.iter().find(|j| j.format == format).map(|j| &j.state);
        job.or_else(|| self.records.iter().find(|r| r.format == format).map(|r| &r.state))
    }
}

#[derive(Default)]
pub struct Results {
    pub artist: Option<String>,
    pub items: Vec<Item>,
    pub selected: usize,
    /// Items marked to download together, in the order they were marked.
    pub marked: Vec<usize>,
}

pub struct App {
    pub storefront: String,
    pub input: String,
    /// Position in `input`, in characters.
    pub cursor: usize,
    /// What the box held when it was last submitted; Enter on it again picks a result.
    submitted: String,
    pub choice: Choice,
    pub results: Results,
    /// The search an artist was opened from.
    previous: Option<Results>,
    request: usize,
    pub searching: bool,
    /// Open windows, with the one on top last.
    windows: Vec<Window>,
    pub sign_in: SignIn,
    /// Nothing can be downloaded until then.
    pub signed_in: bool,
    pub settings: Settings,
    /// Where lossless and Atmos songs are saved.
    pub folders: [String; 2],
    pub form: Option<SettingsForm>,
    pub picker: Option<SongPicker>,
    /// Pasted links to ask about, with the current one first.
    pub pasted: VecDeque<Pasted>,
    /// The download shown in the details window, and the highlighted line if it was moved.
    details: Option<Key>,
    pub details_selected: Option<usize>,
    pub notice: String,
    pub jobs: Vec<Job>,
    pub history: History,
    /// The highlighted line in the downloads window, if it has any.
    list: Option<Place>,
    pub library: Arc<Library>,
    /// How many songs the running library scan found so far.
    pub indexing: Option<usize>,
    /// Why covers are blocky, if they are.
    pub cover_note: Option<&'static str>,
    /// The list file being asked for, and what went wrong with the last one.
    pub import_path: String,
    pub import_error: String,
    pub discography: Discography,
    pub my_playlists: MyPlaylists,
    /// By album id.
    pub checks: HashMap<u64, FormatCheck>,
    /// What Ctrl+T would also get in Atmos: titles, links and picked songs.
    atmos_offer: Vec<(String, String, Vec<String>)>,
    /// What the Atmos-only window would also get in lossless.
    pub lossless_offer: Vec<(String, String, Vec<String>)>,
    /// The Atmos-only window is shown once a session.
    atmos_only_shown: bool,
    /// How many downloads the last big batch added, once its window was shown this session.
    pub big_batch: Option<usize>,
    /// The first job added from the pasted links being asked about.
    pasted_start: usize,
    /// When Apple last limited requests, after which downloads go one at a time for a while.
    throttled_at: Option<Instant>,
    /// Downloads finished and added since the queue was last empty.
    pub batch: (usize, usize),
    /// Whether Hiro can be run.
    pub hiro: Status,
    pub confirm_quit: bool,
    pub errors: VecDeque<String>,
    pub error_count: usize,
    pub output: VecDeque<String>,
    /// What Hiro said while signing in.
    pub hiro_log: VecDeque<String>,
    pub file_check: FileCheck,
}

impl App {
    pub fn new(storefront: String, history: History) -> Self {
        Self {
            storefront,
            input: String::new(),
            cursor: 0,
            submitted: String::new(),
            choice: Choice::Lossless,
            results: Results::default(),
            previous: None,
            request: 0,
            searching: false,
            windows: Vec::new(),
            sign_in: SignIn::new(),
            signed_in: true,
            settings: Settings::default(),
            folders: Default::default(),
            form: None,
            picker: None,
            pasted: VecDeque::new(),
            details: None,
            details_selected: None,
            notice: String::new(),
            jobs: Vec::new(),
            history,
            list: None,
            library: Arc::default(),
            indexing: None,
            cover_note: None,
            import_path: String::new(),
            import_error: String::new(),
            discography: Discography::default(),
            my_playlists: MyPlaylists::default(),
            checks: HashMap::new(),
            atmos_offer: Vec::new(),
            lossless_offer: Vec::new(),
            atmos_only_shown: false,
            big_batch: None,
            pasted_start: 0,
            throttled_at: None,
            batch: (0, 0),
            hiro: Status::Starting,
            confirm_quit: false,
            errors: VecDeque::new(),
            error_count: 0,
            output: VecDeque::new(),
            hiro_log: VecDeque::new(),
            file_check: FileCheck::default(),
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            let busy = self.is_busy() || self.sign_in.is_active();
            if busy && !self.confirm_quit {
                self.confirm_quit = true;
                return None;
            }
            return Some(Action::Quit);
        }
        if self.confirm_quit {
            self.confirm_quit = false;
            if key.code == KeyCode::Esc {
                return None;
            }
        }

        match self.window() {
            Some(Window::SignIn) => return self.sign_in_key(key),
            Some(Window::Settings) => return self.settings_key(key),
            Some(Window::Import) => return self.import_key(key),
            Some(Window::MyPlaylists) if !ctrl => {
                self.my_playlists_key(key);
                return None;
            }
            Some(Window::Discography) => {
                self.discography_key(key);
                return None;
            }
            Some(Window::AtmosOnly) if !ctrl => return self.atmos_only_key(key),
            Some(Window::BigBatch) if !ctrl => return self.big_batch_key(key),
            Some(Window::Damaged) if !ctrl && matches!(key.code, KeyCode::Char(_) | KeyCode::Enter) => {
                return match key.code {
                    KeyCode::Char('s' | 'S') => self.check_files(false),
                    KeyCode::Char('r' | 'R') if self.file_check.running.is_none() => self.check_files(true),
                    KeyCode::Enter => self.redownload(false),
                    KeyCode::Char('a' | 'A') => self.redownload(true),
                    KeyCode::Char('i') => self.ignore_damaged(false),
                    KeyCode::Char('I') => self.ignore_damaged(true),
                    KeyCode::Char('u' | 'U') if self.file_check.ignored > 0 && self.file_check.running.is_none() => {
                        Some(Action::IgnoreDamaged { files: Vec::new(), ignored: false })
                    }
                    _ => None,
                };
            }
            Some(Window::Results) if !ctrl && key.code == KeyCode::Char(' ') => {
                self.toggle_mark();
                return None;
            }
            Some(Window::Confirm) if !ctrl => return self.confirm_key(key),
            Some(Window::Songs) if !ctrl && matches!(key.code, KeyCode::Char(_)) => {
                self.tick_songs(key.code);
                return None;
            }
            _ => {}
        }
        match key.code {
            KeyCode::Char('a') if ctrl => self.open_discography(),
            KeyCode::Char('f') if ctrl => {
                self.import_error.clear();
                self.open(Window::Import);
            }
            KeyCode::Char('t') if ctrl => self.add_atmos(),
            KeyCode::Char('w') if ctrl => return self.find_albums(true),
            KeyCode::Char('x') if ctrl => return self.cancel_download(),
            KeyCode::Char('s') if ctrl => self.open_sign_in(),
            KeyCode::Char('p') if ctrl => self.open_settings(),
            KeyCode::Char('d') if ctrl => self.toggle_details(),
            KeyCode::Char('r') if ctrl => return self.retry(),
            KeyCode::Char('l') if ctrl => self.toggle(Window::Logs),
            KeyCode::Char('e') if ctrl => self.toggle(Window::Damaged),
            KeyCode::Char('u') if ctrl => self.set_input(""),
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert(&c.to_string());
            }
            KeyCode::Backspace if self.cursor > 0 && self.is_typing() => {
                self.cursor -= 1;
                self.input.remove(self.byte_position());
            }
            KeyCode::Delete if self.byte_position() < self.input.len() && self.is_typing() => {
                self.input.remove(self.byte_position());
            }
            KeyCode::Left | KeyCode::Right if matches!(self.window(), Some(Window::Results | Window::Songs)) => {
                self.choose(self.choice.step(key.code == KeyCode::Right));
            }
            KeyCode::Up | KeyCode::Down
                if key.modifiers.contains(KeyModifiers::SHIFT) && self.window() == Some(Window::Results) =>
            {
                self.jump_section(key.code == KeyCode::Down);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.chars().count(),
            KeyCode::Up => self.move_by(-1),
            KeyCode::Down => self.move_by(1),
            KeyCode::PageUp => self.move_by(-10),
            KeyCode::PageDown => self.move_by(10),
            KeyCode::Tab => self.choose(self.choice.next()),
            KeyCode::Enter => return self.enter(),
            KeyCode::Esc => {
                let was_finding = self.window() == Some(Window::Songs)
                    && self.picker.as_ref().is_some_and(|p| p.finding.is_some());
                self.back();
                if was_finding {
                    return Some(Action::CancelAlbums);
                }
            }
            _ => {}
        }
        None
    }

    /// Pasting links into an empty box starts them straight away.
    pub fn paste(&mut self, text: &str) -> Option<Action> {
        self.confirm_quit = false;
        if self.window() == Some(Window::SignIn) {
            self.sign_in.insert(text);
            return None;
        }
        if let Some(form) = self.form.as_mut().filter(|_| self.windows.last() == Some(&Window::Settings)) {
            if let Some(folder) = form.folders.get_mut(form.focus) {
                folder.push_str(text.trim());
            }
            return None;
        }
        if self.window() == Some(Window::Import) {
            self.import_path.push_str(text.trim());
            return None;
        }
        let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if self.window() == Some(Window::Confirm) && is_links(&one_line) {
            return self.open_links(&one_line);
        }
        if !self.is_typing() {
            return None;
        }
        // Pasting a link into a finished search replaces it.
        if self.input == self.submitted && is_links(&one_line) {
            self.set_input("");
        }
        let start_now = self.input.is_empty() && is_links(&one_line);
        self.insert(&one_line);
        if start_now { self.open_links(&one_line) } else { None }
    }

    fn insert(&mut self, text: &str) {
        if !self.is_typing() {
            return;
        }
        let at = self.byte_position();
        self.input.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    pub fn window(&self) -> Option<Window> {
        self.windows.last().copied()
    }

    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    pub fn open(&mut self, window: Window) {
        self.windows.retain(|w| *w != window);
        self.windows.push(window);
    }

    fn toggle(&mut self, window: Window) {
        self.notice.clear();
        if self.window() == Some(window) {
            self.windows.pop();
        } else {
            self.open(window);
        }
    }

    /// Whether keys go to the search box. Typing over the results goes back to it.
    fn is_typing(&mut self) -> bool {
        if self.window() == Some(Window::Results) {
            self.windows.pop();
        }
        self.windows.is_empty()
    }

    fn open_sign_in(&mut self) {
        if self.jobs.iter().any(|j| j.state.is_running()) {
            self.notice = "Wait for downloads to finish before signing in".to_string();
            return;
        }
        if !self.sign_in.is_active() {
            self.sign_in = SignIn::new();
        }
        self.open(Window::SignIn);
    }

    fn sign_in_key(&mut self, key: KeyEvent) -> Option<Action> {
        let has_modifier = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char(c) if !has_modifier => self.sign_in.insert(&c.to_string()),
            KeyCode::Backspace => self.sign_in.backspace(),
            KeyCode::Tab | KeyCode::Down | KeyCode::BackTab | KeyCode::Up => {
                self.sign_in.field = self.sign_in.field.other();
            }
            KeyCode::Enter if self.sign_in.stage == Stage::Done => return self.close_sign_in(),
            KeyCode::Enter => return self.sign_in.enter(),
            KeyCode::Esc if self.sign_in.is_active() => {
                self.sign_in.stage = Stage::Working("Cancelling...");
                return Some(Action::CancelSignIn);
            }
            KeyCode::Esc => return self.close_sign_in(),
            _ => {}
        }
        None
    }

    fn close_sign_in(&mut self) -> Option<Action> {
        self.windows.pop();
        self.sign_in = SignIn::new(); // wipes the password
        // Closing it without signing in means not being asked again at startup.
        if self.signed_in || self.settings.skip_sign_in {
            return None;
        }
        self.settings.skip_sign_in = true;
        Some(Action::SaveSettings { folders: None, settings: self.settings })
    }

    fn open_settings(&mut self) {
        self.notice.clear();
        self.form = Some(SettingsForm {
            folders: self.folders.clone(),
            confirm_paste: self.settings.confirm_paste,
            covers: self.settings.covers,
            parallel: self.settings.parallel,
            atmos_album: self.settings.atmos_album,
            convert: self.settings.convert,
            keep_original: self.settings.keep_original,
            focus: 0,
            error: String::new(),
        });
        self.open(Window::Settings);
    }

    fn settings_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let form = self.form.as_mut()?;
        let fields = SettingsForm::FIELDS;
        let changes = matches!(key.code, KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right);
        match key.code {
            KeyCode::Esc => self.close_settings(),
            KeyCode::Char('p') if ctrl => self.close_settings(),
            KeyCode::Tab | KeyCode::Down | KeyCode::BackTab | KeyCode::Up => {
                let step = if matches!(key.code, KeyCode::Tab | KeyCode::Down) { 1 } else { fields - 1 };
                form.focus = (form.focus + step) % fields;
                // Keeping originals only shows when converting.
                if form.focus == SettingsForm::KEEP_ORIGINAL && form.convert.extension().is_none() {
                    form.focus = (form.focus + step) % fields;
                }
            }
            KeyCode::Enter if form.focus == SettingsForm::CHECK_FILES => {
                let action = self.check_files(false);
                if matches!(action, Some(Action::CheckFiles { .. })) {
                    self.open(Window::Damaged);
                }
                return action;
            }
            KeyCode::Enter => {
                let settings = Settings {
                    confirm_paste: form.confirm_paste,
                    covers: form.covers,
                    parallel: form.parallel,
                    atmos_album: form.atmos_album,
                    convert: form.convert,
                    keep_original: form.keep_original,
                    ..self.settings
                };
                // Unchanged folders may be written in ways that are fine but that we'd reject.
                let folders = (form.folders != self.folders).then(|| form.folders.clone());
                return Some(Action::SaveSettings { folders, settings });
            }
            _ => match form.folders.get_mut(form.focus) {
                Some(folder) => match key.code {
                    KeyCode::Char('u') if ctrl => folder.clear(),
                    KeyCode::Char(c) if !ctrl => folder.push(c),
                    KeyCode::Backspace => drop(folder.pop()),
                    _ => {}
                },
                None if form.focus == SettingsForm::CONFIRM_PASTE && key.code == KeyCode::Char(' ') => {
                    form.confirm_paste ^= true;
                }
                None if form.focus == SettingsForm::COVERS && changes => form.covers = form.covers.next(),
                None if form.focus == SettingsForm::PARALLEL && key.code == KeyCode::Char(' ') => {
                    form.parallel ^= true;
                }
                None if form.focus == SettingsForm::ATMOS_ALBUM && key.code == KeyCode::Char(' ') => {
                    form.atmos_album ^= true;
                }
                None if form.focus == SettingsForm::CONVERT && changes => {
                    form.convert = form.convert.step(key.code != KeyCode::Left);
                }
                None if form.focus == SettingsForm::KEEP_ORIGINAL && key.code == KeyCode::Char(' ') => {
                    form.keep_original ^= true;
                }
                None => {}
            },
        }
        None
    }

    /// Stop listing the highlighted damaged file, or all of them, as they play fine.
    fn ignore_damaged(&mut self, all: bool) -> Option<Action> {
        let check = &mut self.file_check;
        if check.running.is_some() {
            check.error = "Stop the check first (S), then ignore files".to_string();
            return None;
        }
        if check.damaged.is_empty() {
            return None;
        }
        let files: Vec<PathBuf> = if all {
            check.damaged.drain(..).map(|d| d.path).collect()
        } else if check.selected < check.damaged.len() {
            vec![check.damaged.remove(check.selected).path]
        } else {
            return None;
        };
        check.selected = check.selected.min(check.damaged.len().saturating_sub(1));
        check.ignored += files.len();
        Some(Action::IgnoreDamaged { files, ignored: true })
    }

    /// Start looking for damaged files, or stop when that is going on already.
    fn check_files(&mut self, again: bool) -> Option<Action> {
        let check = &mut self.file_check;
        check.error.clear();
        if check.running.is_some() {
            check.stopping = true;
            return Some(Action::StopCheck);
        }
        if check.missing_tool.is_some() {
            return None;
        }
        // The folders as they are on the screen.
        let folders = self.form.as_ref().map(|form| form.folders.clone()).filter(|new| *new != self.folders);
        Some(Action::CheckFiles { again, folders })
    }

    /// Download the highlighted damaged file again, or all of them. Their songs are looked up
    /// first, as only the album is known.
    fn redownload(&mut self, all: bool) -> Option<Action> {
        let (damaged, selected) = (&self.file_check.damaged, self.file_check.selected);
        let chosen: &[Damaged] = if all { damaged } else { damaged.get(selected..=selected).unwrap_or_default() };
        let files: Vec<PathBuf> =
            chosen.iter().map(|file| file.path.clone()).filter(|path| !self.is_redownloading(path)).collect();
        if files.is_empty() {
            if !damaged.is_empty() {
                self.notice = "Already being downloaded again".to_string();
            }
            return None;
        }
        let (albums, problems) = redownload::albums(&files, &self.library);
        let skipped = problems.len();
        for problem in problems {
            self.add_error(format!("Can't download again: {problem}"));
        }
        if albums.is_empty() {
            self.notice = match skipped {
                1 => "rs-rip doesn't know which album that song is from. Ctrl+L explains".to_string(),
                _ => "rs-rip doesn't know which albums those songs are from. Ctrl+L explains".to_string(),
            };
            return None;
        }
        let songs: usize = albums.iter().map(|album| album.songs.len()).sum();
        let plural = if songs == 1 { "" } else { "s" };
        self.notice = format!("Looking up {songs} damaged song{plural} on Apple Music…");
        Some(Action::Redownload { albums, storefront: self.storefront.clone() })
    }

    /// Whether a download that hasn't finished will replace this file.
    pub fn is_redownloading(&self, path: &Path) -> bool {
        self.jobs.iter().any(|job| job.state.is_pending() && job.replacing.iter().any(|p| p == path))
    }

    /// Queue the downloads that replace damaged files.
    fn queue_redownloads(&mut self, plans: Vec<redownload::Plan>, problems: Vec<String>) {
        let skipped = problems.len();
        for problem in problems {
            self.add_error(format!("Can't download again: {problem}"));
        }
        let mut added = 0;
        for plan in plans {
            // A file may have been queued meanwhile.
            let files: Vec<PathBuf> = plan.files.into_iter().filter(|path| !self.is_redownloading(path)).collect();
            if !files.is_empty() && self.add_job(&plan.title, &plan.url, &plan.picked, plan.format) {
                self.jobs.last_mut().expect("just added").replacing = files;
                added += 1;
            }
        }
        let plural = if added == 1 { "" } else { "s" };
        self.notice = match (added, skipped) {
            (0, 0) => "Already being downloaded again".to_string(),
            (0, _) => "None of those songs were found on Apple Music. Ctrl+L explains".to_string(),
            (_, 0) => format!("Added {added} download{plural}. Each damaged file goes once its new one is saved"),
            (_, _) => format!("Added {added} download{plural}. {skipped} couldn't be found, Ctrl+L explains"),
        };
    }

    /// How saving the folders for a check went, and what they are now. Returns whether to go on.
    pub fn check_folders_saved(&mut self, result: Result<(), String>, folders: [String; 2]) -> bool {
        self.folders = folders;
        let Some(form) = &mut self.form else { return result.is_ok() };
        match result {
            Ok(()) => {
                form.folders = self.folders.clone();
                form.error.clear();
                true
            }
            Err(e) => {
                form.error = e;
                self.windows.retain(|w| *w != Window::Damaged);
                false
            }
        }
    }

    fn close_settings(&mut self) {
        self.windows.retain(|w| *w != Window::Settings);
        self.form = None;
    }

    /// How saving went. The folders are as they are now.
    pub fn settings_saved(&mut self, result: Result<(), String>, settings: Settings, folders: [String; 2]) {
        self.folders = folders;
        match (result, &mut self.form) {
            (Ok(()), form) => {
                if form.is_some() {
                    self.notice = "Settings saved".to_string();
                }
                self.settings = settings;
                self.close_settings();
            }
            (Err(e), Some(form)) => form.error = e,
            (Err(e), None) => self.add_error(e),
        }
    }

    fn confirm_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Tab => self.choice = self.choice.next(),
            KeyCode::Left | KeyCode::Right => self.choice = self.choice.step(key.code == KeyCode::Right),
            KeyCode::Enter => self.answer_pasted(true),
            KeyCode::Esc => self.answer_pasted(false),
            KeyCode::Char('a') => {
                while !self.pasted.is_empty() {
                    self.answer_pasted(true);
                }
            }
            _ => {}
        }
        None
    }

    fn answer_pasted(&mut self, download: bool) {
        let Some(Pasted { link, title }) = self.pasted.pop_front() else { return };
        if self.pasted.is_empty() {
            self.windows.retain(|w| *w != Window::Confirm);
        }
        if download {
            let title = title.unwrap_or_else(|| untitled(&link));
            let added = self.add_jobs(&title, &link, &[]);
            self.notice = added_notice(added);
        }
        // Once every link was answered, so it doesn't come between the questions.
        if self.pasted.is_empty() {
            self.warn_atmos_only(self.pasted_start);
            self.warn_big_batch(self.pasted_start);
        }
    }

    fn open_album(&mut self, album: Item) -> Option<Action> {
        let link = match link::parse(&album.url, &self.storefront) {
            Ok(link) => link,
            Err(e) => {
                self.notice = e;
                return None;
            }
        };
        self.notice.clear();
        self.request += 1;
        let action = Action::Songs {
            request: self.request,
            album_id: link.id.clone(),
            storefront: link.storefront.clone(),
        };
        self.picker = Some(SongPicker {
            album,
            link,
            songs: Vec::new(),
            ticked: Vec::new(),
            have: Vec::new(),
            selected: 0,
            loading: true,
            problem: String::new(),
            finding: None,
            whole_albums: false,
            from_file: None,
        });
        self.open(Window::Songs);
        Some(action)
    }

    /// List a playlist's songs to choose from.
    fn open_playlist(&mut self, link: Link) -> Option<Action> {
        self.notice.clear();
        self.request += 1;
        let action = Action::Playlist { request: self.request, url: link.url.clone() };
        let name = untitled(&link);
        let playlist = Item { kind: Kind::Album, title: name.clone(), name, url: link.url.clone(), ..Item::default() };
        self.picker = Some(SongPicker {
            album: playlist,
            link,
            songs: Vec::new(),
            ticked: Vec::new(),
            have: Vec::new(),
            selected: 0,
            loading: true,
            problem: String::new(),
            finding: None,
            whole_albums: false,
            from_file: None,
        });
        self.open(Window::Songs);
        Some(action)
    }

    /// Find the ticked songs of a playlist on Apple Music, to get them or their whole albums.
    fn find_albums(&mut self, whole: bool) -> Option<Action> {
        let picker = self.picker.as_mut().filter(|_| self.windows.last() == Some(&Window::Songs))?;
        if !picker.is_playlist() {
            self.notice = "Ctrl+W gets the albums of songs in a playlist".to_string();
            return None;
        }
        if picker.loading || picker.finding.is_some() {
            return None;
        }
        let albums = picker.from_file.as_deref().unwrap_or_default();
        let ticked = picker.songs.iter().enumerate().filter(|(i, _)| picker.ticked.get(*i) == Some(&true));
        let songs: Vec<Wanted> = ticked
            .map(|(i, song)| Wanted {
                name: song.name.clone(),
                artist: song.artist.clone(),
                album: albums.get(i).cloned().unwrap_or_default(),
            })
            .collect();
        if songs.is_empty() {
            picker.problem = if whole { "Tick the songs whose albums you want" } else { "Tick at least one song" }.to_string();
            return None;
        }
        picker.finding = Some((0, songs.len()));
        picker.whole_albums = whole;
        self.request += 1;
        Some(Action::FindAlbums { request: self.request, songs, storefront: self.storefront.clone(), whole })
    }

    /// Get songs found on Apple Music, one download per album.
    fn queue_found(&mut self, found: Vec<(Item, String)>, missing: usize) {
        let start = self.jobs.len();
        let mut albums: Vec<(Item, Vec<String>)> = Vec::new();
        for (album, song) in found {
            match albums.iter_mut().find(|(a, _)| a.album_id == album.album_id) {
                Some((_, songs)) if songs.contains(&song) => {}
                Some((_, songs)) => songs.push(song),
                None => albums.push((album, vec![song])),
            }
        }
        if albums.is_empty() {
            self.notice = "Found none of the songs on Apple Music (Ctrl+L)".to_string();
            return;
        }
        let mut added = 0;
        for (album, songs) in albums {
            let Ok(link) = link::parse(&album.url, &self.storefront) else { continue };
            let plural = if songs.len() == 1 { "" } else { "s" };
            let title = format!("{}{PICKED_MARK}{} song{plural}", album.name, songs.len());
            added += self.add_jobs(&title, &link, &songs);
        }
        self.notice = added_notice(added);
        if missing > 0 {
            self.notice = format!("{}, {missing} songs not found (Ctrl+L)", self.notice);
        }
        self.warn_atmos_only(start);
        self.warn_big_batch(start);
    }

    /// List the playlists of an exported library, or say why it can't be read.
    fn library_playlists(&mut self, result: Result<Vec<Playlist>, String>) {
        match result {
            Ok(playlists) if playlists.is_empty() => {
                self.import_error = "That library has no playlists of your own".to_string();
            }
            Ok(playlists) => {
                self.import_error.clear();
                self.windows.retain(|w| *w != Window::Import);
                self.my_playlists = MyPlaylists { playlists, ..MyPlaylists::default() };
                self.open(Window::MyPlaylists);
            }
            Err(e) => self.import_error = e,
        }
    }

    fn my_playlists_key(&mut self, key: KeyEvent) {
        let mine = &mut self.my_playlists;
        let count = mine.listed().len();
        let step = |by: isize| (mine.selected as isize + by).clamp(0, count.saturating_sub(1) as isize) as usize;
        match key.code {
            KeyCode::Up => mine.selected = step(-1),
            KeyCode::Down => mine.selected = step(1),
            KeyCode::PageUp => mine.selected = step(-10),
            KeyCode::PageDown => mine.selected = step(10),
            KeyCode::Home => mine.selected = 0,
            KeyCode::End => mine.selected = count.saturating_sub(1),
            KeyCode::Char(c) => {
                mine.filter.push(c);
                mine.selected = 0;
            }
            KeyCode::Backspace => {
                mine.filter.pop();
                mine.selected = 0;
            }
            KeyCode::Esc if !mine.filter.is_empty() => {
                mine.filter.clear();
                mine.selected = 0;
            }
            KeyCode::Esc => drop(self.windows.pop()),
            KeyCode::Enter => {
                if let Some(index) = mine.listed().get(mine.selected).copied() {
                    self.open_file_playlist(index);
                }
            }
            _ => {}
        }
    }

    /// How many songs of a playlist from an exported library are in the library here.
    pub fn owned_of(&self, playlist: &Playlist) -> usize {
        playlist.tracks.iter().filter(|t| self.library.song(0, &t.artist, &t.name).any()).count()
    }

    /// Choose songs from a playlist of an exported library.
    fn open_file_playlist(&mut self, index: usize) {
        let Some(playlist) = self.my_playlists.playlists.get(index) else { return };
        self.notice.clear();
        self.request += 1;
        let songs: Vec<Track> = playlist
            .tracks
            .iter()
            .enumerate()
            .map(|(i, track)| {
                let seconds = track.length.unwrap_or(0) / 1000;
                Track {
                    id: (i + 1).to_string(),
                    number: i as u32 + 1,
                    name: track.name.clone(),
                    artist: track.artist.clone(),
                    length: if seconds > 0 { format!("{}:{:02}", seconds / 60, seconds % 60) } else { String::new() },
                    ..Track::default()
                }
            })
            .collect();
        let have = songs.iter().map(|song| self.library.song(0, &song.artist, &song.name)).collect();
        let name = playlist.name.clone();
        let link = Link { url: String::new(), kind: "playlist", id: String::new(), storefront: self.storefront.clone() };
        self.picker = Some(SongPicker {
            album: Item { kind: Kind::Album, title: name.clone(), name, ..Item::default() },
            link,
            songs,
            ticked: Vec::new(),
            have,
            selected: 0,
            loading: false,
            problem: String::new(),
            finding: None,
            whole_albums: false,
            from_file: Some(playlist.tracks.iter().map(|t| t.album.clone()).collect()),
        });
        self.open(Window::Songs);
        self.tick_missing();
    }

    fn tick_songs(&mut self, key: KeyCode) {
        let Some(picker) = &mut self.picker else { return };
        match key {
            KeyCode::Char(' ') => {
                if let Some(ticked) = picker.ticked.get_mut(picker.selected) {
                    *ticked ^= true;
                }
            }
            KeyCode::Char('a') => {
                let tick = !picker.is_whole_album();
                picker.ticked.fill(tick);
            }
            _ => {}
        }
    }

    fn choose(&mut self, choice: Choice) {
        self.choice = choice;
        if self.window() == Some(Window::Songs) {
            self.tick_missing();
        }
    }

    /// Tick the songs that aren't in the library in the chosen formats.
    fn tick_missing(&mut self) {
        let Some(picker) = &mut self.picker else { return };
        let formats = self.choice.formats(self.settings.stereo_format());
        picker.ticked = picker.have.iter().map(|have| !formats.iter().all(|f| have.has(*f))).collect();
        let notes = ["You have all of these already", "Songs you already have aren't ticked"];
        if notes.iter().any(|note| picker.problem.starts_with(note)) {
            picker.problem.clear();
        }
        if !picker.ticked.is_empty() && picker.ticked.iter().all(|t| !t) {
            picker.problem = format!("{}. Tick any to get them again", notes[0]);
        } else if picker.ticked.iter().any(|t| !t) && picker.problem.is_empty() {
            picker.problem = notes[1].to_string();
        }
    }

    /// Queue the ticked songs.
    fn queue_picked(&mut self) {
        let start = self.jobs.len();
        if self.picker.as_ref().is_some_and(|p| p.finding.is_some()) {
            return;
        }
        let Some(picker) = self.picker.take() else { return };
        // While loading, or when that failed, nothing is ticked and the whole album is meant.
        let added = if picker.is_whole_album() {
            self.add_jobs(&picker.album.name, &picker.link, &[])
        } else {
            // For a playlist, these are the songs' places in it.
            let ticked = picker.songs.iter().zip(&picker.ticked).filter(|(_, ticked)| **ticked);
            let ids: Vec<String> = ticked.map(|(song, _)| song.id.clone()).collect();
            if ids.is_empty() {
                self.picker = Some(SongPicker { problem: "Tick at least one song".to_string(), ..picker });
                return;
            }
            let plural = if ids.len() == 1 { "" } else { "s" };
            let title = format!("{}{PICKED_MARK}{} song{plural}", picker.album.name, ids.len());
            self.add_jobs(&title, &picker.link, &ids)
        };
        self.windows.retain(|w| *w != Window::Songs);
        self.notice = added_notice(added);
        // Of the songs it gets, how many have Atmos.
        let album_id = picker.album.album_id;
        let wanted: Vec<(&Track, bool)> = if picker.is_whole_album() {
            picker.songs.iter().map(|s| (s, true)).collect()
        } else {
            picker.songs.iter().zip(picker.ticked.iter().copied()).filter(|(_, t)| *t).collect()
        };
        let with: Vec<bool> = wanted.iter().filter_map(|(s, _)| self.song_atmos(album_id, &s.name)).collect();
        let offers = if with.contains(&true) {
            let picked = if picker.is_whole_album() {
                Vec::new()
            } else {
                wanted.iter().map(|(s, _)| s.id.clone()).collect()
            };
            let title = self.jobs.last().map(|j| j.title.clone()).unwrap_or_default();
            vec![(title, picker.link.url.clone(), picked)]
        } else {
            Vec::new()
        };
        let missing = usize::from(!with.is_empty() && !with.contains(&true));
        self.note_atmos(offers, missing);
        self.warn_atmos_only(start);
        self.warn_big_batch(start);
    }

    /// Show the highlighted download, or else the last one from this session.
    fn toggle_details(&mut self) {
        self.notice.clear();
        if self.window() == Some(Window::Details) {
            self.windows.pop();
            return;
        }
        let listed = self.listed().map(|row| row.key());
        let listed = listed.filter(|(url, picked)| {
            self.jobs.iter().any(|j| j.url == *url && j.picked == *picked)
        });
        let latest = || self.jobs.last().map(|j| (j.url.clone(), j.picked.clone()));
        let Some(key) = listed.or_else(|| self.highlighted()).or_else(latest) else {
            self.notice = "Nothing downloaded since the app was opened".to_string();
            return;
        };
        self.details = Some(key);
        self.details_selected = None;
        self.open(Window::Details);
    }

    /// The newest job in each format of the download shown in the details window.
    pub fn detailed_jobs(&self) -> Vec<&Job> {
        let Some((url, picked)) = &self.details else { return Vec::new() };
        [Format::Lossless, Format::Aac, Format::Atmos, Format::Video]
            .into_iter()
            .filter_map(|format| {
                let is_wanted = |j: &&Job| j.format == format && j.url == *url && j.picked == *picked;
                self.jobs.iter().rev().find(is_wanted)
            })
            .collect()
    }

    /// The cover to show next to the window on top.
    pub fn wanted_cover(&self) -> Option<&str> {
        let item = match self.window() {
            _ if self.confirm_quit => return None,
            Some(Window::Results) => self.results.items.get(self.results.selected)?,
            Some(Window::Songs) => &self.picker.as_ref()?.album,
            _ => return None,
        };
        Some(item.artwork.as_str()).filter(|address| !address.is_empty())
    }

    fn byte_position(&self) -> usize {
        self.input.char_indices().nth(self.cursor).map_or(self.input.len(), |(i, _)| i)
    }

    fn set_input(&mut self, text: &str) {
        self.notice.clear();
        self.input = text.to_string();
        self.cursor = text.chars().count();
    }

    /// Move through the window on top, otherwise the queued downloads.
    fn move_by(&mut self, by: isize) {
        let moved = |position: usize, count: usize| {
            position.saturating_add_signed(by).min(count.saturating_sub(1))
        };
        match self.window() {
            Some(Window::Results) => {
                self.results.selected = moved(self.results.selected, self.results.items.len());
            }
            Some(Window::Songs) => {
                if let Some(picker) = &mut self.picker {
                    picker.selected = moved(picker.selected, picker.songs.len());
                }
            }
            Some(Window::Details) => {
                let count = self.detailed_jobs().iter().map(|j| j.progress.songs.len()).sum();
                let current = self.details_selected.unwrap_or(count);
                self.details_selected = Some(moved(current, count));
            }
            Some(Window::Downloads) => self.move_in_list(by),
            Some(Window::Damaged) => {
                self.file_check.selected = moved(self.file_check.selected, self.file_check.damaged.len());
            }
            Some(_) => {}
            None if by > 0 => self.open_downloads(),
            None => {}
        }
    }

    fn open_downloads(&mut self) {
        self.notice.clear();
        self.list = None;
        self.open(Window::Downloads);
        self.move_in_list(0);
    }

    fn move_in_list(&mut self, by: isize) {
        let rows = self.rows();
        let lines = list_lines(&rows);
        let at = self.list_position(&rows, &lines).unwrap_or(0);
        // ↑ from the top leaves, like Esc. Page Up only goes to the top.
        if at == 0 && by == -1 {
            drop(rows);
            self.back();
            return;
        }
        let target = (!lines.is_empty()).then(|| at.saturating_add_signed(by).min(lines.len() - 1));
        let place = target.map(|line| {
            let (row, part) = lines[line];
            Place { key: rows[row].key(), part, line }
        });
        self.list = place;
    }

    /// The highlighted line, if the downloads window is open and has anything in it.
    pub fn list_position(&self, rows: &[Row], lines: &[(usize, Part)]) -> Option<usize> {
        let place = self.list.as_ref()?;
        let find = |part: Part| {
            lines.iter().position(|(row, p)| *p == part && rows[*row].is_for(&place.key))
        };
        // Once a download finishes, its songs are no longer listed.
        let found = find(place.part).or_else(|| find(Part::Download));
        found.or_else(|| Some(place.line.min(lines.len().checked_sub(1)?)))
    }

    /// The download that the highlighted line in the list is about.
    fn listed(&self) -> Option<Row<'_>> {
        let mut rows = self.rows();
        let lines = list_lines(&rows);
        let (row, _) = lines[self.list_position(&rows, &lines)?];
        Some(rows.swap_remove(row))
    }

    pub fn is_list_open(&self) -> bool {
        self.list.is_some() && self.windows.contains(&Window::Downloads)
    }

    /// Go to the next or previous part of the results, or first to the start of this one.
    fn jump_section(&mut self, forward: bool) {
        let Results { items, selected, .. } = &mut self.results;
        let Some(section) = items.get(*selected).map(|item| item.kind.section()) else { return };
        let start_of =
            |section| items.iter().position(|item| item.kind.section() == section).unwrap_or(0);
        if forward {
            let next = items[*selected..].iter().position(|item| item.kind.section() != section);
            *selected += next.unwrap_or(0);
        } else if start_of(section) < *selected {
            *selected = start_of(section);
        } else if *selected > 0 {
            *selected = start_of(items[*selected - 1].kind.section());
        }
    }

    /// What of a search result is in the library.
    pub fn owned(&self, item: &Item) -> Owned {
        match item.kind {
            Kind::Song => Owned::Song(self.library.song(item.album_id, &item.artist, &item.title)),
            Kind::Album => {
                let have = self.library.album(item.album_id, &item.artist, &item.title);
                if have.most() == 0 { Owned::Nothing } else { Owned::Album(have, item.track_count) }
            }
            Kind::LibrarySong => Owned::Song(self.library.song(item.album_id, &item.artist, &item.title)),
            Kind::LibraryAlbum => {
                let have = self.library.album(item.album_id, &item.artist, &item.title);
                Owned::Song(have.formats())
            }
            Kind::Artist => Owned::Nothing,
        }
    }

    /// Whether a song from the library has a damaged file, in any format.
    pub fn is_damaged(&self, item: &Item) -> bool {
        item.kind == Kind::LibrarySong
            && !self.file_check.damaged.is_empty()
            && self
                .library
                .songs_called(&item.artist, &item.title)
                .any(|song| song.album_name() == item.album && self.file_check.is_damaged(&song.path))
    }

    /// Matches from the library, to list before Apple's results.
    fn library_items(&self, text: &str) -> Vec<Item> {
        let (albums, songs) = self.library.search(text);
        let albums = albums.into_iter().map(|album| {
            let count = album.songs.most();
            let plural = if count == 1 { "" } else { "s" };
            Item {
                kind: Kind::LibraryAlbum,
                detail: format!("{} · {count} song{plural}", album.artist),
                url: if album.album_id == 0 {
                    String::new()
                } else {
                    format!("https://music.apple.com/{}/album/{}", self.storefront, album.album_id)
                },
                title: album.name.clone(),
                name: album.name,
                artist: album.artist,
                album_id: album.album_id,
                track_count: count,
                file: album.folder.display().to_string(),
                ..Item::default()
            }
        });
        let songs = songs.into_iter().map(|song| Item {
            kind: Kind::LibrarySong,
            name: song.title.clone(),
            detail: format!("{} · {}", song.artist, song.album_name()),
            title: song.title.clone(),
            artist: song.artist.clone(),
            album: song.album_name().to_string(),
            album_id: song.album_id,
            file: song.path.display().to_string(),
            ..Item::default()
        });
        albums.chain(songs).collect()
    }

    /// Running jobs, then waiting ones.
    pub fn queued(&self) -> impl Iterator<Item = &Job> {
        let running = self.jobs.iter().filter(|j| j.state.is_running());
        running.chain(self.jobs.iter().filter(|j| j.state == JobState::Waiting))
    }

    /// Everything to list, unfinished downloads first, with all formats of one thing together.
    pub fn rows<'a>(&'a self) -> Vec<Row<'a>> {
        let mut rows: Vec<Row> = Vec::new();
        let mut places: HashMap<(&str, &[String]), usize> = HashMap::new();
        let mut place = |title, url: &'a str, picked: &'a [String]| {
            *places.entry((url, picked)).or_insert_with(|| {
                rows.push(Row { title, url, picked, jobs: vec![], records: vec![] });
                rows.len() - 1
            })
        };
        let jobs: Vec<(usize, &Job)> =
            self.queued().map(|job| (place(job.title.as_str(), &job.url, &job.picked), job)).collect();
        let records: Vec<(usize, &Record)> =
            self.finished().map(|r| (place(r.title.as_str(), &r.url, &r.picked), r)).collect();
        for (at, job) in jobs {
            rows[at].jobs.push(job);
        }
        for (at, record) in records {
            rows[at].records.push(record);
        }
        rows
    }

    fn queued_rows(&self) -> impl Iterator<Item = Row<'_>> {
        self.rows().into_iter().filter(|row| !row.jobs.is_empty())
    }

    #[cfg(test)]
    pub fn finished_rows(&self) -> impl Iterator<Item = Row<'_>> {
        self.rows().into_iter().filter(|row| row.jobs.is_empty())
    }

    /// The unfinished download that Ctrl+X would cancel: the one highlighted in the downloads
    /// window, or the first one when it isn't open.
    pub fn highlighted(&self) -> Option<Key> {
        if self.is_list_open() {
            return self.listed().filter(|row| !row.jobs.is_empty()).map(|row| row.key());
        }
        self.queued_rows().next().map(|row| row.key())
    }

    /// Cancel every format of the highlighted download.
    fn cancel_download(&mut self) -> Option<Action> {
        let (url, picked) = self.highlighted()?;
        let is_wanted = |j: &&Job| j.url == url && j.picked == picked && j.state.is_pending();
        let (running, waiting): (Vec<&Job>, Vec<&Job>) =
            self.jobs.iter().filter(is_wanted).partition(|j| j.state.is_running());
        let running: Vec<usize> = running.iter().map(|j| j.id).collect();
        let waiting: Vec<usize> = waiting.iter().map(|j| j.id).collect();
        for id in waiting {
            self.set_job_state(id, JobState::Cancelled);
        }
        (!running.is_empty()).then_some(Action::CancelDownloads(running))
    }

    fn enter(&mut self) -> Option<Action> {
        match self.window() {
            Some(Window::Downloads) => {
                let finished = self.listed().filter(|row| row.jobs.is_empty());
                if let Some(row) = finished {
                    let records: Vec<Record> = row.records.into_iter().cloned().collect();
                    self.download_again(&records);
                }
                return None;
            }
            Some(Window::Songs) if self.picker.as_ref().is_some_and(|p| p.from_file.is_some()) => {
                return self.find_albums(false);
            }
            Some(Window::Songs) => {
                self.queue_picked();
                return None;
            }
            Some(Window::Results) | None => {}
            Some(_) => return None,
        }
        if self.window().is_none() {
            let text = self.input.trim().to_string();
            return if text.is_empty() {
                None
            } else if is_links(&text) {
                self.open_links(&text)
            } else if text == self.submitted && !self.results.items.is_empty() {
                self.open(Window::Results);
                None
            } else {
                Some(self.search(text))
            };
        }
        if self.searching {
            return None;
        }
        if !self.results.marked.is_empty() {
            let marked = std::mem::take(&mut self.results.marked);
            let items = marked.iter().filter_map(|i| self.results.items.get(*i).cloned()).collect();
            self.queue_items(items);
            return None;
        }
        let item = self.results.items.get(self.results.selected)?.clone();
        if item.kind == Kind::Artist {
            let storefront = self.storefront.clone();
            return Some(self.open_artist(item.id.to_string(), storefront));
        }
        match item.kind {
            Kind::Album => return self.open_album(item),
            Kind::LibraryAlbum if !item.url.is_empty() => return self.open_album(item),
            Kind::LibraryAlbum | Kind::LibrarySong => {
                self.notice = item.file;
                return None;
            }
            _ => {}
        }
        self.queue_items(vec![item]);
        None
    }

    pub fn search(&mut self, text: String) -> Action {
        self.submitted = text.clone();
        self.set_input(&text);
        self.previous = None;
        self.results = Results::default();
        self.notice.clear();
        Action::Search { request: self.new_request(), text }
    }

    fn open_artist(&mut self, artist_id: String, storefront: String) -> Action {
        let results = std::mem::take(&mut self.results);
        if results.artist.is_none() && !results.items.is_empty() {
            self.previous = Some(results);
        }
        self.notice.clear();
        Action::Artist { request: self.new_request(), artist_id, storefront }
    }

    /// Results that don't belong to the latest request are ignored.
    fn new_request(&mut self) -> usize {
        self.request += 1;
        self.searching = true;
        self.open(Window::Results);
        self.request
    }

    /// Queue pasted links. A lone artist link opens the artist instead.
    fn open_links(&mut self, text: &str) -> Option<Action> {
        let links: Result<Vec<Link>, String> =
            text.split_whitespace().map(|l| link::parse(l, &self.storefront)).collect();
        let links = match links {
            Ok(links) => links,
            Err(e) => {
                self.notice = e;
                return None;
            }
        };
        if let [playlist] = &links[..]
            && playlist.kind == "playlist"
        {
            let playlist = playlist.clone();
            self.set_input("");
            self.submitted.clear();
            return self.open_playlist(playlist);
        }
        if let [artist] = &links[..]
            && artist.kind == "artist"
        {
            let (id, storefront) = (artist.id.clone(), artist.storefront.clone());
            self.set_input("");
            self.submitted.clear();
            return Some(self.open_artist(id, storefront));
        }
        if links.iter().any(|l| l.kind == "artist") {
            self.notice = "Paste artist links one at a time".to_string();
            return None;
        }

        // The box is ready for the next link.
        self.set_input("");
        self.submitted.clear();
        self.queue_links(links)
    }

    /// Download these, or ask first if the settings say so.
    fn queue_links(&mut self, links: Vec<Link>) -> Option<Action> {
        if self.settings.confirm_paste {
            if self.pasted.is_empty() {
                self.pasted_start = self.jobs.len();
            }
            self.pasted.extend(links.iter().map(|link| Pasted { link: link.clone(), title: None }));
            self.open(Window::Confirm);
            return Some(Action::FetchTitles(links));
        }
        let start = self.jobs.len();
        let mut added = 0;
        for link in &links {
            added += self.add_jobs(&untitled(link), link, &[]);
        }
        self.notice = added_notice(added);
        self.warn_atmos_only(start);
        self.warn_big_batch(start);
        (added > 0).then_some(Action::FetchTitles(links))
    }

    fn open_discography(&mut self) {
        if self.window() != Some(Window::Results) || self.results.artist.is_none() {
            self.notice = "Open an artist first to get all their albums".to_string();
            return;
        }
        self.discography.focus = 0;
        self.open(Window::Discography);
    }

    fn discography_key(&mut self, key: KeyEvent) {
        let form = &mut self.discography;
        let count = form.options.len();
        match key.code {
            KeyCode::Up | KeyCode::BackTab => form.focus = (form.focus + count - 1) % count,
            KeyCode::Down => form.focus = (form.focus + 1) % count,
            KeyCode::Char(' ') => form.options[form.focus] ^= true,
            KeyCode::Tab => self.choice = self.choice.next(),
            KeyCode::Left | KeyCode::Right => self.choice = self.choice.step(key.code == KeyCode::Right),
            KeyCode::Esc => drop(self.windows.pop()),
            KeyCode::Enter => {
                let items = self.discography_items();
                self.windows.pop();
                if items.is_empty() {
                    self.notice = "Nothing left to download".to_string();
                } else {
                    self.queue_items(items);
                }
            }
            _ => {}
        }
    }

    /// How many albums, and singles and EPs, the artist has.
    pub fn discography_counts(&self) -> (usize, usize) {
        let releases = self.results.items.iter().filter(|item| item.kind == Kind::Album);
        let singles = releases.clone().filter(|item| is_single(item)).count();
        (releases.count() - singles, singles)
    }

    /// The artist's releases that the discography window would queue.
    pub fn discography_items(&self) -> Vec<Item> {
        let [albums, singles, skip_clean, skip_owned] = self.discography.options;
        let releases: Vec<&Item> = self.results.items.iter().filter(|item| item.kind == Kind::Album).collect();
        let has_explicit_twin = |clean: &Item| {
            releases.iter().any(|other| {
                !other.clean && other.album_id != clean.album_id
                    && library::plain(&other.title) == library::plain(&clean.title)
                    && library::plain(&other.artist) == library::plain(&clean.artist)
            })
        };
        let is_complete = |item: &Item| match self.owned(item) {
            Owned::Album(have, total) => have.formats() != Have::default() && have.most() >= total,
            _ => false,
        };
        releases
            .iter()
            .filter(|item| if is_single(item) { singles } else { albums })
            .filter(|item| !(skip_clean && item.clean && has_explicit_twin(item)))
            .filter(|item| !(skip_owned && is_complete(item)))
            .map(|item| (*item).clone())
            .collect()
    }

    fn import_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => drop(self.windows.pop()),
            KeyCode::Enter if !self.import_path.trim().is_empty() => {
                self.import_error = "Reading...".to_string();
                return Some(Action::Import(self.import_path.trim().to_string()));
            }
            KeyCode::Backspace => drop(self.import_path.pop()),
            KeyCode::Char('u') if ctrl => self.import_path.clear(),
            KeyCode::Char(c) if !ctrl => self.import_path.push(c),
            _ => {}
        }
        None
    }

    /// Queue what a list file held.
    pub fn imported(&mut self, result: Result<(Vec<Link>, Vec<String>), String>) -> Option<Action> {
        let (links, mut skipped) = match result {
            Ok(found) => found,
            Err(e) => {
                self.import_error = e;
                return None;
            }
        };
        let (artists, links): (Vec<Link>, Vec<Link>) = links.into_iter().partition(|l| l.kind == "artist");
        skipped.extend(artists.iter().map(|a| format!("{} (open artists from the search box)", a.url)));
        if links.is_empty() {
            self.import_error = format!("No links to download in that file, {} lines skipped", skipped.len());
            return None;
        }
        self.windows.retain(|w| *w != Window::Import);
        for line in &skipped {
            push_line(&mut self.output, format!("List file: skipped {line}"));
        }
        let action = self.queue_links(links);
        if !skipped.is_empty() {
            self.notice = format!("{}, {} skipped (Ctrl+L)", self.notice, skipped.len());
        }
        action
    }

    fn toggle_mark(&mut self) {
        let Results { items, selected, marked, .. } = &mut self.results;
        let Some(item) = items.get(*selected) else { return };
        if !matches!(item.kind, Kind::Song | Kind::Album) {
            self.notice = "Only songs and albums can be marked".to_string();
            return;
        }
        match marked.iter().position(|i| i == selected) {
            Some(at) => drop(marked.remove(at)),
            None => marked.push(*selected),
        }
        // Down to the next, as marking usually goes through a list.
        *selected = (*selected + 1).min(items.len() - 1);
    }

    /// Which album a song or album result is on, to check for Atmos, unless that is known.
    pub fn atmos_wanted(&self) -> Option<(u64, String)> {
        let (album_id, url) = match self.window()? {
            Window::Results => {
                let item = self.results.items.get(self.results.selected)?;
                if !matches!(item.kind, Kind::Song | Kind::Album) {
                    return None;
                }
                (item.album_id, item.url.as_str())
            }
            Window::Songs => {
                let picker = self.picker.as_ref()?;
                (picker.album.album_id, picker.link.url.as_str())
            }
            _ => return None,
        };
        let url = url.split('?').next()?.to_string();
        (album_id != 0 && !self.checks.contains_key(&album_id)).then_some((album_id, url))
    }

    /// The album of the first song or album result that wasn't checked yet, to check in the
    /// background when nothing else is wanted.
    pub fn next_unchecked(&self) -> Option<(u64, String)> {
        if !self.windows.contains(&Window::Results) {
            return None;
        }
        let items = self.results.items.iter().take(CHECKED_RESULTS);
        let item = items
            .filter(|item| matches!(item.kind, Kind::Song | Kind::Album) && item.album_id != 0)
            .find(|item| !self.checks.contains_key(&item.album_id))?;
        Some((item.album_id, item.url.split('?').next()?.to_string()))
    }

    /// Whether a song has an Atmos version, if known.
    pub fn song_atmos(&self, album_id: u64, title: &str) -> Option<bool> {
        let Some(FormatCheck::Known(tracks)) = self.checks.get(&album_id) else { return None };
        let title = library::plain(title);
        Some(tracks.iter().any(|track| track.atmos && library::plain(&track.name) == title))
    }

    /// How many songs of an album have Atmos, of how many, if known.
    pub fn album_atmos(&self, album_id: u64) -> Option<(usize, usize)> {
        let Some(FormatCheck::Known(tracks)) = self.checks.get(&album_id) else { return None };
        Some((tracks.iter().filter(|t| t.atmos).count(), tracks.len()))
    }

    /// A song's best lossless resolution, as in "24-bit/96 kHz", if known.
    pub fn song_resolution(&self, album_id: u64, title: &str) -> Option<&str> {
        let Some(FormatCheck::Known(tracks)) = self.checks.get(&album_id) else { return None };
        let title = library::plain(title);
        let track = tracks.iter().find(|track| library::plain(&track.name) == title)?;
        track.resolution.as_deref()
    }

    /// The best resolution of any song on an album, if known.
    pub fn album_resolution(&self, album_id: u64) -> Option<&str> {
        let Some(FormatCheck::Known(tracks)) = self.checks.get(&album_id) else { return None };
        let resolutions = tracks.iter().filter_map(|t| t.resolution.as_deref());
        resolutions.reduce(formats::best_resolution)
    }

    /// An item's best resolution, if known.
    pub fn item_resolution(&self, item: &Item) -> Option<&str> {
        match item.kind {
            Kind::Song => self.song_resolution(item.album_id, &item.title),
            Kind::Album => self.album_resolution(item.album_id),
            _ => None,
        }
    }

    /// Whether an item has Atmos, if known.
    pub fn item_atmos(&self, item: &Item) -> Option<bool> {
        match item.kind {
            Kind::Song => self.song_atmos(item.album_id, &item.title),
            Kind::Album => self.album_atmos(item.album_id).map(|(with, _)| with > 0),
            _ => None,
        }
    }

    /// Remember what could also be had in Atmos, and say so. Warn about what can't.
    fn note_atmos(&mut self, offers: Vec<(String, String, Vec<String>)>, missing: usize) {
        if missing > 0 && self.choice != Choice::Lossless {
            let what = if missing == 1 { "this has".to_string() } else { format!("{missing} of these have") };
            self.notice = format!("{}. Only {what} no Atmos version", self.notice);
        }
        self.atmos_offer = if self.choice == Choice::Lossless { offers } else { Vec::new() };
        if !self.atmos_offer.is_empty() {
            self.notice = format!("{}. Atmos is available too: Ctrl+T", self.notice);
        }
    }

    /// The first time only Atmos is queued, explain that few players can play it, and offer to
    /// get the same in lossless. `start` is where the new jobs begin.
    fn warn_atmos_only(&mut self, start: usize) {
        if self.choice != Choice::Atmos || self.settings.hide_atmos_warning || self.atmos_only_shown {
            return;
        }
        let new = self.jobs.get(start..).unwrap_or_default().iter().filter(|j| j.format == Format::Atmos);
        self.lossless_offer = new.map(|j| (j.title.clone(), j.url.clone(), j.picked.clone())).collect();
        if !self.lossless_offer.is_empty() {
            self.atmos_only_shown = true;
            self.open(Window::AtmosOnly);
        }
    }

    /// Once a session, when one action queues a lot with parallel downloads on, suggest
    /// turning them off, as Apple is then more likely to limit requests.
    fn warn_big_batch(&mut self, start: usize) {
        let added = self.jobs.len().saturating_sub(start);
        if added < BIG_BATCH || !self.settings.parallel || self.big_batch.is_some() {
            return;
        }
        self.big_batch = Some(added);
        self.open(Window::BigBatch);
    }

    fn big_batch_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Char('o' | 'O') => {
                self.windows.retain(|w| *w != Window::BigBatch);
                self.settings.parallel = false;
                self.notice = "Downloading one at a time".to_string();
                return Some(Action::SaveSettings { folders: None, settings: self.settings });
            }
            KeyCode::Enter | KeyCode::Esc => self.windows.retain(|w| *w != Window::BigBatch),
            _ => {}
        }
        None
    }

    fn atmos_only_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Char('l' | 'L') => {
                let offers = std::mem::take(&mut self.lossless_offer);
                let stereo = self.settings.stereo_format();
                let added = offers.iter().filter(|(title, url, picked)| self.add_job(title, url, picked, stereo));
                let added = added.count();
                self.windows.retain(|w| *w != Window::AtmosOnly);
                self.notice = added_notice(added);
            }
            KeyCode::Char('n' | 'N') => {
                self.windows.retain(|w| *w != Window::AtmosOnly);
                self.settings.hide_atmos_warning = true;
                return Some(Action::SaveSettings { folders: None, settings: self.settings });
            }
            KeyCode::Enter | KeyCode::Esc => self.windows.retain(|w| *w != Window::AtmosOnly),
            _ => {}
        }
        None
    }

    /// Get what was just queued in Atmos too.
    fn add_atmos(&mut self) {
        let offers = std::mem::take(&mut self.atmos_offer);
        if offers.is_empty() {
            self.notice = "Nothing to add in Atmos".to_string();
            return;
        }
        let added = offers.iter().filter(|(title, url, picked)| self.add_job(title, url, picked, Format::Atmos)).count();
        self.notice = added_notice(added);
    }

    fn queue_items(&mut self, items: Vec<Item>) {
        let start = self.jobs.len();
        let mut added = 0;
        let mut offers = Vec::new();
        let mut missing = 0;
        for item in items {
            match link::parse(&item.url, &self.storefront) {
                Ok(link) => {
                    added += self.add_jobs(&item.name, &link, &[]);
                    match self.item_atmos(&item) {
                        Some(true) => offers.push((item.name.clone(), link.url, Vec::new())),
                        Some(false) => missing += 1,
                        None => {}
                    }
                }
                Err(e) => return self.notice = e,
            }
        }
        self.notice = added_notice(added);
        self.note_atmos(offers, missing);
        self.warn_atmos_only(start);
        self.warn_big_batch(start);
    }

    /// Add a job per chosen format, skipping ones already waiting or running.
    fn add_jobs(&mut self, title: &str, link: &Link, picked: &[String]) -> usize {
        let formats =
            if link.kind == "music-video" { vec![Format::Video] } else { self.choice.formats(self.settings.stereo_format()) };
        formats.into_iter().filter(|format| self.add_job(title, &link.url, picked, *format)).count()
    }

    fn add_job(&mut self, title: &str, url: &str, picked: &[String], format: Format) -> bool {
        let is_same = |j: &Job| j.url == url && j.picked == picked && j.format == format;
        if self.jobs.iter().any(|j| is_same(j) && j.state.is_pending()) {
            return false;
        }
        if !self.is_busy() {
            self.batch = (0, 0);
        }
        self.batch.1 += 1;
        self.jobs.push(Job {
            id: self.jobs.len(),
            title: title.to_string(),
            url: url.to_string(),
            picked: picked.to_vec(),
            format,
            state: JobState::Waiting,
            progress: Progress::default(),
            attempt: 0,
            retry: None,
            replacing: Vec::new(),
        });
        if !self.signed_in && !self.sign_in.is_active() {
            self.open(Window::SignIn);
        }
        true
    }

    fn download_again(&mut self, records: &[Record]) {
        let added = records.iter().filter(|r| self.add_job(&r.title, &r.url, &r.picked, r.format)).count();
        self.notice = added_notice(added);
    }

    fn retry(&mut self) -> Option<Action> {
        for id in 0..self.jobs.len() {
            let (earlier, later) = self.jobs.split_at_mut(id + 1);
            let job = &mut earlier[id];
            let wants_retry = match job.state {
                JobState::Failed(_) | JobState::Cancelled => true,
                // Songs that don't exist in this format won't appear by trying again.
                JobState::Partial(_) => {
                    job.progress.songs.iter().any(|s| matches!(s.result, Some(SongResult::Failed(_))))
                }
                _ => false,
            };
            let is_replaced = later
                .iter()
                .any(|j| j.url == job.url && j.picked == job.picked && j.format == job.format);
            if wants_retry && !is_replaced {
                job.state = JobState::Waiting;
                job.progress = Progress::default();
                (job.attempt, job.retry) = (0, None);
            }
        }
        matches!(self.hiro, Status::Failed(_)).then_some(Action::CheckHiro)
    }

    fn back(&mut self) {
        self.notice.clear();
        match self.window() {
            Some(Window::Results) if !self.results.marked.is_empty() => self.results.marked.clear(),
            Some(Window::Results) => {
                self.request += 1; // ignore results still on their way
                self.searching = false;
                match self.previous.take() {
                    Some(previous) => self.results = previous,
                    None => drop(self.windows.pop()),
                }
            }
            Some(Window::Songs) => {
                self.request += 1;
                self.picker = None;
                self.windows.pop();
            }
            Some(Window::Downloads) => {
                self.list = None;
                self.windows.pop();
            }
            Some(_) => drop(self.windows.pop()),
            None => self.set_input(""),
        }
    }

    pub fn update(&mut self, update: Update) {
        match update {
            Update::Results { request, artist, items, errors } => {
                if request != self.request {
                    return;
                }
                self.searching = false;
                self.notice = match errors.first() {
                    Some(error) => error.clone(),
                    None => String::new(),
                };
                for error in errors {
                    self.add_error(error);
                }
                let mut items = items;
                if artist.is_none() {
                    let mut found = self.library_items(&self.submitted);
                    found.append(&mut items);
                    items = found;
                }
                if items.is_empty() && self.notice.is_empty() {
                    self.notice = "Nothing found".to_string();
                }
                self.results = Results { artist, items, ..Results::default() };
            }
            Update::Songs { request, songs } => {
                let picker = self.picker.as_mut().filter(|_| request == self.request);
                let Some(picker) = picker else { return };
                picker.loading = false;
                match songs {
                    Ok(songs) if songs.is_empty() => {
                        picker.problem = "Apple doesn't list the songs. Enter gets the whole album".to_string();
                    }
                    Ok(songs) => {
                        let (listed, total) = (songs.len(), picker.album.track_count);
                        if listed < total {
                            picker.problem = format!("Only {listed} of {total} songs are listed. Ticking all gets every one");
                        }
                        let album = &picker.album;
                        picker.have = songs
                            .iter()
                            .map(|song| self.library.song(album.album_id, &album.artist, &song.name))
                            .collect();
                        picker.songs = songs;
                        self.tick_missing();
                    }
                    Err(e) => {
                        picker.problem = format!("{e} Enter gets the whole album");
                        self.add_error(e);
                    }
                }
            }
            Update::Playlist { request, result } => {
                let picker = self.picker.as_mut().filter(|_| request == self.request);
                let Some(picker) = picker else { return };
                picker.loading = false;
                match result {
                    Ok((name, songs)) => {
                        picker.album.name = name.clone();
                        picker.album.title = name;
                        picker.songs = songs
                            .into_iter()
                            .map(|song| Track {
                                id: song.number.to_string(),
                                number: song.number,
                                name: song.name,
                                artist: song.artist,
                                ..Track::default()
                            })
                            .collect();
                        picker.have =
                            picker.songs.iter().map(|song| self.library.song(0, &song.artist, &song.name)).collect();
                        self.tick_missing();
                    }
                    Err(e) => {
                        picker.problem = format!("{e}. Enter gets the whole playlist");
                        self.add_error(e);
                    }
                }
            }
            Update::FindingAlbums { request, done } => {
                if let Some(picker) = self.picker.as_mut().filter(|_| request == self.request)
                    && let Some((_, total)) = picker.finding
                {
                    picker.finding = Some((done, total));
                }
            }
            Update::LibraryPlaylists(result) => self.library_playlists(result),
            Update::Albums { request, found, missing, errors } => {
                if request != self.request || self.picker.as_ref().is_none_or(|p| p.finding.is_none()) {
                    return;
                }
                for error in errors {
                    self.add_error(error);
                }
                for song in &missing {
                    push_line(&mut self.output, format!("Playlist: found no album for {song}"));
                }
                let whole = self.picker.take().is_some_and(|p| p.whole_albums);
                self.windows.retain(|w| *w != Window::Songs);
                if !whole {
                    return self.queue_found(found, missing.len());
                }
                // Songs from the same album find it again.
                let mut albums: Vec<Item> = found.into_iter().map(|(album, _)| album).collect();
                let mut seen = std::collections::HashSet::new();
                albums.retain(|album| seen.insert(album.album_id));
                if albums.is_empty() {
                    self.notice = "Found none of their albums (Ctrl+L)".to_string();
                    return;
                }
                self.queue_items(albums);
                if !missing.is_empty() {
                    self.notice = format!("{}, {} songs' albums not found (Ctrl+L)", self.notice, missing.len());
                }
            }
            Update::Titles(titles) => {
                for (title, url) in titles {
                    for job in self.jobs.iter_mut().filter(|j| j.url == url && j.picked.is_empty()) {
                        job.title = title.clone();
                    }
                    for pasted in self.pasted.iter_mut().filter(|p| p.link.url == url) {
                        pasted.title = Some(title.clone());
                    }
                    self.history.rename(&url, &title);
                }
            }
            Update::Download { id, event: download::Event::State(state) } => self.job_ended(id, state),
            Update::Download { id, event: download::Event::Progress(progress) } => {
                self.jobs[id].progress = progress;
            }
            Update::Download { id, event: download::Event::Output { line, is_problem } } => {
                if is_problem {
                    let title = self.jobs[id].title.clone();
                    self.add_error(format!("{title}: {line}"));
                }
                push_line(&mut self.output, format!("[{}] {line}", id + 1));
            }
            Update::Download { id, event: download::Event::Replaced { new, kept } } => {
                let title = self.jobs[id].title.clone();
                for path in kept {
                    self.add_error(format!("{title}: not replaced, the damaged file is still there: {}", path.display()));
                }
                // The new files are only taken off the list once checked.
                self.file_check.verify.extend(new);
            }
            Update::Download { event: download::Event::Throttled, .. } => {
                if self.limit() > 1 {
                    self.notice = "Apple is limiting requests. Downloading one at a time for a while".to_string();
                }
                self.throttled_at = Some(Instant::now());
            }
            Update::SignIn(login::Event::NeedsCode) => {
                self.sign_in.stage = Stage::Code(Instant::now());
            }
            Update::SignIn(login::Event::Finished(Ok(()))) => {
                self.sign_in.stage = Stage::Done;
                self.signed_in = true;
            }
            Update::SignIn(login::Event::Finished(Err(e))) => {
                self.sign_in.stage = Stage::Form;
                self.sign_in.field = if self.sign_in.user.is_empty() { Field::User } else { Field::Password };
                self.sign_in.code.clear();
                self.sign_in.error = e;
            }
            Update::Indexing(found) => self.indexing = Some(found),
            Update::Imported(result) => drop(self.imported(result)),
            Update::Formats { album_id, result } => {
                let check = match result {
                    Ok(tracks) => FormatCheck::Known(tracks),
                    Err(e) => {
                        push_line(&mut self.output, e);
                        FormatCheck::Failed
                    }
                };
                self.checks.insert(album_id, check);
            }
            Update::FileCheck(check::Progress::Started { known, total }) => {
                self.file_check.running = Some((known, total));
            }
            Update::FileCheck(check::Progress::Checked { path, problem }) => {
                if let Some((done, _)) = &mut self.file_check.running {
                    *done += 1;
                }
                self.file_check.add(path, problem);
            }
            Update::FileCheckEnded(result) => {
                self.file_check.running = None;
                self.file_check.stopping = false;
                if let Err(e) = result {
                    self.file_check.error = e;
                }
            }
            Update::Redownload { plans, problems } => self.queue_redownloads(plans, problems),
            Update::Leftovers(notes) => {
                for note in notes {
                    self.add_error(note);
                }
            }
            Update::Library { library, problems } => {
                self.indexing = None;
                self.library = library;
                for problem in problems {
                    push_line(&mut self.output, format!("Library: {problem}"));
                }
            }
        }
    }

    /// Take in how a run of Hiro went. Failures that may pass are tried again after a while.
    fn job_ended(&mut self, id: usize, state: JobState) {
        let Some(wait) = self.retry_wait(&self.jobs[id], &state) else {
            return self.set_job_state(id, state);
        };
        let (JobState::Failed(reason) | JobState::Partial(reason)) = state else { return };
        let job = &mut self.jobs[id];
        job.attempt += 1;
        let note = format!("{}: {reason} (trying again in {} s)", job.title, wait.as_secs());
        job.retry = Some((Instant::now() + wait, reason));
        job.state = JobState::Waiting;
        job.progress = Progress::default();
        self.add_error(note);
    }

    /// How long to wait before trying again, if it's worth it.
    fn retry_wait(&self, job: &Job, state: &JobState) -> Option<Duration> {
        let wait = *RETRY_WAITS.get(job.attempt as usize)?;
        let reason = match state {
            JobState::Failed(reason) => reason,
            // Songs that aren't available won't appear by trying again.
            JobState::Partial(reason)
                if job.progress.songs.iter().any(|s| matches!(s.result, Some(SongResult::Failed(_)))) =>
            {
                reason
            }
            _ => return None,
        };
        let lower = reason.to_lowercase();
        // Only signing in again helps with these.
        if ["sign in", "login", "token", "401", "403", "not signed"].iter().any(|t| crate::hiro::mentions(&lower, t)) {
            return None;
        }
        let is_throttled = crate::hiro::mentions(&lower, "429") || lower.contains("too many") || self.is_throttled();
        Some(if is_throttled { wait * 2 } else { wait })
    }

    pub fn set_job_state(&mut self, id: usize, state: JobState) {
        if state.is_running() {
            self.jobs[id].retry = None;
        } else if !state.is_pending() && self.jobs[id].state.is_pending() {
            self.batch.0 += 1;
        }
        if let JobState::Failed(reason) = &state {
            let error = format!("{}: {reason}", self.jobs[id].title);
            // Hiro's own message is usually the reason, and already listed.
            if !self.errors.back().is_some_and(|last| same_reason(last, reason)) {
                self.add_error(error);
            }
        }
        self.jobs[id].state = state;
        if !self.jobs[id].state.is_pending() {
            self.history.add(&self.jobs[id]);
        }
    }

    /// Record whatever is still queued when quitting.
    pub fn cancel_pending(&mut self) {
        for id in 0..self.jobs.len() {
            if self.jobs[id].state.is_pending() {
                self.set_job_state(id, JobState::Cancelled);
            }
        }
    }

    /// Finished downloads, without ones that are queued again.
    pub fn finished(&self) -> impl Iterator<Item = &Record> {
        let pending: Vec<&Job> = self.jobs.iter().filter(|j| j.state.is_pending()).collect();
        self.history.records.iter().filter(move |r| !pending.iter().any(|j| r.is_for(j)))
    }

    pub fn set_hiro(&mut self, status: Status) {
        if status == self.hiro {
            return;
        }
        if let Status::Failed(reason) = &status {
            for line in reason.lines().filter(|l| !l.trim().is_empty()) {
                push_line(&mut self.errors, line.to_string());
            }
            self.error_count += 1;
        }
        self.hiro = status;
    }

    pub fn add_error(&mut self, error: String) {
        self.error_count += 1;
        push_line(&mut self.errors, error);
    }

    /// Whether Apple limited requests a short while ago.
    fn is_throttled(&self) -> bool {
        self.throttled_at.is_some_and(|at| at.elapsed() < RELAX)
    }

    /// How many downloads may run at once: as set, unless Apple limited requests lately.
    pub fn limit(&self) -> usize {
        if self.settings.parallel && !self.is_throttled() { MAX_RUNNING } else { 1 }
    }

    /// Whether any downloads are running or waiting.
    pub fn is_busy(&self) -> bool {
        self.jobs.iter().any(|j| j.state.is_pending())
    }

    /// The next job to run, once Hiro can.
    pub fn next_job(&self) -> Option<&Job> {
        let running: Vec<&Job> = self.jobs.iter().filter(|j| j.state.is_running()).collect();
        if !self.signed_in || self.hiro != Status::Ready || running.len() >= self.limit() {
            return None;
        }
        self.jobs
            .iter()
            .find(|j| {
                let is_due = j.retry.as_ref().is_none_or(|(at, _)| *at <= Instant::now());
                j.state == JobState::Waiting && is_due && !running.iter().any(|r| j.conflicts_with(r))
            })
    }
}

/// Everything in the downloads window, as the number of the row and what to show of it.
pub fn list_lines(rows: &[Row]) -> Vec<(usize, Part)> {
    rows.iter().enumerate().flat_map(|(i, row)| row.parts().into_iter().map(move |p| (i, p))).collect()
}

/// Singles and EPs, as opposed to albums.
fn is_single(item: &Item) -> bool {
    item.title.ends_with(" - Single") || item.title.ends_with(" - EP") || (1..=3).contains(&item.track_count)
}

/// What to call a pasted link until its title is known.
fn untitled(link: &Link) -> String {
    format!("{} {}", link.kind, link.id)
}

fn is_links(text: &str) -> bool {
    !text.trim().is_empty() && text.split_whitespace().all(link::looks_like_link)
}

fn same_reason(error: &str, reason: &str) -> bool {
    let Some((_, message)) = error.split_once(": ") else { return false };
    // As in "[ERROR] track 1/2 failed (id=5): [net] connection reset".
    let message = message.strip_prefix("[ERROR] ").unwrap_or(message);
    let message = message.split_once("): ").filter(|_| message.starts_with("track ")).map_or(message, |(_, m)| m);
    reason.ends_with(&crate::hiro::tidy(message))
}

fn added_notice(added: usize) -> String {
    match added {
        0 => "Already in the queue".to_string(),
        1 => "Added 1 download".to_string(),
        n => format!("Added {n} downloads"),
    }
}

fn push_line(lines: &mut VecDeque<String>, line: String) {
    if lines.len() >= LOG_LINES {
        lines.pop_front();
    }
    lines.push_back(line);
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn press(app: &mut App, code: KeyCode) -> Option<Action> {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    pub fn ctrl(app: &mut App, c: char) -> Option<Action> {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    pub fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    pub fn item(kind: Kind, name: &str, number: u64) -> Item {
        let path = match kind {
            Kind::Song => "album/x/1000?i=",
            Kind::Album => "album/x/",
            _ => "artist/x/",
        };
        Item {
            kind,
            name: name.to_string(),
            detail: "Detail".to_string(),
            url: format!("https://music.apple.com/us/{path}{number}"),
            id: number,
            artwork: format!("https://is1-ssl.mzstatic.com/{number}/300x300bb.jpg"),
            track_count: 3,
            title: name.to_string(),
            album_id: number,
            ..Item::default()
        }
    }

    /// Answer the request for an album's songs.
    pub fn list_songs(app: &mut App, action: Option<Action>, names: &[&str]) {
        let Some(Action::Songs { request, .. }) = action else { panic!("{action:?}") };
        let songs = names.iter().enumerate().map(|(i, name)| Track {
            id: format!("{}", 100 + i),
            number: i as u32 + 1,
            disc: 1,
            name: name.to_string(),
            length: "3:21".to_string(),
            artist: String::new(),
        });
        app.update(Update::Songs { request, songs: Ok(songs.collect()) });
    }

    pub fn new_app() -> App {
        App::new("us".to_string(), History::default())
    }

    pub fn searched() -> App {
        let mut app = new_app();
        type_text(&mut app, "name");
        let action = press(&mut app, KeyCode::Enter);
        assert_eq!(action, Some(Action::Search { request: 1, text: "name".to_string() }));
        app.update(Update::Results {
            request: 1,
            artist: None,
            items: vec![
                item(Kind::Song, "Song", 11),
                item(Kind::Album, "Album", 22),
                item(Kind::Artist, "Artist", 33),
            ],
            errors: vec![],
        });
        app
    }

    #[test]
    fn enter_searches_then_queues_the_selection() {
        let mut app = searched();
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        let jobs: Vec<_> = app.jobs.iter().map(|j| (j.title.as_str(), j.format)).collect();
        assert_eq!(jobs, [("Song", Format::Lossless), ("Song", Format::Atmos)]);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.jobs.len(), 2, "the same download isn't queued twice");
    }

    #[test]
    fn artists_open_and_escape_returns() {
        let mut app = searched();
        press(&mut app, KeyCode::PageDown);
        let action = press(&mut app, KeyCode::Enter);
        assert_eq!(
            action,
            Some(Action::Artist { request: 2, artist_id: "33".into(), storefront: "us".into() })
        );
        let items = vec![
            item(Kind::Song, "Hit", 66),
            item(Kind::Song, "Other", 77),
            item(Kind::Album, "One", 44),
            item(Kind::Album, "Two", 55),
        ];
        app.update(Update::Results { request: 2, artist: Some("Artist".into()), items, errors: vec![] });
        let mut jump = |code| {
            match code {
                KeyCode::Char('↓') => app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
                KeyCode::Char('↑') => app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)),
                code => press(&mut app, code),
            };
            app.results.selected
        };
        let (down, up) = (KeyCode::Char('↓'), KeyCode::Char('↑'));
        assert_eq!([jump(down), jump(down), jump(KeyCode::Down)], [2, 2, 3]);
        assert_eq!([jump(up), jump(up), jump(up)], [2, 0, 0]);
        ctrl(&mut app, 'a');
        press(&mut app, KeyCode::Enter);
        let titles: Vec<_> = app.jobs.iter().map(|j| j.title.as_str()).collect();
        assert_eq!(titles, ["One", "Two"], "songs aren't albums");
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.results.items.len(), 3);
        assert_eq!(app.results.selected, 2);

        press(&mut app, KeyCode::Esc);
        assert_eq!(app.window(), None);
        assert_eq!(press(&mut app, KeyCode::Enter), None, "the same search just reopens");
        assert_eq!(app.window(), Some(Window::Results));
        type_text(&mut app, "s");
        assert_eq!(app.window(), None, "typing goes back to the search box");
        assert!(matches!(press(&mut app, KeyCode::Enter), Some(Action::Search { .. })));
    }

    #[test]
    fn late_results_are_ignored() {
        let mut app = searched();
        app.update(Update::Results { request: 0, artist: None, items: vec![], errors: vec![] });
        assert_eq!(app.results.items.len(), 3);
    }

    #[test]
    fn pasted_links() {
        let mut app = searched();
        let action =
            app.paste("https://music.apple.com/us/album/x/66\nmusic.apple.com/us/music-video/x/77\n");
        assert_eq!(app.window(), None);
        assert!(matches!(action, Some(Action::FetchTitles(links)) if links.len() == 2));
        assert_eq!(app.jobs[1].format, Format::Video);
        assert_eq!(app.input, "");
        app.update(Update::Titles(vec![("Name".into(), app.jobs[0].url.clone())]));
        assert_eq!(app.jobs[0].title, "Name");

        let action = app.paste("https://music.apple.com/jp/artist/x/88");
        assert_eq!(app.window(), Some(Window::Results));
        assert!(matches!(action, Some(Action::Artist { storefront, .. }) if storefront == "jp"));

        press(&mut app, KeyCode::Esc);
        assert_eq!(app.paste("https://example.com/a"), None);
        assert!(app.notice.contains("not an Apple Music link"));
        assert_eq!(app.jobs.len(), 2);
    }

    #[test]
    fn editing_wide_characters() {
        let mut app = new_app();
        type_text(&mut app, "夜é x");
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Delete);
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Delete);
        type_text(&mut app, "y");
        assert_eq!(app.input, " xy");
    }

    #[test]
    fn quitting_asks_only_when_busy() {
        let mut app = searched();
        assert_eq!(ctrl(&mut app, 'c'), Some(Action::Quit));
        press(&mut app, KeyCode::Enter);
        assert_eq!(ctrl(&mut app, 'c'), None);
        press(&mut app, KeyCode::Esc);
        assert!(!app.confirm_quit);
        assert_eq!(ctrl(&mut app, 'c'), None);
        assert_eq!(ctrl(&mut app, 'c'), Some(Action::Quit));
    }

    #[test]
    fn jobs_wait_for_hiro_and_can_be_retried() {
        let mut app = searched();
        press(&mut app, KeyCode::Enter);
        assert!(app.next_job().is_none());
        app.set_hiro(Status::Ready);
        assert_eq!(app.next_job().unwrap().id, 0);

        app.update(Update::Download {
            id: 0,
            event: download::Event::Output { line: "[ERROR] track 1/1 failed (id=5): [net] connection reset".into(), is_problem: true },
        });
        app.set_job_state(0, JobState::Failed("0/1 tracks: connection reset".into()));
        assert_eq!(app.error_count, 1, "one failure is one error");
        assert!(app.next_job().is_none());

        app.set_hiro(Status::Failed("stopped".into()));
        assert_eq!(ctrl(&mut app, 'r'), Some(Action::CheckHiro));
        assert_eq!(app.jobs[0].state, JobState::Waiting);
        assert_eq!(app.finished().count(), 0, "a retried download isn't listed twice");
        app.cancel_pending();
        assert_eq!(app.finished().next().unwrap().state, JobState::Cancelled);
    }

    fn running(app: &mut App) -> Vec<usize> {
        while let Some(id) = app.next_job().map(|j| j.id) {
            app.set_job_state(id, JobState::Running);
        }
        app.jobs.iter().filter(|j| j.state.is_running()).map(|j| j.id).collect()
    }

    #[test]
    fn several_jobs_run_at_once() {
        let mut app = new_app();
        app.set_hiro(Status::Ready);
        let link = |path: &str| format!("https://music.apple.com/us/album/{path}");
        app.paste(&["11", "11?i=99", "22", "33", "44"].map(link).join(" "));
        assert_eq!(running(&mut app), [0, 2, 3], "a song from a running album waits");

        assert_eq!(ctrl(&mut app, 'x'), Some(Action::CancelDownloads(vec![0])));
        for _ in 0..3 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(ctrl(&mut app, 'x'), Some(Action::CancelDownloads(vec![2])));
        press(&mut app, KeyCode::PageDown);
        assert_eq!(ctrl(&mut app, 'x'), None, "a waiting job is cancelled directly");
        assert_eq!(app.jobs[4].state, JobState::Cancelled);

        app.update(Update::Download { id: 2, event: download::Event::Throttled });
        assert!(app.notice.contains("one at a time"));
        app.set_job_state(0, JobState::Cancelled);
        assert_eq!(running(&mut app), [2, 3], "nothing new starts until one is left");
        app.set_job_state(2, JobState::Cancelled);
        app.set_job_state(3, JobState::Cancelled);
        assert_eq!(running(&mut app), [1]);
    }

    #[test]
    fn downloads_window_repeats_downloads() {
        let mut app = searched();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Enter);
        list_songs(&mut app, action, &["One"]);
        press(&mut app, KeyCode::Enter);
        app.cancel_pending();
        open_downloads(&mut app);
        assert_eq!(app.window(), Some(Window::Downloads));
        type_text(&mut app, "ignored");
        assert_eq!(app.input, "name");
        press(&mut app, KeyCode::PageDown);
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.jobs[2].title.as_str(), &app.jobs[2].state), ("Song", &JobState::Waiting));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.window(), None);
        assert!(!app.is_list_open());
    }

    /// Close every window, then open the downloads window.
    pub fn open_downloads(app: &mut App) {
        while app.window().is_some() {
            press(app, KeyCode::Esc);
        }
        press(app, KeyCode::Down);
    }

    #[test]
    fn signing_in() {
        let mut app = new_app();
        ctrl(&mut app, 's');
        type_text(&mut app, "me@example.com");
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        app.paste("secret\n");
        let action = press(&mut app, KeyCode::Enter);
        assert!(matches!(&action, Some(Action::SignIn { user, password })
            if user == "me@example.com" && password.as_str() == "secret"));
        assert!(!format!("{action:?}").contains("secret"));
        assert_eq!(app.sign_in.password.as_str(), "", "the form doesn't keep the password");

        app.update(Update::SignIn(login::Event::NeedsCode));
        type_text(&mut app, "12 34x5");
        assert_eq!(press(&mut app, KeyCode::Enter), None, "the code is too short");
        type_text(&mut app, "67");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::SubmitCode("123456".into())));

        app.update(Update::SignIn(login::Event::Finished(Err("refused".into()))));
        assert_eq!((app.sign_in.error.as_str(), &app.sign_in.stage), ("refused", &Stage::Form));
        app.paste("secret");
        press(&mut app, KeyCode::Enter);
        assert_eq!(press(&mut app, KeyCode::Esc), Some(Action::CancelSignIn));
        assert_eq!(app.window(), Some(Window::SignIn), "open until the old login is back");
        app.update(Update::SignIn(login::Event::Finished(Ok(()))));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.window(), None);
    }

    #[test]
    fn no_sign_in_while_downloading() {
        let mut app = searched();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        app.set_job_state(0, JobState::Running);
        ctrl(&mut app, 's');
        assert_eq!(app.window(), None);
        assert!(app.notice.contains("Wait for downloads"));
    }

    #[test]
    fn picking_songs() {
        let mut app = searched();
        press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Enter);
        assert_eq!(
            action,
            Some(Action::Songs { request: 2, album_id: "22".into(), storefront: "us".into() })
        );
        list_songs(&mut app, action, &["One", "Two", "Three"]);
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.jobs[0].title.as_str(), app.jobs[0].picked.len()), ("Album", 0));
        assert_eq!(app.window(), Some(Window::Results));

        let action = press(&mut app, KeyCode::Enter);
        list_songs(&mut app, action, &["One", "Two", "Three"]);
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Enter);
        assert!(app.picker.as_ref().unwrap().problem.contains("at least one"));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::PageDown);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.jobs[1].title, "Album · 2 songs");
        assert_eq!(app.jobs[1].picked, ["101", "102"]);
        app.set_hiro(Status::Ready);
        assert_eq!(running(&mut app), [0], "both write to the same folder");

        app.cancel_pending();
        assert_eq!(app.finished_rows().count(), 2, "they are separate in the history");
        open_downloads(&mut app);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.jobs[2].picked, ["101", "102"]);
    }

    #[test]
    fn unlisted_songs() {
        let mut app = searched();
        press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        list_songs(&mut app, action, &["Late"]);
        assert!(app.picker.is_none());

        let action = press(&mut app, KeyCode::Enter);
        list_songs(&mut app, action, &["One", "Two"]);
        assert!(app.picker.as_ref().unwrap().problem.contains("Only 2 of 3"));
        press(&mut app, KeyCode::Esc);

        let Some(Action::Songs { request, .. }) = press(&mut app, KeyCode::Enter) else { panic!() };
        app.update(Update::Songs { request, songs: Err("Offline.".into()) });
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.jobs.len(), app.jobs[0].picked.len()), (1, 0), "the whole album is still possible");
    }

    #[test]
    fn confirming_pasted_links() {
        let mut app = new_app();
        app.settings.confirm_paste = true;
        let link = |id: &str| format!("https://music.apple.com/us/album/{id}");
        let action = app.paste(&["11", "22", "33", "44"].map(link).join(" "));
        assert!(matches!(action, Some(Action::FetchTitles(links)) if links.len() == 4));
        assert!(app.jobs.is_empty());
        app.update(Update::Titles(vec![("First".into(), link("11"))]));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.window(), Some(Window::Confirm));
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.window(), Some(Window::AtmosOnly), "after the questions, about all three");
        assert_eq!(app.lossless_offer.len(), 3);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.window(), None);
        let jobs: Vec<_> = app.jobs.iter().map(|j| (j.title.as_str(), j.format)).collect();
        assert_eq!(
            jobs,
            [("First", Format::Atmos), ("album 33", Format::Atmos), ("album 44", Format::Atmos)]
        );
    }

    #[test]
    fn formats_share_a_row() {
        let mut app = new_app();
        app.choice = Choice::Both;
        app.paste("https://music.apple.com/us/album/11");
        app.set_hiro(Status::Ready);
        assert_eq!(running(&mut app), [0, 1]);
        app.set_job_state(0, JobState::Done("1/1 track".into()));
        let rows = app.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state(Format::Lossless), Some(&JobState::Done("1/1 track".into())));
        assert_eq!(rows[0].state(Format::Atmos), Some(&JobState::Running));
        assert_eq!(ctrl(&mut app, 'x'), Some(Action::CancelDownloads(vec![1])));
        app.set_job_state(1, JobState::Cancelled);
        open_downloads(&mut app);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.queued().count(), 2, "downloading again covers both formats");
        assert_eq!(app.finished_rows().count(), 0);
    }

    #[test]
    fn retrying_partly_finished_downloads() {
        let mut app = new_app();
        app.paste("https://music.apple.com/us/album/11 https://music.apple.com/us/album/22");
        let song = |result| download::Song { result: Some(result), ..Default::default() };
        app.jobs[0].progress.songs = vec![song(SongResult::Failed("x".into()))];
        app.jobs[1].progress.songs = vec![song(SongResult::Unavailable)];
        app.set_job_state(0, JobState::Partial("1/2 tracks: x".into()));
        app.set_job_state(1, JobState::Partial("1/2 tracks, 1 not available".into()));
        assert_eq!(app.history.records[0].failures.len(), 1);
        ctrl(&mut app, 'r');
        assert_eq!(app.jobs[0].state, JobState::Waiting);
        assert!(app.jobs[0].progress.songs.is_empty());
        assert!(!app.jobs[1].state.is_pending());
    }

    #[test]
    fn without_signing_in() {
        let mut app = new_app();
        app.signed_in = false;
        app.set_hiro(Status::Ready);
        app.open(Window::SignIn);
        let action = press(&mut app, KeyCode::Esc);
        assert!(matches!(action, Some(Action::SaveSettings { folders: None, settings, .. }) if settings.skip_sign_in));

        app.paste("https://music.apple.com/us/album/11");
        assert_eq!(app.window(), Some(Window::SignIn));
        assert_eq!(press(&mut app, KeyCode::Esc), None, "it's already remembered");
        assert!(app.next_job().is_none());
        ctrl(&mut app, 's');
        assert_eq!(app.window(), Some(Window::SignIn), "a waiting download doesn't prevent signing in");
        app.update(Update::SignIn(login::Event::Finished(Ok(()))));
        assert_eq!(app.next_job().unwrap().id, 0);
    }

    #[test]
    fn checking_files() {
        let mut app = new_app();
        app.folders = ["/a".into(), "/b".into()];
        ctrl(&mut app, 'p');
        app.paste("/new");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        let folders = Some(["/a/new".to_string(), "/b".to_string()]);
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::CheckFiles { again: false, folders }));
        assert_eq!(app.window(), Some(Window::Damaged));
        assert!(!app.check_folders_saved(Err("no such folder".into()), ["/a".into(), "/b".into()]));
        assert_eq!((app.window(), app.form.as_ref().unwrap().error.as_str()), (Some(Window::Settings), "no such folder"));
        assert!(matches!(press(&mut app, KeyCode::Enter), Some(Action::CheckFiles { .. })));
        assert!(app.check_folders_saved(Ok(()), ["/a/new".into(), "/b".into()]));

        let problem = Problem::Short { decoded: 30.0, stated: 200.0 };
        let checked = |name: &str, problem: Option<&Problem>| {
            Update::FileCheck(check::Progress::Checked { path: name.into(), problem: problem.cloned() })
        };
        app.update(Update::FileCheck(check::Progress::Started { known: 5, total: 9 }));
        app.update(checked("/b", Some(&problem)));
        app.update(checked("/d", Some(&problem)));
        press(&mut app, KeyCode::Down);
        app.update(checked("/c", Some(&problem)));
        app.update(checked("/x", None));
        assert_eq!(app.file_check.running, Some((9, 9)));
        assert_eq!(app.file_check.selected, 2, "still on /d");
        app.update(checked("/d", None));
        assert_eq!((app.file_check.selected, app.file_check.damaged.len()), (1, 2), "/d is fine again");

        press(&mut app, KeyCode::Esc);
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::StopCheck), "the same row stops it");
        assert!(app.file_check.stopping);
        app.update(Update::FileCheckEnded(Ok(())));
        press(&mut app, KeyCode::Esc);
        ctrl(&mut app, 'e');
        assert_eq!(press(&mut app, KeyCode::Char('r')), Some(Action::CheckFiles { again: true, folders: None }));
        app.file_check.missing_tool = Some("ffmpeg");
        assert_eq!(press(&mut app, KeyCode::Char('s')), None);
    }

    #[test]
    fn ignoring_files_that_play_fine() {
        let mut app = new_app();
        let problem = Problem::Short { decoded: 30.0, stated: 200.0 };
        let damaged = ["/a", "/b", "/c"].map(|path| Damaged { path: path.into(), problem: problem.clone() });
        app.file_check.set_known(3, damaged.to_vec());
        ctrl(&mut app, 'e');
        assert_eq!(press(&mut app, KeyCode::Char('u')), None, "nothing ignored yet");
        press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Char('i'));
        assert_eq!(action, Some(Action::IgnoreDamaged { files: vec!["/b".into()], ignored: true }));
        assert_eq!((app.file_check.damaged.len(), app.file_check.ignored, app.file_check.selected), (2, 1, 1));
        let action = press(&mut app, KeyCode::Char('I'));
        assert_eq!(action, Some(Action::IgnoreDamaged { files: vec!["/a".into(), "/c".into()], ignored: true }));
        assert!(app.file_check.damaged.is_empty());
        assert_eq!(press(&mut app, KeyCode::Char('i')), None, "none left");
        assert_eq!(press(&mut app, KeyCode::Char('I')), None, "none left");
        let action = press(&mut app, KeyCode::Char('u'));
        assert_eq!(action, Some(Action::IgnoreDamaged { files: vec![], ignored: false }));

        app.file_check.running = Some((1, 9));
        app.file_check.damaged = damaged.to_vec();
        assert_eq!(press(&mut app, KeyCode::Char('i')), None, "not while checking");
        assert!(app.file_check.error.contains("Stop the check"));
    }

    #[test]
    fn downloading_damaged_files_again() {
        let mut app = new_app();
        let songs = vec![library::tests::song("One", "Album", 7, false), library::tests::song("Two", "Album", 7, false)];
        let paths: Vec<PathBuf> = songs.iter().map(|song| song.path.clone()).collect();
        app.library = Arc::new(Library::new(songs.clone()));
        let problem = Problem::Short { decoded: 30.0, stated: 200.0 };
        let mut damaged: Vec<Damaged> = paths.iter().map(|path| Damaged { path: path.clone(), problem: problem.clone() }).collect();
        damaged.push(Damaged { path: "/m/Other.flac".into(), problem });
        app.file_check.set_known(3, damaged);
        ctrl(&mut app, 'e');
        press(&mut app, KeyCode::Down);

        let Some(Action::Redownload { albums, storefront }) = press(&mut app, KeyCode::Enter) else { panic!() };
        assert_eq!((albums.len(), albums[0].songs.as_slice(), storefront.as_str()), (1, &songs[1..], "us"));
        assert!(app.notice.starts_with("Looking up 1 damaged song"), "{}", app.notice);
        let Some(Action::Redownload { albums, .. }) = press(&mut app, KeyCode::Char('a')) else { panic!() };
        assert_eq!(albums[0].songs.len(), 2);
        assert_eq!(app.error_count, 1, "the file that isn't in the library");
        press(&mut app, KeyCode::Down);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(app.notice.contains("doesn't know which album"), "{}", app.notice);

        let plan = redownload::Plan {
            title: "Album · 2 damaged songs".into(),
            url: "https://music.apple.com/us/album/7".into(),
            picked: vec!["71".into(), "72".into()],
            format: Format::Lossless,
            files: paths.clone(),
        };
        app.update(Update::Redownload { plans: vec![plan.clone()], problems: vec![] });
        assert_eq!(app.jobs[0].replacing, paths);
        assert!(app.notice.starts_with("Added 1 download"), "{}", app.notice);
        assert!(app.is_redownloading(&paths[0]));
        assert_eq!(press(&mut app, KeyCode::Char('a')), None, "only the one it can't download is left");
        app.file_check.selected = 0;
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.notice, "Already being downloaded again");
        app.update(Update::Redownload { plans: vec![plan], problems: vec!["x".into()] });
        assert_eq!(app.jobs.len(), 1, "queued meanwhile");

        app.set_job_state(0, JobState::Running);
        let event = download::Event::Replaced { new: vec![paths[0].clone()], kept: vec![paths[1].clone()] };
        app.update(Update::Download { id: 0, event });
        assert_eq!(app.file_check.verify, &paths[..1], "checked next");
        assert!(app.errors.back().unwrap().contains("not replaced"));
        app.set_job_state(0, JobState::Done("2/2 tracks".into()));
        assert!(!app.is_redownloading(&paths[1]), "it can be tried again");
    }

    #[test]
    fn changing_settings() {
        let mut app = new_app();
        app.folders = ["/a".into(), "/b".into()];
        ctrl(&mut app, 'p');
        press(&mut app, KeyCode::Up);
        assert_eq!(app.form.as_ref().unwrap().focus, SettingsForm::CONVERT, "keeping originals is hidden");
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.form.as_ref().unwrap().focus, SettingsForm::ATMOS_ALBUM);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.form.as_ref().unwrap().focus, SettingsForm::PARALLEL);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char(' '));
        let expected = Settings {
            confirm_paste: true,
            covers: Covers::Blocks,
            convert: Convert::Flac,
            keep_original: true,
            parallel: false,
            atmos_album: false,
            ..Settings::default()
        };
        let action = press(&mut app, KeyCode::Enter);
        assert_eq!(action, Some(Action::SaveSettings { folders: None, settings: expected }));
        for _ in 0..6 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.form.as_ref().unwrap().focus, 0, "round to the first folder");
        ctrl(&mut app, 'u');
        app.paste("/new folder\n");
        let action = press(&mut app, KeyCode::Enter);
        assert!(matches!(action, Some(Action::SaveSettings { folders: Some(f), .. }) if f == ["/new folder", "/b"]));

        app.settings_saved(Err("no".into()), expected, app.folders.clone());
        assert_eq!(app.form.as_ref().unwrap().error, "no");
        assert!(!app.settings.confirm_paste);
        app.settings_saved(Ok(()), expected, ["/new folder".into(), "/b".into()]);
        assert_eq!((app.window(), app.settings.confirm_paste, app.settings.keep_original), (None, true, true));
    }

    #[test]
    fn covers_follow_the_highlight() {
        let mut app = searched();
        assert!(app.wanted_cover().unwrap().contains("/11/"));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.wanted_cover().unwrap().contains("/22/"));
        ctrl(&mut app, 'l');
        assert_eq!(app.wanted_cover(), None);
    }

    #[test]
    fn the_downloads_window_opens_and_closes() {
        let mut app = new_app();
        press(&mut app, KeyCode::Up);
        assert_eq!(app.window(), None);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.window(), Some(Window::Downloads), "says there is nothing yet");
        assert!(!app.is_list_open());
        press(&mut app, KeyCode::Esc);
        app.paste("https://music.apple.com/us/album/11");
        app.cancel_pending();
        press(&mut app, KeyCode::Down);
        assert!(app.is_list_open());
        press(&mut app, KeyCode::PageUp);
        type_text(&mut app, "x");
        assert!(app.is_list_open(), "typing doesn't close it");
        assert_eq!(app.input, "");
        ctrl(&mut app, 'o');
        assert!(app.is_list_open(), "Ctrl+O is gone");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.jobs[1].state, JobState::Waiting, "a finished download is fetched again");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.jobs.len(), 2, "an unfinished one isn't");
        press(&mut app, KeyCode::Esc);
        assert!(!app.is_list_open());
        assert_eq!(app.window(), None);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.window(), None, "↑ from the top closes it");
    }

    #[test]
    fn the_highlight_stays_put() {
        let mut app = new_app();
        app.set_hiro(Status::Ready);
        app.paste("https://music.apple.com/us/album/11 https://music.apple.com/us/album/22");
        assert_eq!(running(&mut app), [0, 1]);
        let songs = |count| Progress { total: 3, songs: vec![download::Song::default(); count] };
        app.jobs[1].progress = songs(1);
        let highlighted = |app: &App| {
            let rows = app.rows();
            let lines = list_lines(&rows);
            let (row, part) = lines[app.list_position(&rows, &lines).unwrap()];
            (rows[row].title.to_string(), part)
        };
        for _ in 0..5 {
            press(&mut app, KeyCode::Down);
        }
        let song = ("album 22".to_string(), Part::Song(Format::Lossless, 0));
        assert_eq!(highlighted(&app), song);
        app.jobs[0].progress = songs(3);
        app.jobs[1].progress = songs(2);
        assert_eq!(highlighted(&app), song, "more songs above and below");
        assert_eq!(ctrl(&mut app, 'x'), Some(Action::CancelDownloads(vec![1])));
        app.set_job_state(1, JobState::Cancelled);
        assert_eq!(highlighted(&app), ("album 22".to_string(), Part::Download));
        assert_eq!(ctrl(&mut app, 'x'), None, "it's already finished");
        assert!(app.jobs[0].state.is_running());
    }

    #[test]
    fn library_marks_and_results() {
        use crate::library::tests::song;
        let mut app = new_app();
        app.library = Arc::new(Library::new(vec![
            song("Song", "Album", 22, false),
            song("Song", "Album", 22, true),
            song("Two", "Album", 22, false),
            song("Name Here", "Older", 0, false),
        ]));
        type_text(&mut app, "older");
        let Some(Action::Search { request, .. }) = press(&mut app, KeyCode::Enter) else { panic!() };
        let mut album = item(Kind::Album, "Album", 22);
        album.artist = "Artist".into();
        let mut single = item(Kind::Song, "Song", 11);
        single.artist = "Artist".into();
        let items = vec![single, album, item(Kind::Album, "Missing", 44)];
        app.update(Update::Results { request, artist: None, items, errors: vec![] });

        let kinds: Vec<Kind> = app.results.items.iter().map(|i| i.kind).collect();
        assert_eq!(kinds, [Kind::LibraryAlbum, Kind::LibrarySong, Kind::Song, Kind::Album, Kind::Album]);
        assert_eq!(app.results.items[1].detail, "Artist · Older");
        assert_eq!(app.owned(&app.results.items[1]), Owned::Song(Have { lossless: true, ..Have::default() }));
        assert_eq!(app.owned(&app.results.items[2]), Owned::Song(Have { lossless: true, atmos: true, aac: false }));
        assert_eq!(app.owned(&app.results.items[3]), Owned::Album(AlbumHave { lossless: 2, atmos: 1, aac: 0 }, 3));
        assert_eq!(app.owned(&app.results.items[4]), Owned::Nothing);
        app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        assert_eq!(app.results.selected, 2, "both library kinds are one section");

        // An album without an Apple id can't be opened, so it shows where it is.
        press(&mut app, KeyCode::Home);
        app.results.selected = 0;
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.notice, "/m/Older");

        // Songs already there in the chosen format start unticked.
        app.results.selected = 3;
        let action = press(&mut app, KeyCode::Enter);
        list_songs(&mut app, action, &["Song", "Two", "Three"]);
        let picker = app.picker.as_ref().unwrap();
        assert_eq!(picker.ticked, [false, false, true]);
        assert!(picker.problem.contains("aren't ticked"));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.picker.as_ref().unwrap().ticked, [false, true, true], "no Atmos version of Two");
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.choice, Choice::Both, "stops at the end");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.choice, Choice::Lossless);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.jobs[0].picked, ["102"]);
    }

    #[test]
    fn failures_are_tried_again() {
        let mut app = new_app();
        app.set_hiro(Status::Ready);
        app.paste("https://music.apple.com/us/album/11");
        assert_eq!(running(&mut app), [0]);
        let fail = |app: &mut App, reason: &str| {
            app.update(Update::Download { id: 0, event: download::Event::State(JobState::Failed(reason.into())) });
        };
        fail(&mut app, "connection reset");
        let job = &app.jobs[0];
        assert_eq!((job.attempt, &job.state), (1, &JobState::Waiting));
        let wait = job.retry.as_ref().unwrap().0 - Instant::now();
        assert!(wait > Duration::from_secs(9) && wait <= Duration::from_secs(10));
        assert!(app.next_job().is_none(), "not yet");
        app.jobs[0].retry.as_mut().unwrap().0 = Instant::now();
        assert_eq!(running(&mut app), [0]);
        assert!(app.jobs[0].retry.is_none());
        fail(&mut app, "429 Too Many Requests");
        let wait = app.jobs[0].retry.as_ref().unwrap().0 - Instant::now();
        assert!(wait > Duration::from_secs(50), "longer after Apple says slow down");
        app.jobs[0].retry.as_mut().unwrap().0 = Instant::now();
        running(&mut app);
        assert!(app.history.records.is_empty(), "not finished yet");
        fail(&mut app, "connection reset");
        assert_eq!(app.jobs[0].state, JobState::Failed("connection reset".into()), "out of tries");
        assert_eq!(app.history.records.len(), 1);
        assert_eq!(app.batch, (1, 1));

        // Not for things another try can't fix.
        for state in [JobState::Unavailable("x".into()), JobState::Failed("not signed in".into()), JobState::Cancelled] {
            let job = Job { attempt: 0, ..app.jobs[0].clone() };
            assert_eq!(app.retry_wait(&job, &state), None, "{state:?}");
        }
    }

    #[test]
    fn counting_a_batch() {
        let mut app = new_app();
        app.set_hiro(Status::Ready);
        app.paste("https://music.apple.com/us/album/11 https://music.apple.com/us/album/22");
        assert_eq!(app.batch, (0, 2));
        app.set_job_state(0, JobState::Done("1/1 track".into()));
        app.paste("https://music.apple.com/us/album/33");
        assert_eq!(app.batch, (1, 3), "added while busy");
        app.set_job_state(1, JobState::Cancelled);
        app.set_job_state(2, JobState::Done("1/1 track".into()));
        assert_eq!(app.batch, (3, 3));
        app.paste("https://music.apple.com/us/album/44");
        assert_eq!(app.batch, (0, 1), "a new batch");
    }

    #[test]
    fn marking_results_to_download_together() {
        let mut app = searched();
        app.choice = Choice::Lossless;
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!((app.results.marked.clone(), app.results.selected), (vec![0, 1], 2));
        press(&mut app, KeyCode::Char(' '));
        assert!(app.notice.contains("Only songs and albums"), "artists can't be marked");
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.results.marked, [0], "unmarked again");
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Esc);
        assert!(app.results.marked.is_empty());
        assert_eq!(app.window(), Some(Window::Results), "Esc only unmarks first");

        app.results.selected = 0;
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(press(&mut app, KeyCode::Enter), None, "no song list for marked albums");
        let urls: Vec<&str> = app.jobs.iter().map(|j| j.url.as_str()).collect();
        assert_eq!(urls, ["https://music.apple.com/us/album/1000?i=11", "https://music.apple.com/us/album/22"]);
        assert!(app.results.marked.is_empty());
    }

    fn artist_page() -> App {
        let mut app = new_app();
        let release = |name: &str, number: u64, tracks: usize, clean: bool| Item {
            track_count: tracks,
            clean,
            ..item(Kind::Album, name, number)
        };
        app.results = Results {
            artist: Some("Artist".into()),
            items: vec![
                item(Kind::Song, "Hit", 1),
                release("First", 10, 12, false),
                release("Second", 11, 10, false),
                release("Second", 12, 10, true),
                release("Only Clean", 13, 9, true),
                release("Song - Single", 14, 1, false),
                release("Four Songs - EP", 15, 4, false),
                release("Short", 16, 2, false),
            ],
            ..Results::default()
        };
        app.open(Window::Results);
        app
    }

    #[test]
    fn whole_discography() {
        let mut app = artist_page();
        ctrl(&mut app, 'a');
        assert_eq!(app.window(), Some(Window::Discography));
        assert_eq!(app.discography_counts(), (4, 3));
        let names = |app: &App| app.discography_items().iter().map(|i| i.album_id).collect::<Vec<_>>();
        assert_eq!(names(&app), [10, 11, 13, 14, 15, 16], "the clean twin is skipped");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(names(&app), [10, 11, 12, 13], "no singles, both versions");
        app.choice = Choice::Lossless;
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.jobs.len(), 4);
        assert_eq!(app.window(), Some(Window::Results));

        // Only on an artist page.
        let mut app = searched();
        ctrl(&mut app, 'a');
        assert_eq!(app.window(), Some(Window::Results));
    }

    #[test]
    fn importing_a_list() {
        let mut app = new_app();
        app.choice = Choice::Lossless;
        ctrl(&mut app, 'f');
        assert_eq!(app.window(), Some(Window::Import));
        type_text(&mut app, "~/list.txt");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::Import("~/list.txt".into())));
        app.update(Update::Imported(Err("Cannot read /x: gone".into())));
        assert_eq!((app.window(), app.import_error.as_str()), (Some(Window::Import), "Cannot read /x: gone"));

        let links = ["https://music.apple.com/us/album/1234567", "https://music.apple.com/us/artist/7654321"]
            .map(|url| link::parse(url, "us").unwrap());
        app.update(Update::Imported(Ok((links.to_vec(), vec!["line 3: nope".into()]))));
        assert_eq!(app.window(), None);
        assert_eq!(app.jobs.len(), 1, "artists aren't downloaded whole");
        assert!(app.notice.ends_with("2 skipped (Ctrl+L)"), "{}", app.notice);
        assert!(app.output.iter().any(|line| line.contains("line 3: nope")));
    }

    /// Paste a playlist link and answer the request for its songs.
    pub fn open_playlist(app: &mut App) {
        let url = "https://music.apple.com/us/playlist/hits/pl.abc";
        let Some(Action::Playlist { request, url }) = app.paste(url) else { panic!() };
        assert_eq!(url, "https://music.apple.com/us/playlist/pl.abc");
        let song = |number: u32, name: &str, artist: &str| playlist::Song {
            number,
            name: name.into(),
            artist: artist.into(),
        };
        let songs = vec![song(1, "One", "A"), song(2, "Two", "B"), song(3, "Three", "A")];
        app.update(Update::Playlist { request, result: Ok(("Hits".into(), songs)) });
    }

    #[test]
    fn picking_from_a_playlist() {
        let mut app = new_app();
        open_playlist(&mut app);
        let picker = app.picker.as_ref().unwrap();
        assert!(picker.is_playlist() && picker.is_whole_album());
        assert_eq!((picker.album.name.as_str(), picker.songs[1].artist.as_str()), ("Hits", "B"));
        press(&mut app, KeyCode::Enter);
        let job = &app.jobs[0];
        assert_eq!((job.title.as_str(), job.url.as_str()), ("Hits", "https://music.apple.com/us/playlist/pl.abc"));
        assert!(job.picked.is_empty(), "the whole playlist, in its own folder");

        open_playlist(&mut app);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        let job = &app.jobs[1];
        assert_eq!((job.title.as_str(), job.picked.clone()), ("Hits · 2 songs", vec!["1".to_string(), "3".into()]));
    }

    #[test]
    fn getting_the_albums_of_a_playlist() {
        let mut app = new_app();
        let action = ctrl(&mut app, 'w');
        assert_eq!(action, None);
        open_playlist(&mut app);
        press(&mut app, KeyCode::Char(' '));
        let Some(Action::FindAlbums { request, songs, whole: true, .. }) = ctrl(&mut app, 'w') else { panic!() };
        let wanted = |name: &str, artist: &str| Wanted { name: name.into(), artist: artist.into(), album: String::new() };
        assert_eq!(songs, [wanted("Two", "B"), wanted("Three", "A")]);
        assert_eq!(ctrl(&mut app, 'w'), None, "once at a time");
        press(&mut app, KeyCode::Enter);
        assert!(app.jobs.is_empty(), "not while finding");
        app.update(Update::FindingAlbums { request, done: 1 });
        assert_eq!(app.picker.as_ref().unwrap().finding, Some((1, 2)));

        let album = |number| item(Kind::Album, &format!("Album {number}"), number);
        let found = vec![(album(77), "1".into()), (album(77), "2".into()), (album(88), "3".into())];
        app.update(Update::Albums { request, found, missing: vec!["Gone by C".into()], errors: vec![] });
        let titles: Vec<&str> = app.jobs.iter().map(|j| j.title.as_str()).collect();
        assert_eq!(titles, ["Album 77", "Album 88"], "each album once: {}", app.notice);
        assert!(app.picker.is_none() && app.window().is_none());
        assert!(app.notice.contains("1 songs' albums not found"), "{}", app.notice);
        assert!(app.output.back().unwrap().contains("Gone by C"));

        open_playlist(&mut app);
        ctrl(&mut app, 'w');
        assert_eq!(press(&mut app, KeyCode::Esc), Some(Action::CancelAlbums));
        assert_eq!(app.window(), None);
    }

    #[test]
    fn playlists_from_an_exported_library() {
        use crate::apple_library::Track as FileTrack;
        let mut app = new_app();
        app.library = Arc::new(Library::new(vec![crate::library::tests::song("Have", "Album", 22, false)]));
        let track = |name: &str, album: &str| FileTrack {
            name: name.into(),
            artist: "Artist".into(),
            album: album.into(),
            length: Some(61_000),
        };
        let playlists = vec![
            Playlist { name: "Road trip".into(), tracks: vec![track("Have", "Album"), track("New", "Other"), track("Too", "Other")] },
            Playlist { name: "Gym".into(), tracks: vec![track("Have", "Album")] },
        ];
        ctrl(&mut app, 'f');
        app.update(Update::LibraryPlaylists(Ok(Vec::new())));
        assert_eq!((app.window(), app.import_error.as_str()), (Some(Window::Import), "That library has no playlists of your own"));
        app.update(Update::LibraryPlaylists(Ok(playlists)));
        assert_eq!(app.windows(), [Window::MyPlaylists]);
        assert_eq!(app.owned_of(&app.my_playlists.playlists[0]), 1);

        type_text(&mut app, "gym");
        assert_eq!(app.my_playlists.listed(), [1]);
        press(&mut app, KeyCode::Esc);
        assert_eq!((app.my_playlists.filter.as_str(), app.window()), ("", Some(Window::MyPlaylists)), "Esc clears the filter first");
        press(&mut app, KeyCode::Enter);
        let picker = app.picker.as_ref().unwrap();
        assert_eq!((picker.album.name.as_str(), picker.songs[0].length.as_str()), ("Road trip", "1:01"));
        assert_eq!(picker.ticked, [false, true, true], "songs you have aren't ticked");

        let Some(Action::FindAlbums { request, songs, whole: false, .. }) = press(&mut app, KeyCode::Enter) else { panic!() };
        assert_eq!(songs[0], Wanted { name: "New".into(), artist: "Artist".into(), album: "Other".into() });
        assert_eq!(songs.len(), 2);
        let album = |number| item(Kind::Album, &format!("Album {number}"), number);
        let found = vec![(album(77), "7".into()), (album(88), "8".into()), (album(77), "9".into()), (album(77), "9".into())];
        app.update(Update::Albums { request, found, missing: vec!["Gone by C".into()], errors: vec![] });
        let jobs: Vec<(&str, &str, Vec<String>)> =
            app.jobs.iter().map(|j| (j.title.as_str(), j.url.as_str(), j.picked.clone())).collect();
        assert_eq!(
            jobs,
            [
                ("Album 77 · 2 songs", "https://music.apple.com/us/album/77", vec!["7".to_string(), "9".into()]),
                ("Album 88 · 1 song", "https://music.apple.com/us/album/88", vec!["8".to_string()]),
            ]
        );
        assert!(app.notice.contains("1 songs not found"), "{}", app.notice);
        assert!(app.windows().starts_with(&[Window::MyPlaylists]), "back to the playlists: {:?}", app.windows());

        // Ctrl+W still gets whole albums.
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('a'));
        assert!(matches!(ctrl(&mut app, 'w'), Some(Action::FindAlbums { whole: true, .. })));
    }

    #[test]
    fn the_sign_in_form() {
        let mut app = new_app();
        ctrl(&mut app, 's');
        press(&mut app, KeyCode::Up);
        assert_eq!(app.sign_in.field, Field::Password);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.sign_in.field, Field::User);
        type_text(&mut app, "me@example.com");
        let action = press(&mut app, KeyCode::Enter);
        assert_eq!((action, app.sign_in.field), (None, Field::Password), "Enter goes on to the password");
    }

    #[test]
    fn checking_every_result() {
        let mut app = searched();
        assert_eq!(app.next_unchecked(), Some((11, "https://music.apple.com/us/album/x/1000".to_string())));
        app.checks.insert(11, FormatCheck::Checking);
        assert_eq!(app.next_unchecked().map(|(id, _)| id), Some(22));
        app.checks.insert(22, FormatCheck::Failed);
        assert_eq!(app.next_unchecked(), None, "artists aren't checked, nor failures again");

        let mut app = searched();
        let many = (100..140).map(|n| item(Kind::Album, "Album", n)).collect();
        app.results.items = many;
        for n in 100..100 + CHECKED_RESULTS as u64 {
            app.checks.insert(n, FormatCheck::Failed);
        }
        assert_eq!(app.next_unchecked(), None, "only the first ones");
        app.checks.clear();
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.next_unchecked(), None, "not once the results are closed");
    }

    #[test]
    fn parallel_downloads() {
        let mut app = new_app();
        assert_eq!(app.limit(), MAX_RUNNING);
        app.paste("https://music.apple.com/us/album/x/11");
        app.update(Update::Download { id: 0, event: download::Event::Throttled });
        assert_eq!(app.limit(), 1, "Apple is limiting requests");
        app.throttled_at = Some(Instant::now() - RELAX - Duration::from_secs(1));
        assert_eq!(app.limit(), MAX_RUNNING, "back to normal after a quiet while");
        app.settings.parallel = false;
        assert_eq!(app.limit(), 1);
    }

    #[test]
    fn suggests_one_at_a_time_for_big_batches() {
        let mut app = new_app();
        let links: Vec<String> = (10..10 + BIG_BATCH).map(|id| format!("https://music.apple.com/us/album/{id}")).collect();
        app.paste(&links[..BIG_BATCH - 1].join(" "));
        assert_eq!(app.window(), None, "not big yet");
        app.paste(&links.join(" "));
        assert_eq!(app.window(), None, "only the one new download counts");

        let mut app = new_app();
        app.paste(&links.join(" "));
        assert_eq!((app.window(), app.big_batch), (Some(Window::BigBatch), Some(BIG_BATCH)));
        let action = press(&mut app, KeyCode::Char('o'));
        assert!(matches!(action, Some(Action::SaveSettings { settings, .. }) if !settings.parallel));
        assert_eq!((app.window(), app.limit()), (None, 1));

        let mut app = new_app();
        app.settings.parallel = false;
        app.paste(&links.join(" "));
        assert_eq!(app.window(), None, "already one at a time");
    }

    #[test]
    fn warns_once_about_atmos_only() {
        let mut app = new_app();
        app.choice = Choice::Atmos;
        app.paste("https://music.apple.com/us/album/x/11");
        assert_eq!(app.window(), Some(Window::AtmosOnly));
        assert_eq!(app.lossless_offer.len(), 1);
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.window(), None);
        let formats: Vec<Format> = app.jobs.iter().map(|j| j.format).collect();
        assert_eq!(formats, [Format::Atmos, Format::Lossless]);

        app.paste("https://music.apple.com/us/album/x/22");
        assert_eq!(app.window(), None, "only once a session");

        let mut app = new_app();
        app.choice = Choice::Both;
        app.paste("https://music.apple.com/us/album/x/11");
        assert_eq!(app.window(), None, "a lossless copy is coming");

        let mut app = new_app();
        app.choice = Choice::Atmos;
        app.paste("https://music.apple.com/us/album/x/11");
        let action = press(&mut app, KeyCode::Char('n'));
        assert!(matches!(action, Some(Action::SaveSettings { folders: None, settings, .. }) if settings.hide_atmos_warning));
        assert_eq!(app.jobs.len(), 1);
    }

    #[test]
    fn atmos_availability() {
        let mut app = searched();
        assert_eq!(app.atmos_wanted(), Some((11, "https://music.apple.com/us/album/x/1000".into())));
        app.checks.insert(11, FormatCheck::Checking);
        assert_eq!(app.atmos_wanted(), None, "being checked");
        let track = |name: &str, atmos| formats::Track { name: name.into(), atmos, ..Default::default() };
        app.update(Update::Formats { album_id: 11, result: Ok(vec![track("Other", true), track("Song", false)]) });
        app.update(Update::Formats { album_id: 22, result: Ok(vec![track("One", true), track("Two", false)]) });
        assert_eq!(app.item_atmos(&app.results.items[0]), Some(false));
        assert_eq!(app.item_atmos(&app.results.items[1]), Some(true));

        // Lossless only of an album with Atmos: offer it.
        app.choice = Choice::Lossless;
        press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Enter);
        list_songs(&mut app, action, &["One", "Two"]);
        assert_eq!(app.album_atmos(22), Some((1, 2)));
        press(&mut app, KeyCode::Enter);
        assert!(app.notice.ends_with("Atmos is available too: Ctrl+T"), "{}", app.notice);
        ctrl(&mut app, 't');
        let formats: Vec<Format> = app.jobs.iter().map(|j| j.format).collect();
        assert_eq!(formats, [Format::Lossless, Format::Atmos]);
        assert_eq!(app.jobs[1].url, app.jobs[0].url);
        ctrl(&mut app, 't');
        assert_eq!(app.jobs.len(), 2, "only once");

        // Atmos of a song without it: a warning.
        app.choice = Choice::Atmos;
        app.results.selected = 0;
        press(&mut app, KeyCode::Enter);
        assert!(app.notice.contains("no Atmos version"), "{}", app.notice);

        // A failed check is remembered so it isn't repeated, and marks nothing.
        app.update(Update::Formats { album_id: 33, result: Err("Cannot check for Atmos: x".into()) });
        assert_eq!(app.checks.get(&33), Some(&FormatCheck::Failed));
    }
}
