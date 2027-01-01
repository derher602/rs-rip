//! An index of the songs already in the music folders, read from their tags.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::UNIX_EPOCH;

use nix::fcntl::{PosixFadviseAdvice, posix_fadvise};
use serde::{Deserialize, Serialize};

use crate::download::Format;

const READERS: usize = 8;
/// What songs may have been converted to. Their tags are read with ffprobe.
const CONVERTED: [&str; 4] = ["flac", "mp3", "opus", "wav"];
/// Where converted songs keep Apple's id of their album.
pub const ALBUM_ID_TAG: &str = "APPLE_ALBUM_ID";
const MAX_ALBUM_HITS: usize = 5;
const MAX_SONG_HITS: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Song {
    pub path: PathBuf,
    pub size: u64,
    /// Seconds since 1970, to tell whether the file changed.
    pub modified: u64,
    pub atmos: bool,
    /// In the AAC folder.
    pub aac: bool,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub track: u32,
    pub disc: u32,
    /// Apple's id of the album, when the downloader wrote it.
    pub album_id: u64,
}

/// Which formats of something are there.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Have {
    pub lossless: bool,
    pub atmos: bool,
    pub aac: bool,
}

impl Have {
    pub fn any(self) -> bool {
        self.lossless || self.atmos || self.aac
    }

    pub fn has(self, format: Format) -> bool {
        match format {
            Format::Lossless => self.lossless,
            Format::Atmos => self.atmos,
            Format::Aac => self.aac,
            Format::Video => false,
        }
    }

    /// As in "L", "A", "L+A" or "AAC".
    pub fn letters(self) -> String {
        let parts = [(self.lossless, "L"), (self.atmos, "A"), (self.aac, "AAC")];
        parts.iter().filter(|(has, _)| *has).map(|(_, letters)| *letters).collect::<Vec<_>>().join("+")
    }

    fn add(&mut self, song: &Song) {
        match song.format() {
            Format::Atmos => self.atmos = true,
            Format::Aac => self.aac = true,
            _ => self.lossless = true,
        }
    }
}

/// How much of an album is there, per format.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AlbumHave {
    pub lossless: usize,
    pub atmos: usize,
    pub aac: usize,
}

impl AlbumHave {
    pub fn most(self) -> usize {
        self.lossless.max(self.atmos).max(self.aac)
    }

