//! Copies kept on the device: where each goes, and a copy kept over a
//! failed one.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use darkwire_cardputer::copies::{fresh, keep, place};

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
    keep(&copy, b"new", 5000).unwrap();
    assert_eq!(fs::read(&copy).unwrap(), b"new");
    assert!(!part.exists());
    assert!(fresh(&copy, 3, 5000));
    assert!(!fresh(&copy, 3, 5001));
    assert!(!fresh(&copy, 4, 5000));
}
