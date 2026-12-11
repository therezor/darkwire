//! Workspaces: managed from the list, and chosen for the open chat.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use darkwire_cardputer::app::{App, Memory, Shared};
use darkwire_cardputer::net::sock::{Addr, Target};
use darkwire_cardputer::pages::workspaces::Workspaces;
use darkwire_protocol::rest::SessionSummary;
use gh0st_app::testing::Driver;
use serde_json::json;

use crate::fake::{Fake, Reply};

fn workspace(id: &str, name: &str, chats: u64) -> serde_json::Value {
    json!({
        "id": id, "name": name, "isDefault": id == "default",
        "createdAtMs": 1, "updatedAtMs": 2, "sessionCount": chats,
    })
}

fn chat(key: &str, workspace: &str) -> serde_json::Value {
    json!({
        "key": key, "title": key, "messageCount": 2, "createdAtMs": 1,
        "updatedAtMs": 2, "workspaceId": workspace,
    })
}

/// A server with Default and Acme, `s1`'s row answered `row`, and every
/// change answered `change`.
fn server(row: u16, change: u16) -> Fake {
    Fake::start(move |method, path| {
        match (method, path) {
        ("GET", "/api/workspaces") => Reply::Http(
            200,
            json!({"workspaces": [workspace("default", "Default", 2), workspace("acme", "Acme", 1)]})
                .to_string(),
        ),
        ("GET", "/api/sessions/s1") if row == 200 => {
            Reply::Http(200, chat("s1", "default").to_string())
        }
        ("GET", "/api/sessions/s1") => Reply::Http(row, "{}".to_owned()),
        ("PATCH", "/api/sessions/s1") if change == 200 => {
            Reply::Http(200, chat("s1", "acme").to_string())
        }
        (_, _) if change == 200 => Reply::Http(200, "{}".to_owned()),
        (_, _) => Reply::Http(
            change,
            json!({"error": {"code": "x", "message": "No"}}).to_string(),
        ),
    }
    })
}

/// Signed in to `fake`, with `s1` open and listed in `listed`.
fn signed_to(fake: &Fake, listed: &str) -> Shared {
    let app = App::new(Box::new(Memory::default())).shared();
    {
        let mut a = app.borrow_mut();
        a.server = Target::parse(&format!("http://127.0.0.1:{}", fake.port));
        a.addr = Some(Addr::Tcp(([127, 0, 0, 1], fake.port).into()));
        a.token = Some("token".to_owned());
        a.store.open("s1");
        a.sessions = vec![serde_json::from_value::<SessionSummary>(chat("s1", listed)).unwrap()];
    }
    app
}

/// Holds a dialog's red chip on 7 long enough to say yes.
fn hold_yes(d: &mut Driver) {
    d.keys("down 7");
    d.wait(800);
    d.keys("up 7");
}

/// Pumps until `fake` has heard `n` requests, then draws.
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
fn both_modes_and_every_dialog_fit_both_screens() {
    for h in [170, 240] {
        let fake = server(200, 200);
        let app = signed_to(&fake, "default");
        let mut d = Driver::sized(Workspaces::manage(app.clone()), 320, h);
        served(&fake, &mut d, 1);
        assert_eq!(d.lint(), Vec::<String>::new(), "manage at 320x{h}");
        d.keys("down");
        for key in ["n", "r", "m", "d"] {
            d.keys(key);
            assert!(d.dialog().is_some(), "{key} asks");
            assert_eq!(d.lint(), Vec::<String>::new(), "{key} at 320x{h}");
            d.keys("esc");
        }
        d.keys("o");
        assert_eq!(d.depth(), 2, "where the chats go is a pick");
        assert_eq!(d.lint(), Vec::<String>::new(), "the pick at 320x{h}");

        let mut d = Driver::sized(Workspaces::choose(app), 320, h);
        served(&fake, &mut d, 3);
        assert_eq!(d.lint(), Vec::<String>::new(), "choose at 320x{h}");
    }
}