    /// The formats that have the most songs.
    pub fn formats(self) -> Have {
        let most = self.most();
        let is_most = |count: usize| most > 0 && count == most;
        Have { lossless: is_most(self.lossless), atmos: is_most(self.atmos), aac: is_most(self.aac) }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    pub songs: usize,
    pub albums: usize,
    pub artists: usize,
    pub bytes: u64,
}

/// An album found by a library search.
#[derive(Debug, Clone, PartialEq)]
pub struct AlbumHit {
    pub name: String,
    pub artist: String,
    pub album_id: u64,
    pub songs: AlbumHave,
    pub folder: PathBuf,
}

#[derive(Debug, Default)]
pub struct Library {
    pub songs: Vec<Song>,
    by_album_id: HashMap<u64, Vec<usize>>,
    /// By album artist and album name, made comparable.
    by_album_name: HashMap<(String, String), Vec<usize>>,
    by_album_title: HashMap<(u64, String), Vec<usize>>,
    by_artist_title: HashMap<(String, String), Vec<usize>>,
    pub stats: Stats,
}

impl Library {
    pub fn new(mut songs: Vec<Song>) -> Self {
        songs.sort_by(|a, b| a.path.cmp(&b.path));
        let mut library = Library::default();
        let mut albums = HashSet::new();
        let mut artists = HashSet::new();
        for (i, song) in songs.iter().enumerate() {
            let album_artist = plain(song.album_artist());
            if song.album_id != 0 {
                library.by_album_id.entry(song.album_id).or_default().push(i);
                library.by_album_title.entry((song.album_id, plain(&song.title))).or_default().push(i);
            }
            library.by_album_name.entry((album_artist.clone(), plain(song.album_name()))).or_default().push(i);
            library.by_artist_title.entry((plain(&song.artist), plain(&song.title))).or_default().push(i);
            albums.insert((album_artist.clone(), plain(song.album_name())));
            artists.insert(album_artist);
            library.stats.bytes += song.size;
        }
        library.stats.songs = songs.len();
        library.stats.albums = albums.len();
        library.stats.artists = artists.len();
        library.songs = songs;
        library
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Library::new)
                .map_err(|e| format!("Cannot read {}, indexing again: {e}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Library::default()),
            Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_string(&self.songs).map_err(|e| e.to_string())?;
        let copy = path.with_extension("json.new");
        fs::write(&copy, json)
            .and_then(|()| fs::rename(&copy, path))
            .map_err(|e| format!("Cannot save {}: {e}", path.display()))
    }

    /// Which formats of a song are there: from the same album if possible, otherwise any
    /// song with the same title by the same artist.
    pub fn song(&self, album_id: u64, artist: &str, title: &str) -> Have {
        let title = plain(title);
        let found = self
            .by_album_title
            .get(&(album_id, title.clone()))
            .or_else(|| self.by_artist_title.get(&(plain(artist), title)));
        self.have(found)
    }

    /// The song in this file, if it is one of the library's.
    pub fn song_at(&self, path: &Path) -> Option<&Song> {
        self.songs.binary_search_by(|song| song.path.as_path().cmp(path)).ok().map(|at| &self.songs[at])
    }

    /// Every file of the songs with this title by this artist.
    pub fn songs_called(&self, artist: &str, title: &str) -> impl Iterator<Item = &Song> {
        let key = (plain(artist), plain(title));
        let found = self.by_artist_title.get(&key).into_iter().flatten().map(|i| &self.songs[*i]);
        // Names of only symbols all look the same when made comparable.
        found.filter(move |s| (!key.0.is_empty() || s.artist == artist) && (!key.1.is_empty() || s.title == title))
    }

    /// How many songs of an album are there.
    pub fn album(&self, album_id: u64, album_artist: &str, album: &str) -> AlbumHave {
        count(self.album_songs(album_id, album_artist, album).iter().map(|i| &self.songs[*i]))
    }

    fn album_songs(&self, album_id: u64, album_artist: &str, album: &str) -> Vec<usize> {
        let by_id = self.by_album_id.get(&album_id).filter(|_| album_id != 0);
        by_id
            .or_else(|| self.by_album_name.get(&(plain(album_artist), plain(album))))
            .cloned()
            .unwrap_or_default()
    }

    fn have(&self, found: Option<&Vec<usize>>) -> Have {
        let mut have = Have::default();
        for i in found.into_iter().flatten() {
            have.add(&self.songs[*i]);
        }
        have
    }

    /// Albums and songs where every word appears in the title, album or artist.
    pub fn search(&self, text: &str) -> (Vec<AlbumHit>, Vec<&Song>) {
        let words: Vec<String> = text.split_whitespace().map(plain).filter(|w| !w.is_empty()).collect();
        if words.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let matches = |fields: &[&str]| {
            let fields: Vec<String> = fields.iter().map(|f| plain(f)).collect();
            words.iter().all(|word| fields.iter().any(|field| field.contains(word.as_str())))
        };
        let mut albums: Vec<AlbumHit> = Vec::new();
        let mut seen = HashSet::new();
        for song in &self.songs {
            let key = (plain(song.album_artist()), plain(song.album_name()));
            if seen.contains(&key) || !matches(&[song.album_name(), song.album_artist()]) {
                continue;
            }
            seen.insert(key);
            albums.push(AlbumHit {
                name: song.album_name().to_string(),
                artist: song.album_artist().to_string(),
                album_id: song.album_id,
                songs: self.album(song.album_id, song.album_artist(), song.album_name()),
                folder: song.path.parent().map(Path::to_path_buf).unwrap_or_default(),
            });
            if albums.len() == MAX_ALBUM_HITS {
                break;
            }
        }
        let mut songs: Vec<&Song> = Vec::new();
        let mut seen = HashSet::new();
        for song in &self.songs {
            let key = (plain(&song.artist), plain(&song.title), plain(song.album_name()));
            if matches(&[&song.title, &song.artist, song.album_name()]) && seen.insert(key) {
                songs.push(song);
                if songs.len() == MAX_SONG_HITS {
                    break;
                }
            }
        }
        (albums, songs)
    }
}

impl Song {
    /// Which of the music folders it is in.
    pub fn format(&self) -> Format {
        match (self.atmos, self.aac) {
            (true, _) => Format::Atmos,
            (false, true) => Format::Aac,
            (false, false) => Format::Lossless,
        }
    }

