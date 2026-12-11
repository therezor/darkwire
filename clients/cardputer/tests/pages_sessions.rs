//! The chat list's search, and its check on the workspace new chats start in.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use darkwire_cardputer::app::Status;
use gh0st_app::testing::Driver;
use serde_json::json;

use crate::fake::{Fake, Reply};
use crate::flows::{UNAUTHORIZED, at_login, signed_in, signed_in_at, wait};
use crate::pages_notifications::answered as replied;

fn chats(keys: &[&str], next: Option<&str>) -> String {
    let rows: Vec<_> = keys
        .iter()
        .map(|key| json!({"key": key, "title": key, "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2}))
        .collect();
    json!({"sessions": rows, "total": rows.len(), "nextCursor": next}).to_string()
}

/// One chat, `s1`, and a search for each case: `plan` has two pages,
/// `slow` answers late, `boom` fails and `none` matches nothing.
fn server() -> Fake {
    Fake::start(|method, path| match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.contains("q=plan&cursor=c2") => Reply::Http(200, chats(&["p2"], None)),
        ("GET", p) if p.contains("q=plan") => Reply::Http(200, chats(&["p1"], Some("c2"))),
        ("GET", p) if p.contains("q=slow") => {
            std::thread::sleep(Duration::from_millis(300));
            Reply::Http(200, chats(&["late"], None))
        }
        ("GET", p) if p.contains("q=boom") => Reply::Http(
            500,
            json!({"error": {"code": "x", "message": "disk full"}}).to_string(),
        ),
        ("GET", p) if p.contains("q=none") => Reply::Http(200, chats(&[], None)),
        ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(200, chats(&["s1"], None)),
        ("GET", "/api/workspaces") => Reply::Http(
            200,
            json!({"workspaces": [{
                "id": "default", "name": "Default", "isDefault": true,
                "createdAtMs": 1, "updatedAtMs": 2, "sessionCount": 1,
            }]})
            .to_string(),
        ),
        ("GET", p) if p.starts_with("/api/sessions/") => Reply::Http(200, "{}".to_owned()),
        ("DELETE", "/api/sessions/s1") => {
            std::thread::sleep(Duration::from_millis(400));
            Reply::Http(200, "{}".to_owned())
        }
        _ => Reply::Http(404, "{}".to_owned()),
    })
}

fn find(d: &mut Driver, query: &str) {
    d.keys("/");
    assert!(d.dialog().is_some(), "/ asks what to find");
    d.keys(&format!("type {query}\nenter"));
    answered(d);
}

/// Pumps until the search's notice, drawn as it starts, gives way to its
/// answer.
fn answered(d: &mut Driver) {
    let searching = d.frame().pixels().to_vec();
    let until = Instant::now() + Duration::from_secs(10);
    while d.frame().pixels() == searching.as_slice() {
        assert!(Instant::now() < until, "the search was never answered");
        d.pump(10);
    }
}

/// Pumps until `fake` has heard a request holding `part`.
fn heard(fake: &Fake, d: &mut Driver, part: &str) {
    let until = Instant::now() + Duration::from_secs(10);
    while !fake.requests().iter().any(|r| r.contains(part)) {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
}

#[test]
fn a_search_shows_its_matches_pages_on_and_esc_brings_the_list_back() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    find(&mut d, "plan");
    let title = d.title();
    assert!(title.contains("plan"), "{title}");
    assert!(
        fake.requests()
            .iter()
            .any(|r| r.contains("&q=plan") && !r.contains("cursor")),
        "{:?}",
        fake.requests()
    );
    // The last match reads the next page.
    d.keys("down");
    heard(&fake, &mut d, "q=plan&cursor=c2");
    d.keys("esc");
    assert_eq!(d.depth(), 1);
    assert_eq!(d.title(), app.borrow().tr("home.title"));
    // And the first page is back: its newest chat is `s1`.
    d.keys("down\nenter");
    assert_eq!(app.borrow().store.transcript.as_ref().unwrap().key, "s1");
}

#[test]
fn a_match_opens_and_joins_the_list_so_its_title_reads_elsewhere() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    find(&mut d, "plan");
    d.keys("enter");
    assert_eq!(d.depth(), 2);
    let a = app.borrow();
    assert_eq!(a.store.transcript.as_ref().unwrap().key, "p1");
    assert!(a.sessions.iter().any(|s| s.key == "p1"));
}

#[test]
fn a_late_answer_to_an_older_search_is_dropped() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    d.keys("/\ntype slow\nenter\n/");
    d.keys("backspace\nbackspace\nbackspace\nbackspace\ntype plan\nenter");
    answered(&mut d);
    heard(&fake, &mut d, "q=slow");
    d.pump(400);
    d.keys("enter");
    assert_eq!(app.borrow().store.transcript.as_ref().unwrap().key, "p1");
}

