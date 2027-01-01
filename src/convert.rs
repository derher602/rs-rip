//! Turns downloaded lossless songs into other formats with ffmpeg, keeping their tags, and their
//! cover where the format can hold one.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

use crate::check::file_url;
use crate::library;
use crate::settings::Convert;

/// Convert `path`, which keeps its name but gets the format's extension. The original is deleted
/// unless it is to be kept. Nothing is replaced: a converted file that is already there stays.
pub fn convert(path: &Path, to: Convert, keep_original: bool, stop: &AtomicBool) -> Result<PathBuf, String> {
    let Some(extension) = to.extension() else { return Ok(path.to_path_buf()) };
    let target = path.with_extension(extension);
    let name = || target.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if fs::symlink_metadata(&target).is_ok() {
        return Err(format!("{} is already there, so it wasn't converted again", name()));
    }
    // Hidden, and not a music file, until it is finished.
    let unfinished = target.with_file_name(format!(".{}.rs-rip-converting.{extension}", name()));
    let mut command = Command::new("ffmpeg");
    command.args(["-nostdin", "-v", "error", "-i"]).arg(file_url(path));
    command.args(["-map", "0:a:0", "-map_metadata", "0"]);
    // Apple's id of the album, which the library goes by, has no usual tag of its own.
    if let Ok(song) = library::read_tags(path)
        && song.album_id > 0
    {
        command.arg("-metadata").arg(format!("{}={}", library::ALBUM_ID_TAG, song.album_id));
    }
    // The cover is a picture stream of its own.
    if matches!(to, Convert::Flac | Convert::Mp3) {
        command.args(["-map", "0:v?", "-c:v", "copy", "-disposition:v", "attached_pic"]);
    }
    match to {
        Convert::Flac => drop(command.args(["-c:a", "flac"])),
        Convert::Mp3 => drop(command.args(["-c:a", "libmp3lame", "-b:a", "320k", "-id3v2_version", "3"])),
        Convert::Opus => drop(command.args(["-c:a", "libopus", "-b:a", "192k"])),
        Convert::Wav => drop(command.args(["-c:a", if bits(path) > 16 { "pcm_s24le" } else { "pcm_s16le" }])),
        Convert::Off | Convert::Aac => {}
    }
    command.args(["-f", muxer(to)]).arg(file_url(&unfinished));
    let failed = |why: String| {
        let _ = fs::remove_file(&unfinished);
        Err(format!("Cannot convert {} to {}: {why}", path.display(), to.label()))
    };
    let mut child = match command.stdout(Stdio::null()).stderr(Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("ffmpeg can't be started ({e})")),
    };
    let status = loop {
        if stop.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return failed("stopped".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => sleep(Duration::from_millis(50)),
            Err(e) => return failed(e.to_string()),
        }
    };
    if !status.success() {
        let output = child.wait_with_output().map(|o| String::from_utf8_lossy(&o.stderr).into_owned());
        let why = output.ok().and_then(|text| text.lines().next().map(str::to_string));
        return failed(why.unwrap_or_else(|| status.to_string()));
    }
    // Checked again, as something else may have made it meanwhile.
    if fs::symlink_metadata(&target).is_ok() {
        return failed(format!("{} appeared meanwhile", name()));
    }
    if let Err(e) = fs::rename(&unfinished, &target) {
        return failed(e.to_string());
    }
    if !keep_original {
        let _ = fs::remove_file(path);
    }
    Ok(target)
}

fn muxer(to: Convert) -> &'static str {
    match to {
        Convert::Flac => "flac",
        Convert::Mp3 => "mp3",
        Convert::Opus => "opus",
        _ => "wav",
    }
}

/// How many bits each sample has, or 0 if ffprobe can't tell.
fn bits(path: &Path) -> u32 {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a:0", "-show_entries", "stream=bits_per_raw_sample"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(file_url(path))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    output.ok().and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converting_a_song() {
        if crate::check::missing_tool().is_some() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rs-rip-convert-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let song = dir.join("01. A: song.m4a");
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=d=2:r=48000", "-c:a", "alac", "-sample_fmt", "s32p"])
            .args(["-metadata", "title=A song"])
            .arg(&song)
            .status()
            .unwrap();
        assert!(made.success());
        let stop = AtomicBool::new(false);

        let flac = convert(&song, Convert::Flac, true, &stop).unwrap();
        assert_eq!(flac, dir.join("01. A: song.flac"));
        assert!(song.exists(), "kept");
        let again = convert(&song, Convert::Flac, false, &stop);
        assert!(again.unwrap_err().contains("already there"));
        assert!(song.exists(), "not deleted when nothing was converted");
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format_tags=title:stream=bits_per_raw_sample", "-of", "csv=p=0"])
            .arg(&flac)
            .output()
            .unwrap();
        let probed = String::from_utf8_lossy(&probe.stdout);
        assert!(probed.contains("A song") && probed.contains("24"), "the tags and depth: {probed}");

        let wav = convert(&song, Convert::Wav, false, &stop).unwrap();
        assert!(wav.exists() && !song.exists(), "the original goes");
        assert_eq!(convert(&wav, Convert::Off, false, &stop).unwrap(), wav, "nothing to do");
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with('.')).collect();
        assert!(leftovers.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
