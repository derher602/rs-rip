use std::ffi::OsString;
use std::path::PathBuf;

use clap::Parser;

use crate::{import, link};

/// Download from Apple Music with Hiro. Run with no arguments for the full screen app.
#[derive(Parser, Debug)]
#[command(name = "rs-rip", version, about)]
pub struct Args {
    /// Open the app with a search for an artist
    #[arg(short, long, value_name = "NAME", conflicts_with_all = ["album", "song", "links"])]
    artist: Option<String>,

    /// Open the app with a search for an album
    #[arg(short = 'l', long, value_name = "NAME", conflicts_with_all = ["song", "links"])]
    album: Option<String>,

    /// Open the app with a search for a song
    #[arg(short, long, value_name = "NAME", conflicts_with = "links")]
    song: Option<String>,

    /// Apple Music links. Quote links containing "?", or paste them into the app
    links: Vec<String>,

    /// A text file of Apple Music links: one or more per line, "#" starts a comment
    #[arg(short, long, value_name = "FILE", conflicts_with_all = ["artist", "album", "song"])]
    file: Option<PathBuf>,

    /// Get Dolby Atmos
    #[arg(long, conflicts_with_all = ["aac", "artist", "album", "song"])]
    pub atmos: bool,

    /// Get AAC
    #[arg(long, conflicts_with_all = ["artist", "album", "song"])]
    pub aac: bool,

    /// For artist links, get everything they have (choose albums in the app otherwise)
    #[arg(long, conflicts_with_all = ["artist", "album", "song"])]
    all_albums: bool,

    #[command(flatten)]
    pub local: LocalArgs,

    /// Any other options for `hiro run`, after "--"
    #[arg(last = true, value_name = "HIRO_OPTIONS")]
    pub extra: Vec<OsString>,
}

/// For music that is already on this computer.
#[derive(clap::Args, Debug)]
#[command(next_help_heading = "Your own music files")]
pub struct LocalArgs {
    /// List the playlists in a library file exported from Apple's Music app or iTunes
    #[arg(long, value_name = "XML_FILE", conflicts_with_all = REQUESTS)]
    pub apple_library: Option<PathBuf>,

    /// With --apple-library, only this playlist, with its songs
    #[arg(long, value_name = "NAME", requires = "apple_library")]
    pub playlist: Option<String>,

    /// With --apple-library, write .m3u8 playlists of the songs you have, for Navidrome
    #[arg(long, requires = "apple_library")]
    pub write_playlists: bool,

    /// Write a .m3u8 playlist of the music files in a folder
    #[arg(long, value_name = "FOLDER", conflicts_with_all = REQUESTS, conflicts_with = "apple_library")]
    pub folder_playlist: Option<PathBuf>,

    /// Where to write playlists, instead of "Playlists" in the lossless folder
    #[arg(long, value_name = "FOLDER")]
    pub playlist_dir: Option<PathBuf>,

    /// Find damaged or cut short files, in your music folders or this folder or file
    #[arg(long, value_name = "PATH", num_args = 0..=1, conflicts_with_all = REQUESTS,
        conflicts_with_all = ["apple_library", "folder_playlist"])]
    pub check_files: Option<Option<PathBuf>>,

    /// With --check-files, also check files that were checked before and didn't change
    #[arg(long, requires = "check_files")]
    pub recheck: bool,

    /// Save a list of the files that --check-files found damaged, as a table if FILE ends in .csv
    #[arg(long, value_name = "FILE", conflicts_with_all = REQUESTS,
        conflicts_with_all = ["apple_library", "folder_playlist", "check_files", "playlist_dir", "skip_damaged"])]
    pub export_damaged: Option<PathBuf>,

    /// Download the files that --check-files found damaged again, in your music folders or this folder or file
    #[arg(long, value_name = "PATH", num_args = 0..=1, conflicts_with_all = REQUESTS,
        conflicts_with_all = ["apple_library", "folder_playlist", "check_files", "export_damaged", "playlist_dir", "skip_damaged"])]
    pub redownload_damaged: Option<Option<PathBuf>>,

    /// Leave files that --check-files found damaged out of the playlists
    #[arg(long, conflicts_with_all = REQUESTS, conflicts_with = "check_files")]
    pub skip_damaged: bool,
}

const REQUESTS: [&str; 8] = ["artist", "album", "song", "links", "file", "atmos", "aac", "all_albums"];

impl LocalArgs {
    pub fn has_request(&self) -> bool {
        self.apple_library.is_some()
            || self.folder_playlist.is_some()
            || self.check_files.is_some()
            || self.export_damaged.is_some()
            || self.redownload_damaged.is_some()
    }
}

impl Args {
    /// Whether a search or link was given, rather than opening the full screen app.
    pub fn has_request(&self) -> bool {
        self.artist.is_some()
            || self.album.is_some()
            || self.song.is_some()
            || !self.links.is_empty()
            || self.file.is_some()
    }

    /// Whether options were given that only make sense with a search or link.
    pub fn has_options(&self) -> bool {
        self.atmos || self.aac || self.all_albums || self.local.playlist_dir.is_some() || self.local.skip_damaged || !self.extra.is_empty()
    }

    /// What to search for in the app, if a search was given.
    pub fn search(&self) -> Option<String> {
        self.artist.clone().or_else(|| self.album.clone()).or_else(|| self.song.clone())
    }

