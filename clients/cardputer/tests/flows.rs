//! The pages against a scripted server: sign-outs from any depth, and a
//! frame too big to read.

use std::time::{Duration, Instant};

use darkwire_cardputer::app::{App, Memory, Shared, Status, Vault};
use darkwire_cardputer::net::sock::{Addr, Target};
use darkwire_cardputer::pages::run::Run;
use darkwire_cardputer::pages::sessions::Sessions;
use gh0st_app::testing::Driver;
use serde_json::json;

use crate::fake::{Fake, Reply};

const UNAUTHORIZED: &str =
    r#"{"error":{"kind":"unauthorized","message":"Signed out","retryable":false}}"#;

/// `s1`'s stored turn, newest first: a question, a step that reads a
/// file, and the answer.
fn stored() -> serde_json::Value {
    let row = |seq: u64, message: serde_json::Value| json!({"id": seq.to_string(), "sessionKey": "s1", "seq": seq, "createdAtMs": seq, "turnId": "t0", "message": message});
    json!([
        row(
            4,
            json!({"role": "assistant", "content": [{"type": "text", "text": "Done."}]})
        ),
        row(
            3,
            json!({"role": "tool", "toolCallId": "r", "name": "read", "content": "hello"})
        ),
        row(
            2,
            json!({
                "role": "assistant", "content": [{"type": "text", "text": "Reading it."}],
                "toolCalls": [{"id": "r", "name": "read", "argumentsJson": "{}"}],
            })
        ),
        row(
            1,
            json!({"role": "user", "content": [{"type": "text", "text": "Read a.txt"}]})
        ),
    ])
}

/// A server with one chat, `s1`, whose calls and turns refuse the token.
fn server() -> Fake {
    scripted(401, 200)
}

/// As [`server`], with calls answered `calls` and the extensions' commands
/// `commands`. The call `r` delegated, and reading its subagent's run is
/// refused.
fn scripted(calls: u16, commands: u16) -> Fake {
    Fake::start(move |method, path| {
        match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(
            200,
            json!({"sessions": [{
                "key": "s1", "title": "First", "messageCount": 2,
                "createdAtMs": 1, "updatedAtMs": 2,
            }], "total": 1})
            .to_string(),
        ),
        ("GET", p) if p.starts_with("/api/sessions/s1/messages?") => Reply::Http(
            200,
            json!({
                "sessionKey": "s1", "messages": stored(),
                "subagentRuns": {"r": {"sessionKey": "kid", "agentId": "helper", "label": "Helper"}},
            })
            .to_string(),
        ),
        ("GET", p) if p.starts_with("/api/sessions/s1/calls/") && calls != 401 => {
            Reply::Http(calls, "{}".to_owned())
        }
        ("GET", p)
            if p.starts_with("/api/sessions/s1/calls/")
                || p.starts_with("/api/sessions/s1/turns")
                || p.starts_with("/api/sessions/kid/messages?") =>
        {
            Reply::Http(401, UNAUTHORIZED.to_owned())
        }
        ("GET", "/api/commands") if commands != 200 => Reply::Http(commands, "{}".to_owned()),
        ("GET", "/api/commands") => Reply::Http(
            200,
            json!({"commands": [{"id": "hello", "extensionId": "hello", "description": "Says hello", "argsHint": "<name>"}]})
                .to_string(),
        ),
        ("POST", "/api/commands/hello") => Reply::Http(
            200,
            json!({"message": "Hello, world.", "ok": true}).to_string(),
        ),
        _ => Reply::Http(404, "{}".to_owned()),
    }
    })
}

/// The app signed in to `fake` from an earlier run, on the list.
fn signed_in(fake: &Fake) -> (Driver, Shared) {
    let address = format!("http://127.0.0.1:{}", fake.port);
    let mut vault = Memory::default();
    vault.store(&address, "token");
    let app = App::new(Box::new(vault)).shared();
    app.borrow_mut().server = Target::parse(&address);
    fake.send(
        &json!({
            "type": "connected", "protocolVersion": 2, "sessionKey": "main",
            "serverTimeMs": 1, "lastSeq": 0, "epoch": "e",
        })
        .to_string(),
    );
    let mut d = Driver::sized(Sessions::new(app.clone()), 320, 170);
    wait(&mut d, &app, "the list", |a| {
        a.status == Status::Online && a.sessions.len() == 1
    });
    assert_eq!(d.depth(), 1);
    (d, app)
}

