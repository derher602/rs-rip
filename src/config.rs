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
        self.config_value("storefront")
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
            let key = save_dir_key(format).expect("these formats have folders");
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

    fn config_value(&self, key: &str) -> Option<String> {
        let config = fs::read_to_string(self.app_dir.join("config.yaml")).ok()?;
        find_value(&config, key)
    }
}

fn save_dir_key(format: Format) -> Option<&'static str> {
    match format {
        Format::Lossless => Some("alac-save-folder"),
        Format::Atmos => Some("atmos-save-folder"),
        Format::Video => None,
    }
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

/// Change a top-level value, keeping its comment and everything around it.
fn replace_value(config: &str, key: &str, value: &str) -> String {
    let quoted = format!("'{}'", value.replace('\'', "''"));
    let mut found = false;
    let mut out = String::with_capacity(config.len() + quoted.len());
    for line in config.split_inclusive('\n') {
        let old = line.strip_prefix(key).and_then(|rest| rest.strip_prefix(':'));
        let Some(old) = old.filter(|_| !found) else {
            out.push_str(line);
            continue;
        };
        found = true;
        let comment = &old[old.len() - after_value(old).len()..];
        out.push_str(&format!("{key}: {quoted}{}", comment.trim_end_matches(['\r', '\n'])));
        out.push_str(if line.ends_with("\r\n") { "\r\n" } else { "\n" });
    }
    if !found {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("{key}: {quoted}\n"));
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

/// A top-level `key: value` from config.yaml, without quotes or a trailing comment.
fn find_value(config: &str, key: &str) -> Option<String> {
    let value = config
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?
        .trim();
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