#[test]
fn enter_makes_new_chats_start_in_a_workspace_without_asking_the_server() {
    let fake = server(200, 200);
    let app = signed_to(&fake, "default");
    let mut d = Driver::sized(Workspaces::manage(app.clone()), 320, 170);
    served(&fake, &mut d, 1);
    d.keys("down\nenter");
    assert_eq!(app.borrow().workspace, "acme");
    assert_eq!(d.depth(), 1, "managing stays on the page");
    assert_eq!(
        fake.requests().len(),
        1,
        "a choice for new chats asks nothing"
    );
}

#[test]
fn a_choice_gone_from_the_list_falls_back_to_default() {
    let fake = server(200, 200);
    let app = signed_to(&fake, "default");
    app.borrow_mut().workspace = "gone".to_owned();
    let mut d = Driver::sized(Workspaces::manage(app.clone()), 320, 170);
    served(&fake, &mut d, 1);
    assert_eq!(app.borrow().workspace, "default");
}

#[test]
fn a_moved_folder_takes_its_chats_and_the_choice_with_it() {
    let moved = Arc::new(AtomicBool::new(false));
    let fake = Fake::start({
        let moved = moved.clone();
        move |method, _| {
            if method == "PATCH" {
                moved.store(true, Ordering::SeqCst);
                return Reply::Http(200, "{}".to_owned());
            }
            let acme = if moved.load(Ordering::SeqCst) {
                "acme-2"
            } else {
                "acme"
            };
            Reply::Http(
                200,
                json!({"workspaces": [workspace("default", "Default", 0), workspace(acme, "Acme", 1)]})
                    .to_string(),
            )
        }
    });
    let app = signed_to(&fake, "acme");
    app.borrow_mut().workspace = "acme".to_owned();
    let mut d = Driver::sized(Workspaces::manage(app.clone()), 320, 170);
    served(&fake, &mut d, 1);
    // The chosen one is selected as the list arrives.
    d.keys("m");
    d.keys("backspace\nbackspace\nbackspace\nbackspace\ntype acme-2\nenter");
    served(&fake, &mut d, 3);
    assert_eq!(
        fake.body("PATCH /api/workspaces/acme"),
        Some(json!({"id": "acme-2"}))
    );
    let a = app.borrow();
    assert_eq!(a.workspace, "acme-2");
    assert_eq!(a.sessions[0].workspace_id, "acme-2");
}

#[test]
fn a_workspace_with_chats_moves_them_to_default_before_it_goes() {
    let fake = server(200, 200);
    let app = signed_to(&fake, "acme");
    let mut d = Driver::sized(Workspaces::manage(app.clone()), 320, 170);
    served(&fake, &mut d, 1);
    d.keys("down\nd");
    hold_yes(&mut d);
    served(&fake, &mut d, 3);
    let requests = fake.requests();
    assert_eq!(requests[1], "POST /api/workspaces/acme/sessions/move");
    assert_eq!(requests[2], "DELETE /api/workspaces/acme");
    assert_eq!(
        fake.body("POST /api/workspaces/acme/sessions/move"),
        Some(json!({"to": "default"}))
    );
    assert_eq!(app.borrow().sessions[0].workspace_id, "default");
}

#[test]
fn a_failed_move_deletes_nothing_and_says_why() {
    let fake = server(200, 500);
    let app = signed_to(&fake, "acme");
    let mut d = Driver::sized(Workspaces::manage(app.clone()), 320, 170);
    served(&fake, &mut d, 1);
    d.keys("down\nd");
    hold_yes(&mut d);
    served(&fake, &mut d, 3);
    assert!(d.toast().is_some());
    assert!(
        !fake.requests().iter().any(|r| r.starts_with("DELETE")),
        "{:?}",
        fake.requests()
    );
    assert_eq!(app.borrow().sessions[0].workspace_id, "acme");
}

#[test]
fn moving_a_workspaces_chats_picks_where_they_go() {
    let fake = server(200, 200);
    let app = signed_to(&fake, "acme");
    let mut d = Driver::sized(Workspaces::manage(app.clone()), 320, 170);
    served(&fake, &mut d, 1);
    d.keys("down\no");
    assert_eq!(d.depth(), 2);
    d.keys("enter");
    served(&fake, &mut d, 2);
    assert_eq!(d.depth(), 1);
    assert_eq!(
        fake.body("POST /api/workspaces/acme/sessions/move"),
        Some(json!({"to": "default"}))
    );
    assert_eq!(app.borrow().sessions[0].workspace_id, "default");
}

