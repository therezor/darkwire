//! Notifications and Automation from the list: their rows, what each
//! command asks the server, and the chat a row names.

use std::time::{Duration, Instant};

use darkwire_cardputer::app::{App, Memory, Shared, Status};
use darkwire_cardputer::net::sock::{Addr, Target};
use darkwire_cardputer::pages::notifications::Notifications;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use crate::flows::{UNAUTHORIZED, at_login, signed_in, signed_in_at, wait};

fn notification(id: &str, title: &str, read: bool, level: &str, chat: Option<&str>) -> Value {
    json!({
        "id": id, "title": title, "body": format!("{title}, in full."), "level": level,
        "createdAtMs": 1, "readAtMs": read.then_some(2), "sessionKey": chat,
    })
}

fn job(id: &str, name: &str, enabled: bool, runs: u64, next: u64) -> Value {
    json!({
        "id": id, "name": name,
        "schedule": {"kind": "every", "everyMs": 300_000},
        "payload": {"kind": "scheduled", "message": "Check the build."},
        "state": {"nextRunAtMs": next, "lastRunAtMs": 1, "lastStatus": "ok", "lastError": "", "runCount": runs},
        "enabled": enabled, "createdAtMs": 1, "updatedAtMs": 1, "deleteAfterRun": false,
    })
}

fn run(id: &str, status: &str, chat: Option<&str>) -> Value {
    json!({
        "id": id, "jobId": "j1", "startedAtMs": 1, "finishedAtMs": 2_001, "status": status,
        "output": "All good.", "sessionKey": chat, "warnings": ["Output was long."],
    })
}

