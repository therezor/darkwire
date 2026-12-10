//! Copies of server files, kept on the device to open in another app.
//!
//! Each copy sits alone in a folder named for its server, workspace and
//! path, and both are read only, as Gh0st's Files keeps its copies of remote
//! files: the app that opens one cannot save over it, nor rename a new file
//! over it, and offers Save as instead. Nothing goes back to the server.

use std::fs::{self, File, Permissions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The most copies kept. The oldest goes when a new one comes.
pub const KEPT: usize = 8;

/// Where the copy of `path` from `workspace` on `server` lives under `root`,
/// named `name`.
pub fn place(root: &Path, server: &str, workspace: &str, path: &str, name: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    (server, workspace, path).hash(&mut hasher);
    root.join(format!("{:016x}", hasher.finish())).join(name)
}

/// Whether the copy at `path` is the file the server lists: the same size
/// and time.
pub fn fresh(path: &Path, size: u64, modified_ms: u64) -> bool {
    fs::metadata(path).is_ok_and(|m| m.len() == size && m.modified().ok() == Some(at(modified_ms)))
}

/// Keeps `bytes` at `path`, with the server's time, read only in a read only
/// folder. A copy already there is replaced whole or not at all.
pub fn keep(path: &Path, bytes: &[u8], modified_ms: u64) -> io::Result<()> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if folder.exists() {
        fs::set_permissions(folder, Permissions::from_mode(0o755))?;
    }
    fs::create_dir_all(folder)?;
    let part = folder.join(".part");
    if part.exists() {
        fs::remove_file(&part)?;
    }
    let mut file = File::create(&part)?;
    file.write_all(bytes)?;
    file.set_modified(at(modified_ms))?;
    drop(file);
    fs::set_permissions(&part, Permissions::from_mode(0o444))?;
    fs::rename(&part, path)?;
    fs::set_permissions(folder, Permissions::from_mode(0o555))
}

/// Removes all but the `keep` newest copies under `root`.
pub fn prune(root: &Path, keep: usize) {
    let Ok(read) = fs::read_dir(root) else {
        return;
    };
    let mut folders: Vec<(SystemTime, PathBuf)> = read
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    folders.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, folder) in folders.into_iter().skip(keep) {
        let _ = fs::set_permissions(&folder, Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&folder);
    }
}

fn at(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}
