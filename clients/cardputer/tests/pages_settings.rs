//! Settings: each section a form built from the server's schema, saved as
//! one patch.

use std::sync::{Arc, Mutex};

use darkwire_cardputer::app::encode;
use darkwire_cardputer::schema;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use crate::flows::{signed_in, signed_in_at};
use crate::pages_notifications::{answered, heard, hold_yes, lint};

const SETTINGS: &str = "GET /api/settings";
const PATCH: &str = "PATCH /api/settings";

/// The whole settings schema, as the server publishes it.
fn whole_schema() -> Value {
    darkwire_protocol::registered("Config")
        .unwrap()
        .generate()
        .to_value()
}

/// `b` over `a` at `at`, as the server merges a patch: objects merge,
/// `null` deletes, and a node the schema marks `replace` goes whole.
fn merge(schema: &Value, at: &str, a: &mut Value, b: &Value) {
    let whole = schema::at(schema, at).is_some_and(schema::replaced);
    match (a, b) {
        (Value::Object(a), Value::Object(b)) if !whole => {
            for (key, value) in b {
                if value.is_null() {
                    a.remove(key);
                } else {
                    let slot = a.entry(key.clone()).or_insert(Value::Null);
                    merge(schema, &schema::join(at, key), slot, value);
                }
            }
        }
        (a, b) => *a = b.clone(),
    }
}

fn decode(text: &str) -> String {
    text.replace("%2F", "/").replace("%7E", "~")
}

/// How a test's server differs from the plain one.
#[derive(Clone, Copy, Default)]
struct Opts {
    /// A save is refused, naming this field.
    refuse: Option<&'static str>,
    /// A save takes 1.5 s.
    slow_save: bool,
    /// Changes the settings it starts with.
    seed: Option<fn(&mut Value)>,
    /// Changes the schema it publishes.
    schema_seed: Option<fn(&mut Value)>,
    /// The models cannot be read.
    models_fail: bool,
    /// The settings cannot be read.
    settings_fail: bool,
}

/// `value` read as the protocol's `T` and written again: a test answer
/// keeps the wire's field names.
fn wire<T: serde::de::DeserializeOwned + serde::Serialize>(value: Value) -> String {
    let typed: T = serde_json::from_value(value).unwrap();
    serde_json::to_string(&typed).unwrap()
}

/// A server whose settings start as the defaults and take every patch,
/// unless `refuse` is set: then a save is refused with a field's reason.
fn server(refuse: bool) -> Fake {
    server_with(Opts {
        refuse: refuse.then_some("/tools/web/userAgent"),
        ..Opts::default()
    })
}

