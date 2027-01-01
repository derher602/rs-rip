//! Searches Apple's public iTunes Search API, which needs no login.

use std::collections::HashSet;
use std::thread;
use std::time::Duration;

use serde::Deserialize;

use crate::link::Link;

const API: &str = "https://itunes.apple.com";
const MAX_ARTIST_SONGS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Kind {
    #[default]
    Song,
    Album,
    Artist,
    /// In the music folder already.
    LibraryAlbum,
    LibrarySong,
}

impl Kind {
    /// What its name is called in a column heading.
    pub fn title_label(self) -> &'static str {
        match self {
            Kind::Song => "Song",
            Kind::Album => "Album",
            Kind::Artist => "Artist",
            Kind::LibraryAlbum | Kind::LibrarySong => "Title",
        }
    }

    /// The heading of the part of the results that this is listed in.
    pub fn section(self) -> &'static str {
        match self {
            Kind::Song => "SONGS",
            Kind::Album => "ALBUMS",
            Kind::Artist => "ARTISTS",
            Kind::LibraryAlbum | Kind::LibrarySong => "IN YOUR LIBRARY",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    pub detail: String,
    pub url: String,
    /// Only needed to look up an artist's albums.
    pub id: u64,
    /// Address of the cover, if there is one.
    pub artwork: String,
    /// How many songs an album has.
    pub track_count: usize,
    /// The song's or album's name as Apple has it, to compare with the library.
    pub title: String,
    pub artist: String,
    pub album_id: u64,
    /// Where it is, for things in the library.
    pub file: String,
    /// A clean version of something explicit.
    pub clean: bool,
    /// The album a song is on.
    pub album: String,
    pub year: String,
    pub genre: String,
}

/// A song on an album or in a playlist.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Track {
    /// Apple's id, or for a playlist its place in it.
    pub id: String,
    pub number: u32,
    /// Only known for songs on an album.
    pub disc: u32,
    pub name: String,
    pub length: String,
    /// Only known for songs in a playlist.
    pub artist: String,
}

