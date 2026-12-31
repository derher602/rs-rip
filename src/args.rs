use std::ffi::OsString;
use std::path::PathBuf;

use clap::Parser;

use crate::{import, link};

/// Search Apple Music or fetch a link. Run with no arguments for the full screen app.
#[derive(Parser, Debug)]
#[command(name = "rs-rip", version, about)]
pub struct Args {
    /// Search for an artist
    #[arg(short, long, value_name = "NAME", conflicts_with_all = ["album", "song", "links"])]
    artist: Option<String>,

    /// Search for an album
    #[arg(short = 'l', long, value_name = "NAME", conflicts_with_all = ["song", "links"])]
    album: Option<String>,

    /// Search for a song
    #[arg(short, long, value_name = "NAME", conflicts_with = "links")]
    song: Option<String>,

    /// Apple Music links. Quote links containing "?", or paste them into the app
    links: Vec<String>,

    /// A text file of Apple Music links: one or more per line, "#" starts a comment
    #[arg(short, long, value_name = "FILE", conflicts_with_all = ["artist", "album", "song"])]
    file: Option<PathBuf>,

    /// Get Dolby Atmos (song and album searches ask for the quality instead)
    #[arg(long, conflicts_with = "aac")]
    atmos: bool,

    /// Get AAC (song and album searches ask for the quality instead)
    #[arg(long)]
    aac: bool,

    /// For artists, get everything instead of choosing from a list
    #[arg(long)]
    all_albums: bool,

    #[command(flatten)]
    pub local: LocalArgs,

    /// Any other amdl options, after "--"
    #[arg(last = true, value_name = "AMDL_OPTIONS")]
    extra: Vec<OsString>,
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

    /// Leave files that --check-files found damaged out of the playlists
    #[arg(long, conflicts_with_all = REQUESTS, conflicts_with = "check_files")]
    pub skip_damaged: bool,
}

const REQUESTS: [&str; 8] = ["artist", "album", "song", "links", "file", "atmos", "aac", "all_albums"];

impl LocalArgs {
    pub fn has_request(&self) -> bool {
        self.apple_library.is_some() || self.folder_playlist.is_some() || self.check_files.is_some()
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

    /// The argument list for each amdl run that is needed.
    pub fn amdl_runs(&self, default_storefront: &str) -> Result<Vec<Vec<OsString>>, String> {
        let mut options: Vec<OsString> = Vec::new();
        for (enabled, flag) in [
            (self.atmos, "--atmos"),
            (self.aac, "--aac"),
            (self.all_albums, "--all-album"),
        ] {
            if enabled {
                options.push(flag.into());
            }
        }
        options.extend(self.extra.iter().cloned());

        // "--" keeps a search such as "-Some Name-" from being read as an option.
        for (kind, query) in [
            ("artist", &self.artist),
            ("album", &self.album),
            ("song", &self.song),
        ] {
            if let Some(query) = query {
                options.extend(["--search", kind, "--", query.as_str()].map(OsString::from));
                return Ok(vec![options]);
            }
        }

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

        // amdl only handles an artist link when it is alone, so each gets its own run.
        let (artists, others): (Vec<_>, Vec<_>) = links.into_iter().partition(|l| l.kind == "artist");
        let mut groups: Vec<Vec<link::Link>> = Vec::new();
        if !others.is_empty() {
            groups.push(others);
        }
        groups.extend(artists.into_iter().map(|l| vec![l]));

        Ok(groups
            .into_iter()
            .map(|group| {
                let mut run = options.clone();
                run.push("--".into());
                run.extend(group.into_iter().map(|l| OsString::from(l.url)));
                run
            })
            .collect())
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

    fn runs(args: &[&str]) -> Vec<Vec<OsString>> {
        parse(args).unwrap().amdl_runs("us").unwrap()
    }

    #[test]
    fn searches() {
        for (flag, kind) in [("-a", "artist"), ("-l", "album"), ("-s", "song")] {
            assert_eq!(runs(&[flag, "Some Name"]), [["--search", kind, "--", "Some Name"]]);
        }
    }

    #[test]
    fn options_work_in_any_position() {
        let expected = [["--atmos", "--", ALBUM]];
        assert_eq!(runs(&["--atmos", ALBUM]), expected);
        assert_eq!(runs(&[ALBUM, "--atmos"]), expected);
    }

    #[test]
    fn extra_options_come_before_links() {
        assert_eq!(
            runs(&[ALBUM, "--", "--alac-max", "96000"]),
            [["--alac-max", "96000", "--", ALBUM]]
        );
    }

    #[test]
    fn each_artist_gets_its_own_run() {
        assert_eq!(
            runs(&[ARTIST, ALBUM, ARTIST_2, "--all-albums"]),
            [
                ["--all-album", "--", ALBUM],
                ["--all-album", "--", ARTIST],
                ["--all-album", "--", ARTIST_2],
            ]
        );
    }

    #[test]
    fn conflicts_and_bad_links_are_errors() {
        assert!(parse(&["-a", "x", "-s", "y"]).is_err());
        assert!(parse(&["-s", "x", ALBUM]).is_err());
        assert!(parse(&["--atmos", "--aac", ALBUM]).is_err());
        assert!(parse(&[ALBUM, "nonsense"]).unwrap().amdl_runs("us").is_err());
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
    }

    #[test]
    fn links_from_a_file() {
        let path = std::env::temp_dir().join(format!("rs-rip-list-{}.txt", std::process::id()));
        std::fs::write(&path, "# list\nhttps://music.apple.com/us/album/1000001\nhttps://music.apple.com/us/artist/2000002\n").unwrap();
        let args = parse(&["--atmos", "--file", path.to_str().unwrap(), ALBUM]).unwrap();
        assert!(args.has_request());
        let runs = args.amdl_runs("us").unwrap();
        assert_eq!(runs.len(), 2, "the artist gets its own run");
        assert_eq!(runs[0].len(), 4, "--atmos -- and two albums: {:?}", runs[0]);
        assert!(parse(&["--file", "x", "--album", "y"]).is_err());
        std::fs::write(&path, "# nothing\n").unwrap();
        assert!(parse(&["--file", path.to_str().unwrap()]).unwrap().amdl_runs("us").is_err());
        std::fs::remove_file(path).unwrap();
    }
}