fn server_with(opts: Opts) -> Fake {
    let mut start = serde_json::to_value(darkwire_protocol::config::Config::default()).unwrap();
    if let Some(seed) = opts.seed {
        seed(&mut start);
    }
    let config = Arc::new(Mutex::new(start));
    let present = Arc::new(Mutex::new(json!({})));
    let mut schema = whole_schema();
    if let Some(seed) = opts.schema_seed {
        seed(&mut schema);
    }
    Fake::start_with_body(move |method, path, body| {
        let settings = |config: &Value, present: &Value| {
            Reply::Http(
                200,
                json!({"config": config, "credentialsPresent": present, "channels": []})
                    .to_string(),
            )
        };
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => Reply::Http(
                200,
                json!({"sessions": [{"key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2}], "total": 1})
                    .to_string(),
            ),
            ("GET", "/api/settings") if opts.settings_fail => Reply::Http(
                500,
                json!({"error": {"code": "internal", "message": "Disk on fire"}}).to_string(),
            ),
            ("GET", "/api/models") if opts.models_fail => Reply::Http(500, "{}".to_owned()),
            ("GET", "/api/settings") => {
                settings(&config.lock().unwrap(), &present.lock().unwrap())
            }
            ("GET", p) if p.starts_with("/api/settings/schema") => {
                let at = decode(p.split_once("path=").map_or("", |(_, p)| p));
                match schema::at(&schema, &at) {
                    Some(node) => Reply::Http(
                        200,
                        json!({"of": "config", "path": at, "schema": node}).to_string(),
                    ),
                    None => Reply::Http(404, "{}".to_owned()),
                }
            }
            ("PATCH", "/api/settings") if opts.refuse.is_some() => Reply::Http(
                422,
                json!({"error": {"code": "invalid", "message": "Invalid settings",
                    "details": {opts.refuse.unwrap(): "too long"}}})
                    .to_string(),
            ),
            ("PATCH", "/api/settings") => {
                if opts.slow_save {
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                }
                let mut patch: Value = serde_json::from_slice(body).unwrap();
                let renames = patch
                    .as_object_mut()
                    .and_then(|map| map.remove("renameAgents"))
                    .unwrap_or_default();
                let mut config = config.lock().unwrap();
                // As the server does: the renames first, then the patch.
                for rename in renames.as_array().into_iter().flatten() {
                    let list = config["agents"]["list"].as_object_mut().unwrap();
                    let entry = list.remove(rename["from"].as_str().unwrap()).unwrap();
                    list.insert(rename["to"].as_str().unwrap().to_owned(), entry);
                }
                merge(&schema, "", &mut config, &patch);
                settings(&config, &present.lock().unwrap())
            }
            ("PUT", "/api/settings/credentials") => {
                let sent: Value = serde_json::from_slice(body).unwrap();
                let key = sent["key"].as_str().unwrap().to_owned();
                present.lock().unwrap()[key] = Value::Bool(!sent["value"].is_null());
                Reply::Http(204, String::new())
            }
            ("GET", "/api/models") => Reply::Http(
                200,
                wire::<darkwire_protocol::ModelsResponse>(json!({"models": [
                    {"id": "qwen3", "providerId": "local"},
                    {"id": "llama4", "providerId": "local"},
                ], "errors": {}})),
            ),
            ("GET", "/api/tools") => Reply::Http(
                200,
                wire::<darkwire_protocol::ToolListResponse>(json!({"tools": [
                    {"name": "read", "description": "Reads a file.", "parameters": {"type": "object"}},
                    {"name": "zz_extra", "description": "A tool no agent names.", "parameters": {"type": "object"}},
                ]})),
            ),
            ("GET", "/api/environments") => Reply::Http(
                200,
                wire::<darkwire_protocol::EnvironmentListResponse>(json!({"environments": [
                    {"name": "box", "weakened": []},
                ]})),
            ),
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

/// The sections in the order the page lists them.
const ROOTS: &[&str] = &[
    "/agents/list",
    "/providers",
    "/tools/mcpServers",
    "/tools/web",
    "/scheduler",
    "/ui",
    "/server",
];

/// The section `n` rows down, open and read. A section read before asked
/// the same lines, so each wait is for one more than there were.
fn section(fake: &Fake, d: &mut Driver, n: usize) {
    let schema = format!("GET /api/settings/schema?path={}", encode(ROOTS[n]));
    let asked = |line: &str| fake.requests().iter().filter(|r| *r == line).count();
    let before = (asked(SETTINGS), asked(&schema));
    d.keys("p");
    d.keys(&format!("{}enter", "down\n".repeat(n)));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while asked(SETTINGS) == before.0 || asked(&schema) == before.1 {
        assert!(std::time::Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    answered(fake, d, SETTINGS);
    answered(fake, d, &schema);
}

/// How many rows down `field` is in the object at `pointer`.
fn row_of(pointer: &str, field: &str) -> usize {
    let whole = whole_schema();
    let node = schema::at(&whole, pointer).unwrap();
    schema::fields(node)
        .iter()
        .position(|(name, _)| *name == field)
        .unwrap()
}

fn down(d: &mut Driver, n: usize) {
    for _ in 0..n {
        d.keys("down");
    }
}

/// Whether any save was sent: its line is kept as it arrives, its body
/// only once read.
fn sent(fake: &Fake) -> bool {
    fake.requests().iter().any(|r| r.starts_with(PATCH))
}

/// Saves, and the body the save sent. Earlier saves asked the same line,
/// so the wait is for one more than there were.
fn saved(fake: &Fake, d: &mut Driver) -> Value {
    let saves = || fake.requests().iter().filter(|r| *r == PATCH).count();
    let before = saves();
    d.keys("ctrl+s");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while saves() == before {
        assert!(std::time::Instant::now() < until, "no save was sent");
        d.pump(10);
    }
    answered(fake, d, PATCH);
    fake.last_body(PATCH).unwrap()
}

#[test]
fn every_section_and_an_agent_fit_both_screens() {
    for h in [170, 240] {
        let fake = server(false);
        let (mut d, _app) = signed_in_at(&fake, h);
        for (n, root) in ROOTS.iter().enumerate() {
            section(&fake, &mut d, n);
            lint(&mut d, root);
            d.keys("up");
            lint(&mut d, root);
            d.keys("esc\nesc");
            assert_eq!(d.depth(), 1, "{root} closed");
        }
        d.keys("p");
        lint(&mut d, "the sections");
        d.keys("esc");
        section(&fake, &mut d, 0);
        d.keys("enter");
        lint(&mut d, "an agent");
        // Up from the first row is the last.
        d.keys("up");
        lint(&mut d, "an agent's last row");
    }
}

#[test]
fn an_agent_is_sent_whole_with_the_field_changed() {
    let fake = server(false);
    let (mut d, app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "temperature"));
    d.keys("enter\ntype 0.5\nenter");
    let body = saved(&fake, &mut d);
    let entry = &body["agents"]["list"]["default"];
    assert_eq!(entry["temperature"], json!(0.5));
    assert!(
        entry["model"].is_string(),
        "the rest of the entry goes too: {entry}"
    );
    assert_eq!(body.as_object().unwrap().len(), 1, "{body}");
    assert_eq!(d.toast(), Some(app.borrow().tr("settings.saved").as_str()));
}

#[test]
fn a_leaf_alone_goes_and_its_label_s_unit_is_kept() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 3);
    down(&mut d, row_of("/tools/web", "maxBytes"));
    d.keys("enter");
    let (_, _) = d.dialog().expect("the size asks");
    d.keys(&format!("{}type 1024\nenter", "backspace\n".repeat(12)));
    let body = saved(&fake, &mut d);
    assert_eq!(body, json!({"tools": {"web": {"maxBytes": 1_048_576}}}));
}

#[test]
fn a_number_out_of_its_range_asks_again_and_says_why() {
    let fake = server(false);
    let (mut d, app) = signed_in(&fake);
    section(&fake, &mut d, 3);
    down(&mut d, row_of("/tools/web", "cacheEntries"));
    d.keys(&format!("enter\n{}type x\nenter", "backspace\n".repeat(12)));
    let why = d.dialog().and_then(|(_, why)| why).map(str::to_owned);
    assert_eq!(why, Some(app.borrow().tr("settings.notNumber")));
}

#[test]
fn a_refused_save_says_why_and_marks_the_field() {
    let fake = server(true);
    let (mut d, app) = signed_in(&fake);
    section(&fake, &mut d, 3);
    down(&mut d, row_of("/tools/web", "userAgent"));
    d.keys("enter\ntype x\nenter");
    let before = d.frame().pixels().to_vec();
    d.keys("ctrl+s");
    answered(&fake, &mut d, PATCH);
    let note = app.borrow().tr_with(
        "settings.refused",
        darkwire_i18n::args!["reason" => "Invalid settings"],
    );
    assert_eq!(d.toast(), Some(note.as_str()));
    d.wait(3000);
    assert_ne!(d.frame().pixels(), before.as_slice(), "the row says why");
    lint(&mut d, "the refused field");
}

#[test]
fn a_choice_offers_default_where_the_entry_goes_whole() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "reasoningEffort"));
    d.keys("enter");
    // Default, then off, minimal, low.
    d.keys("down\ndown\ndown\nenter");
    let body = saved(&fake, &mut d);
    assert_eq!(body["agents"]["list"]["default"]["reasoningEffort"], "low");
    d.keys("enter\nup\nup\nup\nenter");
    let body = saved(&fake, &mut d);
    assert!(
        body["agents"]["list"]["default"]
            .get("reasoningEffort")
            .is_none(),
        "Default leaves it out: {body}"
    );
}

#[test]
fn a_model_is_picked_from_the_server_s_list() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    heard(&fake, &mut d, "GET /api/models");
    answered(&fake, &mut d, "GET /api/models");
    down(&mut d, row_of("/agents/list/x", "model"));
    d.keys("enter\ndown\ndown\nenter");
    let body = saved(&fake, &mut d);
    assert_eq!(body["agents"]["list"]["default"]["model"], "llama4");
}

#[test]
fn an_agent_renamed_goes_with_its_rename_and_one_deleted_goes_as_null() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    // A second agent, saved, then renamed.
    d.keys("n\ntype helper\nenter\nesc");
    let body = saved(&fake, &mut d);
    assert!(body["agents"]["list"]["helper"].is_object(), "{body}");
    // The new entry stays selected.
    d.keys("r");
    d.keys(&format!("{}type aide\nenter", "backspace\n".repeat(6)));
    let body = saved(&fake, &mut d);
    assert_eq!(
        body["renameAgents"],
        json!([{"from": "helper", "to": "aide"}])
    );
    d.keys("d");
    hold_yes(&mut d);
    let body = saved(&fake, &mut d);
    assert_eq!(body["agents"]["list"]["aide"], Value::Null);
}

#[test]
fn a_provider_s_key_waits_for_the_provider_then_goes_to_the_vault() {
    let fake = server(false);
    let (mut d, app) = signed_in(&fake);
    section(&fake, &mut d, 1);
    d.keys("n\ntype local\nenter");
    // The key row is first.
    d.keys("enter");
    assert_eq!(
        d.toast(),
        Some(app.borrow().tr("settings.keyFirst").as_str())
    );
    down(&mut d, 1 + row_of("/providers/x", "type"));
    d.keys("enter\ntype ollama\nenter");
    let body = saved(&fake, &mut d);
    assert_eq!(body["providers"]["local"]["type"], "ollama");
    d.keys("up\nenter\ntype sk-1\nenter");
    answered(&fake, &mut d, "PUT /api/settings/credentials");
    assert_eq!(
        fake.last_body("PUT /api/settings/credentials"),
        Some(json!({"namespace": "providers", "key": "local", "value": "sk-1"}))
    );
    assert_eq!(
        d.toast(),
        Some(app.borrow().tr("settings.keySaved").as_str())
    );
}

#[test]
fn esc_over_unsaved_changes_asks_first() {
    let fake = server(false);
    let (mut d, app) = signed_in(&fake);
    section(&fake, &mut d, 4);
    d.keys("enter");
    d.keys("esc");
    assert_eq!(
        d.dialog().map(|(title, _)| title.to_owned()),
        Some(app.borrow().tr("settings.discardTitle"))
    );
    hold_yes(&mut d);
    assert_eq!(d.depth(), 2, "back on the sections");
    assert!(!sent(&fake), "nothing was sent");
}

/// The dialog's error once `typed` was entered in the field `rows` down,
/// and back on the first row with the dialog closed.
fn refused_value(d: &mut Driver, rows: usize, typed: &str) -> Option<String> {
    down(d, rows);
    d.keys(&format!(
        "enter\n{}type {typed}\nenter",
        "backspace\n".repeat(24)
    ));
    let why = d.dialog().and_then(|(_, why)| why).map(str::to_owned);
    d.keys("esc");
    for _ in 0..rows {
        d.keys("up");
    }
    why
}

#[test]
fn a_number_must_be_whole_and_within_its_bounds() {
    let fake = server(false);
    let (mut d, app) = signed_in(&fake);
    let tr = |key: &str| app.borrow().tr(key);
    section(&fake, &mut d, 3);
    let rows = row_of("/tools/web", "cacheEntries");
    assert_eq!(
        refused_value(&mut d, rows, "1.5"),
        Some(tr("settings.notWhole"))
    );
    // Asked again and sent unchanged, it is still refused.
    down(&mut d, rows);
    d.keys("enter\ntype x\nenter\nenter");
    let why = d.dialog().and_then(|(_, why)| why).map(str::to_owned);
    assert_eq!(why, Some(tr("settings.notNumber")));
    d.keys("esc");
    d.keys("esc\nesc");
    section(&fake, &mut d, 6);
    down(&mut d, row_of("/server", "hub"));
    d.keys("enter");
    let at_least = app
        .borrow()
        .tr_with("settings.atLeast", darkwire_i18n::args!["min" => "1"]);
    let rows = row_of("/server/hub", "maxSessions");
    assert_eq!(refused_value(&mut d, rows, "0"), Some(at_least));
    d.keys("esc\nesc\nesc");
    section(&fake, &mut d, 0);
    d.keys("enter");
    let at_most = app
        .borrow()
        .tr_with("settings.atMost", darkwire_i18n::args!["max" => "2"]);
    let rows = row_of("/agents/list/x", "temperature");
    assert_eq!(refused_value(&mut d, rows, "3"), Some(at_most));
}

#[test]
fn a_scaled_whole_number_takes_a_fraction_of_its_unit() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 3);
    down(&mut d, row_of("/tools/web", "maxBytes"));
    d.keys(&format!(
        "enter\n{}type 1.0005\nenter",
        "backspace\n".repeat(12)
    ));
    assert!(d.dialog().is_none(), "1.0005 KB rounds to 1,025 bytes");
    let body = saved(&fake, &mut d);
    assert_eq!(body, json!({"tools": {"web": {"maxBytes": 1025}}}));
}