    pub fn album_artist(&self) -> &str {
        if self.album_artist.is_empty() { &self.artist } else { &self.album_artist }
    }

    /// The album, without the mark that tells players its Atmos version from the lossless one.
    pub fn album_name(&self) -> &str {
        if self.atmos { crate::tags::unmarked(&self.album) } else { &self.album }
    }
}

fn count<'a>(songs: impl Iterator<Item = &'a Song>) -> AlbumHave {
    let [mut lossless, mut atmos, mut aac] = [(); 3].map(|()| HashSet::new());
    for song in songs {
        let place = (song.disc, song.track, plain(&song.title));
        match song.format() {
            Format::Atmos => atmos.insert(place),
            Format::Aac => aac.insert(place),
            _ => lossless.insert(place),
        };
    }
    AlbumHave { lossless: lossless.len(), atmos: atmos.len(), aac: aac.len() }
}

/// Text made comparable: lower case letters and digits only.
pub fn plain(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Everything in the music folders. Files whose size and date match `old` aren't read again.
/// `progress` hears how many files were looked at so far. Returns the songs and the files
/// that couldn't be read.
pub fn scan(
    folders: &[(PathBuf, Format)],
    old: &[Song],
    mut progress: impl FnMut(usize),
) -> (Vec<Song>, Vec<String>) {
    let old: HashMap<&Path, &Song> = old.iter().map(|song| (song.path.as_path(), song)).collect();
    let folders_for = |format: Format| -> Vec<&PathBuf> {
        folders.iter().filter(|(_, f)| *f == format).map(|(dir, _)| dir).collect()
    };
    let (atmos_folders, aac_folders) = (folders_for(Format::Atmos), folders_for(Format::Aac));
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut fixed = Vec::new();
    for (folder, _) in folders {
        find_songs(folder, &mut files, &mut seen, &mut fixed);
    }
    let mut songs = Vec::new();
    let mut unknown = Vec::new();
    for (path, size, modified) in files {
        match old.get(path.as_path()).filter(|s| s.size == size && s.modified == modified) {
            Some(song) => songs.push((*song).clone()),
            None => unknown.push((path, size, modified)),
        }
    }
    progress(songs.len());
    let fixed: Vec<String> =
        fixed.iter().map(|path| format!("made readable for other users: {}", path.display())).collect();
    // Several reads at once let the disk take them in the order that suits it.
    let next = AtomicUsize::new(0);
    let (sender, results) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..READERS {
            let (next, unknown, sender) = (&next, &unknown, sender.clone());
            let (atmos_folders, aac_folders) = (&atmos_folders, &aac_folders);
            scope.spawn(move || {
                while let Some((path, size, modified)) = unknown.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let read = read_tags(path).map(|mut song| {
                        // The Atmos folder can be inside the other one.
                        song.atmos = atmos_folders.iter().any(|dir| path.starts_with(dir));
                        song.aac = !song.atmos && aac_folders.iter().any(|dir| path.starts_with(dir));
                        song.size = *size;
                        song.modified = *modified;
                        song.path = path.clone();
                        song
                    });
                    let _ = sender.send(read.map_err(|e| format!("cannot read {}: {e}", path.display())));
                }
            });
        }
        drop(sender);
        let mut problems = fixed;
        for (i, read) in results.iter().enumerate() {
            match read {
                Ok(song) => songs.push(song),
                Err(e) => problems.push(e),
            }
            if i % 50 == 49 {
                progress(songs.len() + problems.len());
            }
        }
        (songs, problems)
    })
}

/// Songs in a folder and the ones in it. Music files and folders that only we can read are
/// made readable for other users on the way, and listed in `fixed`.
fn find_songs(
    folder: &Path,
    files: &mut Vec<(PathBuf, u64, u64)>,
    seen: &mut HashSet<PathBuf>,
    fixed: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
        let is_song = extension == "m4a" || CONVERTED.contains(&extension.as_str());
        let is_music = is_song || matches!(extension.as_str(), "mp4" | "jpg" | "jpeg" | "png" | "lrc" | "ttml");
        if (kind.is_dir() || (kind.is_file() && is_music))
            && let Ok(meta) = entry.metadata()
            && crate::permissions::make_readable(&path, &meta).unwrap_or(false)
        {
            fixed.push(path.clone());
        }
        if kind.is_dir() {
            find_songs(&path, files, seen, fixed);
        } else if kind.is_file()
            && is_song
            && seen.insert(path.clone())
            && let Ok(meta) = entry.metadata()
        {
            let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            files.push((path, meta.len(), modified.map_or(0, |d| d.as_secs())));
        }
    }
}

