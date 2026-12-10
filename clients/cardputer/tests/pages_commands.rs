//! Slash commands: what is one, when each refuses, the agent patch, and the
//! menu a slash opens.

use darkwire_cardputer::app::{App, Memory, Shared};
use darkwire_cardputer::pages::chat::Chat;
use darkwire_cardputer::pages::commands::{
    Builtin, Change, Parsed, Refusal, agent_patch, parse, refusal,
};
use gh0st_app::testing::Driver;
use serde_json::json;

#[test]
fn a_name_its_words_and_its_tail() {
    assert_eq!(
        parse("/rename  a long   title "),
        Some(Parsed {
            name: "rename".to_owned(),
            args: ["a", "long", "title"].map(String::from).to_vec(),
            tail: "a long   title".to_owned(),
        })
    );
    assert_eq!(parse("/slack-post hello").unwrap().name, "slack-post");
    for prose in [
        "/usr/bin/env is on the path",
        "/etc/hosts",
        "/Users/rezor/Code",
        "clear the history",
        "try /clear next time",
        "",
        "/404",
        "/2fa-setup",
        "/",
    ] {
        assert_eq!(parse(prose), None, "{prose:?}");
    }
}

#[test]
fn each_refuses_as_the_web_does() {
    let check = |text: &str, busy: bool, stored: bool| {
        let parsed = parse(text).unwrap();
        refusal(Builtin::named(&parsed.name).unwrap(), &parsed, busy, stored)
    };
    let usage = |key: &'static str| Some(Refusal::Usage(key));
    assert_eq!(check("/new", false, false), None);
    assert_eq!(check("/stop", false, true), Some(Refusal::NotRunning));
    assert_eq!(check("/stop", true, true), None);
    for needs_a_row in ["/clear", "/compact", "/branch", "/rename x"] {
        assert_eq!(check(needs_a_row, false, false), Some(Refusal::NothingYet));
        assert_eq!(check(needs_a_row, false, true), None);
    }
    assert_eq!(
        check("/rename", false, false),
        usage("commands.errors.usageRename"),
        "usage before anything else"
    );
    assert_eq!(
        check("/agent", false, true),
        usage("commands.errors.usageAgent")
    );
    assert_eq!(
        check("/model", false, true),
        usage("commands.errors.usageModel")
    );
    assert_eq!(check("/model qwen3", false, false), None);
    for (text, ok) in [
        ("/effort high", true),
        ("/effort default", true),
        ("/effort max", false),
        ("/effort", false),
        ("/temperature 0.7", true),
        ("/temperature 2", true),
        ("/temperature default", true),
        ("/temperature 2.1", false),
        ("/temperature -1", false),
        ("/temperature NaN", false),
    ] {
        assert_eq!(check(text, false, true).is_none(), ok, "{text}");
    }
}

#[test]
fn the_agent_goes_back_whole_and_default_leaves_the_key_out() {
    let settings = json!({"config": {"agents": {"list": {"default": {
        "model": "old", "provider": "a", "systemPrompt": "Be brief.",
        "tools": {"exec": "ask"}, "reasoningEffort": "low", "temperature": 0.2,
    }}}}});
    let model = agent_patch(
        &settings,
        "default",
        &Change::Model {
            id: "qwen3".to_owned(),
            provider: "fake".to_owned(),
        },
    );
    let entry = &model["agents"]["list"]["default"];
    assert_eq!(
        (&entry["model"], &entry["provider"]),
        (&json!("qwen3"), &json!("fake"))
    );
    assert_eq!(entry["systemPrompt"], "Be brief.");
    assert_eq!(entry["tools"], json!({"exec": "ask"}));

    let off = agent_patch(&settings, "default", &Change::Effort(None));
    assert!(
        off["agents"]["list"]["default"]
            .get("reasoningEffort")
            .is_none()
    );
    assert_eq!(off["agents"]["list"]["default"]["temperature"], 0.2);
    let warm = agent_patch(&settings, "default", &Change::Temperature(Some(1.0)));
    assert_eq!(warm["agents"]["list"]["default"]["temperature"], 1.0);
    let cold = agent_patch(&settings, "default", &Change::Temperature(None));
    assert!(
        cold["agents"]["list"]["default"]
            .get("temperature")
            .is_none()
    );

    let unlisted = agent_patch(
        &settings,
        "helper",
        &Change::Effort(Some("high".to_owned())),
    );
    assert_eq!(
        unlisted,
        json!({"agents": {"list": {"helper": {"reasoningEffort": "high"}}}})
    );
}

fn chat(w: i32, h: i32) -> (Driver, Shared) {
    let app = App::new(Box::new(Memory::default())).shared();
    app.borrow_mut().store.open("s1");
    let mut d = Driver::sized(Chat::new(app.clone(), "First"), w, h);
    d.frame();
    (d, app)
}

#[test]
fn a_slash_lists_the_commands_and_one_that_needs_words_asks_for_them() {
    for (w, h) in [(320, 170), (320, 240)] {
        let (mut d, app) = chat(w, h);
        d.keys("enter\ntype /");
        assert_eq!(d.title(), app.borrow().tr("commands.title"));
        assert_eq!(d.lint(), Vec::<String>::new());
        // Esc keeps the slash, to type a command by hand.
        d.keys("esc\ntype stop\nenter");
        assert_eq!(d.depth(), 1, "a refused command closes at once");
        assert_eq!(
            d.toast(),
            Some(app.borrow().tr("commands.errors.notRunning").as_str())
        );
        // Typed straight on, the letters go past the menu to the composer.
        d.keys("type /stop\nenter");
        assert_eq!(d.depth(), 1, "a refused command closes at once");
        assert_eq!(
            d.toast(),
            Some(app.borrow().tr("commands.errors.notRunning").as_str())
        );
        // /new, /clear, /compact, /rename: Rename takes words.
        d.keys("type /\ndown\ndown\ndown\nenter");
        assert_eq!(d.depth(), 1);
        d.keys("type Plans\nenter");
        assert_eq!(
            d.toast(),
            Some(app.borrow().tr("commands.errors.nothingYet").as_str()),
            "/rename Plans ran, in a chat with nothing stored"
        );
    }
}
