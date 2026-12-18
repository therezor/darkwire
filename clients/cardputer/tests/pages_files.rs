//! Files from the list: a folder at a time, and the changes made in one.

use std::time::{Duration, Instant};

use darkwire_cardputer::app::Shared;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use crate::flows::{UNAUTHORIZED, at_login, signed_in, signed_in_at, wait};
use crate::pages_notifications::{answered, heard, lint, shown, toasted};

/// A folder name a query has to encode: a space, `&`, `#`, `+`, `%` and a
/// letter outside ASCII.
const ODD: &str = "a b&c#d+e%f ü";
const ODD_QUERY: &str = "a%20b%26c%23d%2Be%25f%20%C3%BC";

const ROOT: &str = "GET /api/files?path=.&workspace=default";
const DOCS: &str = "GET /api/files?path=docs&workspace=default";
const OLD: &str = "GET /api/files?path=docs%2Fold&workspace=default";

fn entry(path: &str, directory: bool, size: u64) -> Value {
    let name = path.rsplit('/').next().unwrap_or(path);
    json!({
        "path": path, "name": name, "isDirectory": directory,
        "sizeBytes": size, "modifiedAtMs": 1,
    })
}

fn listing(path: &str, entries: &[Value]) -> Reply {
    Reply::Http(200, json!({"path": path, "entries": entries}).to_string())
}

/// What the root's listing answers.
#[derive(Clone, Copy, Default, PartialEq)]
enum Root {
    #[default]
    Plain,
    /// 600 files.
    Many,
    /// Past the client's body cap.
    Huge,
    Refused,
}

#[derive(Clone, Copy, Default)]
struct Plan {
    root: Root,
    /// A move takes this long.
    move_ms: u64,
    /// A move's destination is taken.
    taken: bool,
    /// `docs/old` cannot be read.
    old_fails: bool,
}

