//! A text copy edited in another app goes back to the server when the app
//! comes to the front, against the version it was read at.

use std::fs::{self, File, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use darkwire_cardputer::app::{Shared, Status};
use darkwire_cardputer::copies::{Tracked, shown};
use darkwire_cardputer::net::fetch::SEND_MAX;
use gh0st_app::testing::Driver;
use serde_json::json;

use crate::fake::{Fake, Reply};
use crate::flows::{UNAUTHORIZED, at_login, wait};
use crate::pages_files::{answered_times, count, files_at};
use crate::pages_files_transfer::{Scratch, at, files, mode, note, opened};
use crate::pages_notifications::{answered, heard, toasted};

const ROOT: &str = "GET /api/files?path=.&workspace=default";
const MEDIA: &str = "GET /api/media/x";
const PUT: &str = "PUT /api/files/text";

/// When `notes.txt` was first written.
const FIRST: u64 = 1_700_000_000_000;

/// How the server answers a save made against its own time. Any other
/// time is a conflict.
#[derive(Clone, Copy, PartialEq)]
enum Put {
    Taken,
    Failed,
    Refused,
    /// A 200 that does not say the new time.
    Odd,
}

/// The server's `notes.txt`, and how it takes a save.
struct State {
    text: Vec<u8>,
    time: u64,
    put: Put,
    put_ms: u64,
}

type Server = Arc<Mutex<State>>;

fn state(text: &[u8]) -> Server {
    Arc::new(Mutex::new(State {
        text: text.to_vec(),
        time: FIRST,
        put: Put::Taken,
        put_ms: 0,
    }))
}

fn server(state: Server) -> Fake {
    Fake::start_with_body(move |method, path, body| {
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
            ("GET", "/api/setup") => Reply::Http(200, json!({"required": false}).to_string()),
            ("POST", "/api/auth/login") => Reply::Session("again"),
            ("GET", "/api/status") => Reply::Http(200, json!({"configured": true}).to_string()),
            _ if line == ROOT => {
                let s = state.lock().unwrap();
                let file = |name: &str, size: usize, time: u64| {
                    json!({
                        "path": name, "name": name, "isDirectory": false,
                        "sizeBytes": size, "modifiedAtMs": time,
                    })
                };
                let entries = [
                    file("notes.txt", s.text.len(), s.time),
                    file("other.txt", s.text.len(), 1),
                    file(".base", 2, 1),
                ];
                Reply::Http(200, json!({"path": ".", "entries": entries}).to_string())
            }
            ("POST", "/api/files/signed-url") => Reply::Http(
                200,
                json!({"url": "/api/media/x", "expiresAtMs": 9}).to_string(),
            ),
            ("GET", "/api/media/x") => Reply::Bytes(200, state.lock().unwrap().text.clone()),
            ("PUT", "/api/files/text") => {
                let wait = state.lock().unwrap().put_ms;
                std::thread::sleep(Duration::from_millis(wait));
                let mut s = state.lock().unwrap();
                let base = serde_json::from_slice::<serde_json::Value>(body).unwrap()
                    ["expectedModifiedAtMs"]
                    .as_u64();
                if base != Some(s.time) {
                    let error = json!({"error": {
                        "code": "conflict", "message": "Changed on disk",
                        "details": {"modifiedAtMs": s.time},
                    }});
                    return Reply::Http(409, error.to_string());
                }
                match s.put {
                    Put::Taken => {
                        s.time += 1000;
                        let entry = json!({
                            "path": "notes.txt", "name": "notes.txt", "isDirectory": false,
                            "sizeBytes": 1, "modifiedAtMs": s.time,
                        });
                        Reply::Http(200, entry.to_string())
                    }
                    Put::Failed => Reply::Http(
                        500,
                        json!({"error": {"code": "internal", "message": "Disk full"}}).to_string(),
                    ),
                    Put::Refused => Reply::Http(401, UNAUTHORIZED.to_owned()),
                    Put::Odd => Reply::Http(200, "{}".to_owned()),
                }
            }
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

/// Opens the selected file in its app with `keys`, and says where its copy is.
fn open(d: &mut Driver, keys: &str) -> PathBuf {
    let before = opened(d).len();
    d.keys(keys);
    let until = Instant::now() + Duration::from_secs(10);
    while opened(d).len() == before {
        assert!(Instant::now() < until, "nothing opened: {:?}", d.toast());
        d.pump(10);
    }
    opened(d).pop().unwrap()
}

/// Away to another app and back, as when the one that opened a copy closes.
fn front(d: &mut Driver) {
    d.pause();
    d.pump(20);
    d.resume();
    d.pump(20);
}

fn saved(fake: &Fake) -> Vec<serde_json::Value> {
    fake.bodies(PUT)
}

fn sent(content: &str, base: u64) -> serde_json::Value {
    json!({
        "path": "notes.txt", "content": content,
        "workspaceId": "default", "expectedModifiedAtMs": base,
    })
}

fn kept(scratch: &Scratch, name: &str) -> PathBuf {
    scratch.0.join("kept").join(name)
}

/// Waits for the notice that an edit was kept at `to`, under the title
/// `key` gives, and answers it.
fn told(d: &mut Driver, app: &Shared, key: &str, to: &Path) {
    let title = app.borrow().tr(key);
    let until = Instant::now() + Duration::from_secs(10);
    while d.dialog().map(|(t, _)| t) != Some(title.as_str()) {
        assert!(Instant::now() < until, "{:?} {:?}", d.dialog(), d.toast());
        d.pump(10);
    }
    let kept = to.file_name().unwrap().to_str().unwrap();
    let line = app.borrow().tr_with(
        "files.keptLine",
        darkwire_i18n::args!["folder" => shown(to.parent().unwrap()), "kept" => kept],
    );
    assert_eq!(app.borrow().kept.first(), Some(&(title, line)));
    let waiting = app.borrow().kept.len();
    d.keys("enter");
    d.pump(20);
    assert_eq!(app.borrow().kept.len(), waiting - 1, "answered");
}

#[test]
fn an_edit_goes_back_once_against_the_version_read_with_files_closed() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-once");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    assert_ne!(mode(&copy) & 0o200, 0, "a text copy is writable");
    assert_ne!(mode(copy.parent().unwrap()) & 0o200, 0, "and its folder");
    fs::write(&copy, "edited\n").unwrap();
    d.keys("esc");
    d.pump(50);
    assert_eq!(d.depth(), 1, "Files is closed");
    front(&mut d);
    answered(&fake, &mut d, PUT);
    assert_eq!(saved(&fake), [sent("edited\n", FIRST)]);
    toasted(&mut d, &note(&app, "files.savedBack", "notes.txt"));
    front(&mut d);
    d.pump(200);
    assert_eq!(count(&fake, PUT), 1, "nothing new to send");
    assert_eq!(
        fs::read(&copy).unwrap(),
        b"edited\n",
        "the copy is the app's"
    );
}

#[test]
fn each_save_goes_against_the_last_and_an_edit_during_one_follows_it() {
    let server_state = state(b"first\n");
    server_state.lock().unwrap().put_ms = 400;
    let fake = server(server_state);
    let scratch = Scratch::new("save-twice");
    let (mut d, _app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "one").unwrap();
    front(&mut d);
    heard(&fake, &mut d, PUT);
    fs::write(&copy, "two").unwrap();
    front(&mut d);
    answered_times(&fake, &mut d, PUT, 2);
    fs::write(&copy, "three").unwrap();
    front(&mut d);
    answered_times(&fake, &mut d, PUT, 3);
    assert_eq!(
        saved(&fake),
        [
            sent("one", FIRST),
            sent("two", FIRST + 1000),
            sent("three", FIRST + 2000)
        ]
    );
}

#[test]
fn a_conflict_moves_the_edit_aside_and_the_servers_version_comes_next() {
    let server_state = state(b"first\n");
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-conflict");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    {
        let mut s = server_state.lock().unwrap();
        s.text = b"theirs".to_vec();
        s.time += 5000;
    }
    front(&mut d);
    let aside = kept(&scratch, "notes.txt");
    told(&mut d, &app, "files.changedThere", &aside);
    assert_eq!(fs::read(&aside).unwrap(), b"mine");
    front(&mut d);
    d.pump(200);
    assert_eq!(count(&fake, PUT), 1, "not sent again");
    d.keys("g");
    answered_times(&fake, &mut d, ROOT, 2);
    let copy = open(&mut d, "e");
    assert_eq!(count(&fake, MEDIA), 2);
    assert_eq!(fs::read(copy).unwrap(), b"theirs");
}

#[test]
fn an_edit_that_is_not_text_or_too_big_to_send_is_kept_not_sent() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-unsendable");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, [0xff, 0xfe, b'x']).unwrap();
    front(&mut d);
    let aside = kept(&scratch, "notes.txt");
    told(&mut d, &app, "files.notText", &aside);
    assert_eq!(fs::read(&aside).unwrap(), [0xff, 0xfe, b'x']);

    // As much as one request carries goes; a byte more does not.
    let copy = open(&mut d, "e");
    assert_eq!(copy, opened(&d)[0], "the same place, fetched again");
    let most = || {
        let t = app.borrow().tracked[0].clone();
        let len = |n: usize| {
            app.borrow()
                .save_request(&t, &"x".repeat(n))
                .unwrap()
                .1
                .len()
        };
        let mut n = SEND_MAX;
        for _ in 0..3 {
            n = SEND_MAX - (len(n) - n);
        }
        assert_eq!(len(n), SEND_MAX);
        n
    };
    let n = most();
    fs::write(&copy, "x".repeat(n)).unwrap();
    front(&mut d);
    answered(&fake, &mut d, PUT);
    assert_eq!(saved(&fake)[0]["content"].as_str().unwrap().len(), n);
    let n = most();
    fs::write(&copy, "x".repeat(n + 1)).unwrap();
    front(&mut d);
    let aside = kept(&scratch, "notes (2).txt");
    told(&mut d, &app, "files.tooBigToSave", &aside);
    assert_eq!(fs::read(&aside).unwrap().len(), n + 1);

    // Longer than any request: not even read.
    let copy = open(&mut d, "e");
    fs::write(&copy, "x".repeat(SEND_MAX + 1)).unwrap();
    front(&mut d);
    let aside = kept(&scratch, "notes (3).txt");
    told(&mut d, &app, "files.tooBigToSave", &aside);
    assert_eq!(fs::read(&aside).unwrap().len(), SEND_MAX + 1);
    assert_eq!(count(&fake, PUT), 1);
}

#[test]
fn a_failed_save_is_tried_again_and_its_edit_is_never_fetched_over_or_pruned() {
    let server_state = state(b"first\n");
    server_state.lock().unwrap().put = Put::Failed;
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-failed");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    front(&mut d);
    let why = app.borrow().tr_with(
        "files.saveFailed",
        darkwire_i18n::args!["name" => "notes.txt", "reason" => "Disk full"],
    );
    toasted(&mut d, &why);

    assert_eq!(open(&mut d, "e"), copy, "the edit itself opens");
    toasted(&mut d, &note(&app, "files.unsent", "notes.txt"));
    assert_eq!(count(&fake, MEDIA), 1, "nothing fetched over it");

    // The oldest of ten, and still there after a prune.
    let root = scratch.0.join("open");
    for i in 2..=10 {
        let folder = root.join(format!("old{i}"));
        fs::create_dir_all(&folder).unwrap();
        File::open(&folder)
            .unwrap()
            .set_modified(at(i * 1000))
            .unwrap();
        fs::set_permissions(&folder, Permissions::from_mode(0o555)).unwrap();
    }
    File::open(copy.parent().unwrap())
        .unwrap()
        .set_modified(at(1000))
        .unwrap();
    open(&mut d, "down\ne");
    assert!(!root.join("old2").exists(), "the prune ran");
    assert_eq!(fs::read(&copy).unwrap(), b"mine");

    server_state.lock().unwrap().put = Put::Taken;
    front(&mut d);
    answered_times(&fake, &mut d, PUT, 2);
    assert_eq!(saved(&fake), [sent("mine", FIRST), sent("mine", FIRST)]);
}

#[test]
fn a_copy_that_is_not_text_stays_read_only_and_is_never_sent() {
    let fake = server(state(&[0, 0xff, 1]));
    let scratch = Scratch::new("save-binary");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    assert_eq!(mode(&copy), 0o444);
    assert!(!copy.parent().unwrap().join(".base").exists());
    assert!(app.borrow().tracked.is_empty());
    front(&mut d);
    d.pump(200);
    assert_eq!(count(&fake, PUT), 0);
}

#[test]
fn an_edit_from_an_earlier_run_is_moved_aside_before_a_download() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-earlier");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    // As after a restart: nothing this run may send.
    app.borrow_mut().tracked.clear();
    front(&mut d);
    let copy = open(&mut d, "e");
    let aside = kept(&scratch, "notes.txt");
    told(&mut d, &app, "files.earlier", &aside);
    assert_eq!(fs::read(&aside).unwrap(), b"mine");
    assert_eq!(fs::read(copy).unwrap(), b"first\n");
    assert_eq!(count(&fake, PUT), 0);
}

