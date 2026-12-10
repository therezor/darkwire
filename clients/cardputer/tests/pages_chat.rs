//! Chat with no server: choosing an entry, what Enter opens on it, and the
//! helpers behind its actions.

use darkwire_cardputer::app::{App, Memory, Shared, tokens};
use darkwire_cardputer::pages::approval::{Approval, format_pattern, patterns};
use darkwire_cardputer::pages::call::Call;
use darkwire_cardputer::pages::chat::{Act, Chat, Move, acts, branch_point, bring};
use darkwire_cardputer::pages::run;
use darkwire_cardputer::store::{Entry, Item, Tool, Transcript};
use darkwire_protocol::messages::StoredMessage;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

fn row(seq: u64, message: &Value) -> StoredMessage {
    serde_json::from_value(json!({
        "id": seq.to_string(), "sessionKey": "s1", "seq": seq, "createdAtMs": seq,
        "turnId": "t", "message": message,
    }))
    .unwrap()
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": text}]})
}

fn answer(text: &str) -> Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
}

/// A question, a step that reads a file, and the answer.
fn turn() -> Vec<StoredMessage> {
    vec![
        row(1, &user("Read a.txt")),
        row(
            2,
            &json!({
                "role": "assistant", "content": [{"type": "text", "text": "Reading it."}],
                "toolCalls": [{"id": "c", "name": "read", "argumentsJson": "{\"path\":\"a.txt\"}"}],
            }),
        ),
        row(
            3,
            &json!({"role": "tool", "toolCallId": "c", "name": "read", "content": "hello"}),
        ),
        row(4, &answer("Done.")),
    ]
}

/// An app with `s1` open on `rows`, oldest first.
fn opened(rows: &[StoredMessage]) -> Shared {
    let app = App::new(Box::new(Memory::default())).shared();
    let mut a = app.borrow_mut();
    a.store.open("s1");
    let newest_first: Vec<StoredMessage> = rows.iter().rev().cloned().collect();
    a.store
        .transcript
        .as_mut()
        .unwrap()
        .set_tail(&newest_first, None);
    drop(a);
    app
}

fn chat(app: &Shared, w: i32, h: i32) -> Driver {
    let mut d = Driver::sized(Chat::new(app.clone(), "First"), w, h);
    d.frame();
    d
}

/// Presses `key` and draws, as the loop does between keys a person types.
fn press(d: &mut Driver, key: &str) {
    d.keys(key);
    d.frame();
}

/// Opens the chosen entry's actions and copies it.
fn copy(d: &mut Driver) -> String {
    press(d, "enter");
    assert_eq!(d.depth(), 2, "Enter opened the actions");
    press(d, "enter");
    assert_eq!(d.depth(), 1);
    String::from_utf8(d.clipboard().unwrap_or_default().to_vec()).unwrap()
}

#[test]
fn up_chooses_the_newest_and_each_up_the_one_before() {
    let app = opened(&turn());
    let mut d = chat(&app, 320, 170);
    d.keys("up");
    assert_eq!(copy(&mut d), "Done.");
    assert_eq!(d.toast(), Some(app.borrow().tr("actions.copied").as_str()));

    d.keys("up\nenter");
    assert_eq!(d.title(), "read", "a call opens whole");
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("esc");

    d.keys("up");
    assert_eq!(copy(&mut d), "Reading it.");
    d.keys("up");
    assert_eq!(copy(&mut d), "Read a.txt");
    d.keys("up");
    assert_eq!(copy(&mut d), "Read a.txt", "the oldest stays chosen");
}

#[test]
fn down_past_the_newest_goes_back_to_writing() {
    let app = opened(&turn());
    let mut d = chat(&app, 320, 170);
    d.keys("up\nup\ndown\ndown\nenter");
    assert_eq!(d.depth(), 1, "Enter writes again");
    d.keys("type hi\nenter");
    let a = app.borrow();
    assert_eq!(a.store.transcript.as_ref().unwrap().pending.len(), 1);
}

#[test]
fn up_reads_through_a_tall_answer_before_moving_on() {
    let long = (1..=40)
        .map(|n| format!("Line {n}."))
        .collect::<Vec<_>>()
        .join("\n\n");
    let app = opened(&[row(1, &user("Tell me")), row(2, &answer(&long))]);
    let mut d = chat(&app, 320, 170);
    press(&mut d, "up");
    press(&mut d, "up");
    assert_eq!(copy(&mut d), long, "the second Up scrolled the answer");
    for _ in 0..200 {
        press(&mut d, "up");
    }
    assert_eq!(copy(&mut d), "Tell me");
}