#[test]
fn a_rename_back_sends_nothing_and_a_renamed_agent_deleted_goes_under_its_saved_name() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("n\ntype helper\nenter\nesc");
    saved(&fake, &mut d);
    let rename = |d: &mut Driver, from: &str, to: &str| {
        d.keys("r");
        d.keys(&format!(
            "{}type {to}\nenter",
            "backspace\n".repeat(from.len())
        ));
    };
    rename(&mut d, "helper", "aide");
    rename(&mut d, "aide", "helper");
    d.keys("ctrl+s");
    d.pump(200);
    let saves = fake
        .requests()
        .iter()
        .filter(|r| r.starts_with(PATCH))
        .count();
    assert_eq!(saves, 1, "nothing changed, so nothing goes");
    rename(&mut d, "helper", "aide");
    d.keys("d");
    hold_yes(&mut d);
    let body = saved(&fake, &mut d);
    assert_eq!(body, json!({"agents": {"list": {"helper": null}}}));
}

#[test]
fn a_name_taken_asks_again() {
    let fake = server(false);
    let (mut d, app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    let taken = app
        .borrow()
        .tr_with("settings.taken", darkwire_i18n::args!["name" => "default"]);
    d.keys("n\ntype default\nenter");
    assert_eq!(d.dialog().and_then(|(_, why)| why), Some(taken.as_str()));
    d.keys(&format!(
        "{}type helper\nenter\nesc",
        "backspace\n".repeat(7)
    ));
    d.keys("r");
    d.keys(&format!("{}type default\nenter", "backspace\n".repeat(6)));
    assert_eq!(d.dialog().and_then(|(_, why)| why), Some(taken.as_str()));
}

#[test]
fn nothing_starts_and_esc_waits_while_a_save_is_out() {
    let fake = server_with(Opts {
        slow_save: true,
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("n\ntype helper\nenter\nesc\nctrl+s");
    heard(&fake, &mut d, PATCH);
    d.keys("n");
    assert!(d.dialog().is_none(), "no New while saving");
    d.keys("esc");
    assert!(d.dialog().is_none(), "no discard while saving");
    assert_eq!(d.depth(), 3, "the form stays");
    answered(&fake, &mut d, PATCH);
    d.keys("esc");
    assert_eq!(d.depth(), 2, "saved, so Esc closes");
}

#[test]
fn a_field_is_named_in_the_web_s_words() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    let web: Value =
        serde_json::from_str(include_str!("../../../packages/i18n/locales/en/web.json")).unwrap();
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "maxToolIterations"));
    d.keys("enter");
    let title = d.dialog().map(|(title, _)| title.to_owned());
    // Not the field's own name made readable: "Max tool iterations".
    assert_eq!(
        title.as_deref(),
        web["agents"]["maxToolIterations"].as_str()
    );
    assert_ne!(title, Some(schema::readable("maxToolIterations")));
}

