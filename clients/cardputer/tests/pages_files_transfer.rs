//! Files that cross to and from the device: an upload from the chooser, and a
//! server file opened in its app from a copy kept here.

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use darkwire_cardputer::app::{CopyDir, Shared};
use darkwire_cardputer::net::fetch::SEND_MAX;
use darkwire_i18n::format_bytes;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use crate::pages_files::{answered_times, count, dialog_title, files_at, hold_yes};
use crate::pages_notifications::{answered, toasted};

const ROOT: &str = "GET /api/files?path=.&workspace=default";
const DOCS: &str = "GET /api/files?path=docs&workspace=default";
const LINK: &str = "POST /api/files/signed-url";
const MEDIA: &str = "GET /api/media/big";
const BYTES: &str = "application/octet-stream";

/// The time `big.bin` is first listed with.
const FIRST: u64 = 1_700_000_000_000;

fn entry(name: &str, directory: bool, size: u64, time: u64) -> Value {
    json!({
        "path": name, "name": name, "isDirectory": directory,
        "sizeBytes": size, "modifiedAtMs": time,
    })
}

fn listing(entries: &[Value]) -> Reply {
    Reply::Http(200, json!({"path": ".", "entries": entries}).to_string())
}

/// What `big.bin` holds at its listed size and time: the time's low byte
/// first, so a copy says which version it is.
fn big(size: u64, time: u64) -> Vec<u8> {
    (0..size)
        .map(|i| if i == 0 { time as u8 } else { (i % 251) as u8 })
        .collect()
}

/// What the media route answers.
#[derive(Clone, Copy, Default, PartialEq)]
enum Media {
    #[default]
    Whole,
    /// Fewer bytes than the head promised.
    Short,
    /// The link is refused.
    Refused,
}

/// What the signed-url route hands back.
#[derive(Clone, Copy, Default, PartialEq)]
enum Link {
    #[default]
    Media,
    /// Another host's address.
    Elsewhere,
    /// A space, which cannot go on a request line.
    Spaced,
}

#[derive(Clone, Default)]
struct Plan {
    media: Media,
    link: Link,
    /// The root holds 600 files.
    many: bool,
    /// A link takes this long.
    link_ms: u64,
    /// Reading `docs` takes this long.
    docs_ms: u64,
    /// `big.bin`'s size and time, changed under the page.
    big: Arc<Mutex<(u64, u64)>>,
}

impl Plan {
    fn new() -> Self {
        Self {
            big: Arc::new(Mutex::new((70_000, FIRST))),
            ..Self::default()
        }
    }
}