#[test]
fn the_actions_and_the_turn_fit_both_screens() {
    for (w, h) in [(320, 170), (320, 240)] {
        let app = opened(&turn());
        let mut d = chat(&app, w, h);
        d.keys("up\nenter");
        assert_eq!(d.title(), app.borrow().tr("actions.title"));
        assert_eq!(d.lint(), Vec::<String>::new());
        // Copy, Regenerate, Branch, Info.
        d.keys("down\ndown\ndown\nenter");
        assert_eq!(d.title(), app.borrow().tr("info.title"));
        assert_eq!(d.lint(), Vec::<String>::new());
    }
}

#[test]
fn always_offers_the_narrowest_wildcard_first_and_never_for_a_shell() {
    let app = App::new(Box::new(Memory::default())).shared();
    let frames = [
        json!({"type": "turn.start", "seq": 1, "sessionKey": "s1", "turnId": "t", "agentId": "a", "model": "m", "provider": "p"}),
        json!({
            "type": "tool.approvalRequest", "seq": 2, "turnId": "t", "callId": "c", "name": "exec",
            "args": {"argv": ["/usr/bin/cargo", "test", "-p", "x"]}, "risk": "exec",
            "expiresAtMs": u64::MAX / 2,
            "command": {"argv": ["/usr/bin/cargo", "test", "-p", "x"], "shell": false},
        }),
    ];
    {
        let mut a = app.borrow_mut();
        a.store.open("s1");
        for f in frames {
            a.store.apply(&serde_json::from_value(f).unwrap(), 0);
        }
        assert!(!a.store.prompt.as_ref().unwrap().shell);
    }
    let mut d = Driver::sized(Approval::new(app.clone()), 320, 170);
    d.keys("a");
    assert_eq!(d.title(), app.borrow().tr("approval.always"));
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("esc");
    assert!(app.borrow().store.prompt.is_some(), "Esc answers nothing");
}

#[test]
fn patterns_match_the_web() {
    let argv: Vec<String> = ["/usr/bin/cargo", "test", "--release", "-p", "x"]
        .map(String::from)
        .to_vec();
    let shown: Vec<String> = patterns(&argv).iter().map(|p| format_pattern(p)).collect();
    assert_eq!(
        shown,
        [
            "cargo test --release -p x",
            "cargo test --release *",
            "cargo test *",
            "cargo *"
        ]
    );
    let ls: Vec<String> = patterns(&["ls".to_owned()])
        .iter()
        .map(|p| format_pattern(p))
        .collect();
    assert_eq!(ls, ["ls", "ls *"]);
    assert!(patterns(&[]).is_empty());
    let windows = patterns(&["C:\\Tools\\git.EXE".to_owned()]);
    assert_eq!(windows[0], ["git"]);
    assert_eq!(patterns(&[".exe".to_owned()])[0], [".exe"]);
    let quoted = ["echo", "", "say \"hi\"", "back\\slash", "a b"].map(String::from);
    assert_eq!(
        format_pattern(&quoted),
        r#"echo '' "say \"hi\"" "back\\slash" "a b""#
    );
}

#[test]
fn token_counts_read_short() {
    assert_eq!(tokens(999), "999");
    assert_eq!(tokens(1_000), "1k");
    assert_eq!(tokens(41_234), "41.2k");
    assert_eq!(tokens(999_949), "999.9k");
    assert_eq!(tokens(999_950), "1M");
    assert_eq!(tokens(1_500_000), "1.5M");
}

fn entry(seq: u64, item: Item) -> Entry {
    Entry {
        seq,
        turn: Some("t".to_owned()),
        item,
        clipped: None,
        attached: false,
    }
}

#[test]
fn the_actions_follow_what_the_entry_is() {
    let question = entry(3, Item::User("q".to_owned()));
    let reply = entry(4, Item::Answer("a".to_owned()));
    assert_eq!(
        acts(&question, false, Some(2)),
        [Act::Copy, Act::Edit, Act::Branch]
    );
    assert_eq!(
        acts(&reply, false, Some(5)),
        [Act::Copy, Act::Regenerate, Act::Branch, Act::Info]
    );
    assert_eq!(
        acts(&reply, true, Some(5)),
        [Act::Copy, Act::Branch, Act::Info],
        "nothing starts a second turn"
    );
    let live = entry(0, Item::Answer("a".to_owned()));
    assert_eq!(acts(&live, false, None), [Act::Copy], "not stored yet");
    let first = entry(1, Item::User("q".to_owned()));
    assert_eq!(
        acts(&first, false, Some(0)),
        [Act::Copy, Act::Edit],
        "no branch before the first question"
    );
    let with_image = Entry {
        attached: true,
        ..question.clone()
    };
    assert_eq!(acts(&with_image, false, Some(2)), [Act::Copy, Act::Branch]);
    let clipped = Entry {
        clipped: Some("/message/content/0/text".to_owned()),
        ..reply
    };
    assert_eq!(
        acts(&clipped, false, None)[..2],
        [Act::Copy, Act::ReadWhole]
    );
    // A thought shares its answer's seq, but only its words are its own.
    let thought = entry(4, Item::Thought(Some(1_200), "Hmm.".to_owned()));
    assert_eq!(acts(&thought, false, Some(5)), [Act::Copy]);
    let left_out = Entry {
        clipped: Some("/message/reasoning".to_owned()),
        ..thought
    };
    assert_eq!(acts(&left_out, false, Some(5)), [Act::Copy, Act::ReadWhole]);
}