#[test]
fn a_prompt_opens_in_the_editor_and_its_lines_come_back() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "systemPrompt"));
    d.keys("enter");
    assert_eq!(d.depth(), 5, "the editor, not a dialog");
    lint(&mut d, "the editor");
    d.keys("type Be brief.\nenter\ntype Twice.\nesc\nesc");
    assert_eq!(d.depth(), 4);
    let body = saved(&fake, &mut d);
    assert_eq!(
        body["agents"]["list"]["default"]["systemPrompt"],
        "Be brief.\nTwice."
    );
}

#[test]
fn a_long_value_opens_in_the_editor_and_comes_back_whole() {
    let fake = server_with(Opts {
        seed: Some(|config| config["tools"]["web"]["userAgent"] = json!("x".repeat(300))),
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 3);
    down(&mut d, row_of("/tools/web", "userAgent"));
    d.keys("enter");
    assert!(d.dialog().is_none(), "a dialog would cut it at 255 bytes");
    assert_eq!(d.depth(), 4);
    d.keys("esc\nesc\nctrl+s");
    d.pump(200);
    assert!(!sent(&fake), "it came back as it was");
}

#[test]
fn a_list_of_tools_is_picked_from_the_server_s_and_a_pick_left_adds_nothing() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "pinnedTools"));
    d.keys("enter");
    answered(&fake, &mut d, "GET /api/tools");
    d.keys("n");
    assert_eq!(d.depth(), 6, "a pick of the tools");
    d.keys("esc\nctrl+s");
    d.pump(200);
    assert!(!sent(&fake), "the pick was left");
    d.keys("n\ndown\nenter");
    let body = saved(&fake, &mut d);
    assert_eq!(
        body["agents"]["list"]["default"]["pinnedTools"],
        json!(["zz_extra"])
    );
}

