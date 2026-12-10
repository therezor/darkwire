//! Copies kept on the device: where each goes, and a copy kept over a
//! failed one.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use darkwire_cardputer::copies::{
    Edit, Tracked, clean, digest, edit_of, fresh, keep, note, place, shown,
};
use darkwire_cardputer::net::fetch::SEND_MAX;

/// A folder under the system's temp folder, removed when dropped, a
/// failed test's included.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dw-copies-{}-{name}", std::process::id()));
        clear(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        clear(&self.0);
    }
}

fn clear(dir: &Path) {
    let _ = fs::set_permissions(dir, Permissions::from_mode(0o755));
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let _ = fs::set_permissions(e.path(), Permissions::from_mode(0o755));
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn each_server_workspace_and_path_has_a_folder_of_its_own() {
    let root = Path::new("/r");
    let one = place(root, "http://a", "w", "x/f.txt", "f.txt");
    assert_eq!(one, place(root, "http://a", "w", "x/f.txt", "f.txt"));
    assert_eq!(one.file_name().unwrap(), "f.txt");
    assert_eq!(one.parent().unwrap().parent().unwrap(), root);
    for other in [
        place(root, "http://b", "w", "x/f.txt", "f.txt"),
        place(root, "http://a", "v", "x/f.txt", "f.txt"),
        place(root, "http://a", "w", "y/f.txt", "f.txt"),
    ] {
        assert_ne!(one.parent(), other.parent());
    }
}

#[test]
fn a_part_left_by_a_failed_copy_is_replaced() {
    let scratch = Scratch::new("part");
    let root = &scratch.0;
    let copy = root.join("h").join("f.txt");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    let part = copy.parent().unwrap().join(".part");
    fs::write(&part, b"old").unwrap();
    fs::set_permissions(&part, Permissions::from_mode(0o444)).unwrap();
    keep(&copy, b"new", 5000, false).unwrap();
    assert_eq!(fs::read(&copy).unwrap(), b"new");
    assert!(!part.exists());
    assert!(fresh(&copy, 3, 5000));
    assert!(!fresh(&copy, 3, 5001));
    assert!(!fresh(&copy, 4, 5000));
}

fn tracked(copy: &Path, digest: (usize, u64)) -> Tracked {
    Tracked {
        copy: copy.to_path_buf(),
        server: "s".to_owned(),
        workspace: "w".to_owned(),
        path: "f".to_owned(),
        base_ms: 1,
        digest,
        seen: None,
        sending: None,
    }
}

#[test]
fn a_copy_too_long_to_send_is_not_read() {
    let scratch = Scratch::new("too-long");
    let copy = scratch.0.join("f");
    fs::write(&copy, vec![b'x'; SEND_MAX + 1]).unwrap();
    assert_eq!(edit_of(&tracked(&copy, digest(b"base"))), Edit::TooBig);
    fs::write(&copy, vec![b'x'; SEND_MAX]).unwrap();
    assert!(matches!(
        edit_of(&tracked(&copy, digest(b"base"))),
        Edit::Text(..)
    ));
}

#[test]
fn a_copy_is_read_again_only_once_its_size_or_time_moves() {
    let scratch = Scratch::new("seen");
    let copy = scratch.0.join("f");
    fs::write(&copy, b"edit").unwrap();
    let mut t = tracked(&copy, digest(b"base"));
    let Edit::Text(text, _, seen) = edit_of(&t) else {
        panic!("an edit")
    };
    assert_eq!(text, "edit");
    t.seen = Some(seen);
    assert_eq!(edit_of(&t), Edit::Same(None), "not read");
    t.digest = digest(b"edit");
    t.seen = None;
    assert!(
        matches!(edit_of(&t), Edit::Same(Some(_))),
        "read, unchanged"
    );
}

#[test]
fn a_copy_still_being_written_is_left_for_the_next_look() {
    let scratch = Scratch::new("busy");
    let copy = scratch.0.join("f");
    fs::write(&copy, b"").unwrap();
    let t = tracked(&copy, digest(b"base"));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (copy, stop) = (copy.clone(), stop.clone());
        std::thread::spawn(move || {
            let file = fs::OpenOptions::new().write(true).open(copy).unwrap();
            // In place, so the copy stays small however long it runs.
            let mut i = 0u8;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::os::unix::fs::FileExt::write_all_at(&file, &[b'a' + i % 26; 64], 0).unwrap();
                i = i.wrapping_add(1);
            }
        })
    };
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while edit_of(&t) != Edit::Busy {
        assert!(std::time::Instant::now() < until, "never seen mid-write");
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
}

#[test]
fn a_note_that_cannot_be_read_or_a_copy_that_cannot_be_read_counts_as_an_edit() {
    let scratch = Scratch::new("unreadable");
    let folder = scratch.0.join("h");
    keep(&folder.join("f"), b"x", 1, true).unwrap();
    assert!(clean(&folder));
    fs::set_permissions(folder.join("f"), Permissions::from_mode(0o000)).unwrap();
    assert!(!clean(&folder), "a copy that cannot be read");
    fs::set_permissions(folder.join("f"), Permissions::from_mode(0o644)).unwrap();
    note(&folder.join("f"), digest(b"x")).unwrap();
    assert!(clean(&folder));
    fs::write(folder.join(".base"), b"not json").unwrap();
    assert!(!clean(&folder), "a note that cannot be read");
}

#[test]
fn a_path_under_home_reads_from_the_tilde() {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
    assert_eq!(shown(&home.join("a/b.txt")), "~/a/b.txt");
    assert_eq!(shown(Path::new("/elsewhere/b.txt")), "/elsewhere/b.txt");
}
