//! Playlists from the library file that Apple's Music app and iTunes export (File > Library >
//! Export Library). It is only read, and nothing is asked of Apple.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Track {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Artist")]
    pub artist: String,
    #[serde(rename = "Album")]
    pub album: String,
    /// Milliseconds.
    #[serde(rename = "Total Time")]
    pub length: Option<u64>,
}

#[derive(Debug, PartialEq)]
pub struct Playlist {
    pub name: String,
    pub tracks: Vec<Track>,
}

#[derive(Deserialize)]
struct Export {
    #[serde(rename = "Tracks", default)]
    tracks: HashMap<String, Track>,
    #[serde(rename = "Playlists", default)]
    playlists: Vec<ExportedPlaylist>,
}

#[derive(Deserialize)]
struct ExportedPlaylist {
    #[serde(rename = "Name", default)]
    name: String,
    /// The whole library, which is listed as a playlist too.
    #[serde(rename = "Master", default)]
    master: bool,
    /// Set on built-in ones such as "Music" and "Downloaded".
    #[serde(rename = "Distinguished Kind")]
    built_in: Option<i64>,
    #[serde(rename = "Folder", default)]
    folder: bool,
    #[serde(rename = "Playlist Items", default)]
    items: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    #[serde(rename = "Track ID")]
    track: u64,
}

pub fn read(path: &Path) -> Result<Vec<Playlist>, String> {
    let export: Export = plist::from_file(path)
        .map_err(|e| format!("Cannot read {} as an exported Apple Music library: {e}", path.display()))?;
    Ok(playlists(export))
}

fn playlists(export: Export) -> Vec<Playlist> {
    let wanted = export.playlists.into_iter().filter(|p| !p.master && !p.folder && p.built_in.is_none());
    wanted
        .map(|playlist| Playlist {
            tracks: playlist.items.iter().filter_map(|i| export.tracks.get(&i.track.to_string()).cloned()).collect(),
            name: playlist.name,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_export() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Major Version</key><integer>1</integer><key>Date</key><date>2026-12-31T10:00:00Z</date>
<key>Tracks</key><dict>
<key>7</key><dict><key>Track ID</key><integer>7</integer><key>Name</key><string>One &#38; Two</string>
<key>Artist</key><string>A</string><key>Total Time</key><integer>200500</integer></dict>
</dict>
<key>Playlists</key><array>
<dict><key>Name</key><string>Library</string><key>Master</key><true/></dict>
<dict><key>Name</key><string>Music</string><key>Distinguished Kind</key><integer>4</integer></dict>
<dict><key>Name</key><string>Folder</string><key>Folder</key><true/></dict>
<dict><key>Name</key><string>Mine</string><key>Playlist Items</key><array>
<dict><key>Track ID</key><integer>7</integer></dict><dict><key>Track ID</key><integer>8</integer></dict>
</array></dict></array></dict></plist>"#;
        let found = playlists(plist::from_bytes(xml.as_bytes()).unwrap());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "Mine");
        let track = Track { name: "One & Two".into(), artist: "A".into(), album: String::new(), length: Some(200_500) };
        assert_eq!(found[0].tracks, [track]);
    }
}