#[test]
fn a_tool_s_policy_is_added_for_a_tool_not_set_yet() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    let set = darkwire_protocol::config::default_agent_tools();
    let free: Vec<&str> = ["read", "zz_extra"]
        .into_iter()
        .filter(|t| !set.contains_key(*t))
        .collect();
    let at = free.iter().position(|t| *t == "zz_extra").unwrap();
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "tools"));
    d.keys("enter");
    answered(&fake, &mut d, "GET /api/tools");
    d.keys("n");
    down(&mut d, at);
    // Then its policy: allow, ask, deny.
    d.keys("enter\ndown\nenter");
    let body = saved(&fake, &mut d);
    let tools = &body["agents"]["list"]["default"]["tools"];
    assert_eq!(tools["zz_extra"], "ask");
    assert_eq!(tools.as_object().unwrap().len(), set.len() + 1, "{tools}");
}

#[test]
fn an_environment_is_picked_from_the_server_s() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "environment"));
    d.keys("enter");
    answered(&fake, &mut d, "GET /api/environments");
    // Default, then box.
    d.keys("enter\ndown\nenter");
    let body = saved(&fake, &mut d);
    assert_eq!(
        body["agents"]["list"]["default"]["environment"]["name"],
        "box"
    );
}

#[test]
fn a_provider_is_not_renamed_since_its_key_stays_under_its_name() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 1);
    d.keys("n\ntype local\nenter\nesc\nr");
    assert!(d.dialog().is_none());
}

