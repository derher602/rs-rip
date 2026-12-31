//! Where things are, and the few config.yaml values we need ourselves.

use std::env;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use crate::download::Format;
use crate::settings::Convert;

const WRAPPER_BIN_NAME: &str = "wrapper-lite-rootless";
const AMDL_BIN_NAME: &str = "amdl";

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

/// `app/` holds amdl, config.yaml and wrapper-lite-rootless.
#[derive(Clone)]
pub struct Paths {
    pub app_dir: PathBuf,
    pub amdl_bin: PathBuf,
    pub wrapper_bin: PathBuf,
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
        Ok(Self {
            amdl_bin: env_or("AMDL_PATH", app_dir.join(AMDL_BIN_NAME)),
            wrapper_bin: env_or("WRAPPER_PATH", app_dir.join(WRAPPER_BIN_NAME)),
            app_dir,
        })
    }

    pub fn wrapper_log(&self) -> PathBuf {
        self.app_dir.join("wrapper.log")
    }

    pub fn amdl_log(&self) -> PathBuf {
        self.app_dir.join("amdl.log")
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

    /// The wrapper's data, which includes the saved login.
    pub fn login_data(&self) -> PathBuf {
        self.app_dir.join("rootfs/data")
    }

    /// The country used for searches and for links without one, or "us" like amdl.
    pub fn storefront(&self) -> String {
        self.config_value(Setting::Storefront)
            .map(|value| value.to_lowercase())
            .filter(|value| value.len() == 2)
            .unwrap_or_else(|| "us".to_string())
    }

    /// Where amdl saves songs in this format.
    pub fn save_dir(&self, format: Format) -> Option<PathBuf> {
        self.config_value(save_dir_key(format)?).map(|dir| self.app_dir.join(dir))
    }

    /// What amdl converts downloads to, if anything, and whether it keeps the originals.
    pub fn conversion(&self) -> (Convert, bool) {
        let is_on = self.config_value(Setting::ConvertAfterDownload).as_deref() == Some("true");
        let format = self.config_value(Setting::ConvertFormat).unwrap_or_default();
        let convert = match format.to_lowercase().as_str() {
            _ if !is_on => Convert::Off,
            "flac" => Convert::Flac,
            "mp3" => Convert::Mp3,
            "opus" => Convert::Opus,
            "wav" => Convert::Wav,
            _ => Convert::Off,
        };
        let keep = self.config_value(Setting::ConvertKeepOriginal).as_deref() == Some("true");
        (convert, keep)
    }

    /// Have amdl convert what it downloads, or stop it. AAC is downloaded as such instead.
    pub fn set_conversion(&self, convert: Convert, keep_original: bool) -> Result<(), String> {
        let mut changes = vec![(Setting::ConvertAfterDownload, Value::Raw(convert.amdl_format().is_some().to_string()))];
        if let Some(format) = convert.amdl_format() {
            changes.push((Setting::ConvertFormat, Value::Text(format.to_string())));
        }
        changes.push((Setting::ConvertKeepOriginal, Value::Raw(keep_original.to_string())));
        // amdl doesn't convert to AAC, so to amdl that is the same as not converting.
        let wanted = if convert.amdl_format().is_some() { convert } else { Convert::Off };
        if self.conversion() == (wanted, keep_original) {
            return Ok(());
        }
        self.write_config(changes)
    }

    /// Whether config.yaml has a media-user-token, other than the example's placeholder.
    pub fn has_media_user_token(&self) -> bool {
        self.config_value(Setting::MediaUserToken).is_some_and(|token| is_real_token(&token))
    }

    /// Put a media-user-token in config.yaml for amdl.
    pub fn set_media_user_token(&self, token: &str) -> Result<(), String> {
        self.write_config(vec![(Setting::MediaUserToken, Value::Text(token.to_string()))])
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
        let mut values = Vec::new();
        for (format, folder) in changes {
            let folder = folder.to_str().ok_or("That folder name is not valid text")?;
            let setting = save_dir_key(format).expect("these formats have folders");
            values.push((setting, Value::Text(folder.to_string())));
        }
        if values.is_empty() {
            return Ok(());
        }
        self.write_config(values)
    }

    /// Change settings in config.yaml, keeping everything else as it is.
    fn write_config(&self, changes: Vec<(Setting, Value)>) -> Result<(), String> {
        let error = |e: io::Error| format!("Cannot change config.yaml: {e}");
        // Follow a link, so that it isn't replaced by a file.
        let path = self.app_dir.join("config.yaml").canonicalize().map_err(error)?;
        let mut config = fs::read_to_string(&path).map_err(error)?;
        for (setting, value) in changes {
            let key = setting.key(&config).ok_or_else(|| {
                format!("This amdl's config.yaml has no {} setting to change", setting.flat_name())
            })?;
            config = replace_value(&config, &key, &value);
        }
        // Copying first keeps the permissions, as the file holds a token.
        let copy = path.with_extension("yaml.new");
        fs::copy(&path, &copy)
            .and_then(|_| fs::write(&copy, config))
            .and_then(|()| fs::rename(&copy, &path))
            .map_err(error)
    }

    fn config_value(&self, setting: Setting) -> Option<String> {
        let config = fs::read_to_string(self.app_dir.join("config.yaml")).ok()?;
        find_value(&config, &setting.key(&config)?)
    }
}