#[test]
fn a_stored_chat_moves_and_an_unsent_one_takes_the_choice_with_its_first_message() {
    // Stored: its row says Default, and Acme is a move.
    let fake = server(200, 200);
    let app = signed_to(&fake, "default");
    app.borrow_mut().sessions.clear();
    let mut d = Driver::sized(Workspaces::choose(app.clone()), 320, 170);
    served(&fake, &mut d, 2);
    d.keys("down\nenter");
    served(&fake, &mut d, 3);
    assert_eq!(
        fake.body("PATCH /api/sessions/s1"),
        Some(json!({"workspaceId": "acme"}))
    );
    assert_eq!(d.depth(), 0, "the move closes the page");
    let a = app.borrow();
    assert_eq!(a.workspace, "default", "new chats keep their own");
    assert_eq!(a.sessions[0].workspace_id, "acme", "the row joins the list");
    drop(a);

    // Unsent: no row, so nothing to move.
    let fake = server(404, 200);
    let app = signed_to(&fake, "default");
    app.borrow_mut().sessions.clear();
    let mut d = Driver::sized(Workspaces::choose(app.clone()), 320, 170);
    served(&fake, &mut d, 2);
    d.keys("down\nenter");
    d.pump(100);
    assert_eq!(app.borrow().workspace, "acme");
    assert!(
        !fake.requests().iter().any(|r| r.starts_with("PATCH")),
        "{:?}",
        fake.requests()
    );
}

#[test]
fn a_chat_whose_row_could_not_be_read_learns_it_is_unsent_from_the_move() {
    let fake = Fake::start(|method, path| {
        match (method, path) {
        ("GET", "/api/workspaces") => Reply::Http(
            200,
            json!({"workspaces": [workspace("default", "Default", 0), workspace("acme", "Acme", 0)]})
                .to_string(),
        ),
        ("GET", _) => Reply::Http(500, "{}".to_owned()),
        _ => Reply::Http(404, "{}".to_owned()),
    }
    });
    let app = signed_to(&fake, "default");
    app.borrow_mut().sessions.clear();
    let mut d = Driver::sized(Workspaces::choose(app.clone()), 320, 170);
    served(&fake, &mut d, 2);
    assert!(d.toast().is_none(), "the row is only a hint");
    d.keys("down\nenter");
    served(&fake, &mut d, 3);
    assert_eq!(app.borrow().workspace, "acme");
}

#[test]
fn a_stored_chat_that_cannot_be_moved_says_why_and_keeps_the_choice() {
    let fake = Fake::start(|method, path| {
        match (method, path) {
        ("GET", "/api/workspaces") => Reply::Http(
            200,
            json!({"workspaces": [workspace("default", "Default", 1), workspace("acme", "Acme", 0)]})
                .to_string(),
        ),
        ("GET", "/api/sessions/s1") => Reply::Http(200, chat("s1", "default").to_string()),
        _ => Reply::Http(
            404,
            json!({"error": {"code": "not_found", "message": "No session"}}).to_string(),
        ),
    }
    });
    let app = signed_to(&fake, "default");
    let mut d = Driver::sized(Workspaces::choose(app.clone()), 320, 170);
    served(&fake, &mut d, 2);
    d.keys("down\nenter");
    served(&fake, &mut d, 3);
    assert!(d.toast().is_some(), "the move failed, and says so");
    assert_eq!(
        app.borrow().workspace,
        "default",
        "new chats keep their own"
    );
    assert_eq!(d.depth(), 1, "the page stays");
}