#[test]
fn a_copy_from_another_server_waits_for_it() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-elsewhere");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    app.borrow_mut().tracked[0].server = "http://elsewhere:1".to_owned();
    front(&mut d);
    d.pump(200);
    assert_eq!(count(&fake, PUT), 0);
    assert_eq!(app.borrow().tracked.len(), 1, "still waiting");
}

/// The server applied the first save, so the second meets the time it
/// moved to: a false conflict, and the edit is kept.
#[test]
fn a_save_cut_off_by_a_sign_out_is_sent_again_after_signing_in() {
    let server_state = state(b"first\n");
    server_state.lock().unwrap().put_ms = 600;
    let fake = server(server_state);
    let scratch = Scratch::new("save-signed-out");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    front(&mut d);
    heard(&fake, &mut d, PUT);
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    at_login(&mut d, &app);
    heard(&fake, &mut d, "GET /api/setup");
    d.keys("enter\ntype ops\nenter\ntype a-long-enough-password\nenter");
    let until = Instant::now() + Duration::from_secs(10);
    // The closed socket's thread would take a greeting queued sooner.
    while fake
        .requests()
        .iter()
        .filter(|r| r.starts_with("GET /ws"))
        .count()
        < 2
    {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    fake.send(
        &json!({
            "type": "connected", "protocolVersion": 2, "sessionKey": "main",
            "serverTimeMs": 1, "lastSeq": 0, "epoch": "e",
        })
        .to_string(),
    );
    answered_times(&fake, &mut d, PUT, 2);
    assert_eq!(saved(&fake), [sent("mine", FIRST), sent("mine", FIRST)]);
    told(
        &mut d,
        &app,
        "files.changedThere",
        &kept(&scratch, "notes.txt"),
    );
}

/// What `key` says of `notes.txt` before its reason.
fn before_reason(app: &Shared, key: &str) -> String {
    let text = app.borrow().tr_with(
        key,
        darkwire_i18n::args!["name" => "notes.txt", "reason" => "|"],
    );
    text.split('|').next().unwrap().to_owned()
}

#[test]
fn a_sent_edit_is_not_set_aside_after_a_restart() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-sent-restart");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    front(&mut d);
    answered(&fake, &mut d, PUT);
    app.borrow_mut().tracked.clear();
    open(&mut d, "e");
    assert_eq!(count(&fake, MEDIA), 2, "fetched again, to be tracked");
    assert!(
        !scratch.0.join("kept").exists(),
        "nothing of the user's to keep"
    );
}

