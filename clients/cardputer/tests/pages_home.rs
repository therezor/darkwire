//! The first page: New chat, the newest chats, All chats and the sections.

use darkwire_cardputer::app::{App, Memory, Shared, Status, Vault};
use darkwire_cardputer::net::sock::Target;
use darkwire_cardputer::pages::sessions::Sessions;
use gh0st_app::testing::Driver;
use serde_json::json;

use crate::fake::{Fake, Reply};
use crate::flows::wait;

/// Five chats, the first page of more.
fn server() -> Fake {
    Fake::start(|method, path| match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => {
            let rows: Vec<_> = (1..=5)
                .map(|n| json!({"key": format!("s{n}"), "title": format!("chat {n}"), "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2}))
                .collect();
            Reply::Http(
                200,
                json!({"sessions": rows, "total": 9, "nextCursor": "c2"}).to_string(),
            )
        }
        _ => Reply::Http(404, "{}".to_owned()),
    })
}

fn home(fake: &Fake, h: i32) -> (Driver, Shared) {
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
    let mut d = Driver::sized(Sessions::new(app.clone()), 320, h);
    wait(&mut d, &app, "the list", |a| {
        a.status == Status::Online && a.sessions.len() == 5
    });
    (d, app)
}

/// Enter on the row `down` presses from the top, then back to the first
/// page. Returns the title it opened and the chat it opened, if any.
fn opens(d: &mut Driver, app: &Shared, down: usize) -> (String, Option<String>) {
    d.keys(&format!("{}enter", "down\n".repeat(down)));
    d.pump(50);
    let opened = (
        d.title(),
        app.borrow()
            .store
            .transcript
            .as_ref()
            .map(|t| t.key.clone()),
    );
    d.keys("esc");
    d.pump(50);
    assert_eq!(d.depth(), 1, "back on the first page from row {down}");
    assert_eq!(d.title(), app.borrow().tr("home.title"));
    // The first page keeps its place: go back to the top.
    d.keys(&"up\n".repeat(down));
    opened
}

#[test]
fn each_row_opens_what_it_names() {
    let fake = server();
    let (mut d, app) = home(&fake, 170);
    assert_eq!(d.title(), app.borrow().tr("home.title"));
    let tr = |key: &str| app.borrow().tr(key);

    let (title, chat) = opens(&mut d, &app, 0);
    assert_eq!(title, tr("sessions.untitled"), "New chat");
    assert!(chat.is_some_and(|key| !["s1", "s2", "s3", "s4", "s5"].contains(&key.as_str())));
    // The three newest, then no more.
    for (row, key) in [(1, "s1"), (2, "s2"), (3, "s3")] {
        let (title, chat) = opens(&mut d, &app, row);
        assert_eq!(chat.as_deref(), Some(key));
        assert_eq!(title, format!("chat {}", &key[1..]));
    }
    let sections = [
        "notifications.title",
        "automation.title",
        "files.title",
        "workspaces.title",
        "settings.title",
        "account.title",
        "connect.title",
    ];
    for (at, key) in sections.iter().enumerate() {
        let (title, _) = opens(&mut d, &app, 5 + at);
        assert_eq!(title, tr(key));
    }
}

#[test]
fn all_chats_shows_the_whole_list_and_esc_comes_back() {
    let fake = server();
    let (mut d, app) = home(&fake, 170);
    d.keys("down\ndown\ndown\ndown\nenter");
    assert_eq!(d.depth(), 1, "a view of the first page, not a page");
    assert_eq!(d.title(), app.borrow().tr("sessions.title"));
    // Its last row reads the next page; its fifth row is the fifth chat.
    d.keys("down\ndown\ndown\ndown\nenter");
    assert_eq!(
        app.borrow()
            .store
            .transcript
            .as_ref()
            .map(|t| t.key.clone()),
        Some("s5".to_owned())
    );
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !fake.requests().iter().any(|r| r.contains("cursor=c2")) {
        assert!(std::time::Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.keys("esc");
    d.pump(50);
    assert_eq!(
        d.title(),
        app.borrow().tr("sessions.title"),
        "back on the list"
    );
    d.keys("esc");
    assert_eq!(d.title(), app.borrow().tr("home.title"));
    assert_eq!(d.depth(), 1);
}

#[test]
fn only_a_chat_row_renames_or_deletes() {
    let fake = server();
    let (mut d, _app) = home(&fake, 170);
    for key in ["r", "d"] {
        d.keys(key);
        assert!(d.dialog().is_none(), "{key} on New chat");
    }
    d.keys("down\nr");
    assert!(d.dialog().is_some(), "rename on a chat");
    d.keys("esc\ndown\ndown\ndown\nd");
    assert!(d.dialog().is_none(), "delete on All chats");
}

#[test]
fn the_first_page_fits_both_screens() {
    for h in [170, 240] {
        let fake = server();
        let (mut d, _app) = home(&fake, h);
        assert_eq!(d.lint(), Vec::<String>::new(), "{h}");
        d.keys(&"down\n".repeat(11));
        assert_eq!(d.lint(), Vec::<String>::new(), "{h}, at its end");
    }
}