#[test]
fn a_change_out_takes_no_other_and_esc_waits_for_its_answer() {
    let fake = Fake::start(|method, path| {
        if (method, path) == ("GET", "/api/workspaces") {
            let list = [
                workspace("default", "Default", 2),
                workspace("acme", "Acme", 1),
            ];
            return Reply::Http(200, json!({ "workspaces": list }).to_string());
        }
        std::thread::sleep(Duration::from_millis(1500));
        Reply::Http(200, "{}".to_owned())
    });
    let app = signed_to(&fake, "default");
    let saving = app.borrow().tr("workspaces.saving");
    let mut d = Driver::sized(Workspaces::manage(app.clone()), 320, 170);
    served(&fake, &mut d, 1);
    d.keys("n\ntype Lab\nenter");
    crate::pages_notifications::heard(&fake, &mut d, "POST /api/workspaces");
    d.wait(400);
    assert_eq!(d.busy(), Some(saving.as_str()));
    // Esc hides the card, and keys reach the page again.
    d.keys("esc");
    assert_eq!(d.busy(), None);
    for key in ["n", "r", "m", "d", "o"] {
        d.keys(key);
        assert!(d.dialog().is_none(), "{key} waits for the change");
        assert_eq!(d.depth(), 1, "{key} opens nothing");
    }
    d.keys("down\nenter");
    assert_eq!(app.borrow().workspace, "default", "nor does Enter choose");
    d.keys("esc");
    assert_eq!(d.depth(), 1, "Esc waits too");
    d.wait(400);
    assert_eq!(d.busy(), Some(saving.as_str()), "and says why");
    crate::pages_notifications::answered(&fake, &mut d, "POST /api/workspaces");
    d.pump(100);
    assert_eq!(d.busy(), None);
}

/// The list over `s1`, with Workspaces' read slow and a new one slower.
fn slow_server() -> Fake {
    Fake::start(|method, path| match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(
            200,
            json!({"sessions": [chat("s1", "default")], "total": 1}).to_string(),
        ),
        ("GET", "/api/workspaces") => {
            std::thread::sleep(Duration::from_millis(500));
            let list = [workspace("default", "Default", 1)];
            Reply::Http(200, json!({ "workspaces": list }).to_string())
        }
        ("POST", "/api/workspaces") => {
            std::thread::sleep(Duration::from_millis(1500));
            Reply::Http(200, "{}".to_owned())
        }
        _ => Reply::Http(404, "{}".to_owned()),
    })
}

#[test]
fn esc_closes_workspaces_while_only_its_list_is_read() {
    let fake = slow_server();
    let (mut d, _app) = crate::flows::signed_in(&fake);
    d.keys("w");
    crate::pages_notifications::heard(&fake, &mut d, "GET /api/workspaces");
    d.keys("esc");
    assert_eq!(d.depth(), 1);
}

#[test]
fn a_sign_out_close_with_a_change_out_still_lands_on_login() {
    let fake = slow_server();
    let (mut d, app) = crate::flows::signed_in(&fake);
    d.keys("w");
    crate::pages_notifications::answered(&fake, &mut d, "GET /api/workspaces");
    d.keys("n\ntype Lab\nenter");
    crate::pages_notifications::heard(&fake, &mut d, "POST /api/workspaces");
    crate::pages_notifications::closed_to_login(&fake, &mut d, &app);
    assert_eq!(d.busy(), None);
}

#[test]
fn esc_closes_the_chat_s_pick_while_only_its_row_is_read() {
    let fake = Fake::start(|method, path| match (method, path) {
        ("GET", p) if p.starts_with("/ws") => Reply::Socket,
        ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(
            200,
            json!({"sessions": [chat("s1", "default")], "total": 1}).to_string(),
        ),
        ("GET", "/api/sessions/s1") => {
            std::thread::sleep(Duration::from_millis(500));
            Reply::Http(200, chat("s1", "default").to_string())
        }
        ("GET", "/api/workspaces") => {
            let list = [workspace("default", "Default", 1)];
            Reply::Http(200, json!({ "workspaces": list }).to_string())
        }
        _ => Reply::Http(404, "{}".to_owned()),
    });
    let (mut d, _app) = crate::flows::signed_in(&fake);
    d.keys("down\nenter");
    assert_eq!(d.depth(), 2);
    d.keys("w");
    crate::pages_notifications::answered(&fake, &mut d, "GET /api/workspaces");
    crate::pages_notifications::heard(&fake, &mut d, "GET /api/sessions/s1");
    d.keys("esc");
    assert_eq!(d.depth(), 2);
}