fn wait(d: &mut Driver, app: &Shared, what: &str, done: impl Fn(&App) -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done(&app.borrow()) {
        if Instant::now() > until {
            let a = app.borrow();
            panic!(
                "timed out waiting for {what}: status {:?}, {} chats, list {:?}, depth {}, title {}",
                a.status,
                a.sessions.len(),
                a.sessions_load,
                d.depth(),
                d.title()
            );
        }
        d.pump(10);
    }
}

/// Opens `s1` and has its turn wait on an approval with a long argument.
fn waiting_on_approval(fake: &Fake, d: &mut Driver, app: &Shared) {
    d.keys("enter");
    assert_eq!(d.depth(), 2);
    fake.send(&json!({"type": "turn.start", "seq": 1, "sessionKey": "s1", "turnId": "t", "agentId": "a", "model": "m", "provider": "p"}).to_string());
    fake.send(
        &json!({
            "type": "tool.approvalRequest", "seq": 2, "turnId": "t", "callId": "c",
            "name": "write", "args": {"path": "a.txt", "content": "x… [99000 characters truncated] …y"},
            "risk": "write", "expiresAtMs": u64::MAX / 2,
            "clipped": [{"path": "/args/content", "chars": 99_002}],
        })
        .to_string(),
    );
    wait(d, app, "the approval", |a| a.approval_open);
    assert_eq!(d.depth(), 3);
}

/// The list with Login over it, and nothing between.
fn at_login(d: &mut Driver, app: &Shared) {
    d.pump(50);
    assert_eq!(d.depth(), 2, "the list and Login");
    assert_eq!(app.borrow().depth, 1, "every page counted itself out");
    assert_eq!(d.title(), app.borrow().tr("login.title"));
    let a = app.borrow();
    assert_eq!(a.status, Status::SignedOut);
    assert!(a.token.is_none() && a.link.is_none() && !a.reauth);
}

#[test]
fn a_refusal_three_pages_up_closes_each_and_opens_login() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    waiting_on_approval(&fake, &mut d, &app);
    // Enter reads the long argument, and the server refuses the token.
    d.keys("enter");
    assert_eq!(d.depth(), 4, "the reader over the approval");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
    assert!(
        fake.requests()
            .iter()
            .any(|r| r.contains("/calls/c?turnId=t&part=args&path=%2Fcontent&offset=0")),
        "{:?}",
        fake.requests()
    );
}

/// Opens `s1` and waits for its stored turn.
fn opened(d: &mut Driver, app: &Shared) {
    d.keys("enter");
    assert_eq!(d.depth(), 2);
    wait(d, app, "the stored turn", |a| {
        a.store
            .transcript
            .as_ref()
            .is_some_and(|t| t.stored.len() == 4)
    });
}

#[test]
fn a_refusal_on_the_call_page_closes_it_and_opens_login() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    // The answer, then the call before it.
    d.keys("up\nup\nenter");
    assert_eq!(d.depth(), 3, "the call over the chat");
    assert_eq!(d.title(), "read");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
    let asked = fake.requests();
    for part in ["args", "result"] {
        let want = format!("/calls/r?turnId=t0&part={part}&clip=");
        assert!(asked.iter().any(|r| r.contains(&want)), "{asked:?}");
    }
}

#[test]
fn a_refusal_on_a_subagents_run_closes_it_and_the_call_and_opens_login() {
    let fake = scripted(404, 200);
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    d.keys("up\nup\nenter");
    assert_eq!(d.title(), "read");
    d.keys("o");
    assert_eq!(d.depth(), 4, "the run over the call");
    assert_eq!(d.lint(), Vec::<String>::new());
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
    let asked = fake.requests();
    assert!(
        asked
            .iter()
            .any(|r| r.starts_with("GET /api/sessions/kid/messages?order=desc")),
        "{asked:?}"
    );
}

