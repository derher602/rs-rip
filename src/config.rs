//! Where things are, and the music folders, kept in config.json.

use std::env;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::download::Format;

/// Where install.sh puts Hiro, inside `app/`.
const HIRO_BIN: &str = "hiro/bin/hiro";

/// Base directory that `app/` is resolved against.
/// Debug builds use the project root; release builds use the executable's directory.
#[cfg(debug_assertions)]
fn base_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[cfg(not(debug_assertions))]
fn base_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .expect("Cannot determine executable directory")
}

/// Env var override, else the given default.
fn env_or(var: &str, default: PathBuf) -> PathBuf {
    env::var_os(var).map(PathBuf::from).unwrap_or(default)
}

/// `app/` holds Hiro, its sign-in, and what rs-rip keeps.
#[derive(Clone)]
pub struct Paths {
    pub app_dir: PathBuf,
    pub hiro_bin: PathBuf,
}

/// The music folders and country, as saved in config.json. Folders may be relative to `app/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Config {
    lossless: String,
    atmos: String,
    aac: String,
    video: String,
    storefront: String,
}

impl Default for Config {
    /// The folders amdl used when it wasn't told otherwise.
    fn default() -> Self {
        Self {
            lossless: "AM-DL downloads".to_string(),
            atmos: "AM-DL-Atmos downloads".to_string(),
            aac: "AM-DL-AAC downloads".to_string(),
            video: "AM-DL-MV downloads".to_string(),
            storefront: "us".to_string(),
        }
    }
}

impl Config {
    fn folder(&self, format: Format) -> &str {
        match format {
            Format::Lossless => &self.lossless,
            Format::Atmos => &self.atmos,
            Format::Aac => &self.aac,
            Format::Video => &self.video,
        }
    }

    /// What amdl's config.yaml said, from when rs-rip ran amdl.
    fn from_amdl(config: &str) -> Self {
        let value = |setting: Setting| find_value(config, &setting.key(config)?);
        let usual = Config::default();
        Self {
            lossless: value(Setting::LosslessFolder).unwrap_or(usual.lossless),
            atmos: value(Setting::AtmosFolder).unwrap_or(usual.atmos),
            aac: value(Setting::AacFolder).unwrap_or(usual.aac),
            video: value(Setting::VideoFolder).unwrap_or(usual.video),
            storefront: value(Setting::Storefront)
                .map(|value| value.to_lowercase())
                .filter(|value| is_storefront(value))
                .unwrap_or(usual.storefront),
        }
    }
}

/// A two-letter country, as in "us".
pub fn is_storefront(text: &str) -> bool {
    text.len() == 2 && text.chars().all(|c| c.is_ascii_lowercase())
}

impl Paths {
    pub fn load() -> Result<Self, String> {
        let app_dir = env_or("APP_DIR", base_dir().join("app"));
        if !app_dir.is_dir() {
            return Err(format!(
                "app directory not found at {} (override with APP_DIR)",
                app_dir.display()
            ));
        }
        Ok(Self { hiro_bin: env_or("HIRO_PATH", app_dir.join(HIRO_BIN)), app_dir })
    }

    /// Hiro's device and sign-in.
    pub fn hiro_state(&self) -> PathBuf {
        self.app_dir.join("hiro-state")
    }

    /// What Hiro said while signing in.
    pub fn hiro_log(&self) -> PathBuf {
        self.app_dir.join("hiro.log")
    }

    /// What Hiro said while downloading.
    pub fn downloads_log(&self) -> PathBuf {
        self.app_dir.join("downloads.log")
    }

    pub fn history(&self) -> PathBuf {
        self.app_dir.join("history.json")
    }

    pub fn library(&self) -> PathBuf {
        self.app_dir.join("library.json")
    }

    /// What checking files for damage found.
    pub fn checks(&self) -> PathBuf {
        self.app_dir.join("checks.json")
    }

    pub fn settings(&self) -> PathBuf {
        self.app_dir.join("settings.json")
    }

    fn config_file(&self) -> PathBuf {
        self.app_dir.join("config.json")
    }

    /// The saved config. The first time, what amdl's config.yaml said is taken over and saved.
    /// A config.json that can't be read is an error, so that its folders aren't lost.
    fn read_config(&self) -> Result<Config, String> {
        let path = self.config_file();
        match fs::read_to_string(&path) {
            Ok(text) => {
                return serde_json::from_str(&text)
                    .map_err(|e| format!("{} can't be read ({e}). Fix it, or delete it to start over", path.display()));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(format!("Cannot read {}: {e}", path.display()));
            }
            Err(_) => {}
        }
        let config = match fs::read_to_string(self.app_dir.join("config.yaml")) {
            Ok(old) => Config::from_amdl(&old),
            Err(_) => Config::default(),
        };
        let _ = self.save_config(&config);
        Ok(config)
    }

