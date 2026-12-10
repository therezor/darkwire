//! Account from the list: the password change and the token it swaps, the
//! timezone search, and signing out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use darkwire_cardputer::app::{Shared, Status};
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use crate::flows::{UNAUTHORIZED, at_login, signed_in, signed_in_at, wait};
use crate::pages_notifications::{answered, closed_to_login, heard, lint, shown, toasted};

/// What the password route answers.
#[derive(Clone, Copy)]
enum Change {
    Done,
    /// A wrong current password: the session still holds.
    Wrong,
    /// The session died: `/api/auth/me` refuses from then on.
    Dead,
    Throttled,
    /// A 200 with no session: every session went with the old password.
    NoCookie,
    /// As `Done`, 300 ms late.
    Slow,
}

/// What `/api/auth/me` answers.
#[derive(Clone, Copy, PartialEq)]
enum Me {
    Signed,
    /// Authentication is off: no password to change.
    Open,
    Refused,
    Down,
}

const ZONE: &str = "UTC";
const LONG_ZONE: &str = "America/Argentina/ComodRivadavia";

fn server(change: Change, me: Me, zone: &'static str) -> Fake {
    let dead = Arc::new(AtomicBool::new(false));
    Fake::start(move |method, path| {
        let ok = |body: Value| Reply::Http(200, body.to_string());
        let refused = || Reply::Http(401, UNAUTHORIZED.to_owned());
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => ok(json!({"sessions": [{
                "key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2,
            }], "total": 1})),
            ("GET", "/api/notifications?limit=1") => {
                ok(json!({"notifications": [], "unreadCount": 0, "total": 0}))
            }
            ("GET", "/api/auth/me" | "/api/settings")
                if dead.load(Ordering::SeqCst) || me == Me::Refused =>
            {
                refused()
            }
            ("GET", "/api/auth/me") if me == Me::Down => Reply::Http(
                500,
                json!({"error": {"kind": "internal", "message": "The store is locked", "retryable": true}})
                    .to_string(),
            ),
            ("GET", "/api/auth/me") => {
                let auth = me == Me::Signed;
                ok(json!({
                    "authenticated": true, "authEnabled": auth,
                    "expiresAtMs": 3_600_000_u64 * 24 * 30, "username": auth.then_some("darkwire"),
                }))
            }
            ("GET", "/api/settings") => ok(json!({"config": {"ui": {"timezone": zone}}})),
            ("PATCH", "/api/settings") => ok(json!({})),
            ("POST", "/api/setup/password") => match change {
                Change::Done => Reply::Session("fresh"),
                Change::Slow => {
                    std::thread::sleep(Duration::from_millis(300));
                    Reply::Session("fresh")
                }
                Change::Wrong => refused(),
                Change::Dead => {
                    dead.store(true, Ordering::SeqCst);
                    refused()
                }
                Change::NoCookie => ok(json!({})),
                Change::Throttled => Reply::Http(
                    429,
                    json!({"error": {"kind": "rate_limited", "message": "Slow down", "retryable": true}})
                        .to_string(),
                ),
            },
            ("POST", "/api/auth/logout") => Reply::Http(204, String::new()),
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

fn plain() -> Fake {
    server(Change::Done, Me::Signed, ZONE)
}

const OLD: &str = "the old password";
const NEW: &str = "a new long password";

/// Account open, its rows drawn.
fn account(fake: &Fake) -> (Driver, Shared) {
    account_at(fake, 170)
}

fn account_at(fake: &Fake, h: i32) -> (Driver, Shared) {
    let (mut d, app) = signed_in_at(fake, h);
    shown(&mut d, "u");
    assert_eq!(d.title(), app.borrow().tr("account.title"));
    answered(fake, &mut d, "GET /api/settings");
    (d, app)
}

/// Through the four dialogs with `name` typed over the one there.
fn change_password(d: &mut Driver, name: Option<&str>) {
    d.keys("p");
    if let Some(name) = name {
        d.keys(&"backspace\n".repeat(8));
        d.keys(&format!("type {name}"));
    }
    d.keys(&format!(
        "enter\ntype {OLD}\nenter\ntype {NEW}\nenter\ntype {NEW}\nenter"
    ));
}

fn error(d: &Driver) -> Option<String> {
    d.dialog().and_then(|(_, why)| why).map(str::to_owned)
}

fn patches(fake: &Fake) -> usize {
    fake.requests()
        .iter()
        .filter(|r| *r == "PATCH /api/settings")
        .count()
}

fn saved_user(d: &Driver) -> Option<String> {
    // The driver keeps the settings file beside its home.
    let path = d.home().with_file_name("config.json");
    let config: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    config["darkwire"]["user"].as_str().map(str::to_owned)
}

#[test]
fn keys_while_a_password_is_changed_do_nothing() {
    let fake = server(Change::Slow, Me::Signed, ZONE);
    let (mut d, app) = account(&fake);
    change_password(&mut d, None);
    heard(&fake, &mut d, "POST /api/setup/password");
    d.keys("enter\np");
    assert!(d.dialog().is_none(), "no second change begun");
    let text = app.borrow().tr("account.changed");
    toasted(&mut d, &text);
}

#[test]
fn a_new_password_keeps_the_token_the_answer_carries() {
    let fake = plain();
    let (mut d, app) = account(&fake);
    change_password(&mut d, None);
    heard(&fake, &mut d, "POST /api/setup/password");
    let text = app.borrow().tr("account.changed");
    toasted(&mut d, &text);
    assert_eq!(
        fake.body("POST /api/setup/password"),
        Some(json!({"password": NEW, "currentPassword": OLD})),
        "the name was left alone, so it is not sent"
    );
    assert_eq!(app.borrow().token.as_deref(), Some("fresh"));
    assert_eq!(app.borrow().status, Status::Online);
    assert_eq!(d.depth(), 2, "the page stays");
}

#[test]
fn a_new_name_is_folded_checked_sent_and_kept_for_the_next_sign_in() {
    let fake = plain();
    let (mut d, app) = account(&fake);
    d.keys("p");
    d.keys(&"backspace\n".repeat(8));
    d.keys("type Ops!\nenter");
    assert_eq!(error(&d), Some(app.borrow().tr("password.badName")));
    d.keys("esc");
    change_password(&mut d, Some("Ops"));
    heard(&fake, &mut d, "POST /api/setup/password");
    let text = app.borrow().tr("account.changed");
    toasted(&mut d, &text);
    assert_eq!(
        fake.body("POST /api/setup/password")
            .map(|b| b["username"].clone()),
        Some(json!("ops")),
        "the server folds the case too"
    );
    assert_eq!(saved_user(&d).as_deref(), Some("ops"));
}

#[test]
fn a_short_or_mismatched_password_asks_again_and_sends_nothing() {
    let fake = plain();
    let (mut d, app) = account(&fake);
    d.keys(&format!("p\nenter\ntype {OLD}\nenter\ntype short\nenter"));
    let short = app
        .borrow()
        .tr_with("password.short", darkwire_i18n::args!["min" => 12_usize]);
    assert_eq!(error(&d), Some(short));
    d.keys(&format!("type {NEW}\nenter\ntype {NEW}x\nenter"));
    assert_eq!(error(&d), Some(app.borrow().tr("password.mismatch")));
    d.keys("esc");
    d.pump(50);
    assert!(d.dialog().is_none());
    assert!(
        !fake
            .requests()
            .iter()
            .any(|r| r.starts_with("POST /api/setup")),
        "{:?}",
        fake.requests()
    );
}

#[test]
fn a_wrong_current_password_or_the_throttle_is_a_toast_and_the_session_stays() {
    for (change, key) in [
        (Change::Wrong, "account.wrong"),
        (Change::Throttled, "login.throttled"),
    ] {
        let fake = server(change, Me::Signed, ZONE);
        let (mut d, app) = account(&fake);
        change_password(&mut d, None);
        let text = app.borrow().tr(key);
        toasted(&mut d, &text);
        let a = app.borrow();
        assert_eq!(a.token.as_deref(), Some("token"), "{key}");
        assert_eq!(a.status, Status::Online, "{key}");
        drop(a);
        assert_eq!(d.depth(), 2, "{key}");
    }
}

#[test]
fn a_refused_password_change_with_a_dead_session_lands_on_login() {
    for change in [Change::Dead, Change::NoCookie] {
        let fake = server(change, Me::Signed, ZONE);
        let (mut d, app) = account(&fake);
        change_password(&mut d, None);
        wait(&mut d, &app, "the refusal", |a| {
            a.status == Status::SignedOut
        });
        at_login(&mut d, &app);
    }
}

#[test]
fn a_dead_session_on_opening_account_lands_on_login_once() {
    let fake = server(Change::Done, Me::Refused, ZONE);
    let (mut d, app) = signed_in(&fake);
    d.keys("u");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    d.pump(100);
    at_login(&mut d, &app);
    assert!(
        !fake.requests().iter().any(|r| r == "GET /api/settings"),
        "the settings wait for the session"
    );
}

#[test]
fn an_account_that_failed_to_load_says_why_and_its_keys_do_nothing() {
    let fake = server(Change::Done, Me::Down, ZONE);
    let (mut d, app) = signed_in(&fake);
    shown(&mut d, "u");
    d.keys("p\nt\ndown\ndown\ndown\ndown\nenter");
    d.pump(100);
    assert!(d.dialog().is_none());
    assert_eq!(d.depth(), 2);
    assert_eq!(d.title(), app.borrow().tr("account.title"), "still Account");
    assert_eq!(app.borrow().status, Status::Online, "not signed out");
}

#[test]
fn without_a_password_there_is_nothing_to_change() {
    let fake = server(Change::Done, Me::Open, ZONE);
    let (mut d, _app) = account(&fake);
    for keys in ["p", "enter", "down\nenter"] {
        d.keys(keys);
        d.pump(20);
        assert!(d.dialog().is_none(), "{keys:?}");
    }
}

#[test]
fn a_timezone_is_found_by_part_of_its_name() {
    let fake = plain();
    let (mut d, app) = account(&fake);
    d.keys("t\ntype qqqq\nenter");
    let none = app
        .borrow()
        .tr_with("account.noZone", darkwire_i18n::args!["query" => "qqqq"]);
    assert_eq!(error(&d), Some(none));

    // The zone already set: nothing to send.
    d.keys("esc\nt\ntype utc\nenter");
    d.pump(100);
    assert_eq!(patches(&fake), 0);

    d.keys("t\ntype kyiv\nenter");
    heard(&fake, &mut d, "PATCH /api/settings");
    assert_eq!(
        fake.body("PATCH /api/settings"),
        Some(json!({"ui": {"timezone": "Europe/Kyiv"}}))
    );
    let set = app.borrow().tr_with(
        "account.zoneSet",
        darkwire_i18n::args!["zone" => "Europe/Kyiv"],
    );
    toasted(&mut d, &set);

    // More than one match: a list to pick from.
    d.keys("t\ntype new york\nenter");
    assert_eq!(d.depth(), 2, "one match is set at once");
    let until = Instant::now() + Duration::from_secs(10);
    while fake.answered("PATCH /api/settings") < 2 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.pump(50);
    d.keys("t\ntype dakota\nenter");
    assert_eq!(d.depth(), 3, "the matches");
    d.keys("enter");
    let until = Instant::now() + Duration::from_secs(10);
    while patches(&fake) < 3 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    assert_eq!(d.depth(), 2);
}

#[test]
fn sign_out_closes_account_and_the_list_signs_out() {
    let fake = plain();
    let (mut d, app) = account(&fake);
    d.keys("down\ndown\ndown\ndown\nenter");
    heard(&fake, &mut d, "POST /api/auth/logout");
    at_login(&mut d, &app);
    assert!(!app.borrow().signing_out);
}

#[test]
fn a_sign_out_close_over_account_its_dialog_or_the_zones_lands_on_login() {
    for (keys, depth, dialog) in [
        ("", 2, false),
        ("p", 2, true),
        ("t\ntype dakota\nenter", 3, false),
    ] {
        let fake = plain();
        let (mut d, app) = account(&fake);
        d.keys(keys);
        assert_eq!(
            (d.depth(), d.dialog().is_some()),
            (depth, dialog),
            "{keys:?}"
        );
        closed_to_login(&fake, &mut d, &app);
    }
}

#[test]
fn account_its_dialogs_and_their_errors_fit_both_screens() {
    for h in [170, 240] {
        let fake = server(Change::Done, Me::Signed, LONG_ZONE);
        let (mut d, app) = account_at(&fake, h);
        lint(&mut d, "account with a long zone");
        d.keys("p");
        lint(&mut d, "the name");
        d.keys(&"backspace\n".repeat(8));
        d.keys("type Ops!\nenter");
        lint(&mut d, "a bad name");
        d.keys("esc\np\nenter");
        lint(&mut d, "the current password");
        d.keys(&format!("type {OLD}\nenter"));
        lint(&mut d, "the new password");
        d.keys("type short\nenter");
        lint(&mut d, "too short");
        d.keys(&format!("type {NEW}\nenter\ntype {NEW}x\nenter"));
        lint(&mut d, "a mismatch");
        d.keys("esc\nt");
        lint(&mut d, "the timezone search");
        d.keys("type qqqq\nenter");
        lint(&mut d, "no zone");
        d.keys("esc\nt\ntype dakota\nenter");
        lint(&mut d, "the matches");
        d.keys("esc\nt\ntype kyiv\nenter");
        let set = app.borrow().tr_with(
            "account.zoneSet",
            darkwire_i18n::args!["zone" => "Europe/Kyiv"],
        );
        toasted(&mut d, &set);
        lint(&mut d, "the zone set");

        for me in [Me::Open, Me::Down] {
            let fake = server(Change::Done, me, ZONE);
            let (mut d, _app) = signed_in_at(&fake, h);
            shown(&mut d, "u");
            d.pump(50);
            lint(&mut d, "no password, or a failed load");
        }
    }
}
