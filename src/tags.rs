//! Marks the album of an Atmos song as "Album (Atmos)" in its tags, so that players don't mix it up
//! with the same album in lossless, whose tags are otherwise the same. Only the tags change: the
//! room the longer name takes comes from the padding Hiro leaves after them, so the audio stays
//! where it is and nothing is encoded again.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::library::Song;

/// What is added to the album's name.
pub const ATMOS_MARK: &str = " (Atmos)";
/// The album and the name it is sorted by.
const ITEMS: [&[u8; 4]; 2] = [b"\xa9alb", b"soal"];
/// Tags with a larger `moov` than this are left alone, as something is odd about the file.
const MAX_MOOV: u64 = 64 * 1024 * 1024;

/// Whether an album's name says it is the Atmos version.
pub fn is_marked(album: &str) -> bool {
    album.trim_end().ends_with(ATMOS_MARK.trim_start())
}

/// The album's name without the Atmos mark.
pub fn unmarked(album: &str) -> &str {
    album.strip_suffix(ATMOS_MARK).unwrap_or(album)
}

/// A box inside the buffer it was found in.
#[derive(Debug, Clone, Copy)]
struct Found {
    kind: [u8; 4],
    start: usize,
    /// Where its contents start: after the header, and after version and flags for `meta`.
    inside: usize,
    end: usize,
    /// Whether its size takes 8 bytes.
    large: bool,
}

/// The boxes from `start` to `end`.
fn boxes(buffer: &[u8], start: usize, end: usize) -> Result<Vec<Found>, String> {
    let mut found = Vec::new();
    let mut at = start;
    while at + 8 <= end {
        let short = u32::from_be_bytes(buffer[at..at + 4].try_into().unwrap()) as u64;
        let kind: [u8; 4] = buffer[at + 4..at + 8].try_into().unwrap();
        let (size, header) = match short {
            1 if at + 16 <= end => (u64::from_be_bytes(buffer[at + 8..at + 16].try_into().unwrap()), 16),
            0 => ((end - at) as u64, 8),
            size => (size, 8),
        };
        let box_end = at.checked_add(size as usize).filter(|e| *e <= end && size >= header as u64);
        let Some(box_end) = box_end else { return Err("the tags are damaged".to_string()) };
        let inside = at + header + if &kind == b"meta" { 4 } else { 0 };
        found.push(Found { kind, start: at, inside: inside.min(box_end), end: box_end, large: short == 1 });
        at = box_end;
    }
    Ok(found)
}

fn child(buffer: &[u8], parent: &Found, kind: &[u8; 4]) -> Result<Option<Found>, String> {
    Ok(boxes(buffer, parent.inside, parent.end)?.into_iter().find(|b| &b.kind == kind))
}

/// Change a box's size by `by` bytes.
fn resize(buffer: &mut [u8], found: &Found, by: isize) {
    if found.large {
        let size = u64::from_be_bytes(buffer[found.start + 8..found.start + 16].try_into().unwrap());
        let size = (size as i64 + by as i64) as u64;
        buffer[found.start + 8..found.start + 16].copy_from_slice(&size.to_be_bytes());
    } else {
        let size = u32::from_be_bytes(buffer[found.start..found.start + 4].try_into().unwrap());
        let size = (size as i64 + by as i64) as u32;
        buffer[found.start..found.start + 4].copy_from_slice(&size.to_be_bytes());
    }
}

/// The padding inside `moov` after `after`, big enough to give up `delta` bytes, with the boxes
/// around it.
fn padding_inside(moov: &[u8], after: usize, delta: usize) -> Result<Option<Vec<Found>>, String> {
    fn look(buffer: &[u8], chain: &mut Vec<Found>, after: usize, delta: usize) -> Result<bool, String> {
        let parent = *chain.last().unwrap();
        for found in boxes(buffer, parent.inside, parent.end)? {
            let size = found.end - found.start;
            let header = found.inside - found.start;
            let fits = size == delta || size >= delta + header;
            if matches!(&found.kind, b"free" | b"skip") && found.start >= after && fits {
                chain.push(found);
                return Ok(true);
            }
            if matches!(&found.kind, b"udta" | b"meta") && found.end > after {
                chain.push(found);
                if look(buffer, chain, after, delta)? {
                    return Ok(true);
                }
                chain.pop();
            }
        }
        Ok(false)
    }
    let top = boxes(moov, 0, moov.len())?;
    let mut chain = vec![top[0]];
    Ok(look(moov, &mut chain, after, delta)?.then_some(chain))
}

