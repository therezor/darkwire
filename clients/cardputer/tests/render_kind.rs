//! What a file is by its name, as Gh0st Files tells it.

use darkwire_cardputer::render::kind::{Kind, kind_icon};

#[test]
fn each_file_shows_the_icon_gh0st_files_gives_it() {
    let shown: Vec<(&str, &str)> = [
        ("docs.zip", true),
        ("backup.tar.gz", false),
        ("Photos.ZIP", false),
        (".zip", false),
        ("notes.md", false),
        ("README", false),
        ("main.rs", false),
        ("cat.png", false),
        ("song.mp3", false),
        ("clip.mp4", false),
        ("blob.bin", false),
        ("noext", false),
    ]
    .into_iter()
    .map(|(name, folder)| (name, kind_icon(Kind::of(name, folder))))
    .collect();
    assert_eq!(
        shown,
        [
            ("docs.zip", "folder"),
            ("backup.tar.gz", "file-archive"),
            ("Photos.ZIP", "file-archive"),
            (".zip", "file"),
            ("notes.md", "file-text"),
            ("README", "file-text"),
            ("main.rs", "file-code"),
            ("cat.png", "file-image"),
            ("song.mp3", "file-music"),
            ("clip.mp4", "file-video"),
            ("blob.bin", "file"),
            ("noext", "file"),
        ]
    );
}
