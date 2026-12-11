//! The pages against a scripted server: sign-outs from any depth, and a
//! frame too big to read.

use std::io::copy;
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use darkwire_cardputer::app::{App, Memory, Shared, Status, Vault};
use darkwire_cardputer::net::sock::{Addr, Target};
use darkwire_cardputer::net::tls::Roots;
use darkwire_cardputer::pages::approval::ARM_MS;
use darkwire_cardputer::pages::context::Context;
use darkwire_cardputer::pages::run::Run;
use darkwire_cardputer::pages::sessions::Sessions;
use darkwire_cardputer::pages::tasks::Tasks;
use gh0st_app::testing::Driver;
use serde_json::json;

use crate::fake::{Fake, Reply};

pub(crate) const UNAUTHORIZED: &str =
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
pub(crate) fn server() -> Fake {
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
        ("POST", "/api/sessions/s1/branch") => {
            std::thread::sleep(Duration::from_millis(400));
            Reply::Http(
                200,
                json!({"key": "s2", "title": "First", "messageCount": 4, "createdAtMs": 1, "updatedAtMs": 2})
                    .to_string(),
            )
        }
        ("PATCH", "/api/sessions/s1") => {
            std::thread::sleep(Duration::from_millis(400));
            Reply::Http(
                200,
                json!({"key": "s1", "title": "Plans", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 3})
                    .to_string(),
            )
        }
        ("POST", "/api/commands/hello") => Reply::Http(
            200,
            json!({"message": "Hello, world.", "ok": true}).to_string(),
        ),
        _ => Reply::Http(404, "{}".to_owned()),
    }
    })
}

/// The app signed in to `fake` from an earlier run, on the list.
pub(crate) fn signed_in(fake: &Fake) -> (Driver, Shared) {
    signed_in_at(fake, 170)
}

/// As [`signed_in`], on a screen `h` tall.
pub(crate) fn signed_in_at(fake: &Fake, h: i32) -> (Driver, Shared) {
    let address = format!("http://127.0.0.1:{}", fake.port);
    signed_in_to(fake, &address, Roots::System, h)
}

/// As [`signed_in`], to `fake` at `address`, trusting `roots`.
pub(crate) fn signed_in_to(fake: &Fake, address: &str, roots: Roots, h: i32) -> (Driver, Shared) {
    let mut vault = Memory::default();
    vault.store(address, "token");
    let app = App::new(Box::new(vault)).shared();
    app.borrow_mut().server = Target::parse(address);
    app.borrow_mut().roots = roots;
    fake.send(
        &json!({
            "type": "connected", "protocolVersion": 2, "sessionKey": "main",
            "serverTimeMs": 1, "lastSeq": 0, "epoch": "e",
        })
        .to_string(),
    );
    let mut d = Driver::sized(Sessions::new(app.clone()), 320, h);
    wait(&mut d, &app, "the list", |a| {
        a.status == Status::Online && a.sessions.len() == 1
    });
    assert_eq!(d.depth(), 1);
    (d, app)
}