/// Read the tags of a song. For MP4 files, only the boxes on the way to the tags are looked at,
/// so the audio and the cover, which is often larger than all the tags, are skipped.
pub fn read_tags(path: &Path) -> io::Result<Song> {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    if CONVERTED.contains(&extension.as_str()) {
        return read_converted_tags(path);
    }
    let file = File::open(path)?;
    // Read ahead would fetch megabytes of audio and cover for a few bytes of tags.
    let _ = posix_fadvise(&file, 0, 0, PosixFadviseAdvice::POSIX_FADV_RANDOM);
    let length = file.metadata()?.len();
    if length == 0 {
        return Err(io::Error::new(ErrorKind::InvalidData, "empty file"));
    }
    let mut file = Reader { file, start: 0, buffer: Vec::new() };
    let not_tagged = || io::Error::new(ErrorKind::InvalidData, "not an MP4 file with tags");
    let moov = file.find((0, length), b"moov")?.ok_or_else(not_tagged)?;
    let mut song = Song::default();
    for udta in file.children(moov)?.into_iter().filter(|(kind, _)| kind == b"udta") {
        for (kind, meta) in file.children(udta.1)? {
            if &kind != b"meta" {
                continue;
            }
            // Usually a "full box" with 4 bytes of version and flags first, but not always.
            let is_plain = file.read(meta.0 + 4, 4)? == b"hdlr";
            let meta = if is_plain { meta } else { (meta.0 + 4, meta.1) };
            let Some(ilst) = file.find(meta, b"ilst")? else { continue };
            for (kind, (start, end)) in file.children(ilst)? {
                if WANTED.contains(&&kind) && end - start <= MAX_ITEM {
                    let item = file.read(start, (end - start) as usize)?.to_vec();
                    read_item(&kind, &item, &mut song);
                }
            }
            return Ok(song);
        }
    }
    Err(not_tagged())
}

/// Read the tags of a converted song with ffprobe.
fn read_converted_tags(path: &Path) -> io::Result<Song> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format_tags:stream_tags", "-of", "json"])
        .arg(crate::check::file_url(path))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("ffprobe is needed to read it ({e})")))?;
    let not_tagged = || io::Error::new(ErrorKind::InvalidData, "not a song with tags");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|_| not_tagged())?;
    // Opus keeps them with the audio stream, the others with the file.
    let mut tags: HashMap<String, String> = HashMap::new();
    for place in ["/format/tags", "/streams/0/tags"] {
        for (key, value) in json.pointer(place).and_then(|t| t.as_object()).into_iter().flatten() {
            if let Some(value) = value.as_str() {
                tags.entry(key.to_lowercase()).or_insert_with(|| value.to_string());
            }
        }
    }
    let get = |keys: &[&str]| keys.iter().find_map(|key| tags.get(*key)).cloned().unwrap_or_default();
    // As in "3/12".
    let number = |text: String| text.split('/').next().and_then(|n| n.trim().parse().ok()).unwrap_or(0);
    let song = Song {
        title: get(&["title"]),
        artist: get(&["artist"]),
        album_artist: get(&["album_artist", "albumartist", "album artist"]),
        album: get(&["album"]),
        track: number(get(&["track", "tracknumber"])),
        disc: number(get(&["disc", "discnumber"])),
        album_id: get(&[&ALBUM_ID_TAG.to_lowercase()]).trim().parse().unwrap_or(0),
        ..Song::default()
    };
    if song.title.is_empty() {
        return Err(not_tagged());
    }
    Ok(song)
}

const WANTED: [&[u8; 4]; 7] = [b"\xa9nam", b"\xa9ART", b"aART", b"\xa9alb", b"trkn", b"disk", b"plID"];
const MAX_ITEM: u64 = 64 * 1024;
/// How much is read at once. The disk spends far longer finding a place than reading it.
const WINDOW: usize = 64 * 1024;

/// Boxes as their type and where their contents start and end.
type Boxes = Vec<([u8; 4], (u64, u64))>;

/// Reads a file a window at a time, as the boxes that matter are mostly close together.
struct Reader {
    file: File,
    start: u64,
    buffer: Vec<u8>,
}