#[test]
fn a_refusal_on_the_turn_page_closes_it_and_opens_login() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    d.keys("up\nenter");
    assert_eq!(d.depth(), 3, "the actions over the chat");
    // Copy, Regenerate, Branch, Info.
    d.keys("down\ndown\ndown\nenter");
    assert_eq!(d.depth(), 3, "the turn in place of the actions");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
    assert!(
        fake.requests()
            .iter()
            .any(|r| r.contains("/api/sessions/s1/turns"))
    );
}

#[test]
fn a_sign_out_close_under_open_pages_lands_on_login() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    waiting_on_approval(&fake, &mut d, &app);
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    at_login(&mut d, &app);
}

#[test]
fn a_sign_out_close_with_a_dialog_up_says_so_then_opens_login() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    d.keys("r");
    assert!(d.dialog().is_some(), "rename asks for the title");
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    d.pump(50);
    let title = app.borrow().tr("status.signedOut");
    assert_eq!(d.dialog().map(|(t, _)| t.to_owned()), Some(title));
    assert_eq!(d.depth(), 1);
    d.keys("enter");
    at_login(&mut d, &app);
    assert!(d.dialog().is_none());
}

#[test]
fn a_frame_too_big_to_read_asks_for_the_turn_again_once_per_turn() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    d.keys("enter");
    fake.send(&json!({"type": "turn.start", "seq": 1, "sessionKey": "s1", "turnId": "t", "agentId": "a", "model": "m", "provider": "p"}).to_string());
    wait(&mut d, &app, "the turn", |a| a.store.busy);
    let resumes = |fake: &Fake| {
        fake.heard()
            .iter()
            .filter(|f| f.contains(r#""type":"session.resume""#) && f.contains(r#""lastSeq":0"#))
            .count()
    };
    let before = resumes(&fake);
    let big =
        json!({"type": "assistant.delta", "seq": 2, "turnId": "t", "text": "x".repeat(1_100_000)})
            .to_string();
    fake.send(&big);
    fake.send(&big);
    // A small frame after them: once it shows, both were read past.
    let marker = |depth: u64| {
        json!({"type": "message.queued", "seq": 3, "sessionKey": "s1", "queueDepth": depth})
            .to_string()
    };
    fake.send(&marker(7));
    wait(&mut d, &app, "the frame after the big ones", |a| {
        a.store.queued == 7
    });
    d.pump(100);
    assert_eq!(
        resumes(&fake),
        before + 1,
        "a second skip in the turn would loop"
    );

    fake.send(&json!({"type": "turn.end", "seq": 3, "turnId": "t", "stopReason": "complete", "firstSeq": 1, "lastSeq": 3}).to_string());
    wait(&mut d, &app, "the end", |a| !a.store.busy);
    fake.send(&json!({"type": "turn.start", "seq": 4, "sessionKey": "s1", "turnId": "u", "agentId": "a", "model": "m", "provider": "p"}).to_string());
    wait(&mut d, &app, "the next turn", |a| a.store.busy);
    fake.send(&big);
    fake.send(&marker(8));
    wait(&mut d, &app, "the frame after the next big one", |a| {
        a.store.queued == 8
    });
    let until = Instant::now() + Duration::from_secs(10);
    while resumes(&fake) < before + 2 {
        assert!(Instant::now() < until, "a new turn may ask again");
        d.pump(10);
    }
}

#[test]
fn an_extensions_command_runs_typed_and_says_what_it_did() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    d.keys("enter\ntype /hello world\nenter");
    let until = Instant::now() + Duration::from_secs(10);
    while d.depth() > 2 {
        assert!(Instant::now() < until, "the command never finished");
        d.pump(10);
    }
    assert_eq!(d.toast(), Some("Hello, world."));
    assert!(
        fake.requests()
            .iter()
            .any(|r| r == "POST /api/commands/hello")
    );
    d.keys("type /nope\nenter");
    let until = Instant::now() + Duration::from_secs(10);
    while d.depth() > 2 {
        assert!(Instant::now() < until, "the unknown command never closed");
        d.pump(10);
    }
    let unknown = app.borrow().tr_with(
        "commands.errors.unknown",
        darkwire_i18n::args!["name" => "nope"],
    );
    assert_eq!(d.toast(), Some(unknown.as_str()));
}