#[test]
fn an_error_under_an_entry_marks_its_row() {
    let fake = server_with(Opts {
        refuse: Some("/agents/list/default/temperature"),
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "temperature"));
    d.keys("enter\ntype 0.5\nenter\nesc");
    let before = d.frame().pixels().to_vec();
    d.keys("ctrl+s");
    answered(&fake, &mut d, PATCH);
    d.wait(3000);
    assert_ne!(d.frame().pixels(), before.as_slice(), "the row says why");
    lint(&mut d, "the marked row");
}

#[test]
fn a_new_entry_left_unanswered_is_taken_away() {
    let fake = server_with(Opts {
        // Whole numbers, so a typed value can be refused.
        schema_seed: Some(|schema| {
            schema["properties"]["server"]["properties"]["allowedHosts"]["items"] =
                json!({"type": "integer", "minimum": 1});
        }),
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 6);
    down(&mut d, row_of("/server", "allowedHosts"));
    d.keys("enter\nn\nesc");
    d.keys("n\ntype x\nenter");
    assert!(d.dialog().is_some_and(|(_, why)| why.is_some()));
    let title = d.dialog().map(|(title, _)| title.to_owned());
    assert_eq!(title, Some(d.title()), "asked under the list's name");
    d.keys("esc\nctrl+s");
    d.pump(200);
    assert!(!sent(&fake), "nothing was added");
}

#[test]
fn an_agent_renamed_before_its_first_save_goes_as_new() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("n\ntype helper\nenter\nesc\nr");
    d.keys(&format!("{}type aide\nenter", "backspace\n".repeat(6)));
    let body = saved(&fake, &mut d);
    assert!(body.get("renameAgents").is_none(), "{body}");
    assert!(body["agents"]["list"]["aide"].is_object(), "{body}");
}

#[test]
fn a_value_past_the_editor_s_room_is_read_only() {
    let fake = server_with(Opts {
        seed: Some(|config| config["tools"]["web"]["userAgent"] = json!("x".repeat(70 * 1024))),
        ..Opts::default()
    });
    let (mut d, app) = signed_in(&fake);
    section(&fake, &mut d, 3);
    down(&mut d, row_of("/tools/web", "userAgent"));
    d.keys("enter");
    assert_eq!(d.depth(), 3, "nothing opened");
    assert_eq!(
        d.toast(),
        Some(app.borrow().tr("settings.readOnly").as_str())
    );
}