#[test]
fn a_failed_search_says_why_where_an_empty_one_says_nothing_matched() {
    // `flip` fails once, then matches nothing: one title, two notices.
    let failed = Arc::new(AtomicBool::new(false));
    let fake = Fake::start({
        let failed = failed.clone();
        move |method, path| match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.contains("q=flip") && !failed.swap(true, Ordering::SeqCst) => {
                Reply::Http(
                    500,
                    json!({"error": {"code": "x", "message": "disk full"}}).to_string(),
                )
            }
            ("GET", p) if p.contains("q=flip") => Reply::Http(200, chats(&[], None)),
            ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(200, chats(&["s1"], None)),
            _ => Reply::Http(404, "{}".to_owned()),
        }
    });
    let (mut d, _) = signed_in(&fake);
    find(&mut d, "flip");
    assert!(d.toast().is_none(), "the reason is on the page");
    let broken = d.frame().pixels().to_vec();
    d.keys("g");
    answered(&mut d);
    assert_ne!(d.frame().pixels(), broken.as_slice());
}

#[test]
fn searching_fits_both_screens() {
    for query in ["plan", "boom", "none"] {
        for h in [170, 240] {
            let fake = server();
            let (mut d, _) = signed_in_at(&fake, h);
            find(&mut d, query);
            assert_eq!(d.lint(), Vec::<String>::new(), "{query} at 320x{h}");
        }
    }
}

#[test]
fn a_sign_out_with_the_find_dialog_up_says_so_then_opens_login() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    d.keys("/");
    assert!(d.dialog().is_some());
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    d.pump(50);
    let title = app.borrow().tr("status.signedOut");
    assert_eq!(d.dialog().map(|(t, _)| t.to_owned()), Some(title));
    d.keys("enter");
    at_login(&mut d, &app);
}

#[test]
fn a_refused_search_signs_out() {
    let fake = Fake::start(|method, path| match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.contains("q=") => Reply::Http(401, UNAUTHORIZED.to_owned()),
        ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(200, chats(&["s1"], None)),
        _ => Reply::Http(404, "{}".to_owned()),
    });
    let (mut d, app) = signed_in(&fake);
    d.keys("/\ntype plan\nenter");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
}

#[test]
fn a_chosen_workspace_gone_from_the_server_falls_back_when_the_list_loads() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    app.borrow_mut().workspace = "gone".to_owned();
    d.keys("g");
    heard(&fake, &mut d, "/api/workspaces");
    wait(&mut d, &app, "the fallback", |a| a.workspace == "default");
}

#[test]
fn the_default_workspace_costs_the_list_no_extra_read() {
    let fake = server();
    let (mut d, _) = signed_in(&fake);
    d.keys("g");
    d.pump(200);
    assert!(
        !fake.requests().iter().any(|r| r == "GET /api/workspaces"),
        "{:?}",
        fake.requests()
    );
}

#[test]
fn coming_back_to_a_shorter_search_keeps_the_selection_on_a_row() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    find(&mut d, "plan");
    d.keys("down");
    heard(&fake, &mut d, "cursor=c2");
    d.pump(100);
    d.keys("down\nenter");
    assert_eq!(app.borrow().store.transcript.as_ref().unwrap().key, "p2");
    // Back on the search, it reads its first page again: one row.
    d.keys("esc");
    assert_eq!(d.depth(), 1);
    d.pump(200);
    d.frame();
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("enter");
    assert_eq!(app.borrow().store.transcript.as_ref().unwrap().key, "p1");
}

fn list_reads(fake: &Fake) -> usize {
    fake.requests()
        .iter()
        .filter(|r| r.starts_with("GET /api/sessions?"))
        .count()
}

#[test]
fn a_list_read_cut_off_by_a_sign_out_is_made_again_after_signing_in() {
    let reads = Arc::new(AtomicUsize::new(0));
    let fake = Fake::start(move |method, path| match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => {
            if reads.fetch_add(1, Ordering::SeqCst) == 1 {
                std::thread::sleep(Duration::from_millis(300));
            }
            Reply::Http(200, chats(&["s1"], None))
        }
        ("GET", "/api/setup") => Reply::Http(200, json!({"required": false}).to_string()),
        ("POST", "/api/auth/login") => Reply::Session("again"),
        ("GET", "/api/status") => Reply::Http(200, json!({"configured": true}).to_string()),
        _ => Reply::Http(404, "{}".to_owned()),
    });
    let (mut d, app) = signed_in(&fake);
    d.keys("g");
    let until = Instant::now() + Duration::from_secs(10);
    while list_reads(&fake) < 2 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    at_login(&mut d, &app);
    replied(&fake, &mut d, "GET /api/setup");
    d.keys("enter\ntype ops\nenter\ntype a-long-enough-password\nenter");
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
    while list_reads(&fake) < 3 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
}