#[derive(Deserialize)]
struct Response {
    results: Vec<Entry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Entry {
    wrapper_type: String,
    artist_name: String,
    artist_id: u64,
    artist_link_url: String,
    primary_genre_name: String,
    collection_name: String,
    /// Set when the album's artist isn't the song's, as on "Various Artists" compilations.
    collection_artist_name: String,
    collection_id: u64,
    collection_view_url: String,
    collection_explicitness: String,
    track_count: u32,
    release_date: String,
    track_name: String,
    track_view_url: String,
    track_explicitness: String,
    is_streamable: Option<bool>,
    track_id: u64,
    track_number: u32,
    disc_number: u32,
    track_time_millis: u64,
    artwork_url100: String,
}

impl Entry {
    fn into_item(self) -> Option<Item> {
        let artwork = self.artwork_url100.replace("100x100bb", "300x300bb");
        let year = self.release_date.get(..4).unwrap_or_default().to_string();
        let genre = self.primary_genre_name.clone();
        let mark = |name: String, rating: &str| {
            if rating == "explicit" { format!("{name} [E]") } else { name }
        };
        let item = match self.wrapper_type.as_str() {
            "track" if self.is_streamable != Some(false) => Item {
                kind: Kind::Song,
                name: mark(self.track_name.clone(), &self.track_explicitness),
                detail: format!("{} · {}", self.artist_name, self.collection_name),
                url: self.track_view_url,
                id: self.artist_id,
                artwork,
                title: self.track_name,
                artist: self.artist_name,
                album_id: self.collection_id,
                album: self.collection_name,
                year,
                genre,
                ..Item::default()
            },
            "collection" => {
                let plural = if self.track_count == 1 { "" } else { "s" };
                Item {
                    kind: Kind::Album,
                    detail: format!(
                        "{} · {} · {} track{plural}",
                        self.artist_name,
                        if year.is_empty() { "?" } else { &year },
                        self.track_count
                    ),
                    name: mark(self.collection_name.clone(), &self.collection_explicitness),
                    url: self.collection_view_url,
                    id: self.artist_id,
                    artwork,
                    track_count: self.track_count as usize,
                    title: self.collection_name,
                    artist: self.artist_name,
                    album_id: self.collection_id,
                    clean: self.collection_explicitness == "cleaned",
                    year,
                    genre,
                    ..Item::default()
                }
            }
            "artist" => Item {
                kind: Kind::Artist,
                name: self.artist_name,
                detail: self.primary_genre_name,
                genre,
                url: self.artist_link_url,
                id: self.artist_id,
                ..Item::default() // Apple lists no artwork for artists
            },
            _ => return None,
        };
        (!item.url.is_empty()).then_some(item)
    }
}

/// Songs, then albums, then artists. Parts that failed are reported separately.
pub fn search(text: &str, storefront: &str) -> (Vec<Item>, Vec<String>) {
    let mut items = Vec::new();
    let mut errors = Vec::new();
    thread::scope(|scope| {
        let requests = [("song", "10"), ("album", "10"), ("musicArtist", "5")].map(|(entity, limit)| {
            scope.spawn(move || {
                get(
                    "search",
                    &[
                        ("term", text),
                        ("country", storefront),
                        ("media", "music"),
                        ("entity", entity),
                        ("limit", limit),
                    ],
                )
            })
        });
        for request in requests {
            match request.join().expect("search thread panicked") {
                Ok(entries) => items.extend(entries.into_iter().filter_map(Entry::into_item)),
                Err(e) => errors.push(e),
            }
        }
    });
    errors.dedup();
    (items, errors)
}

/// An artist's name with their best known songs and all their albums. Parts that failed are
/// reported separately.
pub fn artist_page(id: &str, storefront: &str) -> (String, Vec<Item>, Vec<String>) {
    let lookup = |entity, limit| {
        get("lookup", &[("id", id), ("entity", entity), ("country", storefront), ("limit", limit)])
    };
    let (songs, albums) = thread::scope(|scope| {
        // More than are shown, as some get left out.
        let songs = scope.spawn(|| lookup("song", "50"));
        let albums = lookup("album", "200");
        (songs.join().expect("search thread panicked"), albums)
    });
    let mut name = String::new();
    let mut items = Vec::new();
    let mut errors = Vec::new();
    for (result, pick) in [(songs, top_songs as fn(Vec<Entry>) -> Vec<Entry>), (albums, newest_albums)] {
        match result {
            Ok(entries) => {
                if let Some(artist) = entries.iter().find(|e| e.wrapper_type == "artist") {
                    name = artist.artist_name.clone();
                }
                items.extend(pick(entries).into_iter().filter_map(Entry::into_item));
            }
            Err(e) => errors.push(e),
        }
    }
    errors.dedup();
    (name, items, errors)
}

/// The first few songs in Apple's order, without ones that can't be had or that are repeated
/// because they are on several albums.
fn top_songs(mut entries: Vec<Entry>) -> Vec<Entry> {
    let mut seen = HashSet::new();
    entries.retain(|e| {
        e.wrapper_type == "track"
            && e.is_streamable != Some(false)
            && seen.insert((e.track_name.to_lowercase(), e.artist_name.clone()))
    });
    entries.truncate(MAX_ARTIST_SONGS);
    entries
}

fn newest_albums(mut entries: Vec<Entry>) -> Vec<Entry> {
    entries.retain(|e| e.wrapper_type == "collection");
    entries.sort_by(|a, b| b.release_date.cmp(&a.release_date));
    entries
}

/// The songs on an album, in order. Apple lists at most 200.
pub fn album_songs(id: &str, storefront: &str) -> Result<Vec<Track>, String> {
    let query = [("id", id), ("entity", "song"), ("country", storefront), ("limit", "200")];
    Ok(sort_songs(get("lookup", &query)?))
}

fn sort_songs(mut entries: Vec<Entry>) -> Vec<Track> {
    entries.retain(|e| e.wrapper_type == "track" && e.track_id > 0);
    entries.sort_by_key(|e| (e.disc_number, e.track_number));
    let songs = entries.into_iter().map(|e| {
        let seconds = e.track_time_millis / 1000;
        Track {
            id: e.track_id.to_string(),
            number: e.track_number,
            disc: e.disc_number,
            name: e.track_name,
            length: format!("{}:{:02}", seconds / 60, seconds % 60),
            artist: String::new(),
        }
    });
    songs.collect()
}

/// A song found by its name and artist, as with songs from a playlist: its album, and Apple's id
/// of the song. If the album's name is known, that album is preferred.
pub fn find_song(name: &str, artist: &str, album: &str, storefront: &str) -> Result<Option<(Item, String)>, String> {
    let term = format!("{name} {artist}");
    let query = [("term", term.as_str()), ("country", storefront), ("media", "music"), ("entity", "song"), ("limit", "10")];
    Ok(pick_album(get("search", &query)?, name, artist, album))
}

/// The album of the song with this name, and the song's id, preferring the same artist and
/// leaving out collections of other people's songs, unless that is the album asked for.
fn pick_album(entries: Vec<Entry>, name: &str, artist: &str, album: &str) -> Option<(Item, String)> {
    let plain = crate::library::plain;
    let (name, album) = (plain(name), plain(album));
    // "A & B" is also found as A's song, or B's.
    let artists: Vec<String> =
        std::iter::once(artist).chain(artist.split(['&', ','])).map(plain).filter(|a| !a.is_empty()).collect();
    // The album must be the artist's own, not a compilation that has the song too.
    let is_theirs = |e: &Entry| {
        let album_artist = plain(&e.collection_artist_name);
        album_artist.is_empty() || artists.contains(&album_artist)
    };
    let on_album = |e: &Entry| !album.is_empty() && plain(&e.collection_name) == album;
    let mut songs: Vec<Entry> = entries
        .into_iter()
        .filter(|e| e.wrapper_type == "track" && plain(&e.track_name) == name && (is_theirs(e) || on_album(e)))
        .collect();
    let by = |artist: &String| -> Vec<usize> {
        (0..songs.len()).filter(|at| plain(&songs[*at].artist_name) == *artist).collect()
    };
    let theirs = artists.iter().map(by).find(|found| !found.is_empty())?;
    let at = theirs.iter().copied().find(|at| on_album(&songs[*at])).or_else(|| theirs.iter().copied().find(|at| is_theirs(&songs[*at])))?;
    let found = songs.swap_remove(at);
    let song_id = found.track_id.to_string();
    let url = found.collection_view_url.split('?').next().unwrap_or_default().to_string();
    let album = Entry {
        wrapper_type: "collection".to_string(),
        collection_view_url: url,
        artist_name: found.artist_name,
        artist_id: found.artist_id,
        collection_name: found.collection_name,
        collection_id: found.collection_id,
        collection_explicitness: found.collection_explicitness,
        track_count: found.track_count,
        release_date: found.release_date,
        artwork_url100: found.artwork_url100,
        ..Entry::default()
    };
    Some((album.into_item()?, song_id))
}

/// Download a cover. Only from Apple's image servers, and only if it's a sensible size.
pub fn cover(address: &str) -> Option<Vec<u8>> {
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    if !is_cover_address(address) {
        return None;
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .https_only(true)
        .max_redirects(0)
        .build()
        .into();
    agent.get(address).call().ok()?.body_mut().with_config().limit(MAX_BYTES).read_to_vec().ok()
}

fn is_cover_address(address: &str) -> bool {
    url::Url::parse(address).is_ok_and(|url| {
        url.scheme() == "https" && url.host_str().is_some_and(|host| host.ends_with(".mzstatic.com"))
    })
}

/// The name of whatever a pasted link points at, if Apple lists it.
pub fn title(link: &Link) -> Option<String> {
    let query = [("id", link.id.as_str()), ("country", &link.storefront)];
    let entries = get("lookup", &query).ok()?;
    entries.into_iter().find_map(Entry::into_item).map(|item| item.name)
}

fn get(path: &str, query: &[(&str, &str)]) -> Result<Vec<Entry>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let mut response = agent
        .get(format!("{API}/{path}"))
        .query_pairs(query.iter().copied())
        .call()
        .map_err(|e| match e {
            ureq::Error::StatusCode(403 | 429) => {
                "Apple is limiting searches. Wait a minute and try again.".to_string()
            }
            e => format!("Search failed: {e}"),
        })?;
    let response: Response = response
        .body_mut()
        .read_json()
        .map_err(|e| format!("Search returned something unexpected: {e}"))?;
    Ok(response.results)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(json: &str) -> Vec<Entry> {
        serde_json::from_str::<Response>(json).unwrap().results
    }

    #[test]
    fn songs_albums_and_artists() {
        let items: Vec<Item> = entries(
            r#"{"resultCount":4,"results":[
            {"wrapperType":"track","kind":"song","artistId":1,"artistName":"Artist","collectionName":"Album","trackName":"Song","trackViewUrl":"https://music.apple.com/us/album/x/22?i=33&uo=4","trackExplicitness":"explicit","isStreamable":true},
            {"wrapperType":"track","kind":"song","trackName":"Purchase only","trackViewUrl":"https://music.apple.com/us/album/x/22?i=34","isStreamable":false},
            {"wrapperType":"collection","artistId":1,"artistName":"Artist","collectionName":"Album","collectionViewUrl":"https://music.apple.com/us/album/x/22?uo=4","trackCount":12,"releaseDate":"2024-03-04T08:00:00Z","collectionPrice":11.88},
            {"wrapperType":"artist","artistId":1,"artistName":"Artist","artistLinkUrl":"https://music.apple.com/us/artist/x/11?uo=4","primaryGenreName":"Pop"}]}"#,
        )
        .into_iter()
        .filter_map(Entry::into_item)
        .collect();