#[test]
fn a_model_is_typed_when_the_list_cannot_be_read() {
    let fake = server_with(Opts {
        models_fail: true,
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    answered(&fake, &mut d, "GET /api/models");
    assert!(d.toast().is_none(), "a list read late is no news");
    down(&mut d, row_of("/agents/list/x", "model"));
    d.keys("enter");
    assert!(d.dialog().is_some(), "typed instead");
}

#[test]
fn a_section_that_cannot_be_read_says_so_on_the_page() {
    let fake = server_with(Opts {
        settings_fail: true,
        ..Opts::default()
    });
    let (mut d, _app) = signed_in_at(&fake, 170);
    d.keys("p\nenter");
    answered(&fake, &mut d, SETTINGS);
    assert!(d.toast().is_none(), "the page says it");
    lint(&mut d, "the failed section");
    d.keys("ctrl+s\nn");
    assert!(d.dialog().is_none());
}

#[test]
fn left_and_right_step_a_choice_through_default_and_flip_a_switch() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "reasoningEffort"));
    d.keys("right");
    let body = saved(&fake, &mut d);
    assert_eq!(body["agents"]["list"]["default"]["reasoningEffort"], "off");
    d.keys("left");
    let body = saved(&fake, &mut d);
    assert!(
        body["agents"]["list"]["default"]
            .get("reasoningEffort")
            .is_none(),
        "Default comes before the first word: {body}"
    );
    d.keys("left");
    let body = saved(&fake, &mut d);
    assert_eq!(
        body["agents"]["list"]["default"]["reasoningEffort"],
        "xhigh"
    );
    // A model none of the choices names: Left starts from the last.
    answered(&fake, &mut d, "GET /api/models");
    for _ in 0..row_of("/agents/list/x", "reasoningEffort") {
        d.keys("up");
    }
    down(&mut d, row_of("/agents/list/x", "model"));
    d.keys("left");
    let body = saved(&fake, &mut d);
    assert_eq!(body["agents"]["list"]["default"]["model"], "llama4");
    d.keys("esc\nesc\nesc");
    section(&fake, &mut d, 4);
    d.keys("right");
    let body = saved(&fake, &mut d);
    assert_eq!(body, json!({"scheduler": {"enabled": false}}));
}

#[test]
fn a_row_does_not_change_while_its_save_is_out() {
    let fake = server_with(Opts {
        slow_save: true,
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 4);
    d.keys("enter\nctrl+s");
    heard(&fake, &mut d, PATCH);
    let before = d.frame().pixels().to_vec();
    d.keys("right");
    assert_eq!(
        d.frame().pixels(),
        before.as_slice(),
        "the answer would undo it"
    );
}

#[test]
fn a_field_handed_back_as_it_was_changes_nothing() {
    let fake = server_with(Opts {
        seed: Some(|config| {
            config["agents"]["list"]["default"]["systemPrompt"] = json!("  a\n");
        }),
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    // A prompt with spaces and a line end, and an empty one, in the editor.
    for field in ["systemPrompt", "livePrompt"] {
        down(&mut d, row_of("/agents/list/x", field));
        d.keys("enter\nesc\nesc");
        for _ in 0..row_of("/agents/list/x", field) {
            d.keys("up");
        }
    }
    // An empty label in a dialog.
    down(&mut d, row_of("/agents/list/x", "label"));
    d.keys("enter\nenter");
    d.keys("ctrl+s");
    d.pump(200);
    assert!(!sent(&fake), "nothing changed");
    d.keys("esc\nesc");
    assert_eq!(d.depth(), 2, "and nothing asks to be dropped");
}

#[test]
fn typed_text_keeps_its_spaces() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "wrapUpPrompt"));
    d.keys("enter\ntype  Wrap up.\nenter\nesc\nesc");
    let body = saved(&fake, &mut d);
    assert_eq!(
        body["agents"]["list"]["default"]["wrapUpPrompt"],
        " Wrap up.\n"
    );
}

