//! Says in plain words what the result of a download means and what to do about it.

use crate::download::{Format, JobState};
use crate::history::Failure;

pub fn explain(format: Format, state: &JobState, failures: &[Failure]) -> String {
    match state {
        JobState::Waiting | JobState::Running => "Not finished yet.".to_string(),
        JobState::Done(_) => "Everything was saved.".to_string(),
        JobState::Cancelled => "Stopped before it finished. Enter downloads it again.".to_string(),
        JobState::Unavailable(_) => unavailable(format).to_string(),
        JobState::Failed(reason) => problem(reason),
        JobState::Partial(reason) => {
            let failed = failures.iter().find(|f| !is_unavailable(&f.reason));
            if let Some(failure) = failed {
                format!("Some songs were not saved. {}", problem(&failure.reason))
            } else if reason.contains("not found") {
                "Some songs are no longer on this album in your region.".to_string()
            } else if reason.contains("not available") {
                format!("Some songs were skipped. {}", unavailable(format))
            } else {
                format!("Some songs were not saved. {}", problem(reason))
            }
        }
    }
}

fn unavailable(format: Format) -> &'static str {
    match format {
        Format::Atmos => "Apple has no Atmos version. Nothing went wrong. Try Lossless.",
        Format::Lossless | Format::Aac | Format::Video => "Apple doesn't offer this in your region.",
    }
}

fn is_unavailable(reason: &str) -> bool {
    reason.starts_with("not available")
}

fn problem(reason: &str) -> String {
    let has = |words: &[&str]| words.iter().any(|word| crate::hiro::mentions(reason, word));
    let advice = if has(&["429", "Too Many Requests", "503", "Service Unavailable"]) {
        "Apple is limiting requests. Wait a few minutes and try again."
    } else if has(&["no space left"]) {
        "The disk is full."
    } else if has(&["permission denied", "read-only file system"]) {
        "The music folder can't be written to. Check it in Settings (Ctrl+P)."
    } else if has(&["Hiro can't be run", "install.sh"]) {
        "Hiro is missing or can't be run. Run install.sh again."
    } else if has(&["not signed in", "store.json", "device.json", "session is missing", "hiro login"]) {
        "Hiro isn't signed in. Sign in with Ctrl+S."
    } else if has(&["not converted"]) {
        "The song was saved, but converting it failed. ffmpeg may be missing, or the disk full."
    } else if has(&["404", "nothing was found", "not found in catalog"]) {
        "Apple doesn't have this in your region, or the link is out of date."
    } else if has(&["no such host", "timeout", "timed out", "connection reset", "connection refused", "network is unreachable"]) {
        "The connection failed. Check your internet and try again."
    } else if has(&["key retrieval failed", "license", "ckc", "subscription", "401", "403"]) {
        "Apple didn't give access to this song. Check that your subscription is active, or sign in again (Ctrl+S)."
    } else if has(&["verify", "ALAC repair", "mp4", "MP4"]) {
        "The song arrived but couldn't be processed, so it wasn't saved. Try again."
    } else if has(&["stopped early", "stopped before"]) {
        "The downloader stopped unexpectedly. The logs (Ctrl+L) may say why."
    } else {
        return format!("{reason}. The logs (Ctrl+L) have more.");
    };
    advice.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explanations() {
        let failed = |reason: &str| explain(Format::Lossless, &JobState::Failed(reason.into()), &[]);
        for (reason, expected) in [
            ("0/1 tracks: HTTP 429 Too Many Requests", "limiting"),
            ("Store state directory is missing device.json: app/hiro-state/device.json", "Ctrl+S"),
            ("0/1 tracks: key retrieval failed", "subscription"),
            ("[Errno 13] permission denied: '/m/A'", "Ctrl+P"),
            ("catalog HTTP 404", "region"),
            ("read timed out", "internet"),
            ("0/1 tracks: connection reset (song 1440340312)", "internet"),
            ("Hiro stopped early (signal: 9)", "unexpectedly"),
            ("Failed oddly", "Failed oddly. The logs"),
        ] {
            assert!(failed(reason).contains(expected), "{reason}");
        }
        let none = JobState::Unavailable(String::new());
        assert!(explain(Format::Atmos, &none, &[]).contains("no Atmos version"));
    }

    #[test]
    fn partly_done() {
        let partial = |text: &str, failures: &[&str]| {
            let failures: Vec<_> = failures
                .iter()
                .map(|reason| Failure { song: "Song".into(), reason: reason.to_string() })
                .collect();
            explain(Format::Atmos, &JobState::Partial(text.into()), &failures)
        };
        assert!(partial("1/2 tracks, 1 not available", &["not available in this format"]).contains("no Atmos"));
        assert!(partial("1/3 tracks: x", &["not available in this format", "429"]).contains("limiting"));
        assert!(partial("1/2 tracks, 1 not found", &[]).contains("no longer"));
    }
}