impl Reader {
    fn read(&mut self, at: u64, length: usize) -> io::Result<&[u8]> {
        let end = self.start + self.buffer.len() as u64;
        if at < self.start || at + length as u64 > end {
            self.buffer = vec![0; length.max(WINDOW)];
            self.file.seek(SeekFrom::Start(at))?;
            let mut filled = 0;
            while filled < self.buffer.len() {
                match self.file.read(&mut self.buffer[filled..])? {
                    0 => break,
                    n => filled += n,
                }
            }
            self.buffer.truncate(filled);
            self.start = at;
            if filled < length {
                return Err(io::Error::new(ErrorKind::UnexpectedEof, "file ends early"));
            }
        }
        let from = (at - self.start) as usize;
        Ok(&self.buffer[from..from + length])
    }

    /// The boxes between `start` and `end`, as type and where their contents are.
    fn children(&mut self, within: (u64, u64)) -> io::Result<Boxes> {
        self.children_until(within, None)
    }

    /// Like `children`, but stops at the first box of type `wanted`, so that nothing after it
    /// is read.
    fn children_until(
        &mut self,
        (start, end): (u64, u64),
        wanted: Option<&[u8; 4]>,
    ) -> io::Result<Boxes> {
        let mut found = Vec::new();
        let mut at = start;
        while at + 8 <= end {
            let head = self.read(at, 8)?;
            let kind = [head[4], head[5], head[6], head[7]];
            let (header, size) = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
                0 => (8, end - at),
                1 => (16, u64::from_be_bytes(self.read(at + 8, 8)?.try_into().unwrap_or_default())),
                size => (8, u64::from(size)),
            };
            if size < header || size > end - at {
                return Err(io::Error::new(ErrorKind::InvalidData, "broken MP4 box"));
            }
            found.push((kind, (at + header, at + size)));
            if Some(&kind) == wanted {
                break;
            }
            at += size;
        }
        Ok(found)
    }

    fn find(&mut self, within: (u64, u64), kind: &[u8; 4]) -> io::Result<Option<(u64, u64)>> {
        Ok(self.children_until(within, Some(kind))?.into_iter().find(|(k, _)| k == kind).map(|(_, place)| place))
    }
}

