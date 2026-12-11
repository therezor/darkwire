//! The pages with no server, or one that is down.

use std::net::TcpListener;

use darkwire_cardputer::app::{App, Memory, Shared, Status};
use darkwire_cardputer::pages::approval::{ARM_MS, Approval};
use darkwire_cardputer::pages::chat::Chat;
use darkwire_cardputer::pages::sessions::Sessions;
use gh0st_app::testing::Driver;

fn first_run(w: i32, h: i32) -> (Driver, Shared) {
    let app = App::new(Box::new(Memory::default())).shared();
    let d = Driver::sized(Sessions::new(app.clone()), w, h);
    (d, app)
}

/// A port nothing listens on.
fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn an_address_it_cannot_dial_is_refused_with_the_reason_under_the_field() {
    let (mut d, app) = first_run(320, 170);
    assert_eq!(d.depth(), 2);
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("down\nenter\ntype ws://example.com\nenter");
    let (_, error) = d.dialog().expect("the dialog opens again");
    assert_eq!(error, Some(app.borrow().tr("connect.badAddress").as_str()));
    assert!(app.borrow().server.is_none());
}

#[test]
fn an_https_address_is_taken() {
    use darkwire_cardputer::net::sock::Target;

    let (mut d, app) = first_run(320, 170);
    d.keys("down\nenter\ntype https://ai.example.com\nenter");
    assert!(d.dialog().is_none());
    let server = app.borrow().server.clone();
    assert!(
        matches!(
            &server,
            Some(Target::Tcp {
                port: 443,
                tls: Some(_),
                ..
            })
        ),
        "{server:?}"
    );
}

#[test]
fn this_device_dials_the_socket_the_package_installs() {
    use darkwire_cardputer::net::sock::Target;
    use darkwire_cardputer::pages::connect::DEVICE_SOCKET;

    let (mut d, app) = first_run(320, 170);
    assert_eq!(d.depth(), 2);
    d.keys("enter");
    assert_eq!(
        app.borrow().server,
        Some(Target::Unix(DEVICE_SOCKET.into()))
    );
    // No server answers there in a test, so Login asks.
    assert_eq!(d.title(), app.borrow().tr("login.title"));
    d.keys("esc");
    assert_eq!(d.depth(), 1);
    // Opened again, the device's row says it is the one in use.
    d.keys("s");
    assert_eq!(d.title(), app.borrow().tr("connect.title"));
    assert_eq!(d.lint(), Vec::<String>::new());
}

#[test]
fn esc_from_the_first_connect_leaves_the_list_saying_why() {
    let (mut d, app) = first_run(320, 240);
    d.keys("esc");
    assert_eq!(d.depth(), 1);
    assert_eq!(app.borrow().status, Status::NoServer);
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("enter");
    assert_eq!(d.depth(), 2, "Enter opens Connect again");
}

#[test]
fn a_server_that_is_down_says_so_on_sign_in() {
    let (mut d, app) = first_run(320, 170);
    let port = closed_port();
    d.keys(&format!("down\nenter\ntype http://127.0.0.1:{port}\nenter"));
    assert_eq!(
        app.borrow().server.as_ref().map(ToString::to_string),
        Some(format!("http://127.0.0.1:{port}"))
    );
    assert_eq!(d.depth(), 2, "an IP needs no lookup: Login opens");
    d.pump(200);
    d.keys("enter\ntype darkwire\nenter\ntype secret\nenter");
    for _ in 0..50 {
        d.pump(20);
        if d.busy().is_none() {
            break;
        }
    }
    assert!(app.borrow().token.is_none());
    assert_eq!(d.depth(), 2, "Login stays, with the reason");
    assert_eq!(d.lint(), Vec::<String>::new());
}

#[test]
fn fn_enter_breaks_the_line_and_enter_sends_the_whole() {
    let app = App::new(Box::new(Memory::default())).shared();
    app.borrow_mut().store.open("s1");
    let mut d = Driver::sized(Chat::new(app.clone(), "Chat"), 320, 170);
    d.keys("enter\ntype ab\nfn+enter\ntype c");
    assert!(
        app.borrow()
            .store
            .transcript
            .as_ref()
            .unwrap()
            .pending
            .is_empty()
    );
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("enter");
    let a = app.borrow();
    let pending = &a.store.transcript.as_ref().unwrap().pending;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].text, "ab\nc");
}

#[test]
fn a_name_that_does_not_resolve_says_so_and_enter_looks_again() {
    let (mut d, app) = first_run(320, 170);
    d.keys("down\nenter\ntype http://no-such-host.invalid:3000\nenter");
    d.jobs(5_000);
    assert_eq!(app.borrow().status, Status::LookupFailed);
    assert_eq!(d.depth(), 1, "no Login for a server it cannot find");
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("enter");
    d.jobs(5_000);
    assert_eq!(app.borrow().status, Status::LookupFailed);
    assert_eq!(d.depth(), 1, "Enter looked again rather than opening Login");
}

/// An app whose open chat waits on an `exec` approval.
fn waiting() -> Shared {
    let app = App::new(Box::new(Memory::default())).shared();
    let frames = [
        serde_json::json!({"type": "turn.start", "seq": 1, "sessionKey": "s1", "turnId": "t", "agentId": "a", "model": "m", "provider": "p"}),
        serde_json::json!({
            "type": "tool.approvalRequest", "seq": 2, "turnId": "t", "callId": "c", "name": "exec",
            "args": {"argv": ["rm", "-r", "build"]}, "risk": "exec", "expiresAtMs": u64::MAX / 2,
            "command": {"argv": ["rm", "-r", "build"], "shell": false},
        }),
    ];
    let mut a = app.borrow_mut();
    a.store.open("s1");
    for f in frames {
        a.store.apply(&serde_json::from_value(f).unwrap(), 0);
    }
    drop(a);
    app
}

#[test]
fn x_scrolls_the_approval_and_never_denies() {
    let app = waiting();
    let mut d = Driver::sized(Approval::new(app.clone()), 320, 170);
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("x\nx\nf\no");
    assert!(
        app.borrow().store.prompt.is_some(),
        "not yet: the page is new"
    );
    d.wait(ARM_MS);
    d.keys("o");
    assert!(app.borrow().store.prompt.is_none(), "o approves once");
}

#[test]
fn the_approval_fits_the_taller_screen() {
    let app = waiting();
    let mut d = Driver::sized(Approval::new(app.clone()), 320, 240);
    assert_eq!(d.lint(), Vec::<String>::new());
}

#[test]
fn another_server_starts_new_chats_in_its_default_workspace_and_counts_its_own_bell() {
    let (mut d, app) = first_run(320, 170);
    {
        let mut a = app.borrow_mut();
        a.workspace = "acme".to_owned();
        a.unread = Some(4);
        a.trusted = true;
    }
    let port = closed_port();
    d.keys(&format!("down\nenter\ntype http://127.0.0.1:{port}\nenter"));
    let a = app.borrow();
    assert_eq!(a.workspace, "default");
    assert_eq!(a.unread, None, "the old server's count is not this one's");
    assert!(!a.trusted, "the old server's trust is not this one's");
}
