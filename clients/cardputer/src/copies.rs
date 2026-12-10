//! Copies of server files, kept on the device to open in another app.
//!
//! Each copy sits alone in a folder named for its server, workspace and
//! path. A copy that is plain text and small enough to send back is
//! writable, and a note beside it, `.base`, holds what it was when kept or
//! last sent, so an edit is never pruned or downloaded over. Any other copy
//! is read only in a read only folder, as Gh0st's Files keeps its copies of
//! remote files: the app that opens one offers Save as instead.
//!
//! Only [`Tracked`], held in memory by this run, sends a copy back. What
//! is read from disk can stop an overwrite but never start a write, since
//! other apps can write here.

use std::fs::{self, File, Permissions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::net::fetch::SEND_MAX;

/// The most copies kept. The oldest goes when a new one comes, unless it
/// holds an edit.
pub const KEPT: usize = 8;

/// The note beside a writable copy: no server file of this name is kept.
pub const BASE: &str = ".base";

/// A file's length and hash, to tell an edit from a save that changed
/// nothing.
pub type Digest = (usize, u64);

/// `bytes`'s [`Digest`].
pub fn digest(bytes: &[u8]) -> Digest {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    (bytes.len(), hasher.finish())
}

/// A writable copy this run kept, and what the server last had of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tracked {
    /// Where the copy is.
    pub copy: PathBuf,
    /// The server it came from, as the app names it.
    pub server: String,
    /// The workspace's id.
    pub workspace: String,
    /// Its path on the server.
    pub path: String,
    /// The server's time for what the server has.
    pub base_ms: u64,
    /// What the server has.
    pub digest: Digest,
    /// The copy's size and time when last read: while they hold, it is
    /// not read again.
    pub seen: Option<(u64, SystemTime)>,
    /// What a save on its way holds.
    pub sending: Option<Digest>,
}

/// What a tracked copy holds now.
#[derive(Debug, PartialEq, Eq)]
pub enum Edit {
    /// What the server has, or a read that found nothing new.
    Same(Option<(u64, SystemTime)>),
    /// Text the server does not have, its digest, and the size and time
    /// it was read at.
    Text(String, Digest, (u64, SystemTime)),
    /// Bytes that are not UTF-8.
    Binary,
    /// Too long to send, so not read.
    TooBig,
    /// Changing as it was read: an app is still writing it.
    Busy,
    /// No longer there.
    Gone,
}

/// Reads what `t`'s copy holds, if it may have changed.
pub fn edit_of(t: &Tracked) -> Edit {
    let Some(before) = stat(&t.copy) else {
        return Edit::Gone;
    };
    if t.seen == Some(before) {
        return Edit::Same(None);
    }
    if before.0 > SEND_MAX as u64 {
        return Edit::TooBig;
    }
    let Ok(bytes) = fs::read(&t.copy) else {
        return Edit::Gone;
    };
    if stat(&t.copy) != Some(before) {
        return Edit::Busy;
    }
    let now = digest(&bytes);
    if now == t.digest {
        return Edit::Same(Some(before));
    }
    match String::from_utf8(bytes) {
        Ok(text) => Edit::Text(text, now, before),
        Err(_) => Edit::Binary,
    }
}

fn stat(path: &Path) -> Option<(u64, SystemTime)> {
    let m = fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// The note beside a writable copy.
#[derive(Serialize, Deserialize)]
struct Base {
    name: String,
    len: usize,
    hash: u64,
}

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

/// Whether the copy in `folder` holds no edit: it is read only, gone, or
/// what its note says it was. A note that cannot be read counts as an edit.
pub fn clean(folder: &Path) -> bool {
    let Ok(note) = fs::read(folder.join(BASE)) else {
        return true;
    };
    let Ok(base) = serde_json::from_slice::<Base>(&note) else {
        return false;
    };
    let copy = folder.join(&base.name);
    match fs::metadata(&copy) {
        Ok(m) if m.len() != base.len as u64 => false,
        Ok(_) => fs::read(&copy).is_ok_and(|bytes| digest(&bytes) == (base.len, base.hash)),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Notes that the copy at `copy` is `digest`, as the server has it now.
pub fn note(copy: &Path, digest: Digest) -> io::Result<()> {
    let folder = copy.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = copy
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let base = Base {
        name: name.to_owned(),
        len: digest.0,
        hash: digest.1,
    };
    fs::write(folder.join(BASE), serde_json::to_vec(&base)?)
}

/// Keeps `bytes` at `path`, with the server's time. A copy already there is
/// replaced whole or not at all. A writable copy gets its note; any other
/// is read only in a read only folder.
pub fn keep(path: &Path, bytes: &[u8], modified_ms: u64, writable: bool) -> io::Result<()> {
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
    let base = folder.join(BASE);
    if writable {
        fs::rename(&part, path)?;
        return note(path, digest(bytes));
    }
    if base.exists() {
        fs::remove_file(base)?;
    }
    fs::set_permissions(&part, Permissions::from_mode(0o444))?;
    fs::rename(&part, path)?;
    fs::set_permissions(folder, Permissions::from_mode(0o555))
}

/// Moves the copy at `copy` into `aside`, under a name not taken there, and
/// drops its folder. Returns where it went.
pub fn set_aside(copy: &Path, aside: &Path) -> io::Result<PathBuf> {
    let name = Path::new(copy.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    fs::create_dir_all(aside)?;
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let dot = name
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut to = aside.join(name);
    let mut n = 2;
    while fs::symlink_metadata(&to).is_ok() {
        to = aside.join(format!("{stem} ({n}){dot}"));
        n += 1;
    }
    fs::rename(copy, &to)?;
    if let Some(folder) = copy.parent() {
        let _ = fs::set_permissions(folder, Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(folder);
    }
    Ok(to)
}

/// Whether the copy in `folder` is a writable one.
pub fn writable(folder: &Path) -> bool {
    folder.join(BASE).exists()
}

/// Where a copy goes when it cannot be sent: beside the copies, where no
/// prune reaches.
pub fn aside_of(copy: &Path) -> Option<PathBuf> {
    Some(copy.parent()?.parent()?.parent()?.join("kept"))
}

/// `path` as a person reads it, the home folder as `~`.
pub fn shown(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// Removes all but the `keep` newest copies under `root`. A copy holding
/// an edit stays.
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
        if !clean(&folder) {
            continue;
        }
        let _ = fs::set_permissions(&folder, Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&folder);
    }
}

fn at(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}
