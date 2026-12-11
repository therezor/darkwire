//! The app the server on this device trusts: in with no token, Login never
//! shown, and an Account with nothing to sign out of.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use darkwire_cardputer::app::{App, Memory, Shared, Status};
use darkwire_cardputer::net::sock::Target;
use darkwire_cardputer::pages::sessions::Sessions;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use crate::flows::{UNAUTHORIZED, at_login, wait};
use crate::pages_notifications::{answered, lint, shown};

/// A server that trusts the app while the flag it returns holds, with a
/// password once one is set.
fn server(trusts: bool) -> (Fake, Arc<AtomicBool>) {
    let has_password = Arc::new(AtomicBool::new(false));
    let trust = Arc::new(AtomicBool::new(trusts));
    let trusting = trust.clone();
    let fake = Fake::start(move |method, path| {
        let trusts = trusting.load(Ordering::SeqCst);
        let ok = |body: Value| Reply::Http(200, body.to_string());
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => ok(json!({"sessions": [{
                "key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2,
            }], "total": 1})),
            ("GET", "/api/notifications?limit=1") => {
                ok(json!({"notifications": [], "unreadCount": 0, "total": 0}))
            }
            ("GET", "/api/status") => ok(json!({"configured": true})),
            ("GET", "/api/setup") => ok(json!({"required": false})),
            ("GET", "/api/auth/me") if trusts => ok(json!({
                "authenticated": true, "authEnabled": true, "username": "darkwire",
                "trusted": true, "hasPassword": has_password.load(Ordering::SeqCst),
            })),
            ("GET", "/api/auth/me") => Reply::Http(401, UNAUTHORIZED.to_owned()),
            ("GET", "/api/settings") => ok(json!({"config": {"ui": {"timezone": "UTC"}}})),
            ("POST", "/api/setup/password") => {
                has_password.store(true, Ordering::SeqCst);
                Reply::Session("fresh")
            }
            _ => Reply::Http(404, "{}".to_owned()),
        }
    });
    (fake, trust)
}

/// The app's first start against `fake`, with no token kept.
fn first_start(fake: &Fake) -> (Driver, Shared) {
    let address = format!("http://127.0.0.1:{}", fake.port);
    let app = App::new(Box::new(Memory::default())).shared();
    app.borrow_mut().server = Target::parse(&address);
    fake.send(
        &json!({
            "type": "connected", "protocolVersion": 2, "sessionKey": "main",
            "serverTimeMs": 1, "lastSeq": 0, "epoch": "e",
        })
        .to_string(),
    );
    let d = Driver::sized(Sessions::new(app.clone()), 320, 170);
    (d, app)
}

#[test]
fn the_trusted_app_goes_straight_to_its_chats_with_no_token() {
    let (fake, _) = server(true);
    let (mut d, app) = first_start(&fake);
    wait(&mut d, &app, "the list", |a| {
        a.status == Status::Online && a.sessions.len() == 1
    });
    assert_eq!(d.depth(), 1, "Login closed itself");
    assert!(app.borrow().trusted);
    assert_eq!(app.borrow().token, None);
    let head = fake.head("GET /api/sessions?").unwrap().to_lowercase();
    assert!(!head.contains("authorization"), "{head}");
}

#[test]
fn a_server_that_does_not_trust_the_app_keeps_login_open() {
    let (fake, _) = server(false);
    let (mut d, app) = first_start(&fake);
    answered(&fake, &mut d, "GET /api/auth/me");
    answered(&fake, &mut d, "GET /api/setup");
    at_login(&mut d, &app);
    assert!(!app.borrow().trusted);

    // An answer that lets the app in but claims no trust is not trust.
    let open = Fake::start(|method, path| match (method, path) {
        ("GET", "/api/auth/me") => Reply::Http(
            200,
            json!({"authenticated": true, "authEnabled": false}).to_string(),
        ),
        ("GET", "/api/setup") => Reply::Http(200, json!({"required": false}).to_string()),
        _ => Reply::Http(404, "{}".to_owned()),
    });
    let (mut d, app) = first_start(&open);
    answered(&open, &mut d, "GET /api/auth/me");
    answered(&open, &mut d, "GET /api/setup");
    at_login(&mut d, &app);
    assert!(!app.borrow().trusted);
}