    /// The links to download, from the command line and the file.
    pub fn links(&self, default_storefront: &str) -> Result<Vec<link::Link>, String> {
        let mut links = self
            .links
            .iter()
            .map(|text| link::parse(text, default_storefront))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(file) = &self.file {
            let (listed, skipped) = import::read(file, default_storefront)?;
            for line in skipped {
                eprintln!("Skipping {line}");
            }
            if listed.is_empty() {
                return Err(format!("No Apple Music links in {}", file.display()));
            }
            links.extend(listed);
        }
        if !self.all_albums && let Some(artist) = links.iter().find(|l| l.kind == "artist") {
            return Err(format!(
                "{} is an artist. Add --all-albums to get everything they have, or choose albums in the app",
                artist.url
            ));
        }
        Ok(links)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALBUM: &str = "https://music.apple.com/us/album/1234567";
    const ARTIST: &str = "https://music.apple.com/us/artist/1234567";
    const ARTIST_2: &str = "https://music.apple.com/us/artist/7654321";

    fn parse(args: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from([&["app"], args].concat())
    }

    fn links(args: &[&str]) -> Result<Vec<String>, String> {
        Ok(parse(args).unwrap().links("us")?.into_iter().map(|l| l.url).collect())
    }

    #[test]
    fn searches() {
        for flag in ["-a", "-l", "-s"] {
            let args = parse(&[flag, "Some Name"]).unwrap();
            assert_eq!(args.search().as_deref(), Some("Some Name"));
            assert!(args.has_request());
        }
        assert!(parse(&["-s", "x", "--atmos"]).is_err(), "the app asks for the format");
    }

    #[test]
    fn options_work_in_any_position() {
        assert!(parse(&["--atmos", ALBUM]).unwrap().atmos);
        assert!(parse(&[ALBUM, "--atmos"]).unwrap().atmos);
        assert_eq!(links(&[ALBUM, "--atmos"]).unwrap(), [ALBUM]);
    }

    #[test]
    fn extra_options_are_kept_apart() {
        let args = parse(&[ALBUM, "--", "--artwork-size", "3000"]).unwrap();
        assert_eq!(args.extra, ["--artwork-size", "3000"]);
        assert_eq!(links(&[ALBUM, "--", "--artwork-size", "3000"]).unwrap(), [ALBUM]);
    }

    #[test]
    fn artists_need_all_albums() {
        assert!(links(&[ARTIST, ALBUM]).unwrap_err().contains("--all-albums"));
        assert_eq!(links(&[ARTIST, ALBUM, ARTIST_2, "--all-albums"]).unwrap(), [ARTIST, ALBUM, ARTIST_2]);
    }

    #[test]
    fn conflicts_and_bad_links_are_errors() {
        assert!(parse(&["-a", "x", "-s", "y"]).is_err());
        assert!(parse(&["-s", "x", ALBUM]).is_err());
        assert!(parse(&["--atmos", "--aac", ALBUM]).is_err());
        assert!(links(&[ALBUM, "nonsense"]).is_err());
    }

    #[test]
    fn local_commands() {
        assert_eq!(parse(&["--check-files"]).unwrap().local.check_files, Some(None));
        assert_eq!(parse(&["--check-files", "x"]).unwrap().local.check_files, Some(Some("x".into())));
        assert!(parse(&["--apple-library", "x", "--playlist", "y", "--write-playlists"]).unwrap().local.has_request());
        assert!(parse(&["--write-playlists"]).is_err());
        assert!(parse(&["--apple-library", "x", ALBUM]).is_err());
        assert!(parse(&["--apple-library", "x", "--check-files"]).is_err());
        assert!(!parse(&[ALBUM]).unwrap().local.has_request());
        assert!(parse(&["--check-files", "--recheck"]).unwrap().local.recheck);
        assert!(parse(&["--recheck"]).is_err());
        assert!(parse(&["--folder-playlist", "x", "--skip-damaged"]).unwrap().local.skip_damaged);
        assert!(parse(&["--skip-damaged"]).unwrap().has_options());
        assert!(parse(&["--export-damaged", "x.csv"]).unwrap().local.has_request());
        assert!(parse(&["--export-damaged"]).is_err());
        assert!(parse(&["--export-damaged", "x", "--check-files"]).is_err());
        assert_eq!(parse(&["--redownload-damaged"]).unwrap().local.redownload_damaged, Some(None));
        assert_eq!(parse(&["--redownload-damaged", "x"]).unwrap().local.redownload_damaged, Some(Some("x".into())));
        assert!(parse(&["--redownload-damaged"]).unwrap().local.has_request());
        assert!(parse(&["--redownload-damaged", "--check-files"]).is_err());
        assert!(parse(&["--redownload-damaged", "--atmos"]).is_err());
        assert!(parse(&[ALBUM, "--redownload-damaged"]).is_err());
    }

    #[test]
    fn links_from_a_file() {
        let path = std::env::temp_dir().join(format!("rs-rip-list-{}.txt", std::process::id()));
        std::fs::write(&path, "# list\nhttps://music.apple.com/us/album/1000001\nhttps://music.apple.com/us/artist/2000002\n").unwrap();
        let args = parse(&["--atmos", "--all-albums", "--file", path.to_str().unwrap(), ALBUM]).unwrap();
        assert!(args.has_request());
        assert_eq!(args.links("us").unwrap().len(), 3);
        assert!(parse(&["--file", "x", "--album", "y"]).is_err());
        std::fs::write(&path, "# nothing\n").unwrap();
        assert!(links(&["--file", path.to_str().unwrap()]).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
