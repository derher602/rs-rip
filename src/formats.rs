//! Which songs of an album have Dolby Atmos, and their best lossless resolution. Apple's public
//! search doesn't say, so Hiro lists the streams Apple offers, without downloading anything.

use std::time::Duration;

use serde_json::Value;

use crate::config::Paths;
use crate::hiro;

const TIME_LIMIT: Duration = Duration::from_secs(180);

/// A song of the album, whether it has an Atmos version, and its best lossless resolution.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Track {
    pub name: String,
    pub atmos: bool,
    /// As in "24-bit/96 kHz", if Apple has it lossless.
    pub resolution: Option<String>,
}

/// "24-bit/192 kHz" as "24/192", for narrow columns.
pub fn short_resolution(resolution: &str) -> String {
    let Some((bits, rate)) = resolution.split_once('/') else { return resolution.to_string() };
    let bits = bits.trim().trim_end_matches("-bit");
    let rate = rate.trim().trim_end_matches("kHz").trim();
    format!("{bits}/{rate}")
}

/// Which of two resolutions is better, comparing the sample rate, then the bit depth.
pub fn best_resolution<'a>(a: &'a str, b: &'a str) -> &'a str {
    let rank = |text: &str| {
        let numbers: Vec<f64> = text
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .filter_map(|part| part.parse().ok())
            .collect();
        (numbers.get(1).copied().unwrap_or(0.0), numbers.first().copied().unwrap_or(0.0))
    };
    if rank(b) > rank(a) { b } else { a }
}

/// The songs of the album that `album_url` points at.
pub fn check(paths: &Paths, album_url: &str) -> Result<Vec<Track>, String> {
    let result = hiro::query(paths, &["--list-variants"], album_url, TIME_LIMIT, "Checking for Atmos")?;
    let tracks = read(&result);
    if tracks.is_empty() {
        return Err("Cannot check for Atmos: Hiro listed no songs".to_string());
    }
    Ok(tracks)
}

fn read(result: &Value) -> Vec<Track> {
    let tracks = result.get("tracks").and_then(Value::as_array).into_iter().flatten();
    tracks
        .map(|track| {
            let mut found = Track {
                name: track.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
                ..Track::default()
            };
            for variant in track.get("variants").and_then(Value::as_array).into_iter().flatten() {
                let number = |key: &str| variant.get(key).and_then(Value::as_u64).unwrap_or(0);
                match variant.get("quality_tier").and_then(Value::as_str) {
                    Some("atmos") => found.atmos = true,
                    Some("alac" | "hi-res") if number("sample_rate") > 0 && number("bit_depth") > 0 => {
                        let rate = number("sample_rate") as f64 / 1000.0;
                        let resolution = format!("{}-bit/{rate} kHz", number("bit_depth"));
                        found.resolution = Some(match &found.resolution {
                            Some(old) => best_resolution(old, &resolution).to_string(),
                            None => resolution,
                        });
                    }
                    _ => {}
                }
            }
            found
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_formats() {
        let result: Value = serde_json::from_str(
            r#"{"mode": "list-variants", "tracks": [
                {"title": "Alone Again", "variants": [
                    {"quality_tier": "aac", "sample_rate": 44100, "bit_depth": null},
                    {"quality_tier": "alac", "sample_rate": 44100, "bit_depth": 24},
                    {"quality_tier": "hi-res", "sample_rate": 96000, "bit_depth": 24},
                    {"quality_tier": "atmos", "sample_rate": 48000, "bit_depth": null}]},
                {"title": "Too Late", "variants": [{"quality_tier": "alac", "sample_rate": 44100, "bit_depth": 16}]}]}"#,
        )
        .unwrap();
        assert_eq!(
            read(&result),
            [
                Track { name: "Alone Again".into(), atmos: true, resolution: Some("24-bit/96 kHz".into()) },
                Track { name: "Too Late".into(), atmos: false, resolution: Some("16-bit/44.1 kHz".into()) },
            ]
        );
    }

    #[test]
    fn resolutions() {
        assert_eq!(short_resolution("24-bit/192 kHz"), "24/192");
        assert_eq!(short_resolution("16-bit/44.1 kHz"), "16/44.1");
        assert_eq!(best_resolution("24-bit/48 kHz", "24-bit/192 kHz"), "24-bit/192 kHz");
        assert_eq!(best_resolution("24-bit/44.1 kHz", "16-bit/44.1 kHz"), "24-bit/44.1 kHz");
        assert_eq!(best_resolution("24-bit/44 kHz", "16-bit/48 kHz"), "16-bit/48 kHz");
    }

    /// With Hiro signed in: `APP_DIR=... cargo test real_album -- --ignored`.
    #[test]
    #[ignore]
    fn real_album() {
        let paths = Paths::load().unwrap();
        let started = std::time::Instant::now();
        let tracks = check(&paths, "https://music.apple.com/us/album/1499378108").unwrap();
        let with = tracks.iter().filter(|t| t.atmos).count();
        println!("{} songs, {with} with Atmos, in {:?}: {:?}", tracks.len(), started.elapsed(), tracks.first());
        assert_eq!(tracks.len(), 14);
    }
}