    /// For showing and searching. Downloads check `config_problem` first, so they never go to
    /// the usual folders by mistake.
    fn config(&self) -> Config {
        self.read_config().unwrap_or_default()
    }

    /// Why config.json can't be used, if it can't.
    pub fn config_problem(&self) -> Option<String> {
        self.read_config().err()
    }

    fn save_config(&self, config: &Config) -> Result<(), String> {
        let path = self.config_file();
        let json = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
        let copy = path.with_extension("json.new");
        fs::write(&copy, json)
            .and_then(|()| fs::rename(&copy, &path))
            .map_err(|e| format!("Cannot save {}: {e}", path.display()))
    }

    /// The country used for searches and for links without one.
    pub fn storefront(&self) -> String {
        self.config().storefront
    }

    /// Remember the country of the account that signed in.
    pub fn set_storefront(&self, storefront: &str) -> Result<(), String> {
        let mut config = self.read_config()?;
        if !is_storefront(storefront) || config.storefront == storefront {
            return Ok(());
        }
        config.storefront = storefront.to_string();
        self.save_config(&config)
    }

    /// Where songs in this format are saved.
    pub fn save_dir(&self, format: Format) -> Option<PathBuf> {
        let folder = self.config().folder(format).trim().to_string();
        (!folder.is_empty()).then(|| self.app_dir.join(folder))
    }

    /// Use other music folders, creating them if needed. Only touches what is different.
    pub fn set_save_dirs(&self, lossless: &str, atmos: &str) -> Result<(), String> {
        let formats = [(Format::Lossless, lossless), (Format::Atmos, atmos)];
        let mut changes = Vec::new();
        let mut folders = Vec::new();
        for (format, text) in formats {
            let folder = expand(text).map_err(|e| format!("{} folder: {e}", format.label()))?;
            if self.save_dir(format).as_ref() != Some(&folder) {
                changes.push((format, folder.clone()));
            }
            folders.push(folder);
        }
        // Before creating anything, for the obvious case.
        let same = "Use two different folders. The files have the same names, so the second format would be skipped";
        if folders[0] == folders[1] {
            return Err(same.to_string());
        }
        for (_, folder) in &changes {
            check_writable(folder).map_err(|e| format!("Cannot write to {}: {e}", folder.display()))?;
        }
        if let (Ok(a), Ok(b)) = (folders[0].canonicalize(), folders[1].canonicalize())
            && a == b
        {
            return Err(same.to_string());
        }
        if changes.is_empty() {
            return Ok(());
        }
        let mut config = self.read_config()?;
        for (format, folder) in changes {
            let folder = folder.to_str().ok_or("That folder name is not valid text")?.to_string();
            match format {
                Format::Lossless => config.lossless = folder,
                _ => config.atmos = folder,
            }
        }
        self.save_config(&config)
    }
}

/// The settings that are taken over from amdl's config.yaml. Newer amdl versions group settings
/// in sections, as in "paths:" then "  alac: ...", where older ones have "alac-save-folder: ..."
/// at the top.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Setting {
    Storefront,
    LosslessFolder,
    AtmosFolder,
    AacFolder,
    VideoFolder,
}

impl Setting {
    /// Its name in the older layout, with everything at the top.
    fn flat_name(self) -> &'static str {
        match self {
            Setting::Storefront => "storefront",
            Setting::LosslessFolder => "alac-save-folder",
            Setting::AtmosFolder => "atmos-save-folder",
            Setting::AacFolder => "aac-save-folder",
            Setting::VideoFolder => "mv-save-folder",
        }
    }

    /// Where it goes in the newer layout, for the ones whose place is known.
    fn grouped_key(self) -> Option<&'static str> {
        match self {
            Setting::Storefront => Some("general.storefront"),
            Setting::LosslessFolder => Some("paths.alac"),
            Setting::AtmosFolder => Some("paths.atmos"),
            Setting::AacFolder => Some("paths.aac"),
            Setting::VideoFolder => Some("paths.mv"),
        }
    }

    /// Its name in this config: "section.name" for the newer layout. There, settings whose
    /// place isn't known are looked for by their old name, and if they aren't there, there is
    /// no telling where they would go.
    fn key(self, config: &str) -> Option<String> {
        let is_grouped = config.lines().any(|line| matches!(line.trim_end(), "general:" | "paths:" | "media:"));
        match self.grouped_key() {
            _ if !is_grouped => Some(self.flat_name().to_string()),
            Some(key) => Some(key.to_string()),
            None => find_key(config, &[self.flat_name()]),
        }
    }
}