fn server(plan: Plan) -> Fake {
    let odd = format!("GET /api/files?path={ODD_QUERY}&workspace=default");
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
            _ if line == ROOT && plan.root == Root::Refused => {
                Reply::Http(401, UNAUTHORIZED.to_owned())
            }
            _ if line == ROOT && plan.root == Root::Huge => {
                let name = "x".repeat(3 * 1024 * 1024);
                Reply::Unread(json!({"path": ".", "entries": [entry(&name, false, 1)]}).to_string())
            }
            _ if line == ROOT && plan.root == Root::Many => {
                let files: Vec<Value> = (0..600)
                    .map(|i| entry(&format!("f{i:03}.txt"), false, i))
                    .collect();
                listing(".", &files)
            }
            _ if line == ROOT => listing(
                ".",
                &[
                    entry("docs", true, 0),
                    entry(ODD, true, 0),
                    entry("notes.md", false, 1536),
                ],
            ),
            _ if line == DOCS => listing(
                "docs/",
                &[
                    entry("docs/old", true, 0),
                    entry("docs/readme.txt", false, 10),
                ],
            ),
            _ if line == OLD && plan.old_fails => Reply::Http(500, "{}".to_owned()),
            _ if line == OLD => listing("docs/old", &[]),
            _ if line == odd => listing(ODD, &[entry(&format!("{ODD}/x.txt"), false, 3)]),
            ("POST", "/api/files/directory") => {
                Reply::Http(201, entry("docs/new", true, 0).to_string())
            }
            ("POST", "/api/files/move") => {
                std::thread::sleep(Duration::from_millis(plan.move_ms));
                if plan.taken {
                    Reply::Http(
                        409,
                        json!({"error": {"code": "conflict", "message": "Already exists: todo.md"}})
                            .to_string(),
                    )
                } else {
                    Reply::Http(200, entry("todo.md", false, 1).to_string())
                }
            }
            ("DELETE", p) if p.contains("recursive=true") => Reply::Http(204, String::new()),
            ("DELETE", "/api/files?path=docs&workspace=default") => Reply::Http(
                409,
                json!({"error": {
                    "code": "conflict", "message": "Directory is not empty: docs",
                    "details": {"entryCount": 3},
                }})
                .to_string(),
            ),
            ("DELETE", _) => Reply::Http(204, String::new()),
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

/// Files open over the list, the root read.
fn files(fake: &Fake) -> (Driver, Shared) {
    files_at(fake, 170)
}

pub(crate) fn files_at(fake: &Fake, h: i32) -> (Driver, Shared) {
    let (mut d, app) = signed_in_at(fake, h);
    shown(&mut d, "o");
    answered(fake, &mut d, ROOT);
    (d, app)
}

pub(crate) fn count(fake: &Fake, line: &str) -> usize {
    fake.requests().iter().filter(|r| *r == line).count()
}

/// Pumps until `line` has been answered `n` times.
pub(crate) fn answered_times(fake: &Fake, d: &mut Driver, line: &str, n: usize) {
    let until = Instant::now() + Duration::from_secs(10);
    while fake.answered(line) < n {
        assert!(Instant::now() < until, "{line}: {:?}", fake.requests());
        d.pump(10);
    }
    d.pump(50);
}

/// Holds a dialog's red chip on 7 long enough to say yes.
pub(crate) fn hold_yes(d: &mut Driver) {
    d.keys("down 7");
    d.wait(800);
    d.keys("up 7");
}

pub(crate) fn dialog_title(d: &Driver) -> Option<String> {
    d.dialog().map(|(title, _)| title.to_owned())
}

fn error_of(d: &Driver) -> Option<String> {
    d.dialog().and_then(|(_, why)| why).map(str::to_owned)
}

#[test]
fn files_go_a_folder_at_a_time_and_esc_comes_back_up() {
    let fake = server(Plan::default());
    let (mut d, app) = files(&fake);
    assert_eq!(d.title(), app.borrow().tr("files.title"));
    assert_eq!(d.depth(), 2);

    // The odd name is encoded in the query.
    d.keys("down\nenter");
    let odd = format!("GET /api/files?path={ODD_QUERY}&workspace=default");
    answered(&fake, &mut d, &odd);
    assert_eq!(d.title(), ODD);

    // Up selects the folder it came from: Enter goes back into it.
    d.keys("esc");
    answered_times(&fake, &mut d, ROOT, 2);
    assert_eq!(d.title(), app.borrow().tr("files.title"));
    d.keys("enter");
    answered_times(&fake, &mut d, &odd, 2);
    assert_eq!(d.title(), ODD);

    d.keys("esc");
    answered_times(&fake, &mut d, ROOT, 3);
    d.keys("esc");
    assert_eq!(d.depth(), 1, "Esc at the root closes the page");
    assert_eq!(app.borrow().depth, 0);
}

#[test]
fn files_are_read_from_the_workspace_new_chats_start_in() {
    let fake = server(Plan::default());
    let (mut d, app) = signed_in(&fake);
    "acme".clone_into(&mut app.borrow_mut().workspace);
    shown(&mut d, "o");
    heard(&fake, &mut d, "GET /api/files?path=.&workspace=acme");
}

#[test]
fn a_new_folder_is_made_in_the_folder_shown_and_a_bad_name_is_refused() {
    let fake = server(Plan::default());
    let (mut d, app) = files(&fake);
    d.keys("enter");
    answered(&fake, &mut d, DOCS);
    assert_eq!(d.title(), "docs");

    let bad = app.borrow().tr("files.badName");
    for name in ["a/b", ".", "..", " "] {
        d.keys(&format!("n\ntype {name}\nenter"));
        assert_eq!(error_of(&d), Some(bad.clone()), "{name:?}");
        d.keys("esc");
    }
    assert_eq!(count(&fake, "POST /api/files/directory"), 0);

    d.keys("n\ntype new\nenter");
    answered(&fake, &mut d, "POST /api/files/directory");
    assert_eq!(
        fake.body("POST /api/files/directory"),
        Some(json!({"path": "docs/new", "workspaceId": "default"}))
    );
    let made = app
        .borrow()
        .tr_with("files.created", darkwire_i18n::args!["name" => "new"]);
    toasted(&mut d, &made);
    answered_times(&fake, &mut d, DOCS, 2);
}

/// Clears a dialog's text of up to `n` characters.
fn clear(d: &mut Driver, n: usize) {
    d.keys(&"backspace\n".repeat(n));
}

#[test]
fn a_rename_keeps_the_entry_in_its_folder() {
    let fake = server(Plan::default());
    let (mut d, app) = files(&fake);

    // The same name sends nothing.
    d.keys("down\ndown\nr\nenter");
    d.pump(50);
    assert_eq!(count(&fake, "POST /api/files/move"), 0);

    // A bad name asks again, and the next answer still renames the entry.
    d.keys("r");
    clear(&mut d, 8);
    d.keys("type ..\nenter");
    assert_eq!(error_of(&d), Some(app.borrow().tr("files.badName")));
    clear(&mut d, 2);
    d.keys("type todo.md\nenter");
    answered(&fake, &mut d, "POST /api/files/move");
    assert_eq!(
        fake.body("POST /api/files/move"),
        Some(json!({"from": "notes.md", "to": "todo.md", "workspaceId": "default"}))
    );

    // Inside a folder the new name stays beside the old. Keys wait for the
    // folder read again after the rename.
    answered_times(&fake, &mut d, ROOT, 2);
    d.keys("up\nup\nenter");
    answered(&fake, &mut d, DOCS);
    d.keys("down\nr");
    clear(&mut d, 10);
    d.keys("type read.txt\nenter");
    answered_times(&fake, &mut d, "POST /api/files/move", 2);
    assert_eq!(
        fake.bodies("POST /api/files/move").last(),
        Some(&json!({"from": "docs/readme.txt", "to": "docs/read.txt", "workspaceId": "default"}))
    );
}

#[test]
fn a_rename_onto_a_taken_name_says_why() {
    let fake = server(Plan {
        taken: true,
        ..Plan::default()
    });
    let (mut d, _app) = files(&fake);
    d.keys("down\ndown\nr");
    clear(&mut d, 8);
    d.keys("type todo.md\nenter");
    toasted(&mut d, "Already exists: todo.md");
    answered_times(&fake, &mut d, ROOT, 2);
    assert_eq!(d.depth(), 2);
}

#[test]
fn a_move_goes_up_a_level_or_into_a_folder_beside_it() {
    let fake = server(Plan::default());
    let (mut d, app) = files(&fake);
    d.keys("enter");
    answered(&fake, &mut d, DOCS);
    let title = app.borrow().tr_with(
        "files.moveTitle",
        darkwire_i18n::args!["name" => "readme.txt"],
    );

    // Up one level, then `old`, the folder beside it.
    d.keys("down\nm");
    assert_eq!(d.title(), title);
    d.keys("enter");
    answered(&fake, &mut d, "POST /api/files/move");
    d.keys("m\ndown\nenter");
    answered_times(&fake, &mut d, "POST /api/files/move", 2);
    assert_eq!(
        fake.bodies("POST /api/files/move"),
        vec![
            json!({"from": "docs/readme.txt", "to": "readme.txt", "workspaceId": "default"}),
            json!({"from": "docs/readme.txt", "to": "docs/old/readme.txt", "workspaceId": "default"}),
        ]
    );
}

#[test]
fn a_file_is_deleted_once_held_and_a_full_folder_asks_again() {
    let fake = server(Plan::default());
    let (mut d, app) = files(&fake);

    d.keys("down\ndown\nd");
    hold_yes(&mut d);
    answered(
        &fake,
        &mut d,
        "DELETE /api/files?path=notes.md&workspace=default",
    );
    let gone = app
        .borrow()
        .tr_with("files.deleted", darkwire_i18n::args!["name" => "notes.md"]);
    toasted(&mut d, &gone);
    answered_times(&fake, &mut d, ROOT, 2);

    d.keys("up\nup\nd");
    hold_yes(&mut d);
    answered(
        &fake,
        &mut d,
        "DELETE /api/files?path=docs&workspace=default",
    );
    let full = app
        .borrow()
        .tr_with("files.fullTitle", darkwire_i18n::args!["name" => "docs"]);
    assert_eq!(dialog_title(&d), Some(full));
    hold_yes(&mut d);
    answered(
        &fake,
        &mut d,
        "DELETE /api/files?path=docs&workspace=default&recursive=true",
    );
    let gone = app
        .borrow()
        .tr_with("files.deleted", darkwire_i18n::args!["name" => "docs"]);
    toasted(&mut d, &gone);
}

#[test]
fn keys_while_a_change_is_out_do_nothing() {
    let fake = server(Plan {
        move_ms: 300,
        ..Plan::default()
    });
    let (mut d, _app) = files(&fake);
    d.keys("down\ndown\nr");
    clear(&mut d, 8);
    d.keys("type todo.md\nenter");
    heard(&fake, &mut d, "POST /api/files/move");
    d.keys("d\nm\nn\nr");
    assert!(d.dialog().is_none(), "no dialog over a change in flight");
    assert_eq!(d.depth(), 2, "no pick either");
    d.keys("up\nup\nenter");
    answered(&fake, &mut d, "POST /api/files/move");
    assert_eq!(count(&fake, DOCS), 0, "no folder opened either");
}

#[test]
fn a_long_folder_keeps_its_first_rows_and_says_how_many_it_left_out() {
    let fake = server(Plan {
        root: Root::Many,
        ..Plan::default()
    });
    let (mut d, app) = files(&fake);
    // Up from the top wraps to the last row kept: the 500th file.
    d.keys("up\nd");
    let last = app.borrow().tr_with(
        "files.deleteTitle",
        darkwire_i18n::args!["name" => "f499.txt"],
    );
    assert_eq!(dialog_title(&d), Some(last));
    d.keys("esc");
    lint(&mut d, "a long folder");
}

#[test]
fn a_listing_too_big_to_read_says_so() {
    let fake = server(Plan {
        root: Root::Huge,
        ..Plan::default()
    });
    let (mut d, _app) = files(&fake);
    d.keys("n");
    assert!(d.dialog().is_none(), "nothing to add to");
    assert_eq!(d.depth(), 2);
    lint(&mut d, "a listing too big");
}

#[test]
fn a_refused_listing_lands_on_login() {
    let fake = server(Plan {
        root: Root::Refused,
        ..Plan::default()
    });
    let (mut d, app) = signed_in(&fake);
    shown(&mut d, "o");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == darkwire_cardputer::app::Status::SignedOut
    });
    at_login(&mut d, &app);
}

