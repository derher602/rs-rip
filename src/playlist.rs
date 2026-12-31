//! The songs of a playlist. Apple's public search doesn't list playlists, so amdl is asked: its
//! selective mode prints them as a table and then waits for a choice, which is never given.
//!
//! amdl may print its settings too, which include the login tokens. Only the table and the
//! playlist's name are read, and nothing of it is kept or logged.

use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use crate::config::Paths;
use crate::download::for_each_line;

const TIME_LIMIT: Duration = Duration::from_secs(60);

/// A song of a playlist, by its place in it, counting from 1.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Song {
    pub number: u32,
    pub name: String,
    pub artist: String,
    pub explicit: bool,
}

/// The playlist's name and its songs.
pub fn list(paths: &Paths, url: &str) -> Result<(String, Vec<Song>), String> {
    let start_error = |e: io::Error| format!("Cannot start amdl to list the playlist: {e}");
    let (output, writer) = io::pipe().map_err(start_error)?;
    let mut child = Command::new(&paths.amdl_bin)
        .current_dir(&paths.app_dir)
        .args(["--select", "--", url])
        .stdin(Stdio::piped())
        .stdout(writer.try_clone().map_err(start_error)?)
        .stderr(writer)
        .process_group(0)
        .spawn()
        .map_err(start_error)?;
    let group = Pid::from_raw(child.id() as i32);
    // An empty answer is refused, after which amdl stops. Left open: on a closed stdin, amdl
    // retries errors forever.
    let mut input = child.stdin.take();
    if let Some(input) = &mut input {
        let _ = input.write_all(b"\n");
    }

    let (sender, done) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut parser = Parser::default();
        for_each_line(output, |line| parser.feed(&line));
        let _ = sender.send(parser);
    });
    let started = Instant::now();
    let parser = loop {
        if let Ok(parser) = done.recv_timeout(Duration::from_millis(200)) {
            break Some(parser);
        }
        if started.elapsed() > TIME_LIMIT {
            let _ = killpg(group, Signal::SIGKILL);
            break None;
        }
    };
    let _ = killpg(group, Signal::SIGKILL);
    drop(input);
    let _ = child.wait();
    let _ = reader.join();
    let parser = parser.ok_or("Listing the playlist took too long")?;
    parser.finish()
}

#[derive(Default)]
struct Parser {
    /// The lines before the table: the curator, then the name.
    heading: Vec<String>,
    in_table: bool,
    songs: Vec<Song>,
    problem: Option<String>,
}

impl Parser {
    fn feed(&mut self, line: &str) {
        let line = line.trim();
        if line.starts_with("Failed to get playlist") || line.starts_with("Failed to get album") {
            self.problem.get_or_insert_with(|| line.to_string());
            return;
        }
        if line.starts_with("Queue ") {
            self.heading.clear();
            return;
        }
        if line.starts_with('+') {
            self.in_table = true;
            return;
        }
        if !line.starts_with('|') {
            if !self.in_table && !line.is_empty() && !line.contains(':') {
                self.heading.push(line.to_string());
            }
            return;
        }
        // | 12 | Name - Artist | E | SONG |, where long names go on in the next rows.
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        let [number, text, rating, ..] = cells[..] else { return };
        match (number.parse::<u32>(), self.songs.last_mut()) {
            (Ok(number), _) => self.songs.push(Song {
                number,
                name: text.to_string(),
                explicit: rating == "E",
                ..Song::default()
            }),
            (Err(_), Some(song)) if number.is_empty() && !text.is_empty() => {
                song.name.push(' ');
                song.name.push_str(text);
            }
            _ => {} // the heading
        }
    }

    fn finish(mut self) -> Result<(String, Vec<Song>), String> {
        if self.songs.is_empty() {
            return Err(match self.problem {
                Some(problem) => format!("Cannot list the playlist: {problem}"),
                None => "Cannot list the playlist: amdl listed no songs".to_string(),
            });
        }
        for song in &mut self.songs {
            // The artist comes last, and song names are more likely to have dashes.
            if let Some((name, artist)) = song.name.rsplit_once(" - ") {
                (song.name, song.artist) = (name.to_string(), artist.to_string());
            }
        }
        let name = self.heading.pop().unwrap_or_else(|| "Playlist".to_string());
        Ok((name, self.songs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_table() {
        let output = "Warning: config.yaml.example not found\nlite-server regions: [us]\n\
            Queue 1 of 1: Playlist\nApple Music\nToday’s Hits\n\
            +----+--------------------------------+--------+------+\n\
            |    | \x1b[31;1m          TRACK NAME          \x1b[0m | RATING | TYPE |\n\
            +----+--------------------------------+--------+------+\n\
            | 1  | VOGUE (feat. Tame Impala & FKA | E      | SONG |\n\
            |    | twigs) - Don Toliver           |        |      |\n\
            | 2  | Nicole Kidman - ADÉLA          | None   | SONG |\n\
            | 3  | Song - Remix - Some One        | None   | SONG |\n\
            +----+--------------------------------+--------+------+\n\
            {MediaUserToken:secret}\nPlaylists: 3 tracks\nPlease select from the track options above\n\
            select: Invalid option:\n";
        let mut parser = Parser::default();
        for line in output.lines() {
            parser.feed(&crate::download::strip_controls(line));
        }
        let (name, songs) = parser.finish().unwrap();
        assert_eq!(name, "Today’s Hits");
        let shown: Vec<_> = songs.iter().map(|s| (s.number, s.name.as_str(), s.artist.as_str(), s.explicit)).collect();
        assert_eq!(
            shown,
            [
                (1, "VOGUE (feat. Tame Impala & FKA twigs)", "Don Toliver", true),
                (2, "Nicole Kidman", "ADÉLA", false),
                (3, "Song - Remix", "Some One", false),
            ]
        );
        assert!(!format!("{songs:?}{name}").contains("secret"));
    }

    #[test]
    fn reports_amdl_problems() {
        let mut parser = Parser::default();
        parser.feed("Failed to get playlist response.");
        assert_eq!(parser.finish().unwrap_err(), "Cannot list the playlist: Failed to get playlist response.");
    }

    /// With the real amdl and wrapper: `cargo test real_playlist -- --ignored`.
    #[test]
    #[ignore]
    fn real_playlist() {
        let paths = Paths::load().unwrap();
        let (name, songs) = list(&paths, "https://music.apple.com/us/playlist/pl.f4d106fed2bd41149aaacabb233eb5eb").unwrap();
        println!("{name}: {} songs, first {:?}", songs.len(), songs.first());
        assert!(songs.len() > 10);
    }
}