#[test]
fn an_unedited_copy_from_an_earlier_run_is_fetched_again_to_be_tracked() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-unedited-restart");
    let (mut d, app) = files(&fake, &scratch);
    open(&mut d, "e");
    app.borrow_mut().tracked.clear();
    open(&mut d, "e");
    assert_eq!(count(&fake, MEDIA), 2);
    assert_eq!(app.borrow().tracked.len(), 1);
}

#[test]
fn a_tracked_copy_opens_as_it_is_until_the_server_changes_or_it_is_gone() {
    let server_state = state(b"first\n");
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-tracked");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    assert_eq!(open(&mut d, "e"), copy);
    assert_eq!(count(&fake, MEDIA), 1, "opened as it is");
    fs::remove_file(&copy).unwrap();
    open(&mut d, "e");
    assert_eq!(count(&fake, MEDIA), 2, "gone, so fetched");
    fs::remove_file(&copy).unwrap();
    front(&mut d);
    answered_times(
        &fake,
        &mut d,
        "GET /api/sessions?limit=30&excludeOrigin=subagent",
        2,
    );
    assert!(
        app.borrow().tracked.is_empty(),
        "a copy gone is no longer tracked"
    );
    open(&mut d, "e");
    assert_eq!(count(&fake, MEDIA), 3, "gone and no longer tracked");
    {
        let mut s = server_state.lock().unwrap();
        s.text = b"second\n".to_vec();
        s.time += 5000;
    }
    d.keys("g");
    answered_times(&fake, &mut d, ROOT, 2);
    open(&mut d, "e");
    assert_eq!(count(&fake, MEDIA), 4, "changed, so fetched");
    assert_eq!(fs::read(&copy).unwrap(), b"second\n");
    fs::write(&copy, "mine").unwrap();
    front(&mut d);
    answered(&fake, &mut d, PUT);
    assert_eq!(
        saved(&fake),
        [sent("mine", FIRST + 5000)],
        "against the new version"
    );
}