/// Where a setting with one of these names is: "name" at the top, or "section.name" directly
/// inside a section.
fn find_key(config: &str, names: &[&str]) -> Option<String> {
    let lines: Vec<&str> = config.lines().collect();
    let name_of = |text: &str| text.split_once(':').map(|(name, _)| name.trim_end().to_string());
    let mut section: Option<String> = None;
    for line in &lines {
        let text = line.trim_start();
        if text.trim().is_empty() || text.starts_with('#') {
            continue;
        }
        let Some(name) = name_of(text) else { continue };
        if line.len() == text.len() {
            let rest = text.split_once(':').map(|(_, rest)| rest.trim()).unwrap_or_default();
            if rest.is_empty() || rest.starts_with('#') {
                section = Some(name);
            } else {
                section = None;
                if names.contains(&name.as_str()) {
                    return Some(name);
                }
            }
        } else if let Some(section) = &section
            && names.contains(&name.as_str())
        {
            let key = format!("{section}.{name}");
            if find_line(&lines, &key).is_some() {
                return Some(key);
            }
        }
    }
    None
}

/// Which line holds a setting, and where its value starts. `key` is "name" for one at the top,
/// or "section.name" for one inside a section.
fn find_line(lines: &[&str], key: &str) -> Option<(usize, usize)> {
    let starts_value = |line: &str, name: &str| {
        let rest = line.strip_prefix(name)?.strip_prefix(':')?;
        Some(line.len() - rest.len())
    };
    let Some((section, name)) = key.split_once('.') else {
        return lines.iter().enumerate().find_map(|(at, line)| Some((at, starts_value(line, key)?)));
    };
    let start = lines.iter().position(|line| {
        let rest = line.trim_end().strip_prefix(section).and_then(|l| l.strip_prefix(':'));
        rest.is_some_and(|rest| rest.trim_start().is_empty() || rest.trim_start().starts_with('#'))
    })?;
    let mut indent = None;
    for (at, line) in lines.iter().enumerate().skip(start + 1) {
        let text = line.trim_start();
        if text.trim().is_empty() || text.starts_with('#') {
            continue;
        }
        let spaces = line.len() - text.len();
        if spaces == 0 {
            return None; // the next section
        }
        // Only the section's own settings, not those of a group inside it.
        if *indent.get_or_insert(spaces) == spaces
            && let Some(value) = starts_value(text, name)
        {
            return Some((at, spaces + value));
        }
    }
    None
}

/// A full path, where "~" may stand for the home folder.
pub fn expand(text: &str) -> Result<PathBuf, String> {
    let text = text.trim();
    if text.contains(char::is_control) {
        return Err("the name contains characters that can't be used".to_string());
    }
    let path = match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = env::home_dir().ok_or("cannot find your home folder")?;
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(text),
    };
    if !path.is_absolute() {
        return Err("give the full path, starting with / or ~".to_string());
    }
    Ok(path.components().collect()) // without a trailing slash
}

fn check_writable(folder: &Path) -> io::Result<()> {
    fs::create_dir_all(folder)?;
    let test = folder.join(format!(".rs-rip-{}", std::process::id()));
    File::create_new(&test)?;
    fs::remove_file(test)
}

/// Whatever follows a value on its line, which can only be spaces and a comment.
fn after_value(text: &str) -> &str {
    let value = text.trim_start();
    match value.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let mut rest = &value[1..];
            while let Some(end) = rest.find(quote) {
                rest = &rest[end + 1..];
                match rest.strip_prefix(quote) {
                    Some(more) if quote == '\'' => rest = more, // '' is an escaped quote
                    _ => return rest,
                }
            }
            ""
        }
        Some('#') => &text[text.len() - value.len() - 1..],
        _ => text.find(" #").map_or("", |at| &text[at..]),
    }
}

