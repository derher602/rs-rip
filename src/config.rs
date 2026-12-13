//! Where things are, and the few config.yaml values we need ourselves.

use std::env;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use crate::download::Format;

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

        let error = |e: io::Error| format!("Cannot change config.yaml: {e}");
        // Follow a link, so that it isn't replaced by a file.
        let path = self.app_dir.join("config.yaml").canonicalize().map_err(error)?;
        let mut config = fs::read_to_string(&path).map_err(error)?;
        for (format, folder) in changes {
            let key = save_dir_key(format).expect("these formats have folders").key(&config);
            let folder = folder.to_str().ok_or("That folder name is not valid text")?;
            config = replace_value(&config, key, folder);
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
        find_value(&config, setting.key(&config))
    }
}

/// The amdl settings this app uses. Newer amdl versions group settings in sections, as in
/// "paths:" then "  alac: ...", where older ones have "alac-save-folder: ..." at the top.
#[derive(Clone, Copy)]
enum Setting {
    Storefront,
    LosslessFolder,
    AtmosFolder,
}

impl Setting {
    /// Its name in this config: "section.name" for the newer layout.
    fn key(self, config: &str) -> &'static str {
        let is_grouped = config.lines().any(|line| matches!(line.trim_end(), "general:" | "paths:" | "media:"));
        match (self, is_grouped) {
            (Setting::Storefront, true) => "general.storefront",
            (Setting::Storefront, false) => "storefront",
            (Setting::LosslessFolder, true) => "paths.alac",
            (Setting::LosslessFolder, false) => "alac-save-folder",
            (Setting::AtmosFolder, true) => "paths.atmos",
            (Setting::AtmosFolder, false) => "atmos-save-folder",
        }
    }
}

fn save_dir_key(format: Format) -> Option<Setting> {
    match format {
        Format::Lossless => Some(Setting::LosslessFolder),
        Format::Atmos => Some(Setting::AtmosFolder),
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
fn replace_value(config: &str, key: &str, value: &str) -> String {
    let quoted = format!("'{}'", value.replace('\'', "''"));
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
            new = replace_value(&new, key, "/it's # new");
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
        assert_eq!(Setting::Storefront.key(config), "general.storefront");
        assert_eq!(find_value(config, "general.storefront").as_deref(), Some("jp"));
        assert_eq!(find_value(config, "paths.alac").as_deref(), Some("AM-Lossless"));
        assert_eq!(find_value(config, "paths.atmos").as_deref(), Some("AM-Atmos"));
        assert_eq!(find_value(config, "media.alac"), None, "only the section's own settings");
        assert_eq!(find_value(config, "alac"), None, "not a top-level one");

        let new = replace_value(config, "paths.alac", "/music/it's");
        assert!(new.contains("\n  alac: '/music/it''s'  # ALAC\n  atmos: 'AM-Atmos'\n"), "{new}");
        assert_eq!(new.lines().count(), config.lines().count());
        let added = replace_value("general:\n  proxy: \"\"\npaths:\n  aac: x\n  mv:\n    max: 1\n", "paths.atmos", "/a");
        assert_eq!(added, "general:\n  proxy: \"\"\npaths:\n  atmos: '/a'\n  aac: x\n  mv:\n    max: 1\n");
        assert_eq!(find_value(&added, "paths.atmos").as_deref(), Some("/a"));
        let section = replace_value("general:\n  proxy: \"\"\n", "paths.alac", "/l");
        assert_eq!(find_value(&section, "paths.alac").as_deref(), Some("/l"));
        assert_eq!(Setting::LosslessFolder.key("alac-save-folder: x\n"), "alac-save-folder");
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
