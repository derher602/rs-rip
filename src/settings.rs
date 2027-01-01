//! Choices kept in settings.json.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::download::Format;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Ask before downloading pasted links.
    pub confirm_paste: bool,
    /// Don't open the sign-in window at startup.
    pub skip_sign_in: bool,
    pub covers: Covers,
    /// Don't explain that few players can play Atmos.
    pub hide_atmos_warning: bool,
    /// What to get instead of Apple's lossless files.
    pub convert: Convert,
    /// Keep the downloaded file after converting it.
    pub keep_original: bool,
    /// Run several downloads at once.
    pub parallel: bool,
    /// Name Atmos albums "Album (Atmos)" in their tags, so players keep them apart from lossless.
    pub atmos_album: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            confirm_paste: false,
            skip_sign_in: false,
            covers: Covers::default(),
            hide_atmos_warning: false,
            convert: Convert::default(),
            keep_original: false,
            parallel: true,
            atmos_album: true,
        }
    }
}

/// What to turn lossless downloads into.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum Convert {
    /// Apple's ALAC, as it comes.
    #[default]
    Off,
    Flac,
    Mp3,
    /// Apple's own AAC, downloaded as it is rather than converted.
    Aac,
    Opus,
    Wav,
}

impl Convert {
    pub const ALL: [Convert; 6] = [Convert::Off, Convert::Flac, Convert::Mp3, Convert::Aac, Convert::Opus, Convert::Wav];

    pub fn step(self, forward: bool) -> Self {
        let at = Self::ALL.iter().position(|c| *c == self).unwrap_or(0);
        let count = Self::ALL.len();
        Self::ALL[if forward { (at + 1) % count } else { (at + count - 1) % count }]
    }

    pub fn label(self) -> &'static str {
        match self {
            Convert::Off => "Keep ALAC",
            Convert::Flac => "FLAC",
            Convert::Mp3 => "MP3",
            Convert::Aac => "AAC",
            Convert::Opus => "Opus",
            Convert::Wav => "WAV",
        }
    }

    /// Why someone would want it.
    pub fn reason(self) -> &'static str {
        match self {
            Convert::Off => "Apple's lossless files (.m4a) as they come. Plays on Apple devices and in most \
                music apps.",
            Convert::Flac => "Same quality as ALAC, and plays almost everywhere outside Apple's apps: Android, \
                car stereos, Jellyfin and Plex without converting. An open format.",
            Convert::Mp3 => "Plays on anything, including old players and cars, at about a fifth of the \
                size. Some quality is lost, and can't be got back by converting again.",
            Convert::Aac => "Apple's own 256 kbps AAC, downloaded as it is rather than converted, so it \
                sounds as good as lossy gets. Small, and ideal for phones. Saved in the AAC folder.",
            Convert::Opus => "The best sound for its size, good for phones and streaming from a server. \
                Older devices, cars and Apple's apps may not play it.",
            Convert::Wav => "Uncompressed, for editing, DJ software or burning CDs. Very large, and most \
                players ignore its tags.",
        }
    }

    /// What a file with this extension was converted to.
    pub fn from_extension(extension: &str) -> Self {
        match extension.to_ascii_lowercase().as_str() {
            "flac" => Convert::Flac,
            "mp3" => Convert::Mp3,
            "opus" => Convert::Opus,
            "wav" => Convert::Wav,
            _ => Convert::Off,
        }
    }

    /// The file extension it is converted to, if lossless downloads are converted to it.
    pub fn extension(self) -> Option<&'static str> {
        match self {
            Convert::Flac => Some("flac"),
            Convert::Mp3 => Some("mp3"),
            Convert::Opus => Some("opus"),
            Convert::Wav => Some("wav"),
            Convert::Off | Convert::Aac => None,
        }
    }
}

/// How album covers are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum Covers {
    /// As sharp as the terminal is known to manage.
    #[default]
    Auto,
    /// Coloured blocks, which work in any terminal with colours.
    Blocks,
    Off,
}

impl Covers {
    pub fn next(self) -> Self {
        match self {
            Covers::Auto => Covers::Blocks,
            Covers::Blocks => Covers::Off,
            Covers::Off => Covers::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Covers::Auto => "Auto",
            Covers::Blocks => "Blocks",
            Covers::Off => "Off",
        }
    }
}

impl Settings {
    /// What lossless downloads are got as: Apple's lossless, or its AAC.
    pub fn stereo_format(&self) -> Format {
        if self.convert == Convert::Aac { Format::Aac } else { Format::Lossless }
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("Cannot read {}, using the usual settings: {e}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let copy = path.with_extension("json.new");
        fs::write(&copy, json)
            .and_then(|()| fs::rename(&copy, path))
            .map_err(|e| format!("Cannot save {}: {e}", path.display()))
    }
}
