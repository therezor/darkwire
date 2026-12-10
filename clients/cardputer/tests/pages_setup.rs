//! First run: claiming a server with its code, its first password, and the
//! provider and model steps the list opens when the server has neither.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use darkwire_cardputer::app::{App, Memory, Shared, Status, Vault};
use darkwire_cardputer::net::sock::Target;
use darkwire_cardputer::pages::sessions::Sessions;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use crate::flows::{UNAUTHORIZED, at_login, signed_in_at, wait};
use crate::pages_notifications::{answered, closed_to_login, heard, lint, toasted};

/// What the claim answers.
#[derive(Clone, Copy, PartialEq)]
enum Claim {
    Done,
    Wrong,
    /// Claimed meanwhile, from somewhere else.
    Taken,
    Throttled,
}

/// What the first password answers.
#[derive(Clone, Copy, PartialEq)]
enum First {
    Done,
    /// The claim's session is gone.
    Ended,
    /// A password was set from somewhere else.
    SetElsewhere,
}

#[derive(Clone, Copy)]
struct Plan {
    claim: Claim,
    first: First,
    configured: bool,
    /// The provider `/api/status` names.
    provider: &'static str,
    /// The models refresh fails.
    no_models: bool,
    /// The first credentials write fails.
    put_fails: bool,
    /// How long `/api/status` takes.
    status_ms: u64,
    /// How long a settings write takes.
    save_ms: u64,
    /// How long a claim takes.
    claim_ms: u64,
    /// A request whose line starts so is refused.
    refused: &'static str,
}

const PLAN: Plan = Plan {
    claim: Claim::Done,
    first: First::Done,
    configured: true,
    provider: "",
    no_models: false,
    put_fails: false,
    status_ms: 0,
    save_ms: 0,
    claim_ms: 0,
    refused: "",
};

const UNSET: Plan = Plan {
    configured: false,
    ..PLAN
};

const NEW: &str = "a new long password";
const LONG_MODEL: &str = "accounts/fireworks/models/llama-v3p1-405b-instruct-long-context";

fn error(message: &str) -> String {
    json!({"error": {"kind": "invalid_input", "message": message, "retryable": false}}).to_string()
}

fn provider(id: &str, name: &str, local: bool, address: Option<&str>, oauth: bool) -> Value {
    json!({
        "id": id, "displayName": name, "wire": "openai-chat", "isLocal": local,
        "isGateway": false, "isOAuth": oauth, "defaultApiBase": address,
        "supportsModelListing": true,
    })
}