#[test]
fn a_copy_with_a_save_out_is_not_fetched_over() {
    let server_state = state(b"first\n");
    server_state.lock().unwrap().put_ms = 600;
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-out");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    front(&mut d);
    heard(&fake, &mut d, PUT);
    server_state.lock().unwrap().time += 5000;
    d.keys("g");
    answered_times(&fake, &mut d, ROOT, 2);
    assert_eq!(open(&mut d, "e"), copy);
    toasted(&mut d, &note(&app, "files.unsent", "notes.txt"));
    assert_eq!(count(&fake, MEDIA), 1);
    assert_eq!(fs::read(&copy).unwrap(), b"mine");
    answered(&fake, &mut d, PUT);
}

#[test]
fn a_text_copy_whose_save_would_not_fit_stays_read_only() {
    let server_state = state(b"");
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-fit");
    let (mut d, app) = files(&fake, &scratch);
    let mut t = Tracked {
        copy: PathBuf::new(),
        server: app.borrow().server.as_ref().unwrap().to_string(),
        workspace: "default".to_owned(),
        path: "notes.txt".to_owned(),
        base_ms: FIRST,
        digest: (0, 0),
        seen: None,
        sending: None,
    };
    let len = |t: &Tracked, n: usize| {
        app.borrow()
            .save_request(t, &"x".repeat(n))
            .unwrap()
            .1
            .len()
    };
    let mut n = SEND_MAX;
    for _ in 0..3 {
        n = SEND_MAX - (len(&t, n) - n);
    }
    server_state.lock().unwrap().text = "x".repeat(n).into_bytes();
    d.keys("g");
    answered_times(&fake, &mut d, ROOT, 2);
    let copy = open(&mut d, "e");
    assert_ne!(mode(&copy) & 0o200, 0, "its save fits exactly");
    assert_eq!(app.borrow().tracked.len(), 1);
    t.base_ms = FIRST + 1000;
    assert_eq!(len(&t, n + 1), SEND_MAX + 1);
    {
        let mut s = server_state.lock().unwrap();
        s.text = "x".repeat(n + 1).into_bytes();
        s.time = FIRST + 1000;
    }
    d.keys("g");
    answered_times(&fake, &mut d, ROOT, 3);
    open(&mut d, "e");
    assert_eq!(mode(&copy), 0o444, "a byte more does not");
    assert!(app.borrow().tracked.is_empty());
}