#[test]
fn showing_reasoning_asks_the_socket_and_reads_the_rows_again() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    d.keys("r");
    let until = Instant::now() + Duration::from_secs(10);
    let asked = |fake: &Fake| {
        fake.requests()
            .iter()
            .any(|r| r.contains("/api/sessions/s1/messages?") && r.contains("reasoning=true"))
    };
    while !asked(&fake) {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    assert!(app.borrow().reasoning);
    assert!(
        fake.heard().iter().any(
            |f| f.contains(r#""type":"socket.configure""#) && f.contains(r#""reasoning":true"#)
        ),
        "{:?}",
        fake.heard()
    );
}

#[test]
fn the_menu_stays_up_when_the_extensions_cannot_be_read() {
    let fake = scripted(401, 500);
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    d.keys("enter\ntype /");
    let until = Instant::now() + Duration::from_secs(10);
    while !fake.requests().iter().any(|r| r == "GET /api/commands") {
        assert!(Instant::now() < until, "the menu never asked");
        d.pump(10);
    }
    d.pump(100);
    assert_eq!(d.depth(), 3);
    assert_eq!(d.title(), app.borrow().tr("commands.title"));

    // Backspace takes the slash back out.
    d.keys("backspace");
    assert_eq!(d.depth(), 2);
    d.keys("type hi\nenter");
    let a = app.borrow();
    let sent: Vec<_> = a
        .store
        .transcript
        .as_ref()
        .unwrap()
        .pending
        .iter()
        .map(|p| p.text.clone())
        .collect();
    assert_eq!(sent, ["hi"]);
}

/// The Run page alone, reading the conversation `kid` from a server that
/// answers it `status` with `rows`.
fn run(status: u16, rows: serde_json::Value, h: i32) -> (Driver, Shared, Fake) {
    let fake = Fake::start(move |_, path| {
        if path.starts_with("/api/sessions/kid/messages?") {
            Reply::Http(
                status,
                json!({"sessionKey": "kid", "messages": rows}).to_string(),
            )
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
    let mut d = Driver::sized(Run::new(app.clone(), "delegate", "kid"), 320, h);
    let until = Instant::now() + Duration::from_secs(10);
    while fake.requests().is_empty() {
        assert!(Instant::now() < until, "the run was never read");
        d.pump(10);
    }
    d.pump(100);
    d.frame();
    (d, app, fake)
}

#[test]
fn a_run_reads_its_conversation_and_fits_both_screens() {
    let rows = json!([
        {"id": "2", "sessionKey": "kid", "seq": 2, "createdAtMs": 2, "turnId": "k",
         "message": {"role": "assistant", "content": [{"type": "text", "text": "Found it."}]}},
        {"id": "1", "sessionKey": "kid", "seq": 1, "createdAtMs": 1, "turnId": "k",
         "message": {"role": "user", "content": [{"type": "text", "text": "Find a.txt"}]}},
    ]);
    for h in [170, 240] {
        let (mut d, app, _fake) = run(200, rows.clone(), h);
        assert_eq!(d.lint(), Vec::<String>::new(), "at 320x{h}");
        assert_ne!(app.borrow().status, Status::SignedOut);
    }
}

#[test]
fn a_deleted_run_says_so_and_keeps_the_page() {
    let (mut d, app, _fake) = run(404, json!([]), 170);
    assert_eq!(d.depth(), 1);
    assert_ne!(app.borrow().status, Status::SignedOut);
    assert_eq!(d.lint(), Vec::<String>::new());
}
