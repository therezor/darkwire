//! A text file opened from Files: read first, edited on Enter, saved on
//! Ctrl+S against the version it read.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use darkwire_cardputer::app::Status;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use crate::flows::{UNAUTHORIZED, at_login, wait};
use crate::pages_files::{answered_times, count, dialog_title, files_at, hold_yes};
use crate::pages_notifications::{answered, heard, lint, toasted};

const ROOT: &str = "GET /api/files?path=.&workspace=default";
const PUT: &str = "PUT /api/files/text";
const NOTES: &str = "line one\nline two";
/// CRLF, a tab, a letter outside ASCII and no newline at the end.
const CRLF: &str = "a\tb\r\nc ü\r\nd";

fn read_of(name: &str) -> String {
    format!("GET /api/files/text?path={name}&workspace=default")
}

fn entry(name: &str, size: u64) -> Value {
    json!({
        "path": name, "name": name, "isDirectory": false,
        "sizeBytes": size, "modifiedAtMs": 1,
    })
}

fn text(name: &str, content: &str, size: usize, truncated: bool) -> Reply {
    Reply::Http(
        200,
        json!({
            "path": name, "content": content, "sizeBytes": size,
            "modifiedAtMs": 100, "truncated": truncated,
        })
        .to_string(),
    )
}

/// How a save of `notes.md` is answered.
#[derive(Clone, Copy, Default, PartialEq)]
enum Saves {
    #[default]
    Taken,
    /// The file changed on disk.
    Conflict,
    /// The session is refused.
    Refused,
}

/// How a read of `notes.md` is answered.
#[derive(Clone, Copy, Default, PartialEq)]
enum Reads {
    #[default]
    Fine,
    /// The session is refused.
    Refused,
    /// The first read works and the next fails.
    AgainFails,
}

#[derive(Clone, Copy, Default)]
struct Plan {
    saves: Saves,
    reads: Reads,
    /// A save takes this long.
    save_ms: u64,
}