#[test]
fn a_chat_being_deleted_is_not_deleted_again_renamed_or_opened() {
    let fake = server();
    let (mut d, _app) = signed_in(&fake);
    d.keys("down\nd");
    crate::pages_files::hold_yes(&mut d);
    heard(&fake, &mut d, "DELETE /api/sessions/s1");
    d.keys("d");
    assert!(d.dialog().is_none(), "no second delete");
    d.keys("r");
    assert!(d.dialog().is_none(), "no rename either");
    d.keys("enter");
    assert_eq!(d.depth(), 1, "not opened");
    replied(&fake, &mut d, "DELETE /api/sessions/s1");
}

/// A server whose list answers `first` once, then late with `then`.
fn server_listing(first: Reply, then: fn() -> Reply) -> Fake {
    let once = Arc::new(std::sync::Mutex::new(Some(first)));
    Fake::start(move |method, path| match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => {
            if let Some(reply) = once.lock().unwrap().take() {
                return reply;
            }
            std::thread::sleep(Duration::from_millis(500));
            then()
        }
        _ => Reply::Http(404, "{}".to_owned()),
    })
}

#[test]
fn a_late_answer_from_the_server_left_behind_changes_nothing_on_the_new_one() {
    let old = server_listing(Reply::Http(200, chats(&["s1"], Some("c2"))), || {
        Reply::Http(401, UNAUTHORIZED.to_owned())
    });
    let new = server_listing(Reply::Http(200, chats(&["new"], None)), || {
        Reply::Http(200, chats(&["new"], None))
    });
    let (mut d, app) = signed_in(&old);
    let there = format!("http://127.0.0.1:{}", new.port);
    app.borrow_mut().vault.store(&there, "theirs");
    new.send(
        &json!({
            "type": "connected", "protocolVersion": 2, "sessionKey": "main",
            "serverTimeMs": 1, "lastSeq": 0, "epoch": "e",
        })
        .to_string(),
    );
    // The next page, still out when the server changes.
    d.keys("down\ndown\nenter\ndown");
    heard(&old, &mut d, "cursor=c2");
    let more = old.requests().pop().unwrap();
    d.keys("s\ndown\nenter");
    for _ in 0..40 {
        d.keys("backspace");
    }
    d.keys(&format!("type {there}\nenter"));
    wait(&mut d, &app, "the new list", |a| {
        a.status == Status::Online && a.sessions.iter().any(|s| s.key == "new")
    });
    replied(&old, &mut d, &more);
    d.pump(200);
    let a = app.borrow();
    assert_eq!(a.status, Status::Online, "not signed out by the old server");
    assert_eq!(a.token.as_deref(), Some("theirs"));
    assert!(a.sessions.iter().all(|s| s.key == "new"));
}

#[test]
fn a_chat_being_renamed_takes_no_other_change_and_its_neighbour_does() {
    let fake = Fake::start(|method, path| match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => {
            Reply::Http(200, chats(&["s1", "s2"], None))
        }
        ("PATCH", "/api/sessions/s1") => {
            std::thread::sleep(Duration::from_millis(400));
            Reply::Http(200, "{}".to_owned())
        }
        _ => Reply::Http(404, "{}".to_owned()),
    });
    let address = format!("http://127.0.0.1:{}", fake.port);
    let mut vault = darkwire_cardputer::app::Memory::default();
    darkwire_cardputer::app::Vault::store(&mut vault, &address, "token");
    let app = darkwire_cardputer::app::App::new(Box::new(vault)).shared();
    app.borrow_mut().server = darkwire_cardputer::net::sock::Target::parse(&address);
    fake.send(
        &json!({
            "type": "connected", "protocolVersion": 2, "sessionKey": "main",
            "serverTimeMs": 1, "lastSeq": 0, "epoch": "e",
        })
        .to_string(),
    );
    let mut d = Driver::sized(
        darkwire_cardputer::pages::sessions::Sessions::new(app.clone()),
        320,
        170,
    );
    wait(&mut d, &app, "the list", |a| {
        a.status == Status::Online && a.sessions.len() == 2
    });
    d.keys("down\nr\ntype !\nenter");
    heard(&fake, &mut d, "PATCH /api/sessions/s1");
    d.keys("r");
    assert!(d.dialog().is_none(), "no second rename");
    d.keys("d");
    assert!(d.dialog().is_none(), "no delete either");
    d.keys("down\nr");
    assert!(d.dialog().is_some(), "the next chat is not held up");
    d.keys("esc");
    replied(&fake, &mut d, "PATCH /api/sessions/s1");
}