fn server(plan: Plan) -> Fake {
    let password_set = Arc::new(AtomicBool::new(false));
    let put_failed = Arc::new(AtomicBool::new(false));
    Fake::start(move |method, path| {
        let ok = |body: Value| Reply::Http(200, body.to_string());
        if !plan.refused.is_empty() && format!("{method} {path}").starts_with(plan.refused) {
            return Reply::Http(401, UNAUTHORIZED.to_owned());
        }
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => ok(json!({"sessions": [{
                "key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2,
            }], "total": 1})),
            ("GET", "/api/notifications?limit=1") => {
                ok(json!({"notifications": [], "unreadCount": 0, "total": 0}))
            }
            ("GET", "/api/setup") => ok(json!({"required": !password_set.load(Ordering::SeqCst)})),
            ("POST", "/api/setup/claim") => match plan.claim {
                _ if plan.claim_ms > 0 => {
                    std::thread::sleep(Duration::from_millis(plan.claim_ms));
                    Reply::Session("claim")
                }
                Claim::Done => Reply::Session("claim"),
                Claim::Wrong => Reply::Http(401, UNAUTHORIZED.to_owned()),
                Claim::Taken => {
                    password_set.store(true, Ordering::SeqCst);
                    Reply::Http(
                        400,
                        error("This server already has a password; sign in instead"),
                    )
                }
                Claim::Throttled => Reply::Http(429, error("Slow down")),
            },
            ("POST", "/api/setup/password") => match plan.first {
                First::Done => {
                    password_set.store(true, Ordering::SeqCst);
                    Reply::Session("fresh")
                }
                First::Ended => Reply::Http(401, UNAUTHORIZED.to_owned()),
                First::SetElsewhere => {
                    password_set.store(true, Ordering::SeqCst);
                    Reply::Http(400, error("The current password is required to change it"))
                }
            },
            ("GET", "/api/status") => {
                std::thread::sleep(Duration::from_millis(plan.status_ms));
                ok(json!({
                    "version": "1", "protocolVersion": 2, "uptimeMs": 1, "model": "",
                    "provider": plan.provider, "configured": plan.configured,
                }))
            }
            ("GET", "/api/providers") => ok(json!({
                "types": [
                    provider("signin", "Signs in through a browser", false, None, true),
                    provider("ollama", "Ollama", true, Some("http://127.0.0.1:11434/v1"), false),
                    provider("openai", "OpenAI", false, Some("https://api.openai.com/v1"), false),
                    provider("custom", "Custom OpenAI-compatible endpoint", false, None, false),
                ],
                "instances": [{
                    "id": "ollama", "type": "ollama", "displayName": "Ollama",
                    "apiBase": "", "isLocal": true, "isGateway": false, "isOAuth": false,
                    "enabled": true, "supportsModelListing": true, "credentialsPresent": false,
                }],
            })),
            ("PATCH", "/api/settings") => {
                std::thread::sleep(Duration::from_millis(plan.save_ms));
                ok(json!({}))
            }
            ("PUT", "/api/settings/credentials") => {
                if plan.put_fails && !put_failed.swap(true, Ordering::SeqCst) {
                    Reply::Http(500, error("The vault is locked"))
                } else {
                    Reply::Http(204, String::new())
                }
            }
            ("POST", "/api/models/refresh") if plan.no_models => {
                Reply::Http(500, error("Every provider timed out"))
            }
            ("POST", "/api/models/refresh") => ok(json!({
                "models": [
                    {"id": "qwen3", "providerId": "ollama-2"},
                    {"id": "llama3", "providerId": "ollama-2"},
                    {"id": LONG_MODEL, "providerId": "ollama-2"},
                    {"id": "gpt-5", "providerId": "openai"},
                ],
                "errors": {"broken": "connection refused"},
            })),
            ("GET", "/api/settings") => ok(json!({"config": {"agents": {"list": {
                "default": {"provider": "auto", "model": "", "tools": {"read": "allow"}},
            }}}})),
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

/// A first run against `fake` with `vault`, Login up over the list once it
/// knows what the server needs.
fn fresh(fake: &Fake, vault: Memory, h: i32) -> (Driver, Shared) {
    let (mut d, app) = fresh_with(fake, vault, h);
    assert_eq!(d.depth(), 2, "no token: Login");
    answered(fake, &mut d, "GET /api/setup");
    (d, app)
}

/// The app started against `fake` with `vault`.
fn fresh_with(fake: &Fake, vault: Memory, h: i32) -> (Driver, Shared) {
    let address = format!("http://127.0.0.1:{}", fake.port);
    let app = App::new(Box::new(vault)).shared();
    app.borrow_mut().server = Target::parse(&address);
    greets(fake);
    let d = Driver::sized(Sessions::new(app.clone()), 320, h);
    (d, app)
}

/// Queues the greeting for the next socket `fake` takes.
fn greets(fake: &Fake) {
    fake.send(
        &json!({
            "type": "connected", "protocolVersion": 2, "sessionKey": "main",
            "serverTimeMs": 1, "lastSeq": 0, "epoch": "e",
        })
        .to_string(),
    );
}

/// Pumps until Setup is on top.
fn setup_shown(fake: &Fake, d: &mut Driver, app: &Shared) {
    let title = app.borrow().tr("setup.title");
    let until = Instant::now() + Duration::from_secs(10);
    while d.title() != title {
        assert!(
            Instant::now() < until,
            "{} {:?}",
            d.title(),
            fake.requests()
        );
        d.pump(10);
    }
}

fn claim_key(fake: &Fake) -> String {
    format!("http://127.0.0.1:{} claim", fake.port)
}

fn claim_held(app: &Shared, fake: &Fake) -> Option<String> {
    app.borrow_mut().vault.load(&claim_key(fake))
}

fn dialog_title(d: &Driver) -> Option<String> {
    d.dialog().map(|(title, _)| title.to_owned())
}

fn error_of(d: &Driver) -> Option<String> {
    d.dialog().and_then(|(_, why)| why).map(str::to_owned)
}

/// Enter on the code row, the code typed.
fn type_code(d: &mut Driver) {
    d.keys("enter\ntype abcd-efgh-jkmn\nenter");
}

/// The code typed and taken: the first of the password dialogs is up.
fn claimed(fake: &Fake, d: &mut Driver, app: &Shared) {
    type_code(d);
    heard(fake, d, "POST /api/setup/claim");
    let name = app.borrow().tr("password.nameTitle");
    let until = Instant::now() + Duration::from_secs(10);
    while dialog_title(d).as_deref() != Some(name.as_str()) {
        assert!(Instant::now() < until, "{:?}", d.dialog());
        d.pump(10);
    }
}

/// The name kept, the new password twice.
fn first_password(d: &mut Driver) {
    d.keys(&format!("enter\ntype {NEW}\nenter\ntype {NEW}\nenter"));
}

fn count(fake: &Fake, line: &str) -> usize {
    fake.requests().iter().filter(|r| *r == line).count()
}

#[test]
fn keys_while_a_claim_is_out_do_nothing() {
    let fake = server(Plan {
        claim_ms: 300,
        ..PLAN
    });
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    type_code(&mut d);
    heard(&fake, &mut d, "POST /api/setup/claim");
    d.keys("enter");
    assert!(d.dialog().is_none(), "no second code asked for");
    let name = app.borrow().tr("password.nameTitle");
    let until = Instant::now() + Duration::from_secs(10);
    while dialog_title(&d).as_deref() != Some(name.as_str()) {
        assert!(Instant::now() < until, "{:?}", d.dialog());
        d.pump(10);
    }
    assert_eq!(count(&fake, "POST /api/setup/claim"), 1);
}

#[test]
fn a_new_server_is_claimed_with_its_code_and_given_its_first_password() {
    let fake = server(PLAN);
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    claimed(&fake, &mut d, &app);
    assert_eq!(
        fake.body("POST /api/setup/claim"),
        Some(json!({"code": "abcd-efgh-jkmn"}))
    );
    assert_eq!(claim_held(&app, &fake).as_deref(), Some("claim"));
    assert!(app.borrow().token.is_none(), "the list never uses a claim");

    first_password(&mut d);
    wait(&mut d, &app, "the list", |a| a.status == Status::Online);
    assert_eq!(
        fake.body("POST /api/setup/password"),
        Some(json!({"password": NEW, "username": "darkwire"})),
        "a first password needs no current one"
    );
    assert_eq!(app.borrow().token.as_deref(), Some("fresh"));
    assert_eq!(claim_held(&app, &fake), None);
    heard(&fake, &mut d, "GET /api/status");
    d.pump(50);
    assert_eq!(d.depth(), 1, "configured: no setup");
}

#[test]
fn a_wrong_code_asks_again_and_a_claimed_server_signs_in() {
    let fake = server(Plan {
        claim: Claim::Wrong,
        ..PLAN
    });
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    type_code(&mut d);
    answered(&fake, &mut d, "POST /api/setup/claim");
    d.keys("enter");
    let code = app.borrow().tr("login.codeTitle");
    assert_eq!(dialog_title(&d), Some(code), "the code again");
    d.keys("esc");

    let fake = server(Plan {
        claim: Claim::Taken,
        ..PLAN
    });
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    type_code(&mut d);
    answered(&fake, &mut d, "POST /api/setup/claim");
    d.keys("enter");
    let user = app.borrow().tr("login.username");
    assert_eq!(dialog_title(&d), Some(user), "the sign-in rows");
    assert_eq!(claim_held(&app, &fake), None);
}

#[test]
fn a_claim_held_from_an_earlier_run_goes_on_to_the_password() {
    let fake = server(PLAN);
    let mut vault = Memory::default();
    vault.store(&claim_key(&fake), "claim");
    let (mut d, app) = fresh(&fake, vault, 170);
    d.keys("enter");
    let name = app.borrow().tr("password.nameTitle");
    assert_eq!(dialog_title(&d), Some(name));
    first_password(&mut d);
    wait(&mut d, &app, "the list", |a| a.status == Status::Online);
    assert_eq!(app.borrow().token.as_deref(), Some("fresh"));
}

#[test]
fn a_claim_held_for_a_server_with_a_password_now_is_dropped() {
    let fake = server(PLAN);
    let mut vault = Memory::default();
    vault.store(&claim_key(&fake), "claim");
    // Another device claims the server and sets its password.
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    claimed(&fake, &mut d, &app);
    first_password(&mut d);
    wait(&mut d, &app, "the list", |a| a.status == Status::Online);
    drop(d);

    let (mut d, app) = fresh(&fake, vault, 170);
    // The first run's read is on the fake too.
    let until = Instant::now() + Duration::from_secs(10);
    while count(&fake, "GET /api/setup") < 2 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.pump(50);
    assert_eq!(claim_held(&app, &fake), None, "required is false now");
    d.keys("enter");
    let user = app.borrow().tr("login.username");
    assert_eq!(dialog_title(&d), Some(user));
}

#[test]
fn leaving_mid_way_keeps_the_claim_and_the_list_signed_out() {
    let fake = server(PLAN);
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    claimed(&fake, &mut d, &app);
    d.keys("enter\nesc");
    assert!(d.dialog().is_none());
    d.keys("enter");
    let name = app.borrow().tr("password.nameTitle");
    assert_eq!(dialog_title(&d), Some(name), "the password again");
    d.keys("esc\nesc");
    d.pump(50);
    assert_eq!(d.depth(), 1);
    let a = app.borrow();
    assert!(a.token.is_none());
    assert_eq!(a.status, Status::SignedOut);
    drop(a);
    assert_eq!(claim_held(&app, &fake).as_deref(), Some("claim"));
    assert!(
        !fake
            .requests()
            .iter()
            .any(|r| r.starts_with("GET /api/sessions")),
        "{:?}",
        fake.requests()
    );
}

#[test]
fn a_first_password_refused_says_why_and_shows_what_is_needed_now() {
    // The claim's session ended: a new code is needed.
    let fake = server(Plan {
        first: First::Ended,
        ..PLAN
    });
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    claimed(&fake, &mut d, &app);
    first_password(&mut d);
    answered(&fake, &mut d, "POST /api/setup/password");
    assert_eq!(claim_held(&app, &fake), None);
    d.keys("enter");
    let code = app.borrow().tr("login.codeTitle");
    assert_eq!(dialog_title(&d), Some(code));
    d.keys("esc");

    // Set from somewhere else meanwhile: a sign-in.
    let fake = server(Plan {
        first: First::SetElsewhere,
        ..PLAN
    });
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    claimed(&fake, &mut d, &app);
    first_password(&mut d);
    heard(&fake, &mut d, "POST /api/setup/password");
    let until = Instant::now() + Duration::from_secs(10);
    while count(&fake, "GET /api/setup") < 2 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.pump(50);
    assert_eq!(claim_held(&app, &fake), None);
    d.keys("enter");
    let user = app.borrow().tr("login.username");
    assert_eq!(dialog_title(&d), Some(user));
    assert!(app.borrow().token.is_none());
}

#[test]
fn the_throttle_on_a_claim_keeps_the_code_rows() {
    let fake = server(Plan {
        claim: Claim::Throttled,
        ..PLAN
    });
    let (mut d, app) = fresh(&fake, Memory::default(), 170);
    type_code(&mut d);
    answered(&fake, &mut d, "POST /api/setup/claim");
    assert!(app.borrow().token.is_none());
    assert_eq!(claim_held(&app, &fake), None);
    d.keys("enter");
    let code = app.borrow().tr("login.codeTitle");
    assert_eq!(dialog_title(&d), Some(code));
}

/// Signed in from an earlier run, the list loaded. Setup may be up
/// already.
fn listed(fake: &Fake, h: i32) -> (Driver, Shared) {
    let (mut d, app) = signed_in_to(fake, h);
    wait(&mut d, &app, "the list", |a| {
        a.status == Status::Online && a.sessions.len() == 1
    });
    (d, app)
}

/// Started with a token for `fake`.
fn signed_in_to(fake: &Fake, h: i32) -> (Driver, Shared) {
    let address = format!("http://127.0.0.1:{}", fake.port);
    let mut vault = Memory::default();
    vault.store(&address, "token");
    fresh_with(fake, vault, h)
}

/// Signed in to a server that is not configured: Setup over the list.
fn setup(fake: &Fake, h: i32) -> (Driver, Shared) {
    let (mut d, app) = listed(fake, h);
    let title = app.borrow().tr("setup.title");
    let until = Instant::now() + Duration::from_secs(10);
    while d.title() != title {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    assert_eq!(d.depth(), 2);
    // Setup drops keys while its first read is out.
    let first = |r: &String| r == "GET /api/providers" || r == "POST /api/models/refresh";
    while !fake.requests().iter().any(first) || fake.pending() > 0 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    d.pump(50);
    (d, app)
}

/// Pumps until Setup has closed over the list.
fn finished(d: &mut Driver, app: &Shared) {
    let ready = app.borrow().tr("setup.ready");
    toasted(d, &ready);
    assert_eq!(d.depth(), 1);
}

#[test]
fn a_local_provider_and_a_listed_model_configure_the_server() {
    let fake = server(UNSET);
    let (mut d, app) = setup(&fake, 170);
    // Ollama, its own address, no token.
    d.keys("enter\nenter\nenter");
    heard(&fake, &mut d, "PATCH /api/settings");
    assert_eq!(
        fake.body("PATCH /api/settings"),
        Some(json!({"providers": {"ollama-2": {
            "type": "ollama", "label": "", "apiBase": "", "models": [], "enabled": true,
        }}})),
        "ollama is taken, so the next free id"
    );
    heard(&fake, &mut d, "POST /api/models/refresh");
    assert_eq!(count(&fake, "PUT /api/settings/credentials"), 0);
    d.pump(50);
    // Sorted, and only this instance's: the long id, llama3, qwen3.
    d.keys("down\nenter");
    heard(&fake, &mut d, "GET /api/settings");
    finished(&mut d, &app);
    assert_eq!(count(&fake, "PATCH /api/settings"), 2);
    let agent = last_patch(&fake);
    assert_eq!(
        agent,
        json!({"agents": {"list": {"default": {
            "provider": "ollama-2", "model": "llama3", "tools": {"read": "allow"},
        }}}}),
        "the rest of the entry goes back whole"
    );
    // Asked once this run: the list does not open it again.
    d.keys("esc");
    d.pump(100);
    assert_eq!(count(&fake, "GET /api/status"), 1);
}

/// The newest PATCH body.
fn last_patch(fake: &Fake) -> Value {
    fake.bodies("PATCH /api/settings")
        .last()
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn a_second_pick_while_a_provider_is_saved_does_nothing() {
    let fake = server(Plan {
        save_ms: 300,
        ..UNSET
    });
    let (mut d, _app) = setup(&fake, 170);
    d.keys("enter\nenter\nenter");
    heard(&fake, &mut d, "PATCH /api/settings");
    d.keys("enter");
    assert!(d.dialog().is_none(), "no second provider's dialogs");
    heard(&fake, &mut d, "POST /api/models/refresh");
    assert_eq!(count(&fake, "PATCH /api/settings"), 1);
}

#[test]
fn a_model_typed_while_one_is_saved_does_nothing() {
    let fake = server(Plan {
        save_ms: 300,
        ..UNSET
    });
    let (mut d, _app) = setup(&fake, 170);
    at_models(&fake, &mut d);
    d.keys("enter");
    heard(&fake, &mut d, "GET /api/settings");
    d.keys("t");
    assert!(d.dialog().is_none(), "no model id asked for");
}

#[test]
fn a_key_that_fails_to_save_is_tried_again_on_the_same_provider() {
    let fake = server(Plan {
        put_fails: true,
        ..UNSET
    });
    let (mut d, _app) = setup(&fake, 170);
    // OpenAI, its own address, a key.
    d.keys("down\nenter\nenter\ntype sk-test\nenter");
    answered(&fake, &mut d, "PUT /api/settings/credentials");
    assert_eq!(d.depth(), 2, "still on the providers");
    d.keys("enter\nenter\ntype sk-test\nenter");
    let until = Instant::now() + Duration::from_secs(10);
    while count(&fake, "PUT /api/settings/credentials") < 2 {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    heard(&fake, &mut d, "POST /api/models/refresh");
    let patches = fake.bodies("PATCH /api/settings");
    assert_eq!(patches.len(), 2);
    assert!(
        patches
            .iter()
            .all(|p| p["providers"].get("openai").is_some()),
        "the same id both times: {patches:?}"
    );
    assert_eq!(
        fake.bodies("PUT /api/settings/credentials").last().cloned(),
        Some(json!({"namespace": "providers", "key": "openai", "value": "sk-test"}))
    );
}

#[test]
fn a_type_with_no_address_of_its_own_needs_one_and_sign_in_types_are_left_out() {
    let fake = server(UNSET);
    let (mut d, app) = setup(&fake, 170);
    // The first row is Ollama, which has an address of its own; the
    // sign-in type listed before it is not shown.
    d.keys("enter\nenter");
    assert_eq!(dialog_title(&d), Some(app.borrow().tr("setup.token")));
    d.keys("esc\ndown\ndown\nenter\nenter");
    assert_eq!(error_of(&d), Some(app.borrow().tr("setup.addressNeeded")));
}

#[test]
fn a_provider_set_already_goes_straight_to_its_models_or_a_typed_id() {
    let fake = server(Plan {
        provider: "broken",
        ..UNSET
    });
    let (mut d, app) = setup(&fake, 170);
    heard(&fake, &mut d, "POST /api/models/refresh");
    assert!(
        !fake.requests().iter().any(|r| r == "GET /api/providers"),
        "no provider step"
    );
    d.pump(50);
    // Its models could not be read: the only row types an id.
    d.keys("enter\ntype my-model\nenter");
    heard(&fake, &mut d, "GET /api/settings");
    finished(&mut d, &app);
    assert_eq!(
        last_patch(&fake)["agents"]["list"]["default"]["provider"],
        json!("broken")
    );
    assert_eq!(
        last_patch(&fake)["agents"]["list"]["default"]["model"],
        json!("my-model")
    );
}

#[test]
fn models_that_cannot_be_read_leave_typing_an_id() {
    let fake = server(Plan {
        provider: "ollama-2",
        no_models: true,
        ..UNSET
    });
    let (mut d, app) = setup(&fake, 170);
    answered(&fake, &mut d, "POST /api/models/refresh");
    d.keys("t");
    assert_eq!(dialog_title(&d), Some(app.borrow().tr("setup.modelTitle")));
    d.keys("esc\nenter");
    assert_eq!(dialog_title(&d), Some(app.borrow().tr("setup.modelTitle")));
}

#[test]
fn setup_waits_for_the_bare_list() {
    let fake = server(Plan {
        status_ms: 300,
        ..UNSET
    });
    let (mut d, app) = signed_in_at(&fake, 170);
    // A page over the list before the answer comes.
    d.keys("b");
    heard(&fake, &mut d, "GET /api/status");
    // The answer takes 300 ms; nothing shows when it has come.
    d.pump(1000);
    assert_ne!(d.title(), app.borrow().tr("setup.title"));
    assert!(!app.borrow().setup_read, "asked again on the next load");
    d.keys("esc");
    let title = app.borrow().tr("setup.title");
    let until = Instant::now() + Duration::from_secs(10);
    while d.title() != title {
        assert!(Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    assert_eq!(count(&fake, "GET /api/status"), 2);
}

/// Ollama added with no token, and its models drawn.
fn at_models(fake: &Fake, d: &mut Driver) {
    d.keys("enter\nenter\nenter");
    answered(fake, d, "POST /api/models/refresh");
}

#[test]
fn setup_skipped_is_asked_again_after_signing_in_again() {
    let fake = server(UNSET);
    let (mut d, app) = setup(&fake, 170);
    d.keys("esc");
    d.pump(50);
    assert_eq!(d.depth(), 1, "skipped");
    closed_to_login(&fake, &mut d, &app);
    answered(&fake, &mut d, "GET /api/setup");
    claimed(&fake, &mut d, &app);
    first_password(&mut d);
    // The closed socket's thread would take a greeting queued sooner.
    let until = Instant::now() + Duration::from_secs(10);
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
    greets(&fake);
    setup_shown(&fake, &mut d, &app);
    assert_eq!(count(&fake, "GET /api/status"), 2);
}

#[test]
fn setup_skipped_on_one_server_is_asked_on_the_next() {
    let fake = server(UNSET);
    let other = server(UNSET);
    let (mut d, app) = setup(&fake, 170);
    d.keys("esc");
    d.pump(50);
    let address = format!("http://127.0.0.1:{}", other.port);
    app.borrow_mut().vault.store(&address, "token");
    greets(&other);
    d.keys("s\ndown\nenter");
    d.keys(&"backspace\n".repeat(40));
    d.keys(&format!("type {address}\nenter"));
    setup_shown(&other, &mut d, &app);
    assert_eq!(count(&other, "GET /api/status"), 1);
}

#[test]
fn a_refusal_on_any_setup_step_lands_on_login() {
    for refused in [
        "GET /api/providers",
        "PATCH /api/settings",
        "POST /api/models/refresh",
        "GET /api/settings",
    ] {
        let fake = server(Plan { refused, ..UNSET });
        // A refused first read can sign out before the list is seen online.
        let (mut d, app) = signed_in_to(&fake, 170);
        answered(&fake, &mut d, "GET /api/providers");
        match refused {
            "GET /api/providers" => {}
            "GET /api/settings" => {
                at_models(&fake, &mut d);
                d.keys("enter");
            }
            _ => {
                d.keys("enter\nenter\nenter");
            }
        }
        wait(&mut d, &app, refused, |a| a.status == Status::SignedOut);
        at_login(&mut d, &app);
    }
}

#[test]
fn a_sign_out_close_over_any_setup_step_or_dialog_lands_on_login() {
    for (keys, models, dialog) in [
        ("", false, false),
        ("enter", false, true),
        ("enter\nenter", false, true),
        ("", true, false),
        ("t", true, true),
    ] {
        let fake = server(UNSET);
        let (mut d, app) = setup(&fake, 170);
        if models {
            at_models(&fake, &mut d);
        }
        d.keys(keys);
        assert_eq!(d.dialog().is_some(), dialog, "{keys:?}");
        closed_to_login(&fake, &mut d, &app);
    }
}

#[test]
fn claiming_and_setting_up_fit_both_screens() {
    for h in [170, 240] {
        let fake = server(Plan {
            claim: Claim::Wrong,
            ..PLAN
        });
        let (mut d, _app) = fresh(&fake, Memory::default(), h);
        lint(&mut d, "the code rows");
        d.keys("enter");
        lint(&mut d, "the code");
        d.keys("type abcd\nenter");
        answered(&fake, &mut d, "POST /api/setup/claim");
        lint(&mut d, "a wrong code");

        let fake = server(PLAN);
        let mut vault = Memory::default();
        vault.store(&claim_key(&fake), "claim");
        let (mut d, _app) = fresh(&fake, vault, h);
        lint(&mut d, "claimed");

        let fake = server(UNSET);
        let (mut d, _app) = setup(&fake, h);
        lint(&mut d, "the providers");
        d.keys("enter");
        lint(&mut d, "an address");
        d.keys("enter");
        lint(&mut d, "a token");
        d.keys("esc\ndown\ndown\nenter\nenter");
        lint(&mut d, "an address needed");
        d.keys("esc\nup\nup\nenter\nenter\nenter");
        answered(&fake, &mut d, "POST /api/models/refresh");
        lint(&mut d, "the models");
        d.keys("t");
        lint(&mut d, "a typed id");

        let fake = server(Plan {
            provider: "broken",
            ..UNSET
        });
        let (mut d, _app) = setup(&fake, h);
        answered(&fake, &mut d, "POST /api/models/refresh");
        lint(&mut d, "a provider that cannot be reached");
    }
}