#[test]
fn files_fit_both_screens() {
    for h in [170, 240] {
        let fake = server(Plan::default());
        let (mut d, _app) = files_at(&fake, h);
        lint(&mut d, "the root");
        d.keys("down\nenter");
        answered(
            &fake,
            &mut d,
            &format!("GET /api/files?path={ODD_QUERY}&workspace=default"),
        );
        lint(&mut d, "an odd folder");
        d.keys("esc");
        answered_times(&fake, &mut d, ROOT, 2);
        d.keys("up\nup\nd");
        lint(&mut d, "the delete");
    }
}

fn delete_of(app: &Shared, name: &str) -> String {
    app.borrow()
        .tr_with("files.deleteTitle", darkwire_i18n::args!["name" => name])
}

#[test]
fn a_folder_opens_on_its_first_entry_under_an_up_row_that_goes_up() {
    let fake = server(Plan::default());
    let (mut d, app) = files(&fake);
    d.keys("enter");
    answered(&fake, &mut d, DOCS);
    d.keys("d");
    assert_eq!(dialog_title(&d), Some(delete_of(&app, "old")));
    d.keys("esc");

    // ".." is above it, with nothing there to rename, move or delete.
    d.keys("up\nd\nr\nm");
    assert_eq!(d.dialog(), None);
    assert_eq!(d.depth(), 2);
    // Open, the menu's first command, goes up from there as Enter does.
    d.keys("8\nenter");
    answered_times(&fake, &mut d, ROOT, 2);
    assert_eq!(d.title(), app.borrow().tr("files.title"));

    // Up there, the folder it left is selected.
    d.keys("enter");
    answered_times(&fake, &mut d, DOCS, 2);
    assert_eq!(d.title(), "docs");
}