fn server(plan: Plan) -> Fake {
    Fake::start(move |method, path| {
        let line = format!("{method} {path}");
        let (size, time) = *plan.big.lock().unwrap();
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => {
                let chat = json!({
                    "key": "s1", "title": "First", "messageCount": 2,
                    "createdAtMs": 1, "updatedAtMs": 2,
                });
                Reply::Http(200, json!({"sessions": [chat], "total": 1}).to_string())
            }
            _ if line == ROOT && plan.many => listing(
                &(0..600)
                    .map(|i| entry(&format!("f{i:03}.txt"), false, 1, 1))
                    .collect::<Vec<_>>(),
            ),
            _ if line == DOCS => {
                std::thread::sleep(Duration::from_millis(plan.docs_ms));
                Reply::Http(
                    200,
                    json!({"path": "docs/", "entries": [{
                        "path": "docs/readme.txt", "name": "readme.txt", "isDirectory": false,
                        "sizeBytes": 9, "modifiedAtMs": 1,
                    }]})
                    .to_string(),
                )
            }
            _ if line == ROOT => listing(&[
                entry("docs", true, 0, 1),
                entry("big.bin", false, size, time),
                entry("huge.iso", false, 3 * 1024 * 1024, 1),
                entry("notes.md", false, 1536, 1),
                json!({
                    "path": "odd/..", "name": "..", "isDirectory": false,
                    "sizeBytes": 1, "modifiedAtMs": 1,
                }),
            ]),
            ("POST", "/api/files/signed-url") => {
                std::thread::sleep(Duration::from_millis(plan.link_ms));
                let url = match plan.link {
                    Link::Media => "/api/media/big",
                    Link::Elsewhere => "http://elsewhere/api/media/big",
                    Link::Spaced => "/api/media/b g",
                };
                Reply::Http(200, json!({"url": url, "expiresAtMs": 9}).to_string())
            }
            ("GET", "/api/media/big") => match plan.media {
                Media::Whole => Reply::Bytes(200, big(size, time)),
                Media::Short => Reply::Short(big(1000, time), 70_000),
                Media::Refused => Reply::Http(
                    401,
                    json!({"error": {"code": "unauthorized", "message": "Invalid or expired signed URL"}})
                        .to_string(),
                ),
            },
            ("POST", p) if p.starts_with("/api/files/upload?") => Reply::Http(
                201,
                json!({"path": "x", "sizeBytes": 1, "mimeType": BYTES}).to_string(),
            ),
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

/// A folder of its own under the system's temp folder, removed when done,
/// read only parts and all.
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dw-cardputer-{}-{name}", std::process::id()));
        writable(&dir);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// A file here holding `bytes`.
    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn writable(dir: &Path) {
    let _ = fs::set_permissions(dir, Permissions::from_mode(0o755));
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            writable(&e.path());
        }
    }
}

/// Files over the list, its copies kept under `scratch`.
pub(crate) fn files(fake: &Fake, scratch: &Scratch) -> (Driver, Shared) {
    let (d, app) = files_at(fake, 170);
    app.borrow_mut().copies = CopyDir::At(scratch.0.join("open"));
    (d, app)
}

fn upload_of(name: &str) -> String {
    format!("POST /api/files/upload?path={name}&workspace=default")
}

/// Uploads `file` through the chooser.
fn choose(d: &mut Driver, file: &Path) {
    d.keys("u");
    assert_eq!(d.picks().len(), 1, "the chooser came up");
    d.answer_pick(Some(vec![file.to_path_buf()]));
}

pub(crate) fn note(app: &Shared, key: &str, name: &str) -> String {
    app.borrow()
        .tr_with(key, darkwire_i18n::args!["name" => name])
}

/// What `key` says of `name` before its reason.
fn before_reason(app: &Shared, key: &str, name: &str) -> String {
    let text = app
        .borrow()
        .tr_with(key, darkwire_i18n::args!["name" => name, "reason" => "|"]);
    text.split('|').next().unwrap().to_owned()
}

/// Past when a busy card would show: none is left once the work is done.
fn no_card_left(d: &mut Driver) {
    d.wait(400);
    assert_eq!(d.busy(), None);
}

/// Pumps until a toast starts `head`.
fn toasted_starting(d: &mut Driver, head: &str) {
    let until = Instant::now() + Duration::from_secs(10);
    while !d.toast().is_some_and(|t| t.starts_with(head)) {
        assert!(Instant::now() < until, "{:?}, not {head:?}", d.toast());
        d.pump(10);
    }
}

pub(crate) fn opened(d: &Driver) -> Vec<PathBuf> {
    d.opened_requests()
        .iter()
        .map(|(app, path)| {
            assert_eq!(*app, None, "the app its type opens with");
            path.clone()
        })
        .collect()
}

pub(crate) fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

pub(crate) fn at(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

#[test]
fn a_picked_file_goes_up_byte_for_byte_into_the_folder_shown() {
    let fake = server(Plan::new());
    let scratch = Scratch::new("upload");
    let (mut d, app) = files(&fake, &scratch);
    let bytes = [0, 255, 13, 10, 0xC3, 0x28, b'x'];
    choose(&mut d, &scratch.file("up&1.bin", &bytes));
    let line = upload_of("up%261.bin");
    answered(&fake, &mut d, &line);
    let asked: Vec<String> = fake
        .requests()
        .into_iter()
        .filter(|r| r.contains("/api/files"))
        .collect();
    assert_eq!(
        asked[..3],
        [ROOT, ROOT, line.as_str()],
        "the name was checked first"
    );
    assert_eq!(fake.raw(&line).unwrap(), bytes);
    let head = fake.head(&line).unwrap();
    assert!(
        head.contains(&format!("Content-Type: {BYTES}\r\n")),
        "{head}"
    );
    assert!(head.contains("Authorization: Bearer token\r\n"), "{head}");
    toasted(&mut d, &note(&app, "files.sent", "up&1.bin"));
    answered_times(&fake, &mut d, ROOT, 3);
    no_card_left(&mut d);
}

#[test]
fn a_name_already_there_asks_first_even_past_the_rows_kept() {
    let fake = server(Plan {
        many: true,
        ..Plan::new()
    });
    let scratch = Scratch::new("replace");
    let (mut d, app) = files(&fake, &scratch);
    let file = scratch.file("f550.txt", b"new");
    let title = note(&app, "files.replaceTitle", "f550.txt");
    choose(&mut d, &file);
    answered_times(&fake, &mut d, ROOT, 2);
    assert_eq!(dialog_title(&d), Some(title.clone()));
    d.keys("esc");
    d.pump(50);
    choose(&mut d, &file);
    answered_times(&fake, &mut d, ROOT, 3);
    assert_eq!(dialog_title(&d), Some(title));
    hold_yes(&mut d);
    let line = upload_of("f550.txt");
    answered(&fake, &mut d, &line);
    assert_eq!(count(&fake, &line), 1, "Esc sent nothing");
    assert_eq!(fake.raw(&line).unwrap(), b"new");
}

#[test]
fn a_file_goes_to_the_folder_it_was_chosen_in_after_going_up() {
    let fake = server(Plan {
        docs_ms: 400,
        ..Plan::new()
    });
    let scratch = Scratch::new("went-up");
    let (mut d, app) = files(&fake, &scratch);
    d.keys("enter");
    answered(&fake, &mut d, DOCS);
    choose(&mut d, &scratch.file("readme.txt", b"mine"));
    d.pump(20);
    d.keys("esc");
    answered_times(&fake, &mut d, DOCS, 2);
    assert_eq!(
        dialog_title(&d),
        Some(note(&app, "files.replaceTitle", "readme.txt"))
    );
    hold_yes(&mut d);
    let line = upload_of("docs%2Freadme.txt");
    answered(&fake, &mut d, &line);
    assert_eq!(fake.raw(&line).unwrap(), b"mine");
    answered_times(&fake, &mut d, ROOT, 3);
    assert_eq!(count(&fake, DOCS), 2, "the root stayed shown");
    d.keys("esc");
    d.pump(50);
    assert_eq!(d.depth(), 1, "Files closed from the root");
}

#[test]
fn a_folder_of_that_name_is_left_be() {
    let fake = server(Plan::new());
    let scratch = Scratch::new("folder");
    let (mut d, app) = files(&fake, &scratch);
    choose(&mut d, &scratch.file("docs", b"x"));
    toasted(&mut d, &note(&app, "files.folderThere", "docs"));
    assert_eq!(dialog_title(&d), None);
    assert!(fake.requests().iter().all(|r| !r.contains("upload")));
}

#[test]
fn a_file_is_refused_before_it_is_read_when_empty_unnamed_or_gone() {
    let fake = server(Plan::new());
    let scratch = Scratch::new("refused");
    let (mut d, app) = files(&fake, &scratch);
    choose(&mut d, &scratch.file("empty.bin", b""));
    toasted(&mut d, &note(&app, "files.emptyFile", "empty.bin"));
    let latin = scratch.0.join(OsStr::from_bytes(b"caf\xe9.txt"));
    choose(&mut d, &latin);
    toasted(&mut d, &app.borrow().tr("files.unsendable"));
    choose(&mut d, &scratch.0.join("gone.txt"));
    toasted_starting(
        &mut d,
        &before_reason(&app, "files.readLocalFailed", "gone.txt"),
    );
    d.keys("u");
    d.answer_pick(None);
    d.pump(100);
    assert_eq!(count(&fake, ROOT), 1, "nothing was read again");
}

#[test]
fn a_file_goes_up_to_what_one_request_can_carry() {
    let fake = server(Plan::new());
    let scratch = Scratch::new("limit");
    let (mut d, app) = files(&fake, &scratch);
    let path = "/api/files/upload?path=max.bin&workspace=default";
    let mut size = SEND_MAX;
    for _ in 0..3 {
        size = SEND_MAX - app.borrow().head_len("POST", path, size, BYTES);
    }
    let over = scratch.file("max.bin", &vec![7; size + 1]);
    choose(&mut d, &over);
    let why = app.borrow().tr_with(
        "files.tooBigToSend",
        darkwire_i18n::args!["size" => format_bytes(size as u64 + 1).as_str()],
    );
    toasted(&mut d, &why);
    assert_eq!(count(&fake, ROOT), 1, "refused before anything was asked");
    choose(&mut d, &scratch.file("max.bin", &vec![7; size]));
    let line = upload_of("max.bin");
    answered(&fake, &mut d, &line);
    assert_eq!(fake.raw(&line).unwrap().len(), size);
}

#[test]
fn a_file_changed_while_replace_is_asked_is_checked_again() {
    let fake = server(Plan::new());
    let scratch = Scratch::new("changed");
    let (mut d, app) = files(&fake, &scratch);
    let file = scratch.file("notes.md", b"short");
    choose(&mut d, &file);
    answered_times(&fake, &mut d, ROOT, 2);
    fs::write(&file, vec![b'x'; SEND_MAX]).unwrap();
    hold_yes(&mut d);
    toasted(&mut d, &app.borrow().tr("error.tooLarge"));
    answered_times(&fake, &mut d, ROOT, 3);
    no_card_left(&mut d);
    fs::write(&file, b"short").unwrap();
    choose(&mut d, &file);
    answered_times(&fake, &mut d, ROOT, 4);
    fs::write(&file, b"").unwrap();
    hold_yes(&mut d);
    toasted(&mut d, &note(&app, "files.emptyFile", "notes.md"));
    assert_eq!(count(&fake, &upload_of("notes.md")), 0);
}

#[test]
fn a_large_file_opens_in_its_app_from_a_read_only_copy() {
    let plan = Plan::new();
    let fake = server(plan.clone());
    let scratch = Scratch::new("open");
    let (mut d, _app) = files(&fake, &scratch);
    d.keys("down\nenter");
    answered(&fake, &mut d, MEDIA);
    assert_eq!(
        fake.body(LINK).unwrap(),
        json!({"path": "big.bin", "workspaceId": "default"})
    );
    let head = fake.head(MEDIA).unwrap().to_ascii_lowercase();
    assert!(!head.contains("authorization"), "the link alone: {head}");
    let copies = opened(&d);
    assert_eq!(copies.len(), 1);
    let copy = &copies[0];
    assert!(copy.starts_with(scratch.0.join("open")), "{copy:?}");
    assert_eq!(copy.file_name().unwrap(), "big.bin");
    assert_eq!(fs::read(copy).unwrap(), big(70_000, FIRST));
    assert_eq!(fs::metadata(copy).unwrap().modified().unwrap(), at(FIRST));
    assert_eq!(mode(copy), 0o444);
    assert_eq!(mode(copy.parent().unwrap()), 0o555);
    no_card_left(&mut d);
}

#[test]
fn a_copy_is_fetched_again_only_when_the_listing_changes() {
    let plan = Plan::new();
    let fake = server(plan.clone());
    let scratch = Scratch::new("fresh");
    let (mut d, _app) = files(&fake, &scratch);
    d.keys("down\ne");
    answered(&fake, &mut d, MEDIA);
    d.keys("e");
    d.pump(100);
    assert_eq!(count(&fake, LINK), 1, "the copy was still the file");
    assert_eq!(opened(&d).len(), 2);
    let mut reads = 1;
    for change in [(70_000, FIRST + 1000), (70_001, FIRST + 1000)] {
        *plan.big.lock().unwrap() = change;
        reads += 1;
        d.keys("g");
        answered_times(&fake, &mut d, ROOT, reads);
        d.keys("e");
        answered_times(&fake, &mut d, MEDIA, reads);
        let copy = opened(&d).pop().unwrap();
        assert_eq!(fs::read(&copy).unwrap(), big(change.0, change.1));
        assert_eq!(
            fs::metadata(&copy).unwrap().modified().unwrap(),
            at(change.1)
        );
        assert_eq!(mode(&copy), 0o444);
    }
    assert_eq!(opened(&d).len(), 4);
}

#[test]
fn a_cut_download_keeps_nothing_and_opens_nothing() {
    let fake = server(Plan {
        media: Media::Short,
        ..Plan::new()
    });
    let scratch = Scratch::new("cut");
    let (mut d, app) = files(&fake, &scratch);
    d.keys("down\ne");
    toasted(&mut d, &app.borrow().tr("error.unreadable"));
    assert!(opened(&d).is_empty());
    assert!(!scratch.0.join("open").exists());
    no_card_left(&mut d);
}

#[test]
fn a_refused_link_is_a_toast_not_a_sign_out() {
    let fake = server(Plan {
        media: Media::Refused,
        ..Plan::new()
    });
    let scratch = Scratch::new("refused-link");
    let (mut d, _app) = files(&fake, &scratch);
    d.keys("down\ne");
    toasted(&mut d, "Invalid or expired signed URL");
    no_card_left(&mut d);
    assert_eq!(d.depth(), 2, "the list and Files");
    assert!(opened(&d).is_empty());
}

#[test]
fn a_link_that_is_not_the_servers_media_is_not_followed() {
    for link in [Link::Elsewhere, Link::Spaced] {
        let fake = server(Plan {
            link,
            ..Plan::new()
        });
        let scratch = Scratch::new("elsewhere");
        let (mut d, app) = files(&fake, &scratch);
        d.keys("down\ne");
        toasted(&mut d, &app.borrow().tr("error.unreadable"));
        no_card_left(&mut d);
        assert!(
            fake.requests().iter().all(|r| !r.contains("/api/media")),
            "{:?}",
            fake.requests()
        );
        assert!(opened(&d).is_empty());
    }
}

#[test]
fn a_file_too_big_to_fetch_or_to_name_here_is_refused_by_its_listing() {
    let fake = server(Plan::new());
    let scratch = Scratch::new("listing");
    let (mut d, app) = files(&fake, &scratch);
    d.keys("e");
    d.pump(50);
    d.keys("down\ndown\ne");
    let size = format_bytes(3 * 1024 * 1024);
    toasted(
        &mut d,
        &app.borrow().tr_with(
            "files.tooBig",
            darkwire_i18n::args!["size" => size.as_str()],
        ),
    );
    d.keys("down\ndown\ne");
    toasted(&mut d, &note(&app, "files.unsavable", ".."));
    d.keys("up\ne");
    answered(&fake, &mut d, MEDIA);
    assert_eq!(count(&fake, LINK), 1, "notes.md alone was fetched");
    let copies = opened(&d);
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].file_name().unwrap(), "notes.md");
}