#[test]
fn an_entry_that_cannot_be_deleted_cannot_be_renamed() {
    let fake = server_with(Opts {
        schema_seed: Some(|schema| {
            let servers = &mut schema["properties"]["tools"]["properties"]["mcpServers"];
            servers
                .as_object_mut()
                .unwrap()
                .remove("x-darkwire-null-deletes");
        }),
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 2);
    d.keys("n\ntype files\nenter\nesc\nr");
    assert!(d.dialog().is_none());
}

#[test]
fn an_agent_saved_is_offered_where_agents_are_picked() {
    let fake = server(false);
    let (mut d, _app) = signed_in(&fake);
    section(&fake, &mut d, 0);
    // The default's first subagent, made before there is a second agent.
    d.keys("enter");
    down(&mut d, row_of("/agents/list/x", "subagents"));
    d.keys("enter\nn\nesc\nesc\nesc");
    d.keys("n\ntype helper\nenter\nesc");
    saved(&fake, &mut d);
    d.keys("up\nenter");
    down(&mut d, row_of("/agents/list/x", "subagents"));
    d.keys("enter\nenter");
    down(&mut d, row_of("/agents/list/x/subagents/0", "id"));
    // Default (the field may go), default, helper.
    d.keys("enter\ndown\ndown\nenter");
    let body = saved(&fake, &mut d);
    assert_eq!(
        body["agents"]["list"]["default"]["subagents"][0]["id"],
        "helper"
    );
}

fn three_rules(config: &mut Value) {
    config["agents"]["list"]["default"]["exec"]["rules"] = json!([
        {"action": "allow", "argv": ["a"]},
        {"action": "allow", "argv": ["b"]},
        {"action": "allow", "argv": ["c"]},
    ]);
}

/// The screen under the top bar, whose clock moves.
fn body(d: &mut Driver) -> Vec<u16> {
    let frame = d.frame();
    let width = usize::try_from(frame.width()).unwrap();
    frame.pixels()[20 * width..].to_vec()
}

/// Opens the default agent's exec settings, on its rules row.
fn exec_rules(fake: &Fake, d: &mut Driver) {
    section(fake, d, 0);
    d.keys("enter");
    down(d, row_of("/agents/list/x", "exec"));
    d.keys("enter");
    down(d, row_of("/agents/list/x/exec", "rules"));
}

#[test]
fn a_list_item_moves_up_and_down_and_the_selection_follows() {
    let fake = server_with(Opts {
        seed: Some(three_rules),
        ..Opts::default()
    });
    let (mut d, _app) = signed_in(&fake);
    exec_rules(&fake, &mut d);
    // a stays at the top, then goes down to the end and stays there.
    d.keys("enter\nctrl+up\nctrl+down\nctrl+down\nctrl+down");
    let body = saved(&fake, &mut d);
    let argv: Vec<&Value> = body["agents"]["list"]["default"]["exec"]["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["argv"][0])
        .collect();
    assert_eq!(argv, [&json!("b"), &json!("c"), &json!("a")]);
}

#[test]
fn a_list_moved_or_cut_forgets_what_a_refusal_said_of_its_items() {
    for cut in [false, true] {
        let fake = server_with(Opts {
            refuse: Some("/agents/list/default/exec/rules/2/argv"),
            seed: Some(three_rules),
            ..Opts::default()
        });
        let (mut d, _app) = signed_in(&fake);
        // A change to save, on a row above the rules.
        section(&fake, &mut d, 0);
        d.keys("enter");
        down(&mut d, row_of("/agents/list/x", "exec"));
        d.keys("enter");
        down(&mut d, row_of("/agents/list/x/exec", "timeoutMs"));
        d.keys("enter\ntype 5\nenter");
        for _ in 0..row_of("/agents/list/x/exec", "timeoutMs") {
            d.keys("up");
        }
        down(&mut d, row_of("/agents/list/x/exec", "rules"));
        // Still, past the selection's slide.
        d.wait(500);
        let clean = body(&mut d);
        d.keys("ctrl+s");
        answered(&fake, &mut d, PATCH);
        // Past the refusal's toast.
        d.pump(50).wait(2500);
        assert_ne!(body(&mut d), clean, "the rules row is marked");
        // The third item moves up, or goes and a new third takes its place.
        d.keys("enter\ndown\ndown");
        if cut {
            d.keys("d");
            hold_yes(&mut d);
            d.keys("n\nesc");
        } else {
            d.keys("ctrl+up");
        }
        d.keys("esc");
        d.wait(500);
        assert_eq!(body(&mut d), clean, "cut: {cut}");
    }
}
