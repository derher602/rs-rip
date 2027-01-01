//! Turns whatever Apple Music link was pasted into one plain form.

use url::Url;

const HOSTS: [&str; 6] = [
    "music.apple.com",
    "beta.music.apple.com",
    "classical.music.apple.com",
    "geo.music.apple.com",
    "embed.music.apple.com",
    "itunes.apple.com",
];

const KINDS: [&str; 6] = ["song", "album", "artist", "playlist", "music-video", "station"];

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub url: String,
    pub kind: &'static str,
    /// The track for a song inside an album, otherwise whatever the link points at.
    pub id: String,
    pub storefront: String,
}

/// Whether the text is meant as a link rather than a search.
pub fn looks_like_link(text: &str) -> bool {
    let text = clean(text);
    !text.contains(char::is_whitespace) && (text.contains("://") || text.contains("apple.co"))
}

fn clean(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || "\"'<>".contains(c))
}

pub fn parse(text: &str, default_storefront: &str) -> Result<Link, String> {
    let text = clean(text);
    let with_scheme = if text.contains("://") {
        text.to_string()
    } else {
        format!("https://{text}")
    };
    let url = Url::parse(&with_scheme).map_err(|e| format!("\"{text}\" is not a valid link: {e}"))?;

    let host = url.host_str().unwrap_or_default();
    if host == "apple.co" {
        return Err(format!(
            "{text} is a short link. Open it in a browser and paste the full address."
        ));
    }
    if !HOSTS.contains(&host) {
        return Err(format!("{text} is not an Apple Music link"));
    }

    let mut parts: Vec<&str> = url
        .path_segments()
        .map(|segments| segments.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    let has_storefront = parts
        .first()
        .is_some_and(|s| s.len() == 2 && s.chars().all(|c| c.is_ascii_alphabetic()));
    let storefront = if has_storefront {
        parts.remove(0).to_ascii_lowercase()
    } else {
        default_storefront.to_string()
    };

    // Playlists in someone's library have no public address, and Hiro can't read them.
    if parts.first() == Some(&"library") {
        return Err("That link is to something in your library, which only you can see. In Apple Music, \
            use Share Playlist > Copy Link and paste that link, or open your exported Library.xml with Ctrl+F"
            .to_string());
    }
    let unsupported = || {
        format!("{text} is not a song, album, artist, playlist, music video or station link")
    };
    // What's left is <kind>/<id> or <kind>/<name>/<id>.
    let (kind, id) = match parts.as_slice() {
        [kind, id] | [kind, _, id] => (*kind, *id),
        _ => return Err(unsupported()),
    };
    let Some(kind) = KINDS.into_iter().find(|k| *k == kind) else {
        return Err(unsupported());
    };

    let id = id.strip_prefix("id").unwrap_or(id);
    let valid_id = match kind {
        "playlist" => is_prefixed_id(id, "pl."),
        "station" => is_prefixed_id(id, "ra."),
        _ => is_number(id),
    };
    if !valid_id {
        return Err(unsupported());
    }

    let mut id = id.to_string();
    let mut clean_url = format!("https://music.apple.com/{storefront}/{kind}/{id}");
    if kind == "album"
        && let Some((_, track)) = url.query_pairs().find(|(key, _)| key == "i")
    {
        // Don't quietly fetch the whole album when one track was meant.
        if !is_number(&track) {
            return Err(format!("{text} has an invalid track number"));
        }
        clean_url.push_str(&format!("?i={track}"));
        id = track.into_owned();
    }

    Ok(Link { url: clean_url, kind, id, storefront })
}

/// Apple's ids have more than one digit.
fn is_number(id: &str) -> bool {
    id.len() >= 2 && id.chars().all(|c| c.is_ascii_digit())
}

fn is_prefixed_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> String {
        parse(text, "us").unwrap().url
    }

    #[test]
    fn every_kind() {
        for (input, path) in [
            ("https://music.apple.com/gb/song/some-name/1234567", "gb/song/1234567"),
            ("https://music.apple.com/gb/album/some-name/1234567", "gb/album/1234567"),
            ("https://music.apple.com/gb/album/some-name/1234567?i=7654321", "gb/album/1234567?i=7654321"),
            ("https://music.apple.com/gb/artist/some-name/1234567", "gb/artist/1234567"),
            ("https://music.apple.com/gb/playlist/some-name/pl.u-Ab_12-c", "gb/playlist/pl.u-Ab_12-c"),
            ("https://music.apple.com/gb/music-video/some-name/1234567", "gb/music-video/1234567"),
            ("https://music.apple.com/gb/station/some-name/ra.1234567", "gb/station/ra.1234567"),
        ] {
            assert_eq!(ok(input), format!("https://music.apple.com/{path}"), "{input}");
        }
    }

    #[test]
    fn messy_links() {
        for input in [
            "music.apple.com/us/album/name/1234567",
            "http://music.apple.com/us/album/1234567",
            "  \"https://music.apple.com/us/album/name/1234567\"\n",
            "<https://music.apple.com/us/album/name/1234567>",
            "https://music.apple.com/us/album/name/1234567/",
            "https://music.apple.com/us/album/name/1234567?uo=4&app=music#top",
            "https://music.apple.com/album/name/1234567",
            "https://MUSIC.apple.com/US/album/name/1234567",
            "https://beta.music.apple.com/us/album/name/1234567",
            "https://classical.music.apple.com/us/album/1234567",
            "https://geo.music.apple.com/us/album/name/1234567",
            "https://embed.music.apple.com/us/album/name/1234567",
            "https://itunes.apple.com/us/album/name/id1234567",
            "https://music.apple.com/us/album/%E5%A4%9C/1234567",
        ] {
            assert_eq!(ok(input), "https://music.apple.com/us/album/1234567", "{input}");
        }
    }

    #[test]
    fn track_survives_extra_parameters() {
        assert_eq!(
            ok("https://music.apple.com/us/album/name/1234567?uo=4&i=7654321&l=en"),
            "https://music.apple.com/us/album/1234567?i=7654321"
        );
    }

    #[test]
    fn missing_country_uses_default() {
        let link = parse("https://music.apple.com/artist/name/1234567", "jp").unwrap();
        assert_eq!(link.url, "https://music.apple.com/jp/artist/1234567");
        assert_eq!((link.kind, link.id.as_str(), link.storefront.as_str()), ("artist", "1234567", "jp"));
    }

    #[test]
    fn rejected() {
        for input in [
            "",
            "hello",
            "https://example.com/us/album/name/1234567",
            "https://music.apple.com.example.com/us/album/name/1234567",
            "https://apple.co/abc",
            "https://music.apple.com/us/new",
            "https://music.apple.com/library/playlist/p.abc",
            "https://music.apple.com/us/album/name",
            "https://music.apple.com/us/album/name/1234567?i=abc",
            "https://music.apple.com/us/playlist/name/1234567",
        ] {
            assert!(parse(input, "us").is_err(), "{input}");
        }
        for input in ["https://music.apple.com/library/playlist/p.abc", "music.apple.com/us/library/playlist/p.abc"] {
            assert!(parse(input, "us").unwrap_err().contains("Share Playlist"), "{input}");
        }
    }

    #[test]
    fn links_and_searches_are_told_apart() {
        assert!(looks_like_link(" music.apple.com/us/album/1234567 "));
        assert!(looks_like_link("https://example.com"));
        assert!(!looks_like_link("AC/DC"));
        assert!(!looks_like_link("some song name"));
    }
}