#[test]
fn a_copy_that_turns_binary_on_the_server_comes_back_read_only() {
    let server_state = state(b"first\n");
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-turns-binary");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    {
        let mut s = server_state.lock().unwrap();
        s.text = vec![0, 0xff];
        s.time += 5000;
    }
    d.keys("g");
    answered_times(&fake, &mut d, ROOT, 2);
    open(&mut d, "e");
    assert_eq!(mode(&copy), 0o444);
    assert!(app.borrow().tracked.is_empty());
    assert_eq!(open(&mut d, "e"), copy);
    assert_eq!(count(&fake, MEDIA), 2, "the read only copy opens as it is");
    assert!(
        !scratch.0.join("kept").exists(),
        "nothing of the user's to keep"
    );
}

#[test]
fn an_earlier_edit_that_cannot_be_moved_aside_opens_as_it_is() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-aside-fails");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    app.borrow_mut().tracked.clear();
    fs::write(scratch.0.join("kept"), b"a file, not a folder").unwrap();
    assert_eq!(open(&mut d, "e"), copy);
    let head = before_reason(&app, "files.asideFailed");
    let until = Instant::now() + Duration::from_secs(10);
    while !d.toast().is_some_and(|t| t.starts_with(&head)) {
        assert!(Instant::now() < until, "{:?}", d.toast());
        d.pump(10);
    }
    assert_eq!(count(&fake, MEDIA), 1);
    assert_eq!(fs::read(&copy).unwrap(), b"mine");
}