/// A value from config.yaml, without quotes or a trailing comment. See `find_line` for `key`.
fn find_value(config: &str, key: &str) -> Option<String> {
    let lines: Vec<&str> = config.lines().collect();
    let (at, value_start) = find_line(&lines, key)?;
    let value = lines[at][value_start..].trim();
    let value = match value.chars().next() {
        Some('\'') => {
            let quoted = value[..value.len() - after_value(value).len()].trim_end();
            let inner = quoted.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')).unwrap_or_default();
            return (!inner.is_empty()).then(|| inner.replace("''", "'"));
        }
        Some('"') => value[1..].split('"').next().unwrap_or_default(),
        _ => value.split(" #").next().unwrap_or_default().trim(),
    };
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_values() {
        let config = "a: plain words\nb: \"quo # ted\" # note\nc: us   # note\nd: \"\"\ne: 'it''s' # x\n";
        assert_eq!(find_value(config, "a").as_deref(), Some("plain words"));
        assert_eq!(find_value(config, "b").as_deref(), Some("quo # ted"));
        assert_eq!(find_value(config, "c").as_deref(), Some("us"));
        assert_eq!(find_value(config, "d"), None);
        assert_eq!(find_value(config, "e").as_deref(), Some("it's"));
        assert_eq!(find_value(config, "f"), None);
    }

    #[test]
    fn grouped_settings() {
        let config = "general:\n  storefront: \"jp\"   # country\n  proxy: \"\"\n\
            media:\n  mv:\n    alac: nested\n  alac-max: 1\npaths:   # folders\n\
            \n  # Save folder for ALAC\n  alac: \"AM-Lossless\"  # ALAC\n  atmos: 'AM-Atmos'\n\
            metadata:\n  alac: wrong\n";
        assert_eq!(Setting::Storefront.key(config).as_deref(), Some("general.storefront"));
        assert_eq!(find_value(config, "general.storefront").as_deref(), Some("jp"));
        assert_eq!(find_value(config, "paths.alac").as_deref(), Some("AM-Lossless"));
        assert_eq!(find_value(config, "paths.atmos").as_deref(), Some("AM-Atmos"));
        assert_eq!(find_value(config, "media.alac"), None, "only the section's own settings");
        assert_eq!(find_value(config, "alac"), None, "not a top-level one");
        assert_eq!(Setting::LosslessFolder.key("alac-save-folder: x\n").as_deref(), Some("alac-save-folder"));

        let taken = Config::from_amdl(config);
        assert_eq!((taken.lossless.as_str(), taken.atmos.as_str(), taken.storefront.as_str()), ("AM-Lossless", "AM-Atmos", "jp"));
        assert_eq!(taken.aac, Config::default().aac, "not set there");
    }

    fn temporary_paths(name: &str) -> (PathBuf, Paths) {
        let dir = env::temp_dir().join(format!("rs-rip-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        (dir.clone(), Paths { hiro_bin: dir.join("hiro"), app_dir: dir })
    }

    #[test]
    fn taking_over_amdls_folders() {
        let (dir, paths) = temporary_paths("config-import");
        fs::write(dir.join("config.yaml"), "storefront: \"JP\"\nalac-save-folder: '/music/Lossless'\n").unwrap();
        assert_eq!(paths.save_dir(Format::Lossless), Some(PathBuf::from("/music/Lossless")));
        assert_eq!(paths.save_dir(Format::Atmos), Some(dir.join("AM-DL-Atmos downloads")), "amdl's usual one");
        assert_eq!(paths.storefront(), "jp");
        // From now on config.json counts, even if config.yaml goes.
        fs::remove_file(dir.join("config.yaml")).unwrap();
        assert_eq!(paths.save_dir(Format::Lossless), Some(PathBuf::from("/music/Lossless")));
        paths.set_storefront("gb").unwrap();
        paths.set_storefront("nonsense").unwrap();
        assert_eq!(paths.storefront(), "gb");

        // A broken file is reported and left as it is.
        fs::write(dir.join("config.json"), "{\"lossless\": \"/mine\",}").unwrap();
        let problem = paths.config_problem();
        let refused = paths.set_storefront("jp");
        let after = fs::read_to_string(dir.join("config.json")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(problem.unwrap().contains("can't be read"));
        assert!(refused.is_err());
        assert_eq!(after, "{\"lossless\": \"/mine\",}");
    }

    #[test]
    fn changing_music_folders() {
        let (dir, paths) = temporary_paths("config");
        let text = |name: &str| dir.join(name).to_str().unwrap().to_string();
        let unchanged = paths.set_save_dirs(&text("AM-DL downloads"), &text("AM-DL-Atmos downloads"));
        let same = paths.set_save_dirs(&text("New"), &(text("New") + "/"));
        let relative = paths.set_save_dirs("Music", &text("Atmos"));
        let denied = paths.set_save_dirs("/proc/nope", &text("Atmos"));
        let changed = paths.set_save_dirs(&text("New 夜/One"), &text("Atmos"));
        let (lossless, created) = (paths.save_dir(Format::Lossless), dir.join("New 夜/One").is_dir());
        let atmos = paths.save_dir(Format::Atmos);
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(unchanged, Ok(()));
        assert!(same.unwrap_err().contains("two different"));
        assert!(relative.unwrap_err().contains("full path"));
        assert!(denied.unwrap_err().contains("Cannot write"));
        assert_eq!(changed, Ok(()));
        assert!(created);
        assert_eq!(lossless, Some(dir.join("New 夜/One")));
        assert_eq!(atmos, Some(dir.join("Atmos")));
    }
}
