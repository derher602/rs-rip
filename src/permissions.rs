//! amdl saves songs and covers through temporary files, which are only readable by their owner.
//! Music servers such as Navidrome run as another user, so these make them readable again.

use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use nix::unistd::geteuid;

/// What a new file would get with the user's umask. Only the bits for group and others count.
fn wanted(is_dir: bool) -> u32 {
    let readable = if is_dir { 0o055 } else { 0o044 };
    readable & !umask()
}

/// Read from /proc, as setting it is the only other way to learn it.
fn umask() -> u32 {
    static UMASK: OnceLock<u32> = OnceLock::new();
    *UMASK.get_or_init(|| {
        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let value = status.lines().find_map(|line| line.strip_prefix("Umask:"));
        value.and_then(|v| u32::from_str_radix(v.trim(), 8).ok()).unwrap_or(0o022)
    })
}

/// Whether others are kept from reading something of ours that they should be able to read.
pub fn needs_fixing(meta: &Metadata) -> bool {
    let mode = meta.mode() & 0o777;
    meta.uid() == geteuid().as_raw() && mode & wanted(meta.is_dir()) != wanted(meta.is_dir())
}

/// Let others read it, and look into it if it's a folder, as far as the umask allows. Nothing
/// is taken away. Returns whether anything changed.
pub fn make_readable(path: &Path, meta: &Metadata) -> io::Result<bool> {
    if !needs_fixing(meta) {
        return Ok(false);
    }
    let mode = (meta.mode() & 0o7777) | wanted(meta.is_dir());
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(true)
}

/// Fix everything in `folder` that changed since `since`, including folders. Returns what was
/// changed.
pub fn fix_since(folder: &Path, since: SystemTime) -> Vec<PathBuf> {
    let mut fixed = Vec::new();
    fix_folder(folder, since, &mut fixed);
    fixed
}

fn fix_folder(folder: &Path, since: SystemTime, fixed: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        // Not following links, which may lead anywhere.
        let Ok(meta) = entry.metadata() else { continue };
        let path = entry.path();
        let is_new = meta.modified().is_ok_and(|modified| modified >= since);
        if is_new && make_readable(&path, &meta).unwrap_or(false) {
            fixed.push(path.clone());
        }
        if meta.is_dir() {
            fix_folder(&path, since, fixed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn new_files_become_readable() {
        let dir = std::env::temp_dir().join(format!("rs-rip-modes-{}", std::process::id()));
        let album = dir.join("Artist/Album");
        fs::create_dir_all(&album).unwrap();
        let old = dir.join("old.m4a");
        fs::write(&old, b"x").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o600)).unwrap();
        let since = SystemTime::now() - Duration::from_millis(10);
        std::thread::sleep(Duration::from_millis(20));
        // The old file is older than the job.
        let past = fs::FileTimes::new().set_modified(since - Duration::from_secs(60));
        fs::File::options().write(true).open(&old).unwrap().set_times(past).unwrap();
        let song = album.join("01. Song.m4a");
        fs::write(&song, b"x").unwrap();
        fs::set_permissions(&song, fs::Permissions::from_mode(0o600)).unwrap();
        let cover = album.join("cover.jpg");
        fs::write(&cover, b"x").unwrap();
        fs::set_permissions(&cover, fs::Permissions::from_mode(0o640)).unwrap();
        fs::set_permissions(&album, fs::Permissions::from_mode(0o700)).unwrap();

        let fixed = fix_since(&dir, since);
        let (file, folder) = (0o600 | wanted(false), 0o700 | wanted(true));
        assert_eq!(mode(&song), file);
        assert_eq!(mode(&cover), 0o640 | wanted(false), "nothing taken away");
        assert_eq!(mode(&album), folder);
        assert_eq!(mode(&old), 0o600, "only what the job wrote");
        assert_eq!(fixed.len(), 3);
        assert!(fix_since(&dir, since).is_empty(), "already done");

        let meta = fs::metadata(&old).unwrap();
        assert!(make_readable(&old, &meta).unwrap());
        assert_eq!(mode(&old), file);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn follows_the_umask() {
        if umask() == 0o002 {
            assert_eq!((wanted(false), wanted(true)), (0o044, 0o055));
        }
        assert_eq!(wanted(true) & umask(), 0);
    }
}