#[test]
fn a_refused_save_signs_out_and_keeps_the_edit() {
    let server_state = state(b"first\n");
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-refused");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    server_state.lock().unwrap().put = Put::Refused;
    front(&mut d);
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
    assert_eq!(app.borrow().tracked.len(), 1, "still to send");
    assert_eq!(fs::read(&copy).unwrap(), b"mine");
}

#[test]
fn a_save_answered_without_the_new_time_says_so() {
    let server_state = state(b"first\n");
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-odd");
    let (mut d, app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "mine").unwrap();
    server_state.lock().unwrap().put = Put::Odd;
    front(&mut d);
    let unreadable = app.borrow().tr("error.unreadable");
    let why = app.borrow().tr_with(
        "files.saveFailed",
        darkwire_i18n::args!["name" => "notes.txt", "reason" => unreadable.as_str()],
    );
    toasted(&mut d, &why);
}

#[test]
fn with_copies_off_nothing_is_kept() {
    let fake = server(state(b"first\n"));
    let (mut d, app) = files_at(&fake, 170);
    d.keys("e");
    toasted(&mut d, &note(&app, "files.unsavable", "notes.txt"));
    assert!(fake.requests().iter().all(|r| !r.contains("signed-url")));
}

#[test]
fn a_copy_opened_again_after_a_save_goes_on_from_the_saved_version() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-reopen");
    let (mut d, _app) = files(&fake, &scratch);
    let copy = open(&mut d, "e");
    fs::write(&copy, "one").unwrap();
    front(&mut d);
    answered(&fake, &mut d, PUT);
    // Files still lists the time the copy was fetched at.
    assert_eq!(open(&mut d, "e"), copy);
    assert_eq!(count(&fake, MEDIA), 1, "opened as it is");
    fs::write(&copy, "two").unwrap();
    front(&mut d);
    answered_times(&fake, &mut d, PUT, 2);
    assert_eq!(
        saved(&fake),
        [sent("one", FIRST), sent("two", FIRST + 1000)]
    );
    // And once Files has read a time older than the last save made.
    d.keys("g");
    answered_times(&fake, &mut d, ROOT, 2);
    fs::write(&copy, "three").unwrap();
    front(&mut d);
    answered_times(&fake, &mut d, PUT, 3);
    assert_eq!(open(&mut d, "e"), copy);
    fs::write(&copy, "four").unwrap();
    front(&mut d);
    answered_times(&fake, &mut d, PUT, 4);
    assert_eq!(count(&fake, MEDIA), 1);
    assert_eq!(
        saved(&fake),
        [
            sent("one", FIRST),
            sent("two", FIRST + 1000),
            sent("three", FIRST + 2000),
            sent("four", FIRST + 3000)
        ]
    );
}

