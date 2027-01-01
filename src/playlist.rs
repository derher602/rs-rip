//! The songs of a playlist. Apple's public search doesn't list playlists, so Hiro is asked to
//! plan its download without downloading anything. That looks at every song's streams, so it
//! takes a while for long playlists.

use std::time::Duration;

use serde_json::Value;

use crate::config::Paths;
use crate::hiro;

const TIME_LIMIT: Duration = Duration::from_secs(300);

/// A song of a playlist, by its place in it, counting from 1.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Song {
    pub number: u32,
    pub name: String,
    pub artist: String,
}

/// The playlist's name and its songs.
pub fn list(paths: &Paths, url: &str) -> Result<(String, Vec<Song>), String> {
    // AAC, which every song has, so that none is left out for lack of a format.
    let options = ["--dry-run", "--quality", "aac"];
    let result = hiro::query(paths, &options, url, TIME_LIMIT, "Listing the playlist")?;
    read(&result)
}

fn read(result: &Value) -> Result<(String, Vec<Song>), String> {
    let text = |item: &Value, key: &str| item.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let listed = ["tracks", "failed"].into_iter().filter_map(|key| result.get(key)?.as_array()).flatten();
    let mut songs: Vec<Song> = listed
        .filter_map(|item| {
            Some(Song {
                number: item.get("index")?.as_u64()? as u32,
                name: text(item, "title"),
                artist: text(item, "artist"),
            })
        })
        .collect();
    songs.sort_by_key(|song| song.number);
    songs.dedup_by_key(|song| song.number);
    if songs.is_empty() {
        return Err("Cannot list the playlist: Hiro listed no songs".to_string());
    }
    let collection = result.get("collections").and_then(|c| c.get(0));
    let name = collection.map(|c| text(c, "title")).filter(|name| !name.is_empty());
    Ok((name.unwrap_or_else(|| "Playlist".to_string()), songs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_plan() {
        let result: Value = serde_json::from_str(
            r#"{"mode": "dry-run", "collections": [{"kind": "playlist", "title": "Today’s Hits", "total_tracks": 3}],
                "tracks": [
                    {"index": 2, "title": "Nicole Kidman", "artist": "ADÉLA", "output": "x"},
                    {"index": 1, "title": "VOGUE (feat. Tame Impala & FKA twigs)", "artist": "Don Toliver"}],
                "failed": [{"index": 3, "title": "Song - Remix", "error": "no variant"}]}"#,
        )
        .unwrap();
        let (name, songs) = read(&result).unwrap();
        assert_eq!(name, "Today’s Hits");
        let shown: Vec<_> = songs.iter().map(|s| (s.number, s.name.as_str(), s.artist.as_str())).collect();
        assert_eq!(
            shown,
            [
                (1, "VOGUE (feat. Tame Impala & FKA twigs)", "Don Toliver"),
                (2, "Nicole Kidman", "ADÉLA"),
                (3, "Song - Remix", ""),
            ]
        );
        assert!(read(&serde_json::json!({"tracks": []})).is_err());
    }

    /// With Hiro signed in: `cargo test real_playlist -- --ignored`.
    #[test]
    #[ignore]
    fn real_playlist() {
        let paths = Paths::load().unwrap();
        let (name, songs) = list(&paths, "https://music.apple.com/us/playlist/pl.f4d106fed2bd41149aaacabb233eb5eb").unwrap();
        println!("{name}: {} songs, first {:?}", songs.len(), songs.first());
        assert!(songs.len() > 10);
    }
}
