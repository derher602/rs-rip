//! Playlist files (.m3u8) that Navidrome and most players read, made from songs that are already
//! in the music folders.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// In every file written here. Files without it are somebody else's and are left alone.
const MARK: &str = "# Made by rs-rip";
/// Room for a number and the ending within the 255 bytes a file name may have.
const MAX_NAME: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    /// Seconds, or None when not known.
    pub length: Option<u32>,
    /// As in "Artist - Title".
    pub label: String,
}

#[derive(Debug, PartialEq)]
pub enum Written {
    New,
    Changed,
    Same,
}

/// Writes playlists to one folder, each to its own file.
pub struct Writer {
    folder: PathBuf,
    used: HashSet<String>,
}

impl Writer {
    pub fn new(folder: &Path) -> Result<Self, String> {
        let error = |e| format!("Cannot use the playlist folder {}: {e}", folder.display());
        fs::create_dir_all(folder).map_err(error)?;
        Ok(Writer { folder: folder.canonicalize().map_err(error)?, used: HashSet::new() })
    }

    /// Write a playlist, replacing the one it wrote before under this name.
    pub fn write(&mut self, name: &str, entries: &[Entry]) -> Result<(PathBuf, Written), String> {
        let base = file_name(name);
        let numbered = (2..).map(|n| format!("{base} ({n})"));
        let free = std::iter::once(base.clone()).chain(numbered).find(|n| !self.used.contains(&n.to_lowercase()));
        let base = free.unwrap_or(base);
        self.used.insert(base.to_lowercase());

        let path = self.folder.join(format!("{base}.m3u8"));
        let text = self.contents(name, entries);
        let written = match fs::read(&path) {
            Ok(old) if old == text.as_bytes() => return Ok((path, Written::Same)),
            Ok(old) if !String::from_utf8_lossy(&old).lines().any(|line| line == MARK) => {
                return Err(format!("{} wasn't made by rs-rip, so it was left alone", path.display()));
            }
            Ok(_) => Written::Changed,
            Err(e) if e.kind() == ErrorKind::NotFound => Written::New,
            Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
        };
        // Through a copy, as a music server may read it at any moment.
        let copy = self.folder.join(format!(".{base}.new"));
        fs::write(&copy, text)
            .and_then(|()| fs::rename(&copy, &path))
            .map_err(|e| format!("Cannot save {}: {e}", path.display()))?;
        Ok((path, written))
    }

    fn contents(&self, name: &str, entries: &[Entry]) -> String {
        let mut text = format!("#EXTM3U\n{MARK}\n#PLAYLIST:{}\n", one_line(name));
        for entry in entries {
            let Some(path) = self.relative(&entry.path) else { continue };
            let length = entry.length.map_or(-1, i64::from);
            text += &format!("#EXTINF:{length},{}\n{path}\n", one_line(&entry.label));
        }
        text
    }

    /// The way from the playlist to a song. Relative, as Navidrome often runs in a container
    /// where the music folder has another name.
    fn relative(&self, song: &Path) -> Option<String> {
        let folder = song.parent()?.canonicalize().ok()?;
        let path = relative(&self.folder, &folder.join(song.file_name()?));
        let path = path.to_str().filter(|p| !p.contains(['\n', '\r']))?;
        // A line that starts with "#" is a comment.
        Some(if path.starts_with('#') { format!("./{path}") } else { path.to_string() })
    }
}

fn relative(from: &Path, to: &Path) -> PathBuf {
    let shared = from.components().zip(to.components()).take_while(|(a, b)| a == b).count();
    let up = from.components().skip(shared).map(|_| Component::ParentDir);
    up.chain(to.components().skip(shared)).collect()
}

fn one_line(text: &str) -> String {
    text.split(['\n', '\r']).collect::<Vec<_>>().join(" ")
}

/// A playlist's name as a file name.
fn file_name(name: &str) -> String {
    let safe: String =
        name.chars().map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c }).collect();
    let mut safe = safe.trim().trim_start_matches('.').to_string();
    while safe.len() > MAX_NAME {
        safe.pop();
    }
    if safe.is_empty() { "Playlist".to_string() } else { safe }
}

/// The songs of a folder in the order of their file names, where "2." comes before "10.".
pub fn folder_entries(folder: &Path) -> Vec<Entry> {
    let mut files = crate::check::music_files(folder);
    files.sort_by(|a, b| by_number(&a.to_string_lossy(), &b.to_string_lossy()));
    files
        .into_iter()
        .map(|path| {
            let label = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            Entry { path, length: None, label }
        })
        .collect()
}

/// Compares text, with the numbers in it by their value.
fn by_number(a: &str, b: &str) -> Ordering {
    let parts = |text: &str| -> Vec<(u64, String)> {
        let mut parts: Vec<(bool, String)> = Vec::new();
        for c in text.chars() {
            let digit = c.is_ascii_digit();
            match parts.last_mut().filter(|(d, _)| *d == digit) {
                Some((_, part)) => part.push(c),
                None => parts.push((digit, c.to_string())),
            }
        }
        parts.into_iter().map(|(_, part)| (part.parse().unwrap_or(u64::MAX), part.to_lowercase())).collect()
    };
    parts(a).cmp(&parts(b)).then_with(|| a.cmp(b))
}

/// Seconds as in "3:20".
pub fn clock(seconds: f64) -> String {
    let seconds = seconds as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(file_name("AC/DC: best?"), "AC_DC_ best_");
        assert_eq!(file_name("../x"), "_x");
        assert_eq!(file_name(" .. "), "Playlist");
        assert!(file_name(&"夜".repeat(200)).len() <= MAX_NAME);
    }

    #[test]
    fn numbers_in_order() {
        let mut names = ["10. b", "2. c", "02. a", "1. z"];
        names.sort_by(|a, b| by_number(a, b));
        assert_eq!(names[0], "1. z");
        assert_eq!(names[3], "10. b");
    }

    #[test]
    fn writes_only_its_own_files() {
        let dir = std::env::temp_dir().join(format!("rs-rip-m3u-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Artist/#1")).unwrap();
        let song = dir.join("Artist/#1/01. Song.m4a");
        fs::write(&song, b"x").unwrap();
        let entries = [Entry { path: song, length: Some(200), label: "Artist - Song".into() }];
        let folder = dir.join("Playlists");

        let mut writer = Writer::new(&folder).unwrap();
        let (path, written) = writer.write("Mix", &entries).unwrap();
        assert_eq!(written, Written::New);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "#EXTM3U\n# Made by rs-rip\n#PLAYLIST:Mix\n#EXTINF:200,Artist - Song\n../Artist/#1/01. Song.m4a\n"
        );
        let (second, _) = writer.write("mix", &[]).unwrap();
        assert!(second.ends_with("mix (2).m3u8"), "two playlists with one name");

        let mut writer = Writer::new(&folder).unwrap();
        assert_eq!(writer.write("Mix", &entries).unwrap().1, Written::Same);
        fs::write(folder.join("Mine.m3u8"), "#EXTM3U\n").unwrap();
        assert!(writer.write("Mine", &entries).is_err());
        assert_eq!(fs::read_to_string(folder.join("Mine.m3u8")).unwrap(), "#EXTM3U\n");

        let mut inside = Writer::new(&dir.join("Artist")).unwrap();
        let (path, _) = inside.write("Mix", &entries).unwrap();
        assert!(fs::read_to_string(path).unwrap().contains("\n./#1/01. Song.m4a\n"), "not a comment");
        fs::remove_dir_all(dir).unwrap();
    }
}