#[test]
fn coming_up_into_a_folder_selects_the_one_left_past_its_up_row() {
    let fake = server(Plan::default());
    let (mut d, _app) = files(&fake);
    d.keys("enter");
    answered(&fake, &mut d, DOCS);
    d.keys("enter");
    answered(&fake, &mut d, OLD);
    assert_eq!(d.title(), "old");
    d.keys("esc");
    answered_times(&fake, &mut d, DOCS, 2);
    d.keys("enter");
    answered_times(&fake, &mut d, OLD, 2);
    assert_eq!(d.title(), "old");
}

#[test]
fn an_empty_folder_keeps_its_way_up() {
    for h in [170, 240] {
        let fake = server(Plan::default());
        let (mut d, _app) = files_at(&fake, h);
        d.keys("enter");
        answered(&fake, &mut d, DOCS);
        d.keys("enter");
        answered(&fake, &mut d, OLD);
        lint(&mut d, "an empty folder");
        // ".." is selected as it opens: a key that cannot move it changes
        // nothing on screen.
        let opened = d.frame().pixels().to_vec();
        d.keys("down");
        let changed = d
            .frame()
            .pixels()
            .iter()
            .zip(&opened)
            .filter(|(now, then)| now != then)
            .count();
        assert_eq!(changed, 0);
        d.keys("d");
        assert_eq!(d.dialog(), None);
        d.keys("enter");
        answered_times(&fake, &mut d, DOCS, 2);
        assert_eq!(d.title(), "docs");
    }
}

#[test]
fn a_folder_that_failed_to_read_goes_back_on_esc_alone() {
    let fake = server(Plan {
        old_fails: true,
        ..Plan::default()
    });
    let (mut d, _app) = files(&fake);
    d.keys("enter");
    answered(&fake, &mut d, DOCS);
    d.keys("enter");
    answered(&fake, &mut d, OLD);
    lint(&mut d, "a failed folder");
    d.keys("enter");
    d.pump(200);
    assert_eq!(count(&fake, DOCS), 1, "no row to go up from");
    d.keys("esc");
    answered_times(&fake, &mut d, DOCS, 2);
    assert_eq!(d.title(), "docs");
}
