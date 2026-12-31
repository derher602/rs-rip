//! Remembers finished downloads between sessions, newest first.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::download::{Format, Job, JobState, SongResult};

const MAX_RECORDS: usize = 1000;
/// How many failed songs are remembered per download.
const MAX_FAILURES: usize = 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub title: String,
    pub url: String,
    /// Ids of the songs picked from an album, or empty for all of it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picked: Vec<String>,
    pub format: Format,
    pub state: JobState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<Failure>,
    /// Seconds since 1970.
    pub finished: u64,
}

/// A song that was not saved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub song: String,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct History {
    pub records: Vec<Record>,
    /// Whether there is anything new to save.
    changed: bool,
}

impl History {
    /// An unreadable file is set aside rather than overwritten.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
        };
        match serde_json::from_str(&text) {
            Ok(records) => Ok(Self { records, changed: false }),
            Err(e) => {
                let aside = path.with_extension("json.bad");
                let _ = fs::rename(path, &aside);
                Err(format!("The download history is damaged ({e}). Moved to {}", aside.display()))
            }
        }
    }

    pub fn save_if_changed(&mut self, path: &Path) -> Result<(), String> {
        if !self.changed {
            return Ok(());
        }
        self.changed = false;
        // Write a copy first, so being interrupted can't lose the old one.
        let copy = path.with_extension("json.new");
        let json = serde_json::to_string_pretty(&self.records).map_err(|e| e.to_string())?;
        fs::write(&copy, json)
            .and_then(|()| fs::rename(&copy, path))
            .map_err(|e| format!("Cannot save the download history: {e}"))
    }

    /// Add a finished job, replacing any older record of the same download.
    pub fn add(&mut self, job: &Job) {
        self.records.retain(|r| !r.is_for(job));
        let failures = job.progress.songs.iter().filter_map(|song| {
            let reason = match song.result.as_ref()? {
                SongResult::Failed(reason) => reason.clone(),
                SongResult::Unavailable => "not available in this format".to_string(),
                SongResult::Done | SongResult::AlreadyExists => return None,
            };
            Some(Failure { song: song.name.clone(), reason })
        });
        self.records.insert(
            0,
            Record {
                title: job.title.clone(),
                url: job.url.clone(),
                picked: job.picked.clone(),
                format: job.format,
                state: job.state.clone(),
                failures: failures.take(MAX_FAILURES).collect(),
                finished: now(),
            },
        );
        self.records.truncate(MAX_RECORDS);
        self.changed = true;
    }

    pub fn rename(&mut self, url: &str, title: &str) {
        let is_same = |r: &&mut Record| r.url == url && r.picked.is_empty() && r.title != title;
        for record in self.records.iter_mut().filter(is_same) {
            record.title = title.to_string();
            self.changed = true;
        }
    }
}

impl Record {
    pub fn is_for(&self, job: &Job) -> bool {
        self.url == job.url && self.picked == job.picked && self.format == job.format
    }

    pub fn age(&self) -> String {
        describe_age(now().saturating_sub(self.finished))
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn describe_age(seconds: u64) -> String {
    match seconds {
        0..60 => "just now".to_string(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(url: &str, state: JobState) -> Job {
        Job {
            id: 0,
            title: "Title".into(),
            url: url.into(),
            picked: vec![],
            format: Format::Atmos,
            state,
            progress: Default::default(),
            attempt: 0,
            retry: None,
            replacing: Vec::new(),
        }
    }

    #[test]
    fn older_files_still_load() {
        let json = r#"[{"title":"T","url":"u","format":"Lossless","state":{"Done":"2/2 tracks"},"finished":5},
            {"title":"T","url":"u","format":"Atmos","state":"Cancelled","finished":5}]"#;
        let records: Vec<Record> = serde_json::from_str(json).unwrap();
        assert_eq!(records[0].state, JobState::Done("2/2 tracks".into()));
        assert!(records[1].picked.is_empty() && records[1].failures.is_empty());
    }

    #[test]
    fn picks_are_kept_apart() {
        let mut history = History::default();
        let whole = job("a", JobState::Cancelled);
        let picked = Job { picked: vec!["1".into()], ..whole.clone() };
        history.add(&whole);
        history.add(&picked);
        history.rename("a", "Album");
        let titles: Vec<_> = history.records.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["Title", "Album"]);
    }

    #[test]
    fn survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("rs-rip-history-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");

        let mut history = History::load(&path).unwrap();
        history.add(&job("a", JobState::Failed("reason".into())));
        history.add(&job("b", JobState::Cancelled));
        history.add(&job("a", JobState::Done("1/1 track".into())));
        history.rename("b", "Better title");
        history.save_if_changed(&path).unwrap();
        let loaded = History::load(&path).unwrap().records;

        fs::write(&path, "not json").unwrap();
        let damaged = History::load(&path);
        let kept = dir.join("history.json.bad").exists();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(loaded, history.records);
        assert_eq!(loaded.len(), 2, "a repeated download replaces its old record");
        assert_eq!(loaded[0].state, JobState::Done("1/1 track".into()));
        assert_eq!(loaded[1].title, "Better title");
        assert!(damaged.is_err() && kept);
    }

    #[test]
    fn ages() {
        assert_eq!(describe_age(5), "just now");
        assert_eq!(describe_age(125), "2m ago");
        assert_eq!(describe_age(7200), "2h ago");
        assert_eq!(describe_age(200_000), "2d ago");
    }
}
