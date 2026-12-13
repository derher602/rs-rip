//! Which songs of an album have Dolby Atmos. Apple's public search doesn't say, so amdl's debug
//! mode is asked, which looks at the streams Apple offers without downloading anything.
//!
//! That output also prints amdl's settings, including the login tokens. Only the lines about
//! tracks and formats are read, and nothing of it is kept or logged.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use crate::config::Paths;
use crate::download::for_each_line;

const TIME_LIMIT: Duration = Duration::from_secs(90);

/// A song of the album, and whether it has an Atmos version.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub name: String,
    pub atmos: bool,
}

/// The songs of the album that `album_url` points at.
pub fn check(paths: &Paths, album_url: &str) -> Result<Vec<Track>, String> {
    let start_error = |e: io::Error| format!("Cannot start amdl to check for Atmos: {e}");
    let (output, writer) = io::pipe().map_err(start_error)?;
    let mut child = Command::new(&paths.amdl_bin)
        .current_dir(&paths.app_dir)
        .args(["--debug", "--", album_url])
        // Left open: on a closed stdin, amdl retries errors forever.
        .stdin(Stdio::piped())
        .stdout(writer)
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(start_error)?;
    let group = Pid::from_raw(child.id() as i32);

    let (sender, lines) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut parser = Parser::default();
        for_each_line(output, |line| parser.feed(&line));
        let _ = sender.send(parser);
    });
    let started = Instant::now();
    let parser = loop {
        if let Ok(parser) = lines.recv_timeout(Duration::from_millis(200)) {
            break Some(parser);
        }
        if started.elapsed() > TIME_LIMIT {
            let _ = killpg(group, Signal::SIGKILL);
            break None;
        }
    };
    let _ = child.wait();
    let _ = reader.join();
    let parser = parser.ok_or("Checking for Atmos took too long")?;
    match parser.problem {
        _ if !parser.tracks.is_empty() => Ok(parser.tracks),
        Some(problem) => Err(format!("Cannot check for Atmos: {problem}")),
        None => Err("Cannot check for Atmos: amdl listed no songs".to_string()),
    }
}

#[derive(Default)]
struct Parser {
    tracks: Vec<Track>,
    expecting_name: bool,
    problem: Option<String>,
}

impl Parser {
    fn feed(&mut self, line: &str) {
        let line = line.trim();
        if line.starts_with("Track ") && line.ends_with(':') && line.contains(" of ") {
            self.expecting_name = true;
        } else if self.expecting_name {
            self.expecting_name = false;
            // As in "09. Blinding Lights".
            let name = line.split_once(". ").map_or(line, |(_, name)| name);
            self.tracks.push(Track { name: name.to_string(), atmos: false });
        } else if let Some(value) = line.strip_prefix("Dolby Atmos").and_then(|l| l.trim_start().strip_prefix(':')) {
            if let Some(track) = self.tracks.last_mut() {
                track.atmos = value.trim() != "Not Available";
            }
        } else if line.starts_with("Failed to get album") || line.starts_with("Failed to get playlist") {
            // Short and made by amdl itself, unlike the settings it prints.
            self.problem.get_or_insert_with(|| line.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_formats() {
        let output = "The Weeknd\nAfter Hours\n\nTrack 1 of 2:\n01. Alone Again\n\
            Debug: All Available Variants:\n| ec-3 | atmos |\n\
            {MediaUserToken:secret AuthorizationToken:secret2}\n\
            Lossless        : ALAC | 2 Channel | 24-bit/44 kHz\n\
            Dolby Atmos     : E-AC-3 | 16 Channel | 768 Kbps\n\
            Track 2 of 2:\n02. Too Late\nDolby Atmos     : Not Available\n";
        let mut parser = Parser::default();
        output.lines().for_each(|line| parser.feed(line));
        assert_eq!(
            parser.tracks,
            [
                Track { name: "Alone Again".into(), atmos: true },
                Track { name: "Too Late".into(), atmos: false },
            ]
        );
        assert!(parser.problem.is_none());
        let kept = format!("{:?}", parser.tracks);
        assert!(!kept.contains("secret"));
    }

    #[test]
    fn reports_amdl_problems() {
        let mut parser = Parser::default();
        parser.feed("{AuthorizationToken:secret}");
        parser.feed("Failed to get album response.");
        assert_eq!(parser.problem.as_deref(), Some("Failed to get album response."));
    }

    /// With the real amdl, sign-in and wrapper: `APP_DIR=... cargo test real_album -- --ignored`.
    #[test]
    #[ignore]
    fn real_album() {
        let paths = Paths::load().unwrap();
        let started = Instant::now();
        let tracks = check(&paths, "https://music.apple.com/us/album/1499378108").unwrap();
        let with = tracks.iter().filter(|t| t.atmos).count();
        println!("{} songs, {with} with Atmos, in {:?}: {:?}", tracks.len(), started.elapsed(), tracks.first());
        assert_eq!(tracks.len(), 14);
    }
}