pub(crate) fn wait(d: &mut Driver, app: &Shared, what: &str, done: impl Fn(&App) -> bool) {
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
    d.keys("down\nenter");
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
pub(crate) fn at_login(d: &mut Driver, app: &Shared) {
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
pub(crate) fn opened(d: &mut Driver, app: &Shared) {
    d.keys("down\nenter");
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
    // The first refusal closes the page, so the other half may never go.
    let asked = fake.requests();
    let sent = ["args", "result"].iter().any(|part| {
        let want = format!("/calls/r?turnId=t0&part={part}&clip=");
        asked.iter().any(|r| r.contains(&want))
    });
    assert!(sent, "{asked:?}");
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
            .any(|r| r.contains("/api/sessions/s1/turns?turnId=t0")),
        "the turn is asked for by id: {:?}",
        fake.requests()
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
    d.keys("down\nr");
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
    d.keys("down\nenter");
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

/// A server with `s1`, a plan of three tasks and a measured window. Past
/// the open's own reads, clearing the plan and measuring again answer
/// `later`.
fn working(later: u16) -> Fake {
    let measured = std::sync::atomic::AtomicUsize::new(0);
    Fake::start(move |method, path| {
        match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(
            200,
            json!({"sessions": [{"key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2}], "total": 1})
                .to_string(),
        ),
        ("GET", p) if p.starts_with("/api/sessions/s1/messages?") => Reply::Http(
            200,
            json!({"sessionKey": "s1", "messages": stored()}).to_string(),
        ),
        ("GET", "/api/sessions/s1/tasks") => Reply::Http(
            200,
            json!({"tasks": [
                {"text": "Read", "status": "done"},
                {"text": "Write", "status": "doing"},
                {"text": "Test", "status": "todo"},
            ]})
            .to_string(),
        ),
        ("DELETE", "/api/sessions/s1/tasks") if later != 200 => {
            Reply::Http(later, UNAUTHORIZED.to_owned())
        }
        ("DELETE", "/api/sessions/s1/tasks") => Reply::Http(200, json!({"tasks": []}).to_string()),
        ("GET", "/api/sessions/s1/context?summary=true") => {
            let n = measured.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n > 0 && later != 200 {
                return Reply::Http(later, UNAUTHORIZED.to_owned());
            }
            Reply::Http(
                200,
                json!({
                    "sessionKey": "s1", "systemPrompt": "", "runtimeBlock": "", "tools": [], "messages": [],
                    "estimatedTokens": 41_234, "contextWindowTokens": 131_072,
                    "breakdown": {"systemPrompt": 30_000.0, "messages": 9_000.0, "runtimeBlock": 400.0},
                    "measured": true, "agentId": "default",
                })
                .to_string(),
            )
        }
        _ => Reply::Http(404, "{}".to_owned()),
    }
    })
}

#[test]
fn opening_a_chat_reads_its_plan_and_its_window_and_clear_empties_the_plan() {
    let fake = working(200);
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    wait(&mut d, &app, "the plan and the window", |a| {
        a.store.tasks.len() == 3 && a.store.context == Some((41_234, 131_072))
    });
    assert_eq!(d.lint(), Vec::<String>::new());

    d.keys("t");
    assert_eq!(d.title(), app.borrow().tr("tasks.title"));
    d.frame();
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("d");
    wait(&mut d, &app, "the plan cleared", |a| {
        a.store.tasks.is_empty()
    });
    assert!(
        fake.requests()
            .iter()
            .any(|r| r == "DELETE /api/sessions/s1/tasks")
    );
    d.frame();
    assert_eq!(d.lint(), Vec::<String>::new());

    d.keys("esc\nu");
    assert_eq!(d.title(), app.borrow().tr("context.title"));
    let until = Instant::now() + Duration::from_secs(10);
    while fake
        .requests()
        .iter()
        .filter(|r| r.ends_with("/context?summary=true"))
        .count()
        < 2
    {
        assert!(Instant::now() < until, "the page never measured");
        d.pump(10);
    }
    d.pump(50);
    d.frame();
    assert_eq!(d.lint(), Vec::<String>::new());
}

#[test]
fn a_refusal_on_the_plan_or_the_window_closes_the_page_and_opens_login() {
    for key in ["t\nd", "u"] {
        let fake = working(401);
        let (mut d, app) = signed_in(&fake);
        opened(&mut d, &app);
        wait(&mut d, &app, "the plan", |a| a.store.tasks.len() == 3);
        d.keys(key);
        assert_eq!(d.depth(), 3, "{key}");
        wait(&mut d, &app, "the refusal", |a| {
            a.status == Status::SignedOut
        });
        at_login(&mut d, &app);
    }
}

#[test]
fn a_job_shows_on_its_page_and_enter_stops_it() {
    let fake = working(200);
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    d.keys("j");
    assert_eq!(d.depth(), 2, "no job, no page");
    fake.send(
        &json!({
            "type": "session.status", "seq": 9, "sessionKey": "s1", "busy": false, "queueDepth": 0,
            "jobs": [{"id": "j1", "label": "npm test", "startedAtMs": 1}],
        })
        .to_string(),
    );
    wait(&mut d, &app, "the job", |a| a.store.jobs.len() == 1);
    d.keys("j");
    assert_eq!(d.title(), app.borrow().tr("jobs.title"));
    d.frame();
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("enter");
    let until = Instant::now() + Duration::from_secs(10);
    while !fake
        .heard()
        .iter()
        .any(|f| f.contains(r#""type":"job.stop""#) && f.contains(r#""id":"j1""#))
    {
        assert!(Instant::now() < until, "{:?}", fake.heard());
        d.pump(10);
    }
}

/// The window's totals as the server answers them.
fn window() -> serde_json::Value {
    json!({
        "sessionKey": "s1", "systemPrompt": "", "runtimeBlock": "", "tools": [], "messages": [],
        "estimatedTokens": 41_234, "contextWindowTokens": 131_072,
        "breakdown": {"systemPrompt": 30_000.0}, "measured": true,
    })
}

/// A server with `s1` whose plan and window answer after `delay` ms, the
/// plan with `tasks`.
fn slow(delay: u64, tasks: u16) -> Fake {
    Fake::start(move |method, path| {
        match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(
            200,
            json!({"sessions": [{"key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2}], "total": 1})
                .to_string(),
        ),
        ("GET", p) if p.starts_with("/api/sessions/s1/messages?") => Reply::Http(
            200,
            json!({"sessionKey": "s1", "messages": stored()}).to_string(),
        ),
        ("GET", "/api/sessions/s1/tasks") => {
            std::thread::sleep(Duration::from_millis(delay));
            if tasks == 200 {
                Reply::Http(200, json!({"tasks": [{"text": "Read", "status": "todo"}]}).to_string())
            } else {
                Reply::Http(tasks, "{}".to_owned())
            }
        }
        ("GET", "/api/sessions/s1/context?summary=true") => {
            std::thread::sleep(Duration::from_millis(delay));
            Reply::Http(200, window().to_string())
        }
        _ => Reply::Http(404, "{}".to_owned()),
    }
    })
}

/// Pumps until both of the open's side reads have gone out, then a while
/// past their delay.
fn after_side_reads(fake: &Fake, d: &mut Driver) {
    let until = Instant::now() + Duration::from_secs(10);
    let sent = |fake: &Fake| {
        let asked = fake.requests();
        asked.iter().any(|r| r.ends_with("/tasks"))
            && asked.iter().any(|r| r.ends_with("summary=true"))
    };
    while !sent(fake) {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    let until = Instant::now() + Duration::from_millis(600);
    while Instant::now() < until {
        d.pump(10);
    }
}

#[test]
fn a_late_window_is_dropped_once_a_turn_runs() {
    let fake = slow(300, 200);
    let (mut d, app) = signed_in(&fake);
    d.keys("down\nenter");
    fake.send(
        &json!({"type": "session.status", "seq": 9, "sessionKey": "s1", "busy": true, "queueDepth": 0, "jobs": []})
            .to_string(),
    );
    wait(&mut d, &app, "the turn", |a| a.store.busy);
    after_side_reads(&fake, &mut d);
    let a = app.borrow();
    assert_eq!(a.store.context, None, "the turn's own figures win");
    assert_eq!(a.store.tasks.len(), 1, "the plan is not the turn's to give");
}

#[test]
fn a_late_plan_and_window_are_dropped_once_the_chat_moved() {
    let fake = slow(300, 200);
    let (mut d, app) = signed_in(&fake);
    d.keys("down\nenter");
    app.borrow_mut().store.open("s2");
    after_side_reads(&fake, &mut d);
    let a = app.borrow();
    assert!(a.store.tasks.is_empty(), "another chat's plan");
    assert_eq!(a.store.context, None, "another chat's window");
}

#[test]
fn the_window_is_not_measured_beside_a_turn_nor_again_once_known() {
    // Not started: the open's measure finds nothing.
    let fake = Fake::start(|method, path| {
        match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(
            200,
            json!({"sessions": [{"key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2}], "total": 1})
                .to_string(),
        ),
        ("GET", p) if p.starts_with("/api/sessions/s1/messages?") => Reply::Http(
            200,
            json!({"sessionKey": "s1", "messages": stored()}).to_string(),
        ),
        _ => Reply::Http(404, "{}".to_owned()),
    }
    });
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    let count = |fake: &Fake, end: &str| {
        fake.requests()
            .iter()
            .filter(|r| r.ends_with(end) || r.contains(end))
            .count()
    };
    let tails = |fake: &Fake| count(fake, "/messages?order=desc");
    let reads = tails(&fake);
    after_side_reads(&fake, &mut d);
    assert_eq!(count(&fake, "summary=true"), 1);

    // A turn picked up mid-way reads the rows again, and measures nothing.
    fake.send(
        &json!({"type": "session.replay", "seq": 9, "sessionKey": "s1", "complete": false, "resumingTurnId": "t9", "epoch": "e"})
            .to_string(),
    );
    let until = Instant::now() + Duration::from_secs(10);
    while tails(&fake) <= reads {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    assert!(app.borrow().store.busy);
    assert_eq!(count(&fake, "summary=true"), 1, "beside a turn");

    // Its figures come in its frames; its end reads the rows, not the window.
    let reads = tails(&fake);
    fake.send(
        &json!({"type": "context.usage", "seq": 10, "sessionKey": "s1", "estimatedTokens": 500, "contextWindowTokens": 1_000})
            .to_string(),
    );
    fake.send(
        &json!({"type": "turn.end", "seq": 11, "turnId": "t9", "stopReason": "complete"})
            .to_string(),
    );
    let until = Instant::now() + Duration::from_secs(10);
    while tails(&fake) <= reads {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.pump(50);
    assert_eq!(app.borrow().store.context, Some((500, 1_000)));
    assert_eq!(count(&fake, "summary=true"), 1, "known already");
}

#[test]
fn a_plan_that_cannot_be_read_says_nothing() {
    let fake = slow(0, 500);
    let (mut d, app) = signed_in(&fake);
    d.keys("down\nenter");
    after_side_reads(&fake, &mut d);
    assert_eq!(d.toast(), None);
    assert_eq!(d.depth(), 2);
    let a = app.borrow();
    assert!(a.store.tasks.is_empty());
    assert_eq!(a.store.context, Some((41_234, 131_072)));
}

/// An app signed in to `fake` with `s1` open, for a page alone.
fn signed_to(fake: &Fake) -> Shared {
    let app = App::new(Box::new(Memory::default())).shared();
    {
        let mut a = app.borrow_mut();
        a.server = Target::parse(&format!("http://127.0.0.1:{}", fake.port));
        a.addr = Some(Addr::Tcp(([127, 0, 0, 1], fake.port).into()));
        a.token = Some("token".to_owned());
        a.store.open("s1");
    }
    app
}

/// Pumps until `fake` has seen `n` requests and answered them.
fn served(fake: &Fake, d: &mut Driver, n: usize) {
    let until = Instant::now() + Duration::from_secs(10);
    while fake.requests().len() < n {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.pump(100);
    d.frame();
}

#[test]
fn the_window_page_fits_both_screens_measured_or_not_started() {
    for (status, body) in [(200, window()), (404, json!({}))] {
        for h in [170, 240] {
            let body = body.to_string();
            let fake = Fake::start(move |_, _| Reply::Http(status, body.clone()));
            let mut d = Driver::sized(Context::new(signed_to(&fake), "s1"), 320, h);
            served(&fake, &mut d, 1);
            assert_eq!(d.lint(), Vec::<String>::new(), "{status} at 320x{h}");
        }
    }
}

#[test]
fn a_plan_that_cannot_be_cleared_says_why() {
    let fake = Fake::start(|_, _| {
        Reply::Http(
            500,
            json!({"error": {"code": "internal", "message": "disk full"}}).to_string(),
        )
    });
    let app = signed_to(&fake);
    let mut d = Driver::sized(Tasks::new(app.clone()), 320, 170);
    app.borrow_mut().store.tasks =
        vec![serde_json::from_value(json!({"text": "Read", "status": "todo"})).unwrap()];
    d.frame();
    d.keys("d");
    served(&fake, &mut d, 1);
    assert!(d.toast().is_some(), "a failed clear is said");
    assert_eq!(app.borrow().store.tasks.len(), 1, "and the plan stays");
}

/// One chat, `s1`, and two workspaces, listed with `status`.
fn workspaces(status: u16) -> Fake {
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
        ("GET", "/api/workspaces") if status == 401 => {
            Reply::Http(401, UNAUTHORIZED.to_owned())
        }
        ("GET", "/api/workspaces") => Reply::Http(
            200,
            json!({"workspaces": [
                {"id": "default", "name": "Default", "isDefault": true, "createdAtMs": 1, "updatedAtMs": 2, "sessionCount": 1},
                {"id": "acme", "name": "Acme", "isDefault": false, "createdAtMs": 1, "updatedAtMs": 2, "sessionCount": 1},
            ]})
            .to_string(),
        ),
        _ => Reply::Http(404, "{}".to_owned()),
    }
    })
}

/// The list, with Workspaces over it and its list read.
fn managing(fake: &Fake, d: &mut Driver) {
    d.keys("w");
    assert_eq!(d.depth(), 2);
    let until = Instant::now() + Duration::from_secs(10);
    while !fake.requests().iter().any(|r| r == "GET /api/workspaces") {
        assert!(Instant::now() < until);
        d.pump(10);
    }
    d.pump(100);
}

#[test]
fn a_refusal_on_workspaces_closes_it_and_opens_login() {
    let fake = workspaces(401);
    let (mut d, app) = signed_in(&fake);
    d.keys("w");
    wait(&mut d, &app, "the refusal", |a| {
        a.status == Status::SignedOut
    });
    at_login(&mut d, &app);
}

#[test]
fn a_sign_out_close_with_the_move_pick_over_workspaces_lands_on_login() {
    let fake = workspaces(200);
    let (mut d, app) = signed_in(&fake);
    managing(&fake, &mut d);
    d.keys("down\no");
    assert_eq!(d.depth(), 3, "the pick over Workspaces");
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    at_login(&mut d, &app);
}

#[test]
fn a_sign_out_close_with_a_workspace_dialog_up_lands_on_login() {
    let fake = workspaces(200);
    let (mut d, app) = signed_in(&fake);
    managing(&fake, &mut d);
    d.keys("n");
    assert!(d.dialog().is_some());
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    at_login(&mut d, &app);
    assert!(d.dialog().is_none());
}

#[test]
fn the_chat_chooses_its_workspace_and_a_refusal_there_lands_on_login() {
    let fake = workspaces(200);
    let (mut d, app) = signed_in(&fake);
    d.keys("enter");
    assert_eq!(d.depth(), 2, "the chat");
    d.keys("w");
    assert_eq!(d.depth(), 3, "Workspaces over the chat");
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    at_login(&mut d, &app);
}

#[test]
fn a_link_over_the_network_has_a_ping_due() {
    let fake = server();
    let (_d, app) = signed_in(&fake);
    assert!(app.borrow().conn.deadline().is_some());
}

/// A Unix socket in `dir` that passes each connection to `fake`, as the
/// device's own socket would reach its server.
fn unix_before(fake: &Fake, dir: &std::path::Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("darkwire.sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let port = fake.port;
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if let Ok(behind) = TcpStream::connect(("127.0.0.1", port)) {
                relay(client, behind);
            }
        }
    });
    fake.reached_as("localhost".to_owned());
    path
}

fn relay(client: UnixStream, behind: TcpStream) {
    let (mut up, mut to) = (client.try_clone().unwrap(), behind.try_clone().unwrap());
    thread::spawn(move || {
        let _ = copy(&mut up, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
    let (mut down, mut from) = (client, behind);
    thread::spawn(move || {
        let _ = copy(&mut from, &mut down);
        let _ = down.shutdown(Shutdown::Write);
    });
}

#[test]
fn the_devices_own_socket_has_no_ping_due() {
    let fake = server();
    let dir = std::env::temp_dir().join(format!("dw-cardputer-ping-{}", std::process::id()));
    let path = unix_before(&fake, &dir);
    let (_d, app) = signed_in_to(&fake, path.to_str().unwrap(), Roots::System, 170);
    assert!(matches!(app.borrow().addr, Some(Addr::Unix(_))));
    assert_eq!(app.borrow().conn.deadline(), None);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn going_behind_with_nothing_running_closes_the_socket_with_a_goodbye() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    d.pause();
    assert!(app.borrow().link.is_none());
    let until = Instant::now() + Duration::from_secs(10);
    while !fake.heard().iter().any(|f| f == "close 1000") {
        assert!(Instant::now() < until, "{:?}", fake.heard());
        d.pump(10);
    }
}

/// The approvals the app has sent, once there are `n`.
fn approvals(fake: &Fake, d: &mut Driver, n: usize) -> Vec<String> {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let sent: Vec<_> = fake
            .heard()
            .into_iter()
            .filter(|f| f.contains("\"tool.approve\""))
            .collect();
        if sent.len() >= n {
            return sent;
        }
        assert!(Instant::now() < until, "{sent:?}");
        d.pump(10);
    }
}

fn approval_request(seq: u64, call: &str) -> String {
    json!({
        "type": "tool.approvalRequest", "seq": seq, "turnId": "t", "callId": call,
        "name": "exec", "args": {"argv": ["ls"]}, "risk": "exec",
        "expiresAtMs": u64::MAX / 2,
    })
    .to_string()
}

#[test]
fn a_second_tap_never_answers_the_approval_that_opens_next() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    waiting_on_approval(&fake, &mut d, &app);
    d.keys("o");
    d.pump(50);
    assert!(
        app.borrow().store.prompt.is_some(),
        "a new page takes no answer"
    );
    d.wait(ARM_MS);
    d.keys("o");
    approvals(&fake, &mut d, 1);
    fake.send(&approval_request(3, "c2"));
    wait(&mut d, &app, "the next approval", |a| a.approval_open);
    d.keys("o");
    d.pump(50);
    assert_eq!(
        approvals(&fake, &mut d, 1).len(),
        1,
        "the tap meant for the first"
    );
    d.wait(ARM_MS);
    d.keys("o");
    let sent = approvals(&fake, &mut d, 2);
    assert!(sent[1].contains("\"c2\""), "{sent:?}");
}

#[test]
fn an_approval_waits_behind_the_composer_and_opens_when_typing_stops() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    d.keys("down\nenter");
    assert_eq!(d.depth(), 2);
    d.keys("tab\ntype so");
    fake.send(&json!({"type": "turn.start", "seq": 1, "sessionKey": "s1", "turnId": "t", "agentId": "a", "model": "m", "provider": "p"}).to_string());
    fake.send(&approval_request(2, "c"));
    wait(&mut d, &app, "the request", |a| a.store.prompt.is_some());
    d.wait(ARM_MS);
    d.keys("type s");
    d.pump(50);
    assert!(
        !app.borrow().approval_open,
        "the letters stay the composer's"
    );
    assert_eq!(d.depth(), 2);
    d.keys("esc");
    wait(&mut d, &app, "the approval", |a| a.approval_open);
    assert_eq!(d.depth(), 3);
    assert!(fake.heard().iter().all(|f| !f.contains("\"tool.approve\"")));
    // Left unanswered, it does not come back as typing starts.
    d.keys("esc\ntab");
    d.pump(50);
    assert_eq!(d.depth(), 2);
    assert!(app.borrow().typing);
}

#[test]
fn a_turn_that_ends_behind_says_whether_it_answered() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    d.keys("down\nenter");
    assert_eq!(d.depth(), 2);
    for (turn, seq, reason, title) in [
        ("t", 1, "complete", "Answer ready"),
        ("u", 3, "error", "Turn failed"),
    ] {
        fake.send(&json!({"type": "turn.start", "seq": seq, "sessionKey": "s1", "turnId": turn, "agentId": "a", "model": "m", "provider": "p"}).to_string());
        wait(&mut d, &app, "the turn", |a| a.store.busy);
        d.pause();
        fake.send(&json!({"type": "turn.end", "seq": seq + 1, "sessionKey": "s1", "turnId": turn, "stopReason": reason}).to_string());
        wait(&mut d, &app, "the end", |a| !a.store.busy);
        assert_eq!(
            d.notices().last().map(|n| n.title.clone()).as_deref(),
            Some(title)
        );
        d.resume();
    }
}

#[test]
fn a_chat_closed_while_typing_holds_no_approval_back() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    d.keys("enter");
    d.keys("tab\ntype so");
    assert!(app.borrow().typing);
    fake.close(4401);
    wait(&mut d, &app, "the close", |a| a.status == Status::SignedOut);
    at_login(&mut d, &app);
    assert!(!app.borrow().typing);
}

#[test]
fn branch_chosen_again_while_the_first_is_out_makes_one_fork() {
    const BRANCH: &str = "POST /api/sessions/s1/branch";
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    // Copy, Regenerate, Branch, Info.
    d.keys("up\nenter\ndown\ndown\nenter");
    crate::pages_notifications::heard(&fake, &mut d, BRANCH);
    d.keys("enter\ndown\ndown\nenter");
    crate::pages_notifications::answered(&fake, &mut d, BRANCH);
    d.pump(600);
    assert_eq!(crate::pages_files::count(&fake, BRANCH), 1);
}

#[test]
fn esc_while_a_command_changes_the_chat_waits_for_its_answer() {
    const RENAME: &str = "PATCH /api/sessions/s1";
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    d.keys("enter\ntype /rename Plans\nenter");
    crate::pages_notifications::heard(&fake, &mut d, RENAME);
    d.keys("esc");
    crate::pages_notifications::answered(&fake, &mut d, RENAME);
    d.pump(100);
    assert_eq!(app.borrow().sessions[0].title, "Plans");
    let renamed = app.borrow().tr_with(
        "commands.notes.renamed",
        darkwire_i18n::args!["title" => "Plans"],
    );
    assert_eq!(d.toast(), Some(renamed.as_str()));
    assert_eq!(d.depth(), 2, "back on the chat");
}

#[test]
fn stop_names_the_turn_it_stops() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    fake.send(&json!({"type": "turn.start", "seq": 9, "sessionKey": "s1", "turnId": "t9", "agentId": "a", "model": "m", "provider": "p"}).to_string());
    wait(&mut d, &app, "the turn", |a| a.store.busy);
    let stops = |fake: &Fake| {
        fake.heard()
            .iter()
            .filter(|f| f.contains(r#""type":"turn.stop""#))
            .cloned()
            .collect::<Vec<_>>()
    };
    let named = |frames: &[String]| frames.iter().all(|f| f.contains(r#""turnId":"t9""#));
    d.keys("ctrl+c");
    let until = Instant::now() + Duration::from_secs(10);
    while stops(&fake).is_empty() {
        assert!(Instant::now() < until, "{:?}", fake.heard());
        d.pump(10);
    }
    assert!(named(&stops(&fake)), "{:?}", stops(&fake));
    // And as a command.
    d.keys("enter\ntype /stop\nenter");
    while stops(&fake).len() < 2 {
        assert!(Instant::now() < until, "{:?}", fake.heard());
        d.pump(10);
    }
    assert!(named(&stops(&fake)), "{:?}", stops(&fake));
}

#[test]
fn a_sign_out_close_with_a_command_change_out_still_lands_on_login() {
    let fake = server();
    let (mut d, app) = signed_in(&fake);
    opened(&mut d, &app);
    d.keys("enter\ntype /rename Plans\nenter");
    crate::pages_notifications::heard(&fake, &mut d, "PATCH /api/sessions/s1");
    crate::pages_notifications::closed_to_login(&fake, &mut d, &app);
}
