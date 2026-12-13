//! Choices that are ours rather than amdl's, kept in settings.json.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Ask before downloading pasted links.
    pub confirm_paste: bool,
    /// Don't open the sign-in window at startup.
    pub skip_sign_in: bool,
    pub covers: Covers,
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