/// Take one tag from its box's contents, which hold a "data" box with the value.
fn read_item(kind: &[u8; 4], item: &[u8], song: &mut Song) {
    // After the data box's own header come 8 bytes of type and locale.
    let Some(value) = item.get(4..8).filter(|k| *k == b"data").and_then(|_| item.get(16..)) else {
        return;
    };
    let text = || String::from_utf8_lossy(value).into_owned();
    let pair = || value.get(2..4).map_or(0, |n| u32::from(u16::from_be_bytes([n[0], n[1]])));
    match kind {
        b"\xa9nam" => song.title = text(),
        b"\xa9ART" => song.artist = text(),
        b"aART" => song.album_artist = text(),
        b"\xa9alb" => song.album = text(),
        b"trkn" => song.track = pair(),
        b"disk" => song.disc = pair(),
        b"plID" => {
            song.album_id = match value.len() {
                8 => u64::from_be_bytes(value.try_into().unwrap_or_default()),
                4 => u64::from(u32::from_be_bytes(value.try_into().unwrap_or_default())),
                _ => 0,
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A box with this type and contents.
    fn mp4_box(kind: &[u8; 4], contents: &[u8]) -> Vec<u8> {
        let mut out = ((contents.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend(kind);
        out.extend(contents);
        out
    }

    fn item(kind: &[u8; 4], value: &[u8]) -> Vec<u8> {
        let mut data = vec![0, 0, 0, 1, 0, 0, 0, 0];
        data.extend(value);
        mp4_box(kind, &mp4_box(b"data", &data))
    }

    /// A small file like amdl's, with the audio after the tags or before them.
    fn mp4_file(title: &str, album: &str, album_id: u64, track: u16, audio_first: bool) -> Vec<u8> {
        let items = [
            item(b"\xa9nam", title.as_bytes()),
            item(b"\xa9ART", b"Artist"),
            item(b"\xa9alb", album.as_bytes()),
            item(b"trkn", &[0, 0, 0, track as u8, 0, 9, 0, 0]),
            item(b"disk", &[0, 0, 0, 1, 0, 1]),
            item(b"covr", &[9; 300]),
            item(b"plID", &album_id.to_be_bytes()),
        ]
        .concat();
        let mut meta = vec![0; 4];
        meta.extend(mp4_box(b"hdlr", &[0; 25]));
        meta.extend(mp4_box(b"free", &[0; 3]));
        meta.extend(mp4_box(b"ilst", &items));
        let moov = mp4_box(b"moov", &mp4_box(b"udta", &mp4_box(b"meta", &meta)));
        let audio = mp4_box(b"mdat", &[7; 5000]);
        let parts = if audio_first { [audio, moov] } else { [moov, audio] };
        [mp4_box(b"ftyp", b"M4A \0\0\0\0"), parts.concat()].concat()
    }

    pub fn song(title: &str, album: &str, album_id: u64, atmos: bool) -> Song {
        Song {
            path: PathBuf::from(format!("/m/{album}/{title}{atmos}.m4a")),
            title: title.into(),
            artist: "Artist".into(),
            album: album.into(),
            album_id,
            atmos,
            track: title.len() as u32,
            size: 10,
            ..Song::default()
        }
    }

    #[test]
    fn reads_tags_wherever_they_are() {
        let dir = std::env::temp_dir().join(format!("rs-rip-tags-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for audio_first in [false, true] {
            let path = dir.join(format!("{audio_first}.m4a"));
            fs::write(&path, mp4_file("夜に駆ける", "Album", 1_499_378_108, 3, audio_first)).unwrap();
            let song = read_tags(&path).unwrap();
            assert_eq!(
                (song.title.as_str(), song.artist.as_str(), song.album.as_str()),
                ("夜に駆ける", "Artist", "Album")
            );
            assert_eq!((song.track, song.disc, song.album_id), (3, 1, 1_499_378_108));
        }
        fs::write(dir.join("broken.m4a"), b"\0\0\0\x50moovshort").unwrap();
        assert!(read_tags(&dir.join("broken.m4a")).is_err());
        fs::write(dir.join("empty.m4a"), b"").unwrap();
        assert_eq!(read_tags(&dir.join("empty.m4a")).unwrap_err().to_string(), "empty file");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn converted_songs_are_read_too() {
        if crate::check::missing_tool().is_some() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rs-rip-converted-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        let song = dir.join("Artist/Album/03. One.m4a");
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=d=1", "-c:a", "alac"])
            .args(["-metadata", "title=One", "-metadata", "artist=Artist", "-metadata", "album=Album"])
            .args(["-metadata", "track=3/12", "-metadata", "disc=1/2", "-metadata", "album_artist=Artist"])
            .arg(&song)
            .status()
            .unwrap();
        assert!(made.success());
        let mut tagged = fs::read(&song).unwrap();
        // ffmpeg can't write Apple's album id, so it is added as Hiro does.
        let id = mp4_box(b"plID", &[&[0, 0, 0, 24][..], b"data", &[0, 0, 0, 21, 0, 0, 0, 0], &77u64.to_be_bytes()].concat());
        tagged = add_item(&tagged, &id);
        fs::write(&song, tagged).unwrap();
        assert_eq!(read_tags(&song).unwrap().album_id, 77);

        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut found = Vec::new();
        for to in [crate::settings::Convert::Flac, crate::settings::Convert::Mp3, crate::settings::Convert::Opus] {
            let converted = crate::convert::convert(&song, to, true, &stop).unwrap();
            found.push(read_tags(&converted).unwrap());
        }
        fs::remove_file(&song).unwrap();
        let (songs, problems) = scan(&[(dir.clone(), Format::Lossless)], &[], |_| {});
        fs::remove_dir_all(&dir).unwrap();
        for song in &found {
            assert_eq!((song.title.as_str(), song.album_artist.as_str(), song.track, song.disc, song.album_id), ("One", "Artist", 3, 1, 77));
        }
        assert_eq!(songs.len(), 3, "{problems:?}");
        assert!(Library::new(songs).song(77, "Artist", "One").lossless);
    }

    /// The file with this item put among its tags.
    fn add_item(file: &[u8], item: &[u8]) -> Vec<u8> {
        let at = file.windows(4).position(|w| w == b"ilst").unwrap() - 4;
        let mut out = file.to_vec();
        out.splice(at + 8..at + 8, item.iter().copied());
        // Every box around it grows by as much.
        for kind in [b"ilst", b"meta", b"udta", b"moov"] {
            let start = out.windows(4).position(|w| w == kind).unwrap() - 4;
            let size = u32::from_be_bytes(out[start..start + 4].try_into().unwrap()) + item.len() as u32;
            out[start..start + 4].copy_from_slice(&size.to_be_bytes());
        }
        out
    }

    #[test]
    fn scans_folders_and_reuses_what_it_knows() {
        let dir = std::env::temp_dir().join(format!("rs-rip-scan-{}", std::process::id()));
        let atmos = dir.join("Atmos");
        fs::create_dir_all(atmos.join("Artist/Album")).unwrap();
        fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        fs::write(dir.join("Artist/Album/01. One.m4a"), mp4_file("One", "Album", 5, 1, false)).unwrap();
        fs::write(atmos.join("Artist/Album/01. One.m4a"), mp4_file("One", "Album", 5, 1, false)).unwrap();
        fs::write(dir.join("Artist/Album/cover.jpg"), b"x").unwrap();
        fs::write(dir.join("Artist/Album/bad.m4a"), b"nothing").unwrap();
        let folders = [(dir.clone(), Format::Lossless), (atmos.clone(), Format::Atmos)];

        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let private = dir.join("Artist/Album/01. One.m4a");
        fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
        let (songs, problems) = scan(&folders, &[], |_| {});
        assert_ne!(fs::metadata(&private).unwrap().mode() & 0o044, 0);
        assert!(problems[0].starts_with("made readable"), "{problems:?}");
        let problems: Vec<_> = problems.iter().filter(|p| !p.starts_with("made readable")).collect();
        assert_eq!(problems.len(), 1, "{problems:?}");
        let library = Library::new(songs.clone());
        assert_eq!(library.song(5, "Artist", "one"), Have { lossless: true, atmos: true, aac: false });
        assert_eq!(library.stats.songs, 2);

        // Known files are taken from the old index, without reading them.
        let mut old = songs.clone();
        old.iter_mut().for_each(|s| s.title = "Remembered".into());
        let (again, _) = scan(&folders, &old, |_| {});
        assert!(again.iter().all(|s| s.title == "Remembered"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atmos_albums_are_the_same_album() {
        let library = Library::new(vec![song("One", "Old", 0, false), song("One", "Old (Atmos)", 0, true)]);
        assert_eq!(library.album(0, "Artist", "Old"), AlbumHave { lossless: 1, atmos: 1, aac: 0 });
        let (albums, _) = library.search("old");
        assert_eq!(albums.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Old"], "listed once");
        // A lossless album may really be called that.
        assert_eq!(song("One", "Live (Atmos)", 0, false).album_name(), "Live (Atmos)");
    }

    #[test]
    fn matching() {
        let library = Library::new(vec![
            song("Blinding Lights", "After Hours", 11, false),
            song("Blinding Lights", "After Hours", 11, true),
            song("In Your Eyes", "After Hours", 11, false),
            song("Nameless", "Old Album", 0, false),
        ]);
        assert_eq!(library.song(11, "x", "BLINDING lights!").letters(), "L+A");
        assert_eq!(library.song(99, "Artist", "Blinding Lights").letters(), "L+A", "a single");
        assert!(!library.song(99, "Someone", "Blinding Lights").any());
        assert_eq!(library.album(11, "", ""), AlbumHave { lossless: 2, atmos: 1, aac: 0 });
        assert_eq!(library.album(11, "", "").formats().letters(), "L");
        assert_eq!(library.album(42, "artist", "old album").lossless, 1, "by name");
        let stats = library.stats;
        assert_eq!((stats.songs, stats.albums, stats.artists, stats.bytes), (4, 2, 1, 40));
    }

    #[test]
    fn searching() {
        let library = Library::new(vec![
            song("Blinding Lights", "After Hours", 11, false),
            song("Blinding Lights", "After Hours", 11, true),
            song("Hours", "Something", 12, false),
        ]);
        let (albums, songs) = library.search("after BLINDING");
        assert!(albums.is_empty());
        assert_eq!(songs.len(), 1, "one line for both formats");
        let (albums, songs) = library.search("hours");
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].songs, AlbumHave { lossless: 1, atmos: 1, aac: 0 });
        assert_eq!(songs.len(), 2);
        assert_eq!(library.search("  "), (Vec::new(), Vec::new()));
    }
}