        let shown: Vec<_> = items.iter().map(|i| (i.kind, i.name.as_str(), i.detail.as_str())).collect();
        assert_eq!(
            shown,
            [
                (Kind::Song, "Song [E]", "Artist · Album"),
                (Kind::Album, "Album", "Artist · 2024 · 12 tracks"),
                (Kind::Artist, "Artist", "Pop"),
            ]
        );
        for item in &items {
            assert!(crate::link::parse(&item.url, "us").is_ok(), "{}", item.url);
        }
    }

    #[test]
    fn albums_of_playlist_songs() {
        let found = |name, artist| {
            let json = r#"{"results":[
                {"wrapperType":"track","trackName":"Hit","artistName":"Other","collectionName":"Covers","collectionId":5,"collectionViewUrl":"https://music.apple.com/us/album/covers/5?i=50&uo=4"},
                {"wrapperType":"track","trackName":"Hit","artistName":"A","collectionArtistName":"Various Artists","collectionName":"Now 100","collectionId":4,"collectionViewUrl":"https://music.apple.com/us/album/now/4?i=40"},
                {"wrapperType":"track","trackName":"Hit (Live)","artistName":"A","collectionName":"Live","collectionId":6,"collectionViewUrl":"https://music.apple.com/us/album/live/6?i=60"},
                {"wrapperType":"track","trackName":"Hit","artistName":"A","collectionName":"Album","collectionId":7,"trackCount":9,"collectionViewUrl":"https://music.apple.com/us/album/album/7?i=70&uo=4"}]}"#;
            pick_album(entries(json), name, artist, "").map(|(item, _)| (item.kind, item.title, item.album_id, item.url))
        };
        let album = (Kind::Album, "Album".to_string(), 7, "https://music.apple.com/us/album/album/7".to_string());
        assert_eq!(found("hit", "A"), Some(album.clone()));
        assert_eq!(found("Hit", "A & B"), Some(album), "one of several artists");
        assert_eq!(found("Miss", "A"), None);
        assert_eq!(found("Hit", "Nobody"), None);
    }

    #[test]
    fn songs_on_the_album_asked_for() {
        let json = r#"{"results":[
            {"wrapperType":"track","trackName":"Hit","artistName":"A","trackId":70,"collectionName":"Album","collectionId":7,"collectionViewUrl":"https://music.apple.com/us/album/album/7?i=70"},
            {"wrapperType":"track","trackName":"Hit","artistName":"A","trackId":80,"collectionName":"Best Of","collectionId":8,"collectionViewUrl":"https://music.apple.com/us/album/best/8?i=80"},
            {"wrapperType":"track","trackName":"Hit","artistName":"A","trackId":40,"collectionArtistName":"Various Artists","collectionName":"Now 100","collectionId":4,"collectionViewUrl":"https://music.apple.com/us/album/now/4?i=40"}]}"#;
        let found = |album| pick_album(entries(json), "Hit", "A", album).map(|(item, id)| (item.album_id, id));
        assert_eq!(found(""), Some((7, "70".to_string())));
        assert_eq!(found("Best Of"), Some((8, "80".to_string())));
        assert_eq!(found("Now 100"), Some((4, "40".to_string())), "a compilation, when that's the one");
        assert_eq!(found("Gone"), Some((7, "70".to_string())), "another album of theirs if that one isn't there");
    }

    #[test]
    fn newest_albums_first() {
        let albums = newest_albums(entries(
            r#"{"results":[
            {"wrapperType":"artist","artistName":"Artist","artistLinkUrl":"u"},
            {"wrapperType":"collection","collectionName":"Old","collectionViewUrl":"u","releaseDate":"2001-01-01"},
            {"wrapperType":"collection","collectionName":"New","collectionViewUrl":"u","releaseDate":"2024-01-01"}]}"#,
        ));
        assert_eq!(albums.iter().map(|a| a.collection_name.as_str()).collect::<Vec<_>>(), ["New", "Old"]);
    }

    #[test]
    fn artist_songs_without_repeats() {
        let songs = top_songs(entries(
            r#"{"results":[
            {"wrapperType":"artist","artistName":"A"},
            {"wrapperType":"track","trackName":"Hit","artistName":"A","collectionName":"Album"},
            {"wrapperType":"track","trackName":"Gone","artistName":"A","isStreamable":false},
            {"wrapperType":"track","trackName":"hit","artistName":"A","collectionName":"Single"},
            {"wrapperType":"track","trackName":"Hit","artistName":"B & A"}]}"#,
        ));
        let shown: Vec<_> = songs.iter().map(|s| (s.track_name.as_str(), s.artist_name.as_str())).collect();
        assert_eq!(shown, [("Hit", "A"), ("Hit", "B & A")]);

        let many = (0..50).map(|i| format!(r#"{{"wrapperType":"track","trackName":"{i}"}}"#));
        let json = format!(r#"{{"results":[{}]}}"#, many.collect::<Vec<_>>().join(","));
        assert_eq!(top_songs(entries(&json)).len(), MAX_ARTIST_SONGS);
    }

    #[test]
    fn songs_in_disc_order() {
        let songs = sort_songs(entries(
            r#"{"results":[
            {"wrapperType":"collection","collectionName":"Album"},
            {"wrapperType":"track","trackId":3,"discNumber":2,"trackNumber":1,"trackName":"Third","trackTimeMillis":61000},
            {"wrapperType":"track","trackId":2,"discNumber":1,"trackNumber":2,"trackName":"Second","trackTimeMillis":605999},
            {"wrapperType":"track","trackId":1,"discNumber":1,"trackNumber":1,"trackName":"First"}]}"#,
        ));
        let shown: Vec<_> = songs.iter().map(|s| (s.id.as_str(), s.name.as_str(), s.length.as_str())).collect();
        assert_eq!(shown, [("1", "First", "0:00"), ("2", "Second", "10:05"), ("3", "Third", "1:01")]);
    }

    #[test]
    fn covers_only_come_from_apple() {
        let item = entries(
            r#"{"results":[{"wrapperType":"collection","collectionViewUrl":"u","artworkUrl100":"https://is1-ssl.mzstatic.com/image/a.jpg/100x100bb.jpg"}]}"#,
        )
        .remove(0)
        .into_item()
        .unwrap();
        assert!(item.artwork.ends_with("/300x300bb.jpg") && is_cover_address(&item.artwork));
        for address in ["", "http://is1.mzstatic.com/a", "https://mzstatic.com.example.com/a", "https://xmzstatic.com/a"] {
            assert!(!is_cover_address(address), "{address}");
        }
    }
}