/// Whether a media-user-token looks real, rather than the example's "your-media-user-token".
fn is_real_token(token: &str) -> bool {
    token.len() >= 100 && !token.contains(char::is_whitespace)
}

/// A value to write into config.yaml.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    /// Quoted, for paths and other text.
    Text(String),
    /// As is, for true, false and numbers.
    Raw(String),
}

/// The amdl settings this app uses. Newer amdl versions group settings in sections, as in
/// "paths:" then "  alac: ...", where older ones have "alac-save-folder: ..." at the top.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Setting {
    Storefront,
    LosslessFolder,
    AtmosFolder,
    AacFolder,
    ConvertAfterDownload,
    ConvertFormat,
    ConvertKeepOriginal,
    MediaUserToken,
}

impl Setting {
    /// Its name in the older layout, with everything at the top.
    fn flat_name(self) -> &'static str {
        match self {
            Setting::Storefront => "storefront",
            Setting::LosslessFolder => "alac-save-folder",
            Setting::AtmosFolder => "atmos-save-folder",
            Setting::AacFolder => "aac-save-folder",
            Setting::ConvertAfterDownload => "convert-after-download",
            Setting::ConvertFormat => "convert-format",
            Setting::ConvertKeepOriginal => "convert-keep-original",
            Setting::MediaUserToken => "media-user-token",
        }
    }

    /// Where it goes in the newer layout, for the ones whose place is known.
    fn grouped_key(self) -> Option<&'static str> {
        match self {
            Setting::Storefront => Some("general.storefront"),
            Setting::LosslessFolder => Some("paths.alac"),
            Setting::AtmosFolder => Some("paths.atmos"),
            Setting::AacFolder => Some("paths.aac"),
            _ => None,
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

fn save_dir_key(format: Format) -> Option<Setting> {
    match format {
        Format::Lossless => Some(Setting::LosslessFolder),
        Format::Atmos => Some(Setting::AtmosFolder),
        Format::Aac => Some(Setting::AacFolder),
        Format::Video => None,
    }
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

/// Change a value, keeping its comment and everything around it.
fn replace_value(config: &str, key: &str, value: &Value) -> String {
    let quoted = match value {
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Raw(text) => text.clone(),
    };
    let mut lines: Vec<String> = config.split_inclusive('\n').map(str::to_string).collect();
    let found = find_line(&lines.iter().map(String::as_str).collect::<Vec<_>>(), key);
    if let Some((at, value_start)) = found {
        let line = &lines[at];
        let old = &line[value_start..];
        let comment = old[old.len() - after_value(old).len()..].trim_end_matches(['\r', '\n']);
        let ending = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
        lines[at] = format!("{} {quoted}{comment}{ending}", &line[..value_start]);
        return lines.concat();
    }
    let mut out = lines.concat();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    match key.split_once('.') {
        None => out.push_str(&format!("{key}: {quoted}\n")),
        Some((section, name)) => {
            let heading = format!("{section}:");
            match out.lines().position(|line| line.trim_end() == heading) {
                // At the start of its section, where it can't end up inside a nested group.
                Some(at) => {
                    let mut lines: Vec<&str> = out.split_inclusive('\n').collect();
                    let new = format!("  {name}: {quoted}\n");
                    lines.insert(at + 1, &new);
                    return lines.concat();
                }
                None => out.push_str(&format!("{heading}\n  {name}: {quoted}\n")),
            }
        }
    }
    out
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

    fn text(value: &str) -> Value {
        Value::Text(value.to_string())
    }

    #[test]
    fn config_values() {
        let config = "a: plain words\nb: \"quo # ted\" # note\nc: us   # note\nd: \"\"\n";
        assert_eq!(find_value(config, "a").as_deref(), Some("plain words"));
        assert_eq!(find_value(config, "b").as_deref(), Some("quo # ted"));
        assert_eq!(find_value(config, "c").as_deref(), Some("us"));
        assert_eq!(find_value(config, "d"), None);
        assert_eq!(find_value(config, "e"), None);
    }

    #[test]
    fn replacing_values() {
        let config = "# top\na: old   # note\nb: \"x # y\" # two\nc: 'it''s' # three\nabc: 1\nd:   # empty\n";
        let mut new = config.to_string();
        for key in ["a", "b", "c", "d", "e"] {
            new = replace_value(&new, key, &text("/it's # new"));
            assert_eq!(find_value(&new, key).as_deref(), Some("/it's # new"), "{key}\n{new}");
        }
        let quoted = "'/it''s # new'";
        let expected = format!(
            "# top\na: {quoted} # note\nb: {quoted} # two\nc: {quoted} # three\nabc: 1\nd: {quoted} # empty\ne: {quoted}\n"
        );
        assert_eq!(new.replace("   #", " #").replace("  #", " #"), expected);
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

        let new = replace_value(config, "paths.alac", &text("/music/it's"));
        assert!(new.contains("\n  alac: '/music/it''s'  # ALAC\n  atmos: 'AM-Atmos'\n"), "{new}");
        assert_eq!(new.lines().count(), config.lines().count());
        let added = replace_value("general:\n  proxy: \"\"\npaths:\n  aac: x\n  mv:\n    max: 1\n", "paths.atmos", &text("/a"));
        assert_eq!(added, "general:\n  proxy: \"\"\npaths:\n  atmos: '/a'\n  aac: x\n  mv:\n    max: 1\n");
        assert_eq!(find_value(&added, "paths.atmos").as_deref(), Some("/a"));
        let section = replace_value("general:\n  proxy: \"\"\n", "paths.alac", &text("/l"));
        assert_eq!(find_value(&section, "paths.alac").as_deref(), Some("/l"));
        assert_eq!(Setting::LosslessFolder.key("alac-save-folder: x\n").as_deref(), Some("alac-save-folder"));
    }

    #[test]
    fn conversion_and_token() {
        use std::os::unix::fs::PermissionsExt;
        let dir = env::temp_dir().join(format!("rs-rip-convert-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let paths = Paths { amdl_bin: dir.join("a"), wrapper_bin: dir.join("w"), app_dir: dir.clone() };
        let file = dir.join("config.yaml");
        let token = "0.".to_string() + &"x".repeat(150);
        let flat = "media-user-token: \"your-media-user-token\" # note\n\
            convert-after-download: false     # Enable\nconvert-format: \"flac\"  # flac | mp3\n\
            convert-keep-original: false # Keep\n";
        fs::write(&file, flat).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let before = (paths.conversion(), paths.has_media_user_token());
        paths.set_conversion(Convert::Mp3, true).unwrap();
        let mp3 = paths.conversion();
        paths.set_conversion(Convert::Aac, true).unwrap();
        let aac = (paths.conversion(), fs::read_to_string(&file).unwrap());
        paths.set_media_user_token(&token).unwrap();
        let flat_after = fs::read_to_string(&file).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;

        // A newer layout, where these settings sit in a section of their own.
        let grouped = "general:\n  storefront: us\nauth:\n  media-user-token: \"\"\npaths:\n  alac: x\n";
        fs::write(&file, grouped).unwrap();
        paths.set_media_user_token(&token).unwrap();
        let grouped_token = (paths.has_media_user_token(), fs::read_to_string(&file).unwrap());
        let unknown = paths.set_conversion(Convert::Flac, false);
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(before, ((Convert::Off, false), false));
        assert_eq!(mp3, (Convert::Mp3, true));
        assert_eq!(aac.0, (Convert::Off, true), "amdl doesn't convert to AAC");
        assert!(aac.1.contains("convert-after-download: false # Enable\n"), "{}", aac.1);
        assert!(aac.1.contains("convert-format: 'mp3'  # flac | mp3\n"), "{}", aac.1);
        assert!(flat_after.starts_with(&format!("media-user-token: '{token}' # note\n")), "{flat_after}");
        assert_eq!(mode, 0o600);
        assert!(grouped_token.0);
        assert!(grouped_token.1.contains(&format!("auth:\n  media-user-token: '{token}'\npaths:")), "{}", grouped_token.1);
        assert!(unknown.unwrap_err().contains("no convert-after-download setting"));
    }

    #[test]
    fn changing_music_folders() {
        use std::os::unix::fs::PermissionsExt;
        let dir = env::temp_dir().join(format!("rs-rip-config-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let paths = Paths { amdl_bin: dir.join("a"), wrapper_bin: dir.join("w"), app_dir: dir.clone() };
        let file = dir.join("config.yaml");
        fs::write(&file, "secret: token\nalac-save-folder: ALAC\natmos-save-folder: Atmos # note\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        let text = |name: &str| dir.join(name).to_str().unwrap().to_string();
        let unchanged = paths.set_save_dirs(&text("ALAC"), &text("Atmos"));
        let before = fs::read_to_string(&file).unwrap();
        let same = paths.set_save_dirs(&text("New"), &(text("New") + "/"));
        let relative = paths.set_save_dirs("Music", &text("Atmos"));
        let denied = paths.set_save_dirs("/proc/nope", &text("Atmos"));
        let changed = paths.set_save_dirs(&text("New 夜/One"), &text("Atmos"));
        let after = fs::read_to_string(&file).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        let (lossless, created) = (paths.save_dir(Format::Lossless), dir.join("New 夜/One").is_dir());
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(unchanged, Ok(()));
        assert!(before.contains("alac-save-folder: ALAC\n"));
        assert!(same.unwrap_err().contains("two different"));
        assert!(relative.unwrap_err().contains("full path"));
        assert!(denied.unwrap_err().contains("Cannot write"));
        assert_eq!(changed, Ok(()));
        assert!(after.starts_with("secret: token\n") && after.ends_with("atmos-save-folder: Atmos # note\n"));
        assert_eq!((mode, created), (0o600, true));
        assert_eq!(lossless, Some(dir.join("New 夜/One")));
    }
}
