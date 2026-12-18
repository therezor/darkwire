//! What a file is, from its name, by the rules Gh0st Files uses: so a
//! folder here shows the icons it shows there.

use gh0st_core::mime;

/// What a file is, as a list shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A folder.
    Folder,
    /// A zip, a tarball, a disk image.
    Archive,
    /// Text people read: notes, Markdown, a log.
    Text,
    /// Any other text: source, data, config.
    Code,
    /// A picture.
    Image,
    /// Sound.
    Audio,
    /// A film.
    Video,
    /// Anything else.
    Other,
}

impl Kind {
    /// The kind of an entry named `name`.
    pub fn of(name: &str, folder: bool) -> Self {
        if folder {
            return Self::Folder;
        }
        let lower = name.to_ascii_lowercase();
        if archive(&lower) {
            return Self::Archive;
        }
        match mime::of_name(name) {
            Some(m) => Self::of_mime(m),
            None => match lower.as_str() {
                "readme" | "license" | "copying" | "makefile" => Self::Text,
                _ => Self::Other,
            },
        }
    }

    fn of_mime(m: &str) -> Self {
        // Text people read, as against code and data.
        const PROSE: [&str; 15] = [
            "text/plain",
            "text/markdown",
            "text/x-log",
            "text/csv",
            "text/tab-separated-values",
            "text/org",
            "text/x-rst",
            "text/x-readme",
            "text/x-copying",
            "text/x-tex",
            "text/vtt",
            "text/x-ssa",
            "application/x-subrip",
            "application/rtf",
            "text/x-gettext-translation",
        ];
        match m.split('/').next() {
            Some("image") => Self::Image,
            Some("audio") => Self::Audio,
            Some("video") => Self::Video,
            _ if PROSE.contains(&m) => Self::Text,
            _ if mime::is_a(m, mime::TEXT) => Self::Code,
            _ => Self::Other,
        }
    }
}

/// The icon `kind` has in a list.
pub fn kind_icon(kind: Kind) -> &'static str {
    match kind {
        Kind::Folder => "folder",
        Kind::Archive => "file-archive",
        Kind::Text => "file-text",
        Kind::Code => "file-code",
        Kind::Image => "file-image",
        Kind::Audio => "file-music",
        Kind::Video => "file-video",
        Kind::Other => "file",
    }
}

fn archive(lower: &str) -> bool {
    const EXTS: [&str; 17] = [
        ".zip", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.bz2", ".tbz2", ".tar.zst",
        ".tar.lz4", ".7z", ".rar", ".iso", ".gz", ".xz", ".bz2", ".cpio",
    ];
    EXTS.iter()
        .any(|e| lower.ends_with(e) && lower.len() > e.len())
}