/// Take `delta` bytes from the padding at the end of the chain, removing it if that's all of it.
fn shrink_padding(buffer: &mut Vec<u8>, chain: &[Found], delta: usize) {
    let (padding, parents) = chain.split_last().unwrap();
    if padding.end - padding.start == delta {
        buffer.drain(padding.start..padding.end);
    } else {
        resize(buffer, padding, -(delta as isize));
        buffer.drain(padding.end - delta..padding.end);
    }
    for parent in parents {
        resize(buffer, parent, -(delta as isize));
    }
}

/// Add the Atmos mark to the album of the MP4 file at `path`. Returns whether it changed anything:
/// files without an album, or already marked, are left as they are.
pub fn mark_atmos(path: &Path) -> Result<bool, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let length = file.metadata().map_err(|e| e.to_string())?.len();
    // The boxes at the top: their kind, start and size.
    let mut top = Vec::new();
    let mut at = 0u64;
    while at + 8 <= length {
        let mut header = [0u8; 16];
        file.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        file.read_exact(&mut header[..8]).map_err(|e| e.to_string())?;
        let mut size = u32::from_be_bytes(header[..4].try_into().unwrap()) as u64;
        if size == 1 {
            file.read_exact(&mut header[8..]).map_err(|e| e.to_string())?;
            size = u64::from_be_bytes(header[8..].try_into().unwrap());
        } else if size == 0 {
            size = length - at;
        }
        if size < 8 || at + size > length {
            return Err("not a complete MP4 file".to_string());
        }
        top.push(([header[4], header[5], header[6], header[7]], at, size));
        at += size;
    }
    let Some(place) = top.iter().position(|(kind, ..)| kind == b"moov") else {
        return Err("not an MP4 file".to_string());
    };
    let (_, moov_start, moov_size) = top[place];
    if moov_size > MAX_MOOV {
        return Err("its tags are too large to change".to_string());
    }
    let mut moov = vec![0; moov_size as usize];
    file.seek(SeekFrom::Start(moov_start)).map_err(|e| e.to_string())?;
    file.read_exact(&mut moov).map_err(|e| e.to_string())?;
    drop(file);

    // moov, udta, meta, ilst: the boxes around the items.
    let mut chain = vec![boxes(&moov, 0, moov.len())?[0]];
    for kind in [b"udta", b"meta", b"ilst"] {
        match child(&moov, chain.last().unwrap(), kind)? {
            Some(found) => chain.push(found),
            None => return Ok(false),
        }
    }
    // Each item to change, with its data, and its name as it is.
    let mut edits = Vec::new();
    for kind in ITEMS {
        let Some(item) = child(&moov, chain.last().unwrap(), kind)? else { continue };
        let Some(data) = child(&moov, &item, b"data")? else { continue };
        let Some(text) = moov.get(data.inside + 8..data.end) else { continue };
        let text = String::from_utf8_lossy(text).into_owned();
        if !is_marked(&text) {
            edits.push((item, data, text));
        }
    }
    let album_needs_it = edits.iter().any(|(item, ..)| &item.kind == b"\xa9alb");
    if !album_needs_it {
        return Ok(false);
    }
    let delta = ATMOS_MARK.len() * edits.len();
    let last_edit = edits.iter().map(|(_, data, _)| data.end).max().unwrap_or(0);

    // Make room, in the padding in moov, or in padding right after it, or at the end of the file.
    let inside = padding_inside(&moov, last_edit, delta)?;
    let after = top.get(place + 1).copied();
    let padding_after = after.filter(|(kind, _, size)| {
        matches!(kind, b"free" | b"skip") && (*size as usize == delta || *size as usize >= delta + 8)
    });
    if inside.is_none() && padding_after.is_none() && after.is_some() {
        return Err("there is no room in its tags for a longer album name".to_string());
    }
    if let Some(padding) = &inside {
        shrink_padding(&mut moov, padding, delta);
    }
    // Later edits first, so the places of earlier ones stay right.
    edits.sort_by_key(|(_, data, _)| std::cmp::Reverse(data.start));
    for (item, data, _) in &edits {
        moov.splice(data.end..data.end, ATMOS_MARK.bytes());
        for found in chain.iter().chain([item, data]) {
            resize(&mut moov, found, ATMOS_MARK.len() as isize);
        }
    }
    // What goes where moov was: moov, and what's left of the padding after it.
    let mut region = moov;
    if inside.is_none()
        && let Some((kind, _, size)) = padding_after
    {
        let left = size as usize - delta;
        if left > 0 {
            region.extend((left as u32).to_be_bytes());
            region.extend(kind);
            region.resize(region.len() + left - 8, 0);
        }
    }
    let expected = moov_size + if inside.is_some() { 0 } else { padding_after.map_or(0, |(_, _, s)| s) };
    if inside.is_some() || padding_after.is_some() {
        debug_assert_eq!(region.len() as u64, expected);
        if region.len() as u64 != expected {
            return Err("the tags came out the wrong size".to_string());
        }
    }
    write_region(path, moov_start, &region)?;
    Ok(true)
}