#[test]
fn a_file_named_as_the_note_beside_a_copy_is_not_opened() {
    let fake = server(state(b"first\n"));
    let scratch = Scratch::new("save-note-name");
    let (mut d, app) = files(&fake, &scratch);
    d.keys("down\ndown\ne");
    toasted(&mut d, &note(&app, "files.unsavable", ".base"));
    assert!(fake.requests().iter().all(|r| !r.contains("signed-url")));
}

#[test]
fn edits_kept_at_once_are_told_one_after_the_other() {
    let server_state = state(b"first\n");
    let fake = server(server_state.clone());
    let scratch = Scratch::new("save-two-kept");
    let (mut d, app) = files(&fake, &scratch);
    let notes = open(&mut d, "e");
    let other = open(&mut d, "down\ne");
    fs::write(&notes, "mine").unwrap();
    fs::write(&other, "mine too").unwrap();
    server_state.lock().unwrap().time += 5000;
    front(&mut d);
    answered_times(&fake, &mut d, PUT, 2);
    let kept_at = |name: &str| kept(&scratch, name);
    let until = Instant::now() + Duration::from_secs(10);
    while app.borrow().kept.len() < 2 {
        assert!(Instant::now() < until);
        d.pump(10);
    }
    let order = if app.borrow().kept[0].1.contains("notes.txt") {
        ["notes.txt", "other.txt"]
    } else {
        ["other.txt", "notes.txt"]
    };
    for name in order {
        told(&mut d, &app, "files.changedThere", &kept_at(name));
    }
    assert_eq!(d.dialog(), None);
    assert!(app.borrow().kept.is_empty());
    assert_eq!(fs::read(kept_at("notes.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(kept_at("other.txt")).unwrap(), b"mine too");
}

#[test]
fn a_kept_edit_is_told_whole_on_either_screen() {
    for height in [170, 240] {
        let fake = server(state(b"first\n"));
        let (mut d, app) = files_at(&fake, height);
        let title = app.borrow().tr("files.changedThere");
        let line = app.borrow().tr_with(
            "files.keptLine",
            darkwire_i18n::args![
                "folder" => "~/.local/share/darkwire/kept",
                "kept" => "meeting-notes (2).md",
            ],
        );
        app.borrow_mut().kept.push((title.clone(), line));
        front(&mut d);
        let until = Instant::now() + Duration::from_secs(10);
        while d.dialog().map(|(t, _)| t) != Some(title.as_str()) {
            assert!(Instant::now() < until);
            d.pump(10);
        }
        assert_eq!(d.lint(), Vec::<String>::new(), "at {height}");
    }
}

#[test]
fn a_notice_never_takes_the_place_of_a_question_already_asked() {
    let fake = server(state(b"first\n"));
    let (mut d, app) = files_at(&fake, 170);
    d.keys("n");
    let asked = d.dialog().unwrap().0.to_owned();
    let title = app.borrow().tr("files.changedThere");
    app.borrow_mut().kept.push((title, "line".to_owned()));
    front(&mut d);
    answered_times(
        &fake,
        &mut d,
        "GET /api/sessions?limit=30&excludeOrigin=subagent",
        2,
    );
    d.pump(50);
    assert_eq!(d.dialog().map(|(t, _)| t), Some(asked.as_str()));
    assert_eq!(app.borrow().kept.len(), 1, "still to tell");
}