/// A server with no chats, trusting the app or not, whose answer to `slow`
/// comes after a while.
fn slow(slow: &'static str, trusts: bool) -> Fake {
    Fake::start(move |method, path| {
        let ok = |body: Value| Reply::Http(200, body.to_string());
        if path == slow {
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => {
                ok(json!({"sessions": [], "total": 0}))
            }
            ("GET", "/api/notifications?limit=1") => {
                ok(json!({"notifications": [], "unreadCount": 0, "total": 0}))
            }
            ("GET", "/api/status") => ok(json!({"configured": true})),
            ("GET", "/api/setup") => ok(json!({"required": false})),
            ("GET", "/api/auth/me") if trusts => {
                ok(json!({"authenticated": true, "authEnabled": true, "trusted": true}))
            }
            ("GET", "/api/auth/me") => Reply::Http(401, UNAUTHORIZED.to_owned()),
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

#[test]
fn login_shows_no_form_while_the_server_may_still_trust_the_app() {
    let fake = slow("/api/auth/me", true);
    let (mut d, app) = first_start(&fake);
    let checking = app.borrow().tr("login.checking");
    crate::pages_notifications::heard(&fake, &mut d, "GET /api/auth/me");
    d.wait(400);
    assert_eq!(d.busy(), Some(checking.as_str()));
    answered(&fake, &mut d, "GET /api/auth/me");
    d.pump(100);
    assert_eq!(d.busy(), None);
    assert_eq!(d.depth(), 1, "Login closed itself");

    // Not trusted: the card goes once both reads are back, in either order,
    // and the form shows.
    for (first, last) in [
        ("/api/setup", "/api/auth/me"),
        ("/api/auth/me", "/api/setup"),
    ] {
        let fake = slow(last, false);
        let (mut d, app) = first_start(&fake);
        crate::pages_notifications::heard(&fake, &mut d, &format!("GET {last}"));
        answered(&fake, &mut d, &format!("GET {first}"));
        d.wait(400);
        assert_eq!(d.busy(), Some(checking.as_str()), "{first} alone keeps it");
        answered(&fake, &mut d, &format!("GET {last}"));
        d.pump(100);
        assert_eq!(d.busy(), None, "{last} last");
        at_login(&mut d, &app);
    }
}

#[test]
fn the_empty_list_names_the_key_that_starts_a_chat() {
    let fake = slow("", true);
    let (mut d, app) = first_start(&fake);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !(fake
        .requests()
        .iter()
        .any(|r| r.starts_with("GET /api/sessions?"))
        && fake.pending() == 0)
    {
        assert!(std::time::Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.pump(50);
    assert_eq!(d.depth(), 1);
    assert!(app.borrow().sessions.is_empty());
    let note = app.borrow().tr("sessions.emptyNote");
    let key = note
        .strip_prefix("Press ")
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("{note}"))
        .to_lowercase();
    d.keys(&key);
    assert_eq!(d.depth(), 2, "{note}");
    assert_eq!(d.title(), app.borrow().tr("sessions.untitled"));
}

#[test]
fn the_trusted_app_sets_the_first_password_with_no_current_one_and_cannot_sign_out() {
    let (fake, _) = server(true);
    let (mut d, app) = first_start(&fake);
    wait(&mut d, &app, "the list", |a| {
        a.status == Status::Online && a.sessions.len() == 1
    });
    shown(&mut d, "u");
    answered(&fake, &mut d, "GET /api/settings");
    lint(&mut d, "trusted account");

    // Sign out is off: the server would let the app straight back in.
    d.keys("down\ndown\ndown\ndown\nenter");
    d.pump(50);
    assert_eq!(d.title(), app.borrow().tr("account.title"));
    assert!(!app.borrow().signing_out);

    // The name, then the new password twice: no current one is asked.
    d.keys("up\nup\nup\nenter");
    d.keys("enter\ntype a new long password\nenter\ntype a new long password\nenter");
    answered(&fake, &mut d, "POST /api/setup/password");
    let body = fake.last_body("POST /api/setup/password").unwrap();
    assert_eq!(body["password"], json!("a new long password"));
    assert!(body.get("currentPassword").is_none(), "{body}");
    assert_eq!(app.borrow().token.as_deref(), Some("fresh"));
    answered(&fake, &mut d, "GET /api/auth/me");

    // With a password now, changing it takes the current one.
    d.keys("enter\nenter\ntype a new long password\nenter\ntype another long password\nenter\ntype another long password\nenter");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while fake.bodies("POST /api/setup/password").len() < 2 {
        assert!(std::time::Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    let body = fake.last_body("POST /api/setup/password").unwrap();
    assert_eq!(
        body["currentPassword"],
        json!("a new long password"),
        "{body}"
    );
}

#[test]
fn a_refused_socket_ends_the_trust_and_login_asks_again() {
    let (fake, trust) = server(true);
    let (mut d, app) = first_start(&fake);
    wait(&mut d, &app, "the list", |a| {
        a.status == Status::Online && a.sessions.len() == 1
    });
    let asked = fake.answered("GET /api/auth/me");
    // The server no longer trusts the app: its socket is closed as signed out,
    // and the next question about the app is refused.
    trust.store(false, Ordering::SeqCst);
    fake.close(4401);
    wait(&mut d, &app, "the sign-out", |a| !a.trusted);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while fake.answered("GET /api/auth/me") <= asked {
        assert!(std::time::Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.pump(50);
    at_login(&mut d, &app);
    assert!(!app.borrow().trusted);
}