/// Write `region` at `at` in a copy of the file, then put the copy in its place.
fn write_region(path: &Path, at: u64, region: &[u8]) -> Result<(), String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // Hidden, and not a music file, until it is finished.
    let copy = path.with_file_name(format!(".{name}.rs-rip-tagging"));
    let result = (|| -> std::io::Result<()> {
        fs::copy(path, &copy)?;
        let mut file = fs::OpenOptions::new().write(true).open(&copy)?;
        file.seek(SeekFrom::Start(at))?;
        file.write_all(region)?;
        file.sync_all()?;
        fs::rename(&copy, path)
    })();
    result.map_err(|e| {
        let _ = fs::remove_file(&copy);
        e.to_string()
    })
}

/// Mark the albums of the Atmos songs in the library that aren't yet, keeping the library's
/// entries up to date. Returns how many were marked, what went wrong, and the files that changed
/// with the size and time they had before.
pub fn mark_library(songs: &mut [Song], mut progress: impl FnMut(usize)) -> (usize, Vec<String>, Vec<(std::path::PathBuf, u64, u64)>) {
    let (mut marked, mut problems, mut changed) = (0, Vec::new(), Vec::new());
    let is_mp4 = |song: &Song| song.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("m4a"));
    for song in songs.iter_mut().filter(|s| s.atmos && is_mp4(s) && !is_marked(&s.album)) {
        match mark_atmos(&song.path) {
            Ok(true) => {
                changed.push((song.path.clone(), song.size, song.modified));
                if let Ok(meta) = fs::metadata(&song.path) {
                    song.size = meta.len();
                    let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
                    song.modified = modified.map_or(0, |d| d.as_secs());
                }
                song.album.push_str(ATMOS_MARK);
                marked += 1;
                progress(marked);
            }
            Ok(false) => {}
            Err(e) => problems.push(format!("{}: album not marked as Atmos: {e}", song.path.display())),
        }
    }
    (marked, problems, changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::read_tags;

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

    /// A song with its tags and then `padding` bytes of padding in `meta`, and where the padding
    /// and the audio go.
    fn song(padding: Option<usize>, after_moov: &[Vec<u8>]) -> Vec<u8> {
        let items = [
            item(b"\xa9nam", b"One"),
            item(b"\xa9alb", b"Album"),
            item(b"soal", b"Album"),
            item(b"covr", &[9; 300]),
            item(b"plID", &5u64.to_be_bytes()),
        ]
        .concat();
        let mut meta = vec![0; 4];
        meta.extend(mp4_box(b"hdlr", &[0; 25]));
        meta.extend(mp4_box(b"ilst", &items));
        if let Some(padding) = padding {
            meta.extend(mp4_box(b"free", &vec![0; padding - 8]));
        }
        let trak = mp4_box(b"trak", &mp4_box(b"stco", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 2, 0]));
        let moov = mp4_box(b"moov", &[trak, mp4_box(b"udta", &mp4_box(b"meta", &meta))].concat());
        [mp4_box(b"ftyp", b"M4A \0\0\0\0"), moov, after_moov.concat()].concat()
    }

    fn sort_album(path: &Path) -> String {
        let bytes = fs::read(path).unwrap();
        let at = bytes.windows(4).position(|w| w == b"soal").unwrap();
        let size = u32::from_be_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        String::from_utf8_lossy(&bytes[at + 4 + 16..at + 4 + size]).into_owned()
    }

    #[test]
    fn marks_the_album_in_the_padding() {
        let dir = std::env::temp_dir().join(format!("rs-rip-tags-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let audio = mp4_box(b"mdat", &[7; 5000]);
        let cases = [
            ("padding.m4a", song(Some(100), std::slice::from_ref(&audio))),
            ("exact.m4a", song(Some(16), std::slice::from_ref(&audio))),
            ("after.m4a", song(None, &[mp4_box(b"free", &[0; 40]), audio.clone()])),
            ("last.m4a", [mp4_box(b"ftyp", b"M4A \0\0\0\0"), audio.clone(), song(None, &[])[16..].to_vec()].concat()),
            ("no room.m4a", song(Some(12), std::slice::from_ref(&audio))),
        ];
        let mut results = Vec::new();
        for (name, bytes) in &cases {
            let path = dir.join(name);
            fs::write(&path, bytes).unwrap();
            let first = mark_atmos(&path);
            let again = mark_atmos(&path);
            let after = fs::read(&path).unwrap();
            let tags = read_tags(&path).map(|s| (s.title, s.album, s.album_id));
            results.push((*name, first, again, bytes.clone(), after, tags, sort_album(&path)));
        }
        let leftovers = fs::read_dir(&dir).unwrap().count();
        fs::remove_dir_all(&dir).unwrap();

        let marked: Result<_, String> = Ok(("One".to_string(), "Album (Atmos)".to_string(), 5u64));
        for (name, first, again, before, after, tags, sort) in &results[..4] {
            assert_eq!((first, again), (&Ok(true), &Ok(false)), "{name}");
            assert_eq!(tags.as_ref().map_err(|e| e.to_string()).cloned(), marked.clone(), "{name}");
            assert_eq!(sort, "Album (Atmos)", "{name}");
            if *name != "last.m4a" {
                assert_eq!(after.len(), before.len(), "{name}: the same size");
                assert!(after.ends_with(&audio), "{name}: the audio is where it was");
            } else {
                assert_eq!(after.len(), before.len() + 16, "{name}");
                assert_eq!(after[..audio.len() + 16], before[..audio.len() + 16], "{name}");
            }
        }
        let (_, first, _, before, after, _, _) = &results[4];
        assert!(first.as_ref().unwrap_err().contains("no room"), "{first:?}");
        assert_eq!(after, before, "left alone");
        assert_eq!(leftovers, 5, "no copies left behind");
    }

    #[test]
    fn marks_the_library_once() {
        let dir = std::env::temp_dir().join(format!("rs-rip-mark-library-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let audio = mp4_box(b"mdat", &[7; 50]);
        let entry = |name: &str, atmos: bool| {
            let path = dir.join(name);
            fs::write(&path, song(Some(100), std::slice::from_ref(&audio))).unwrap();
            Song { path, atmos, album: "Album".into(), size: 1, modified: 2, ..Song::default() }
        };
        let mut songs = vec![entry("atmos.m4a", true), entry("lossless.m4a", false)];
        let (marked, problems, changed) = mark_library(&mut songs, |_| {});
        let again = mark_library(&mut songs, |_| {}).0;
        let albums = songs.iter().map(|s| read_tags(&s.path).unwrap().album).collect::<Vec<_>>();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!((marked, problems.len(), again), (1, 0, 0));
        assert_eq!(changed, [(songs[0].path.clone(), 1, 2)], "as it was before");
        assert_eq!((songs[0].album.as_str(), songs[0].album_name()), ("Album (Atmos)", "Album"));
        assert_ne!(songs[0].modified, 2, "the entry follows the file");
        assert_eq!(albums, ["Album (Atmos)", "Album"]);
    }

    #[test]
    fn marks() {
        assert!(is_marked("Album (Atmos)") && !is_marked("Album"));
        assert_eq!(unmarked("Album (Atmos)"), "Album");
        assert_eq!(unmarked("Album"), "Album");
    }
}