#[test]
fn a_branch_from_an_answer_takes_its_whole_step() {
    let mut t = Transcript::new("s1");
    let rows: Vec<StoredMessage> = turn().into_iter().rev().collect();
    t.set_tail(&rows, None);
    let at = |t: &Transcript, text: &str| {
        let e = t
            .stored
            .iter()
            .find(|e| matches!(&e.item, Item::User(x) | Item::Answer(x) if x == text))
            .unwrap();
        branch_point(t, e)
    };
    assert_eq!(at(&t, "Read a.txt"), Some(0));
    assert_eq!(at(&t, "Reading it."), Some(3), "after the call's result");
    assert_eq!(at(&t, "Done."), Some(4));
    t.trimmed = true;
    assert_eq!(at(&t, "Done."), None, "its end was trimmed away");
}

#[test]
fn bringing_a_choice_on_screen_moves_as_little_as_it_can() {
    // 20 lines, 5 on screen. Spans count up from the newest line.
    assert_eq!(bring(20, 0, 5, (1, 0), Move::Older), 0, "already shown");
    assert_eq!(bring(20, 0, 5, (6, 5), Move::Older), 2, "top to the top");
    assert_eq!(
        bring(20, 8, 5, (6, 5), Move::Newer),
        5,
        "bottom to the bottom"
    );
    assert_eq!(bring(20, 0, 5, (12, 3), Move::Older), 3, "tall: its bottom");
    assert_eq!(bring(20, 0, 5, (12, 3), Move::Newer), 8, "tall: its top");
    assert_eq!(bring(6, 0, 5, (5, 5), Move::Older), 1, "never past the top");
}

#[test]
fn enter_on_a_thought_reads_the_reasoning_whole() {
    let thought = json!({"role": "assistant", "content": [{"type": "text", "text": "Yes."}], "reasoningMs": 1_200});
    let mut left_out = row(2, &thought);
    left_out.clipped.push(darkwire_protocol::messages::Clip {
        path: "/message/reasoning".to_owned(),
        chars: 40,
    });
    let app = opened(&[row(1, &user("Sure?")), left_out]);
    let mut d = chat(&app, 320, 170);
    press(&mut d, "up");
    press(&mut d, "up");
    press(&mut d, "enter");
    assert_eq!(d.title(), app.borrow().tr("actions.reasoning"));
    assert_eq!(d.lint(), Vec::<String>::new());
}

#[test]
fn a_run_reads_as_what_it_was_asked_did_and_said() {
    let app = App::new(Box::new(Memory::default()));
    let mut t = Transcript::new("kid");
    t.set_tail(
        &[
            row(4, &answer("Found it.")),
            row(3, &json!({"role": "tool", "toolCallId": "r", "name": "read", "content": "x", "isError": true})),
            row(2, &json!({"role": "assistant", "content": [], "toolCalls": [{"id": "r", "name": "read", "argumentsJson": "{\"path\":\"a.txt\"}"}]})),
            row(1, &user("Find a.txt")),
        ],
        Some("more".to_owned()),
    );
    let text = run::text(&app, &t);
    let failed = app.tr("chat.toolFailed");
    assert_eq!(
        text,
        format!(
            "{}\n\n› Find a.txt\n\nread a.txt ({failed})\n\nFound it.",
            app.tr("run.earlier")
        )
    );
    assert_eq!(
        run::text(&app, &Transcript::new("kid")),
        app.tr("run.empty")
    );
}

#[test]
fn a_run_fits_both_screens() {
    for h in [170, 240] {
        let app = App::new(Box::new(Memory::default())).shared();
        let mut d = Driver::sized(run::Run::new(app, "delegate", "kid"), 320, h);
        d.frame();
        assert_eq!(d.lint(), Vec::<String>::new(), "at 320x{h}");
    }
}

#[test]
fn a_subagents_own_call_opens_the_run_it_was_part_of() {
    let tool = |scope: Option<&str>| Tool {
        call: "c".to_owned(),
        name: "read".to_owned(),
        summary: String::new(),
        result: None,
        scope: scope.map(str::to_owned),
        turn: Some("ct".to_owned()),
        child: None,
    };
    for (scope, depth) in [(Some("kid"), 2), (None, 1)] {
        let app = App::new(Box::new(Memory::default())).shared();
        let mut d = Driver::sized(Call::new(app, "s1", "t", &tool(scope)), 320, 170);
        d.frame();
        press(&mut d, "o");
        assert_eq!(d.depth(), depth, "scope {scope:?}");
    }
}