/// The root holds, in order: `notes.md`, `crlf.txt`, `big.log` (listed
/// past the open limit), `grown.txt` (listed small, read past the editor's
/// limit), `cut.txt` (read truncated), `latin.txt` (not UTF-8) and
/// `bin.dat` (not text), then `cut-emoji.txt` (not UTF-8, at the length
/// it reads back as).
fn server(plan: Plan) -> Fake {
    let saves = Arc::new(AtomicU64::new(100));
    let reads = Arc::new(AtomicU64::new(0));
    Fake::start(move |method, path| {
        let line = format!("{method} {path}");
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => {
                let chat = json!({
                    "key": "s1", "title": "First", "messageCount": 2,
                    "createdAtMs": 1, "updatedAtMs": 2,
                });
                Reply::Http(200, json!({"sessions": [chat], "total": 1}).to_string())
            }
            _ if line == ROOT => Reply::Http(
                200,
                json!({"path": ".", "entries": [
                    entry("notes.md", 17),
                    entry("crlf.txt", 12),
                    entry("big.log", 70_000),
                    entry("grown.txt", 10),
                    entry("cut.txt", 10),
                    entry("latin.txt", 4),
                    entry("bin.dat", 10),
                    entry("cut-emoji.txt", 5),
                ]})
                .to_string(),
            ),
            _ if line == read_of("notes.md") && plan.reads == Reads::Refused => {
                Reply::Http(401, UNAUTHORIZED.to_owned())
            }
            _ if line == read_of("notes.md")
                && plan.reads == Reads::AgainFails
                && reads.fetch_add(1, Ordering::SeqCst) > 0 =>
            {
                Reply::Http(
                    500,
                    json!({"error": {"code": "internal", "message": "Disk on fire"}}).to_string(),
                )
            }
            _ if line == read_of("notes.md") => text("notes.md", NOTES, NOTES.len(), false),
            _ if line == read_of("crlf.txt") => text("crlf.txt", CRLF, CRLF.len(), false),
            _ if line == read_of("grown.txt") => {
                let long = "x".repeat(129 * 1024);
                text("grown.txt", &long, long.len(), false)
            }
            _ if line == read_of("cut.txt") => text("cut.txt", "abc", 600_000, true),
            // One byte that is not UTF-8, read back as U+FFFD.
            _ if line == read_of("latin.txt") => text("latin.txt", "caf\u{FFFD}", 4, false),
            // An emoji cut after three of its four bytes reads back as
            // U+FFFD, the same length.
            _ if line == read_of("cut-emoji.txt") => text("cut-emoji.txt", "ab\u{FFFD}", 5, false),
            _ if line == read_of("bin.dat") => Reply::Http(
                400,
                json!({"error": {"code": "bad_request", "message": "Not a text file: bin.dat"}})
                    .to_string(),
            ),
            ("PUT", "/api/files/text") if plan.saves == Saves::Refused => {
                Reply::Http(401, UNAUTHORIZED.to_owned())
            }
            ("PUT", "/api/files/text") => {
                std::thread::sleep(Duration::from_millis(plan.save_ms));
                if plan.saves == Saves::Conflict {
                    return Reply::Http(
                        409,
                        json!({"error": {
                            "code": "conflict", "message": "Changed since it was read: notes.md",
                            "details": {"modifiedAtMs": 150},
                        }})
                        .to_string(),
                    );
                }
                let at = saves.fetch_add(1, Ordering::SeqCst) + 1;
                let mut written = entry("notes.md", 18);
                written["modifiedAtMs"] = json!(at);
                Reply::Http(200, written.to_string())
            }
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

/// Files open, then the file on `row` read.
fn opened(fake: &Fake, row: usize, name: &str) -> Driver {
    opened_at(fake, row, name, 170)
}

fn opened_at(fake: &Fake, row: usize, name: &str, h: i32) -> Driver {
    let (mut d, _app) = files_at(fake, h);
    d.keys(&"down\n".repeat(row));
    d.keys("enter");
    answered(fake, &mut d, &read_of(name));
    d
}

/// The text on screen, through Copy all; `None` when it copies nothing.
fn copy_all(d: &mut Driver) -> Option<String> {
    d.clear_clipboard();
    d.keys("y");
    d.clipboard()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
}

/// The text on screen, through Copy all.
fn copied(d: &mut Driver) -> String {
    d.clear_clipboard();
    d.keys("y");
    String::from_utf8(d.clipboard().unwrap_or_default().to_vec()).unwrap()
}

fn tr(app: &darkwire_cardputer::app::Shared, key: &str) -> String {
    app.borrow().tr(key)
}

#[test]
fn a_file_opens_read_only_then_saves_twice_against_the_time_each_returned() {
    let fake = server(Plan::default());
    let (mut d, app) = files_at(&fake, 170);
    d.keys("enter");
    answered(&fake, &mut d, &read_of("notes.md"));
    assert_eq!(d.title(), "notes.md");
    assert_eq!(d.depth(), 3);

    d.set_clipboard(b"p");
    d.keys("type qz\nbackspace\nctrl+v\nctrl+s");
    d.pump(50);
    assert_eq!(copied(&mut d), NOTES, "read only until Enter");
    assert_eq!(count(&fake, PUT), 0);

    d.keys("enter\ntype x\nctrl+s");
    answered(&fake, &mut d, PUT);
    assert_eq!(
        fake.body(PUT),
        Some(json!({
            "path": "notes.md", "content": format!("x{NOTES}"),
            "workspaceId": "default", "expectedModifiedAtMs": 100,
        }))
    );
    let saved = app.borrow().tr_with(
        "files.saved",
        darkwire_i18n::args!["name" => "notes.md", "size" => "18 B"],
    );
    toasted(&mut d, &saved);

    d.keys("type y\nctrl+s");
    answered_times(&fake, &mut d, PUT, 2);
    let bodies = fake.bodies(PUT);
    assert_eq!(bodies[1]["content"], json!(format!("xy{NOTES}")));
    assert_eq!(bodies[1]["expectedModifiedAtMs"], json!(101));
}

#[test]
fn the_files_text_unchanged_sends_nothing_and_typing_goes_on_while_saving() {
    let fake = server(Plan {
        save_ms: 300,
        ..Plan::default()
    });
    let (mut d, app) = files_at(&fake, 170);
    d.keys("enter");
    answered(&fake, &mut d, &read_of("notes.md"));
    d.keys("enter\ntype x\nbackspace\nctrl+s");
    d.pump(50);
    assert_eq!(count(&fake, PUT), 0, "the text is the file's again");

    d.keys("type x\nctrl+s");
    heard(&fake, &mut d, PUT);
    d.keys("type z\nctrl+s");
    answered(&fake, &mut d, PUT);
    assert_eq!(count(&fake, PUT), 1, "one save at a time");
    assert_eq!(
        fake.body(PUT).unwrap()["content"],
        json!(format!("x{NOTES}"))
    );
    d.keys("esc");
    assert_eq!(copied(&mut d), format!("xz{NOTES}"), "z typed while saving");

    // z is not saved, so Esc asks.
    d.keys("esc");
    assert_eq!(dialog_title(&d), Some(tr(&app, "files.discardTitle")));
    d.keys("esc\nenter\nbackspace\nesc\nesc");
    assert_eq!(d.depth(), 2, "the file's text again: Esc closes");
    answered_times(&fake, &mut d, ROOT, 2);
}

#[test]
fn a_conflict_keeps_the_edits_and_reload_asks_before_dropping_them() {
    let fake = server(Plan {
        saves: Saves::Conflict,
        ..Plan::default()
    });
    let (mut d, app) = files_at(&fake, 170);
    d.keys("enter");
    answered(&fake, &mut d, &read_of("notes.md"));
    d.keys("enter\ntype x\nctrl+s");
    answered(&fake, &mut d, PUT);
    toasted(&mut d, &tr(&app, "files.conflict"));

    d.keys("ctrl+s");
    d.pump(50);
    assert_eq!(count(&fake, PUT), 1, "no save over a change on disk");
    d.keys("esc");
    assert_eq!(copied(&mut d), format!("x{NOTES}"));
    lint(&mut d, "the conflict");

    let discard = tr(&app, "files.discardTitle");
    d.keys("g");
    assert_eq!(dialog_title(&d), Some(discard));
    d.keys("esc");
    d.pump(50);
    assert_eq!(count(&fake, &read_of("notes.md")), 1, "No keeps the edits");
    assert_eq!(copied(&mut d), format!("x{NOTES}"));

    d.keys("g");
    hold_yes(&mut d);
    answered_times(&fake, &mut d, &read_of("notes.md"), 2);
    assert_eq!(copied(&mut d), NOTES);
}

#[test]
fn esc_over_unsaved_edits_asks_and_only_yes_closes() {
    let fake = server(Plan::default());
    let (mut d, app) = files_at(&fake, 170);
    d.keys("enter");
    answered(&fake, &mut d, &read_of("notes.md"));
    d.keys("enter\ntype x\nesc");
    assert_eq!(d.depth(), 3, "the first Esc stops typing");

    let discard = tr(&app, "files.discardTitle");
    d.keys("esc");
    assert_eq!(dialog_title(&d), Some(discard.clone()));
    d.keys("esc");
    assert!(d.dialog().is_none());
    assert_eq!(d.depth(), 3, "No stays");

    d.keys("esc");
    assert_eq!(dialog_title(&d), Some(discard));
    hold_yes(&mut d);
    assert_eq!(d.depth(), 2);
    assert_eq!(app.borrow().depth, 1);
    assert_eq!(count(&fake, PUT), 0);
}

#[test]
fn crlf_tabs_and_accents_come_back_byte_for_byte() {
    let fake = server(Plan::default());
    let mut d = opened(&fake, 1, "crlf.txt");
    d.keys("enter\ntype x\nenter\nctrl+s");
    answered(&fake, &mut d, PUT);
    assert_eq!(
        fake.body(PUT).unwrap()["content"],
        json!(format!("x\r\n{CRLF}"))
    );

    // A paste takes the file's line ends, and Tab types a tab.
    d.set_clipboard(b"p\nq\r\n");
    d.keys("ctrl+v\ntab\nctrl+s");
    answered_times(&fake, &mut d, PUT, 2);
    assert_eq!(
        fake.bodies(PUT)[1]["content"],
        json!(format!("x\r\np\r\nq\r\n\t{CRLF}"))
    );
    lint(&mut d, "tabs and CRLF");
}

#[test]
fn a_file_listed_past_the_limit_opens_in_its_app_not_here() {
    let fake = server(Plan::default());
    let (mut d, app) = files_at(&fake, 170);
    // Nothing is kept: this server has no links to give.
    app.borrow_mut().copies =
        darkwire_cardputer::app::CopyDir::At(std::env::temp_dir().join("dw-cardputer-unused"));
    d.keys("down\ndown\nenter");
    answered(&fake, &mut d, "POST /api/files/signed-url");
    d.wait(400);
    assert_eq!(d.busy(), None, "the refusal took the card down");
    assert_eq!(d.depth(), 2);
    assert_eq!(count(&fake, &read_of("big.log")), 0);
}

/// Edit, save and copy do nothing, and Esc closes without asking.
fn nothing_to_edit(fake: &Fake, d: &mut Driver, what: &str) {
    d.keys("enter\ni\ntype q\nctrl+s");
    d.pump(50);
    assert_eq!(count(fake, PUT), 0, "{what}");
    lint(d, what);
    d.keys("esc");
    assert_eq!(d.depth(), 2, "{what}");
}

#[test]
fn a_file_too_long_cut_short_or_not_text_shows_why_and_is_not_edited() {
    for (row, name) in [(3, "grown.txt"), (4, "cut.txt"), (6, "bin.dat")] {
        let fake = server(Plan::default());
        let mut d = opened(&fake, row, name);
        assert_eq!(copy_all(&mut d), None, "{name}: nothing shown to copy");
        nothing_to_edit(&fake, &mut d, name);
    }
}

#[test]
fn bytes_that_are_not_utf8_open_read_only() {
    for (row, name, shown) in [
        (5, "latin.txt", "caf\u{FFFD}"),
        (7, "cut-emoji.txt", "ab\u{FFFD}"),
    ] {
        let fake = server(Plan::default());
        let mut d = opened(&fake, row, name);
        assert_eq!(copied(&mut d), shown, "{name}");
        nothing_to_edit(&fake, &mut d, name);
    }
}

#[test]
fn a_refused_read_lands_on_login() {
    let fake = server(Plan {
        reads: Reads::Refused,
        ..Plan::default()
    });
    let (mut d, app) = files_at(&fake, 170);
    d.keys("enter");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
}

#[test]
fn a_file_fits_both_screens() {
    for h in [170, 240] {
        let fake = server(Plan::default());
        let mut d = opened_at(&fake, 1, "crlf.txt", h);
        lint(&mut d, "read");
        d.keys("enter\ntype x");
        lint(&mut d, "typing");
        d.keys("esc\nesc");
        lint(&mut d, "the discard ask");
    }
}

#[test]
fn a_reload_that_fails_leaves_nothing_to_save() {
    let fake = server(Plan {
        reads: Reads::AgainFails,
        ..Plan::default()
    });
    let mut d = opened(&fake, 0, "notes.md");
    d.keys("enter\ntype x\nesc\ng");
    hold_yes(&mut d);
    answered_times(&fake, &mut d, &read_of("notes.md"), 2);
    nothing_to_edit(&fake, &mut d, "a failed reload");
}

#[test]
fn a_paste_past_the_limit_is_cut_and_says_so_and_an_empty_one_says_so() {
    let fake = server(Plan::default());
    let (mut d, app) = files_at(&fake, 170);
    d.keys("enter");
    answered(&fake, &mut d, &read_of("notes.md"));
    d.keys("enter");
    d.clear_clipboard();
    d.keys("ctrl+v");
    toasted(&mut d, &tr(&app, "chat.pasteEmpty"));

    // Two bytes a letter, past what is left: cut between letters.
    d.set_clipboard("é".repeat(70 * 1024).as_bytes());
    d.keys("ctrl+v");
    let full = app
        .borrow()
        .tr_with("files.full", darkwire_i18n::args!["size" => "131 kB"]);
    toasted(&mut d, &full);
    d.keys("ctrl+s");
    answered(&fake, &mut d, PUT);
    let content = fake.body(PUT).unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let pasted = content.len() - NOTES.len();
    assert!(content.len() <= 128 * 1024 && content.len() > 128 * 1024 - 2);
    assert_eq!(pasted % 2, 0, "whole letters");
}

#[test]
fn a_save_refused_for_the_session_lands_on_login() {
    let fake = server(Plan {
        saves: Saves::Refused,
        ..Plan::default()
    });
    let (mut d, app) = files_at(&fake, 170);
    d.keys("enter");
    answered(&fake, &mut d, &read_of("notes.md"));
    d.keys("enter\ntype x\nctrl+s");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
}

#[test]
fn typing_here_is_counted_for_an_approval_to_wait_behind() {
    let fake = server(Plan::default());
    let (mut d, app) = files_at(&fake, 170);
    d.keys("enter");
    answered(&fake, &mut d, &read_of("notes.md"));
    d.keys("enter");
    assert!(app.borrow().typing);
    d.keys("esc");
    assert!(!app.borrow().typing);
    d.keys("enter");
    assert!(app.borrow().typing);
    // Closed while typing: counted out.
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    at_login(&mut d, &app);
    assert!(!app.borrow().typing);
}