#[test]
fn a_copy_that_cannot_be_kept_says_why() {
    let fake = server(Plan::new());
    let scratch = Scratch::new("unkept");
    let (mut d, app) = files(&fake, &scratch);
    app.borrow_mut().copies = CopyDir::At(scratch.file("open", b"a file, not a folder"));
    d.keys("down\ne");
    toasted_starting(&mut d, &before_reason(&app, "files.keepFailed", "big.bin"));
    assert!(opened(&d).is_empty());
}

#[test]
fn the_oldest_copies_go_when_a_new_one_comes() {
    let fake = server(Plan::new());
    let scratch = Scratch::new("prune");
    let (mut d, _app) = files(&fake, &scratch);
    let root = scratch.0.join("open");
    for i in 1..=9 {
        let folder = root.join(format!("old{i}"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("f"), b"x").unwrap();
        File::open(&folder)
            .unwrap()
            .set_modified(at(i * 1000))
            .unwrap();
        fs::set_permissions(&folder, Permissions::from_mode(0o555)).unwrap();
    }
    d.keys("down\ne");
    answered(&fake, &mut d, MEDIA);
    assert_eq!(opened(&d).len(), 1);
    let mut left: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("old"))
        .collect();
    left.sort();
    let kept: Vec<String> = (3..=9).map(|i| format!("old{i}")).collect();
    assert_eq!(left, kept);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 8);
}

#[test]
fn keys_while_a_link_is_out_do_nothing() {
    let fake = server(Plan {
        link_ms: 400,
        ..Plan::new()
    });
    let scratch = Scratch::new("busy");
    let (mut d, _app) = files(&fake, &scratch);
    d.keys("down\ne");
    d.pump(20);
    // On to notes.md, which would ask for a link of its own.
    d.keys("down\ndown\ne\nu");
    answered(&fake, &mut d, MEDIA);
    assert_eq!(count(&fake, LINK), 1);
    assert!(d.picks().is_empty(), "no chooser");
    let copies = opened(&d);
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].file_name().unwrap(), "big.bin");
}