/// The list's server, with notifications and jobs. A request whose line
/// starts `refused` is refused.
pub(crate) fn server(refused: &'static str) -> Fake {
    Fake::start(move |method, path| {
        let ok = |body: Value| Reply::Http(200, body.to_string());
        if !refused.is_empty() && format!("{method} {path}").starts_with(refused) {
            return Reply::Http(401, UNAUTHORIZED.to_owned());
        }
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => ok(json!({"sessions": [{
                "key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2,
            }], "total": 1})),
            ("GET", p) if p.starts_with("/api/sessions/s1/messages?") => {
                ok(json!({"sessionKey": "s1", "messages": []}))
            }
            ("GET", "/api/sessions/s1") => ok(json!({
                "key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2,
            })),
            ("GET", "/api/notifications?limit=1") => ok(json!({
                "notifications": [], "unreadCount": 1, "total": 3,
            })),
            ("GET", "/api/notifications?limit=30") => ok(json!({
                "notifications": [
                    notification("n1", "Build finished", false, "success", Some("s1")),
                    notification("n2", "Build failed", true, "error", Some("gone")),
                ],
                "unreadCount": 1, "nextCursor": "c2", "total": 3,
            })),
            ("GET", "/api/notifications?limit=30&cursor=c2") => ok(json!({
                "notifications": [notification("n3", "Third", true, "warning", None)],
                "unreadCount": 1, "total": 3,
            })),
            ("POST", "/api/notifications/n1/read") => {
                ok(notification("n1", "Build finished", true, "success", Some("s1")))
            }
            ("POST", "/api/notifications/read") => {
                std::thread::sleep(std::time::Duration::from_millis(300));
                Reply::Http(204, String::new())
            }
            ("DELETE", "/api/notifications/n1" | "/api/notifications/n2" | "/api/notifications" | "/api/automation/jobs/j2") => {
                Reply::Http(204, String::new())
            }
            ("GET", "/api/automation/jobs") => ok(json!({"jobs": [
                job("j1", "Nightly", true, 3, 300_001),
                job("j2", "Paused", false, 0, 0),
                job("j3", "Busy", true, 1, 0),
            ]})),
            ("POST", "/api/automation/jobs/j1/run") => {
                std::thread::sleep(std::time::Duration::from_millis(300));
                Reply::Http(
                202,
                json!({"id": "r9", "jobId": "j1", "startedAtMs": 1, "status": "pending"}).to_string(),
            )
            }
            ("POST", "/api/automation/jobs/j3/run") => Reply::Http(
                409,
                json!({"error": {"kind": "conflict", "message": "\"Busy\" is already running.", "retryable": false}})
                    .to_string(),
            ),
            ("PATCH", "/api/automation/jobs/j1") => ok(job("j1", "Nightly", false, 3, 0)),
            ("GET", "/api/automation/jobs/j1/runs?limit=10&clip=4096") => ok(json!({
                "runs": [run("r1", "ok", Some("s1")), run("r2", "error", None)],
                "nextCursor": "rc2", "total": 3,
            })),
            ("GET", "/api/automation/jobs/j1/runs?limit=10&clip=4096&cursor=rc2") => ok(json!({
                "runs": [run("r3", "skipped", None)], "total": 3,
            })),
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

/// Presses `keys`, which open a page or read rows, and pumps until the
/// answer is drawn. The keys alone never poll, so the first frame is the
/// one before the answer.
pub(crate) fn shown(d: &mut Driver, keys: &str) {
    d.keys(keys);
    let before = d.frame().pixels().to_vec();
    let until = Instant::now() + Duration::from_secs(10);
    while d.frame().pixels() == before.as_slice() {
        assert!(Instant::now() < until, "{keys:?} was never answered");
        d.pump(10);
    }
}

/// Pumps until `fake` has heard a request starting `line`.
pub(crate) fn heard(fake: &Fake, d: &mut Driver, line: &str) {
    let until = Instant::now() + Duration::from_secs(10);
    while !fake.requests().iter().any(|r| r.starts_with(line)) {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
}

/// Pumps until every request `line` asked has been answered and taken in.
/// Pages ignore keys while a request is out, and the busy card cannot say
/// so: it shows only after 300 ms.
pub(crate) fn answered(fake: &Fake, d: &mut Driver, line: &str) {
    heard(fake, d, line);
    let asked = || fake.requests().iter().filter(|r| *r == line).count();
    let until = Instant::now() + Duration::from_secs(10);
    while fake.answered(line) < asked() {
        assert!(Instant::now() < until, "{line} was never answered");
        d.pump(10);
    }
    d.pump(50);
}

/// Pumps until the toast says `text`. An earlier one may still be up.
pub(crate) fn toasted(d: &mut Driver, text: &str) {
    let until = Instant::now() + Duration::from_secs(10);
    while d.toast() != Some(text) {
        assert!(Instant::now() < until, "{:?}, not {text:?}", d.toast());
        d.pump(10);
    }
}

/// Holds a dialog's red chip on 7 long enough to say yes.
pub(crate) fn hold_yes(d: &mut Driver) {
    d.keys("down 7");
    d.wait(800);
    d.keys("up 7");
}

pub(crate) fn lint(d: &mut Driver, what: &str) {
    d.frame();
    assert_eq!(d.lint(), Vec::<String>::new(), "{what}");
}

/// Pumps until the list has opened `s1` over itself.
pub(crate) fn opened_s1(d: &mut Driver, app: &Shared) {
    wait(d, app, "the chat", |a| {
        a.opening.is_none() && a.store.transcript.as_ref().is_some_and(|t| t.key == "s1")
    });
    assert_eq!(d.depth(), 2, "the list and the chat");
    assert_eq!(d.title(), "First");
    assert_eq!(app.borrow().depth, 1, "every page above counted itself out");
}

#[test]
fn the_list_shows_the_unread_count_and_a_notification_frame_reads_it_again() {
    let fake = server("");
    let (mut d, app) = signed_in(&fake);
    wait(&mut d, &app, "the count", |a| a.unread == Some(1));
    d.frame();
    assert_eq!(d.status().as_deref(), Some("1 unread"));
    let counts = |fake: &Fake| {
        fake.requests()
            .iter()
            .filter(|r| *r == "GET /api/notifications?limit=1")
            .count()
    };
    assert_eq!(counts(&fake), 1);
    fake.send(
        &json!({
            "type": "notification", "seq": 1, "id": "n4", "title": "Done", "body": "",
            "level": "info", "createdAtMs": 3,
        })
        .to_string(),
    );
    let until = Instant::now() + Duration::from_secs(10);
    while counts(&fake) < 2 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    assert!(d.notices().iter().any(|n| n.title == "Done"));
}

#[test]
fn reading_one_marks_it_read_and_counts_the_bell_down() {
    let fake = server("");
    let (mut d, app) = signed_in(&fake);
    shown(&mut d, "b");
    d.keys("enter");
    assert_eq!(d.depth(), 3, "the notification over the page");
    assert_eq!(d.title(), "Build finished");
    heard(&fake, &mut d, "POST /api/notifications/n1/read");
    wait(&mut d, &app, "the count down", |a| a.unread == Some(0));
    d.keys("esc\nesc");
    assert_eq!(d.depth(), 1);
    d.frame();
    assert_eq!(d.status(), None, "nothing unread");
}

#[test]
fn read_all_delete_and_clear_all_ask_the_server() {
    let fake = server("");
    let (mut d, app) = signed_in(&fake);
    shown(&mut d, "b");
    d.keys("a");
    heard(&fake, &mut d, "POST /api/notifications/read");
    wait(&mut d, &app, "all read", |a| a.unread == Some(0));
    d.keys("down\nd");
    heard(&fake, &mut d, "DELETE /api/notifications/n2");
    let text = app.borrow().tr("notifications.deleted");
    toasted(&mut d, &text);
    d.keys("e");
    assert!(d.dialog().is_some());
    hold_yes(&mut d);
    let until = Instant::now() + Duration::from_secs(10);
    while !fake
        .requests()
        .iter()
        .any(|r| r == "DELETE /api/notifications")
    {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    let text = app.borrow().tr("notifications.cleared");
    toasted(&mut d, &text);
    assert_eq!(d.depth(), 2, "the page stays");
}

#[test]
fn a_notification_opens_its_chat_from_the_list_or_read_whole() {
    let fake = server("");
    let (mut d, app) = signed_in(&fake);
    shown(&mut d, "b");
    d.keys("o");
    opened_s1(&mut d, &app);

    d.keys("esc");
    assert_eq!(d.depth(), 1);
    app.borrow_mut().store.transcript = None;
    shown(&mut d, "b");
    d.keys("enter");
    assert_eq!(d.depth(), 3);
    d.keys("o");
    opened_s1(&mut d, &app);
}

#[test]
fn a_chat_that_is_gone_says_so_and_the_page_stays() {
    let fake = server("");
    let (mut d, app) = signed_in(&fake);
    shown(&mut d, "b");
    d.keys("down\no");
    heard(&fake, &mut d, "GET /api/sessions/gone");
    let text = app.borrow().tr("notifications.gone");
    toasted(&mut d, &text);
    assert_eq!(d.depth(), 2);
    assert!(app.borrow().opening.is_none());
}

#[test]
fn the_next_page_of_notifications_loads_at_the_last_row() {
    let fake = server("");
    // Tall enough that the next page's row is on screen.
    let (mut d, _app) = signed_in_at(&fake, 240);
    shown(&mut d, "b");
    shown(&mut d, "down");
    heard(&fake, &mut d, "GET /api/notifications?limit=30&cursor=c2");
    d.keys("down\nenter");
    assert_eq!(d.title(), "Third");
}

#[test]
fn notifications_a_notification_and_clear_all_fit_both_screens() {
    for h in [170, 240] {
        let fake = server("");
        let (mut d, app) = signed_in_at(&fake, h);
        wait(&mut d, &app, "the count", |a| a.unread == Some(1));
        lint(&mut d, "the list with its bell");
        shown(&mut d, "b");
        lint(&mut d, "notifications");
        d.keys("enter");
        lint(&mut d, "a notification");
        d.keys("esc\ne");
        assert!(d.dialog().is_some());
        lint(&mut d, "clear all");
    }
}

#[test]
fn a_refusal_on_the_list_or_on_a_chat_to_open_lands_on_login() {
    for refused in ["GET /api/notifications?limit=30", "GET /api/sessions/s1"] {
        let fake = server(refused);
        let (mut d, app) = signed_in(&fake);
        if refused.contains("sessions") {
            shown(&mut d, "b");
            d.keys("o");
        } else {
            d.keys("b");
        }
        wait(&mut d, &app, "the refusal", |a| {
            a.status == Status::SignedOut
        });
        at_login(&mut d, &app);
        assert!(app.borrow().opening.is_none(), "{refused}");
    }
}

/// A 4401 close with `fake`'s app as it is: the pages close to Login.
pub(crate) fn closed_to_login(fake: &Fake, d: &mut Driver, app: &Shared) {
    fake.close(4401);
    wait(d, app, "the close", |a| a.status == Status::SignedOut);
    at_login(d, app);
    assert!(d.dialog().is_none());
    assert!(app.borrow().unread.is_none());
}

#[test]
fn a_sign_out_close_over_notifications_a_notification_or_clear_all_lands_on_login() {
    for (keys, depth, dialog) in [("", 2, false), ("enter", 3, false), ("e", 2, true)] {
        let fake = server("");
        let (mut d, app) = signed_in(&fake);
        shown(&mut d, "b");
        d.keys(keys);
        assert_eq!(
            (d.depth(), d.dialog().is_some()),
            (depth, dialog),
            "{keys:?}"
        );
        closed_to_login(&fake, &mut d, &app);
    }
}

/// Clear all's dialog, over two loaded rows of `total` on the server.
fn clear_asked(total: u64) -> Vec<u16> {
    let fake = Fake::start(move |_, path| {
        let page = json!({
            "notifications": [
                notification("n1", "Build finished", false, "success", None),
                notification("n2", "Build failed", true, "error", None),
            ],
            "unreadCount": 1, "nextCursor": "c2", "total": total,
        });
        if path == "/api/notifications?limit=30" {
            Reply::Http(200, page.to_string())
        } else {
            Reply::Http(404, "{}".to_owned())
        }
    });
    let app = App::new(Box::new(Memory::default())).shared();
    {
        let mut a = app.borrow_mut();
        a.server = Target::parse(&format!("http://127.0.0.1:{}", fake.port));
        a.addr = Some(Addr::Tcp(([127, 0, 0, 1], fake.port).into()));
        a.token = Some("token".to_owned());
    }
    let mut d = Driver::sized(Notifications::new(app), 320, 170);
    let loading = d.frame().pixels().to_vec();
    let until = Instant::now() + Duration::from_secs(10);
    while d.frame().pixels() == loading.as_slice() {
        assert!(Instant::now() < until, "the rows never came");
        d.pump(10);
    }
    d.keys("e");
    assert!(d.dialog().is_some());
    d.frame().pixels().to_vec()
}

#[test]
fn clear_all_counts_every_notification_the_server_holds() {
    // Two rows loaded either way; only the server's total differs.
    assert_ne!(clear_asked(3), clear_asked(2));
}

#[test]
fn deleting_every_loaded_row_reads_the_next_page() {
    let fake = server("");
    let (mut d, app) = signed_in(&fake);
    shown(&mut d, "b");
    d.keys("d");
    let deleted = app.borrow().tr("notifications.deleted");
    toasted(&mut d, &deleted);
    d.keys("d");
    heard(&fake, &mut d, "DELETE /api/notifications/n2");
    heard(&fake, &mut d, "GET /api/notifications?limit=30&cursor=c2");
}

#[test]
fn a_change_cut_off_by_esc_has_the_list_count_again() {
    const COUNT: &str = "GET /api/notifications?limit=1";
    let fake = server("");
    let (mut d, app) = signed_in(&fake);
    wait(&mut d, &app, "the count", |a| a.unread.is_some());
    shown(&mut d, "b");
    d.keys("a");
    heard(&fake, &mut d, "POST /api/notifications/read");
    let before = crate::pages_files::count(&fake, COUNT);
    d.keys("esc");
    let until = Instant::now() + Duration::from_secs(10);
    while crate::pages_files::count(&fake, COUNT) == before {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
}
