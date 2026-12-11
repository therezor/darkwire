use darkwire_cardputer::store::{
    Effect, Item, MAX_ENTRIES, Store, Tone, Tool, Transcript, summary, unwrap_tool_output,
};
use darkwire_protocol::messages::Clip;
use darkwire_protocol::messages::StoredMessage;
use darkwire_protocol::rest::SessionMessagesResponse;
use darkwire_protocol::ws::ServerMessage;
use serde_json::{Value, json};

fn frame(v: Value) -> ServerMessage {
    serde_json::from_value(v).unwrap()
}

fn row(seq: u64, turn: Option<&str>, message: Value) -> StoredMessage {
    let mut v = json!({"id": format!("m{seq}"), "sessionKey": "s1", "seq": seq, "createdAtMs": 1, "message": message});
    if let Some(turn) = turn {
        v["turnId"] = json!(turn);
    }
    serde_json::from_value(v).unwrap()
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": text}]})
}

fn answer(text: &str, calls: Value) -> Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}], "toolCalls": calls})
}

fn tool(call: &str, content: &str) -> Value {
    json!({"role": "tool", "toolCallId": call, "name": "read", "content": content})
}

/// What the open transcript shows, oldest first.
fn shown(store: &Store) -> Vec<Item> {
    store
        .transcript
        .as_ref()
        .unwrap()
        .entries()
        .map(|e| e.item.clone())
        .collect()
}

fn opened() -> Store {
    let mut store = Store::default();
    store.open("s1");
    store
}

fn replay(resuming: Option<&str>, complete: bool) -> ServerMessage {
    let mut v = json!({"type": "session.replay", "seq": 5, "sessionKey": "s1", "complete": complete, "epoch": "e"});
    if let Some(turn) = resuming {
        v["resumingTurnId"] = json!(turn);
    }
    frame(v)
}

#[test]
fn a_tail_page_reads_oldest_first_with_results_on_their_calls() {
    let mut store = opened();
    let rows = [
        row(
            3,
            Some("t1"),
            tool(
                "c1",
                "<tool_output_0123abcd source=\"read\">\nfile text\n</tool_output_0123abcd>",
            ),
        ),
        row(
            2,
            Some("t1"),
            answer(
                "Let me look.",
                json!([{"id": "c1", "name": "read", "argumentsJson": "{\"path\":\"a.md\"}"}]),
            ),
        ),
        row(
            1,
            Some("t1"),
            user("[Steering: sent by the user while this task was running]\n\nhi"),
        ),
    ];
    store
        .transcript
        .as_mut()
        .unwrap()
        .set_tail(&rows, Some("cur".into()));
    assert_eq!(
        shown(&store),
        vec![
            Item::User("hi".into()),
            Item::Answer("Let me look.".into()),
            Item::Tool(Tool {
                call: "c1".into(),
                name: "read".into(),
                summary: "a.md".into(),
                result: Some((true, "file text".into())),
                scope: None,
                turn: None,
                child: None,
            }),
        ]
    );
    assert_eq!(
        store.transcript.as_ref().unwrap().older.as_deref(),
        Some("cur")
    );
}

#[test]
fn the_running_turn_is_its_frames_and_not_its_stored_rows() {
    let mut store = opened();
    let rows = [
        row(2, Some("t2"), user("now")),
        row(1, Some("t1"), user("before")),
    ];
    assert_eq!(
        store.apply(&replay(Some("t2"), false), 0),
        vec![Effect::FetchTail]
    );
    store.transcript.as_mut().unwrap().set_tail(&rows, None);
    for f in [
        json!({"type": "assistant.delta", "seq": 6, "turnId": "t2", "text": "Hel"}),
        json!({"type": "assistant.delta", "seq": 7, "turnId": "t2", "text": "lo"}),
        json!({"type": "tool.call", "seq": 8, "turnId": "t2", "callId": "c", "name": "exec", "args": {"command": ["ls", "-la"]}, "risk": "exec"}),
        json!({"type": "tool.result", "seq": 9, "turnId": "t2", "callId": "c", "ok": false, "content": "no", "durationMs": 1}),
        json!({"type": "assistant.delta", "seq": 10, "turnId": "t2", "text": "Done"}),
        json!({"type": "assistant.delta", "seq": 11, "turnId": "other", "text": "never"}),
    ] {
        store.apply(&frame(f), 0);
    }
    assert!(store.busy);
    assert_eq!(
        shown(&store),
        vec![
            Item::User("before".into()),
            Item::Answer("Hello".into()),
            Item::Tool(Tool {
                call: "c".into(),
                name: "exec".into(),
                summary: "ls -la".into(),
                result: Some((false, "no".into())),
                scope: None,
                turn: None,
                child: None,
            }),
            Item::Answer("Done".into()),
        ]
    );
    let end =
        frame(json!({"type": "turn.end", "seq": 12, "turnId": "t2", "stopReason": "complete"}));
    assert_eq!(
        store.apply(&end, 0),
        vec![Effect::FetchTail, Effect::TurnEnded { failed: false }]
    );
    assert!(!store.busy);
}

#[test]
fn a_complete_replay_of_a_loaded_transcript_reads_nothing_again() {
    let mut store = opened();
    store.transcript.as_mut().unwrap().set_tail(&[], None);
    assert_eq!(store.apply(&replay(None, true), 0), vec![]);
    assert_eq!(
        store.apply(&replay(None, false), 0),
        vec![Effect::FetchTail]
    );
}

#[test]
fn an_approval_is_held_until_answered_elsewhere_or_run() {
    let mut store = opened();
    store.apply(&frame(json!({"type": "turn.start", "seq": 1, "sessionKey": "s1", "turnId": "t", "agentId": "a", "model": "m", "provider": "p"})), 0);
    let request = json!({
        "type": "tool.approvalRequest", "seq": 2, "turnId": "t", "callId": "c", "name": "exec",
        "args": {"command": "rm x"}, "risk": "exec", "expiresAtMs": 99,
        "command": {"argv": ["rm", "x"], "shell": false}, "clipped": [{"path": "/args/command", "chars": 9000}, {"path": "/turnId", "chars": 1}],
    });
    assert_eq!(
        store.apply(&frame(request.clone()), 0),
        vec![Effect::Approval]
    );
    let prompt = store.prompt.clone().unwrap();
    assert_eq!(
        (prompt.call.as_str(), prompt.clipped, prompt.argv),
        (
            "c",
            vec![Clip {
                path: "/command".into(),
                chars: 9000
            }],
            Some(vec!["rm".into(), "x".into()])
        )
    );

    let pending =
        |calls: Value| frame(json!({"type": "approvals.pending", "seq": 3, "approvals": calls}));
    store.apply(
        &pending(json!([{"sessionKey": "s1", "callId": "c", "name": "exec", "expiresAtMs": 99}])),
        0,
    );
    assert!(store.prompt.is_some());
    store.apply(&pending(json!([])), 0);
    assert!(store.prompt.is_none(), "answered in another tab");

    store.apply(&frame(request), 0);
    store.apply(&frame(json!({"type": "tool.result", "seq": 4, "turnId": "t", "callId": "c", "ok": true, "content": "", "durationMs": 1})), 0);
    assert!(store.prompt.is_none(), "it ran");
}

#[test]
fn a_subagents_approval_names_its_session() {
    let mut store = opened();
    store.apply(&replay(Some("t"), true), 0);
    let nested = json!({
        "type": "subagent.event", "seq": 7, "turnId": "t", "parentSessionKey": "s1", "parentCallId": "p",
        "agentId": "helper", "label": "", "sessionKey": "child", "depth": 1,
        "event": {"type": "tool.approvalRequest", "turnId": "ct", "callId": "cc", "name": "write", "args": {}, "risk": "write", "expiresAtMs": 5},
    });
    assert_eq!(store.apply(&frame(nested), 0), vec![Effect::Approval]);
    assert_eq!(
        store.prompt.as_ref().unwrap().scope.as_deref(),
        Some("child")
    );
}

#[test]
fn errors_land_on_the_message_the_turn_or_a_toast() {
    let mut store = opened();
    store.sent("m1", "hello");
    store.apply(&frame(json!({"type": "error", "code": "bad_request", "message": "too long", "clientMessageId": "m1"})), 0);
    assert_eq!(
        store.transcript.as_ref().unwrap().pending[0]
            .refused
            .as_deref(),
        Some("too long")
    );

    store.apply(&replay(Some("t"), true), 0);
    store.apply(
        &frame(
            json!({"type": "error", "code": "provider_error", "message": "boom", "turnId": "t"}),
        ),
        0,
    );
    assert_eq!(
        shown(&store).last(),
        Some(&Item::Note(Tone::Critical, "boom".into()))
    );

    let effects = store.apply(
        &frame(json!({"type": "error", "code": "internal", "message": "huh"})),
        0,
    );
    assert_eq!(effects, vec![Effect::Toast("huh".into())]);
}

fn start(turn: &str, posted: bool) -> ServerMessage {
    let mut v = json!({"type": "turn.start", "seq": 2, "sessionKey": "s1", "turnId": turn, "agentId": "a", "model": "m", "provider": "p"});
    if posted {
        v["posted"] = json!({"text": "A job finished.", "from": {"kind": "exec", "id": "j1", "label": "build", "status": "ok"}});
    }
    frame(v)
}

fn ack(id: &str) -> ServerMessage {
    frame(
        json!({"type": "message.ack", "seq": 1, "sessionKey": "s1", "messageId": "x", "clientMessageId": id}),
    )
}

#[test]
fn a_turn_shows_the_message_it_answers_above_its_frames() {
    let end = |turn: &str| {
        frame(
            json!({"type": "turn.end", "seq": 4, "sessionKey": "s1", "turnId": turn, "stopReason": "complete"}),
        )
    };
    let pending = |store: &Store| -> Vec<String> {
        let t = store.transcript.as_ref().unwrap();
        t.pending.iter().map(|p| p.text.clone()).collect()
    };
    let mut store = opened();
    store.sent("m1", "first");
    store.sent("m2", "second");
    store.sent("m3", "third");
    store.apply(&ack("m1"), 0);
    store.apply(&start("t1", false), 0);
    store.apply(&frame(json!({"type": "assistant.delta", "seq": 3, "sessionKey": "s1", "turnId": "t1", "text": "Hi"})), 0);
    assert_eq!(
        shown(&store),
        [Item::User("first".into()), Item::Answer("Hi".into())]
    );
    assert_eq!(pending(&store), ["second", "third"]);

    // A resume replays the start: the question stays, once.
    store.apply(&start("t1", false), 0);
    assert_eq!(shown(&store), [Item::User("first".into())]);

    // Not one the server has not taken.
    store.apply(&end("t1"), 0);
    store.apply(&start("t2", false), 0);
    assert_eq!(pending(&store), ["second", "third"]);

    // Not one it refused, nor for a turn it opened with a result.
    store.apply(&ack("m2"), 0);
    store.apply(&frame(json!({"type": "error", "code": "bad_request", "message": "no", "clientMessageId": "m2"})), 0);
    store.apply(&ack("m3"), 0);
    store.apply(&end("t2"), 0);
    store.apply(&start("t3", true), 0);
    assert_eq!(pending(&store), ["second", "third"]);
    store.apply(&end("t3"), 0);
    store.apply(&start("t4", false), 0);
    assert_eq!(shown(&store).first(), Some(&Item::User("third".into())));
    assert_eq!(pending(&store), ["second"]);
}

fn page(rows: Value, failures: Value, older: Option<&str>) -> SessionMessagesResponse {
    let mut v = json!({"sessionKey": "s1", "messages": rows, "failures": failures});
    if let Some(older) = older {
        v["nextCursor"] = json!(older);
    }
    serde_json::from_value(v).unwrap()
}

fn stored(seq: u64, turn: &str, message: Value) -> Value {
    serde_json::to_value(row(seq, Some(turn), message)).unwrap()
}

#[test]
fn a_failed_turn_says_why_under_its_last_row() {
    let note = |why: &str| Item::Note(Tone::Critical, why.into());
    let shown = |t: &Transcript| t.entries().map(|e| e.item.clone()).collect::<Vec<_>>();
    let failures = json!({"t0": "early", "t1": "boom", "t2": "later", "t4": "gone"});
    let mut store = opened();
    let t = store.transcript.as_mut().unwrap();
    let tail = page(
        json!([
            stored(6, "t4", user("fourth")),
            stored(5, "t3", user("third")),
            stored(4, "t2", answer("half", json!([]))),
        ]),
        failures.clone(),
        Some("c"),
    );
    t.read_tail(&tail);
    assert_eq!(
        shown(t),
        [
            Item::Answer("half".into()),
            note("later"),
            Item::User("third".into()),
            Item::User("fourth".into()),
            note("gone"),
        ]
    );
    assert_eq!(
        t.entries().nth(1).unwrap().seq,
        4,
        "the note sits on its row"
    );

    // An older page: t2 and t4 end in the rows held and are marked there
    // already; t0 and t1 end in the page, and their notes count as going
    // in front.
    let older = page(
        json!([
            stored(2, "t1", user("first")),
            stored(1, "t0", user("zero"))
        ]),
        failures,
        None,
    );
    assert_eq!(t.read_older(&older), 4, "two rows and two notes");
    assert_eq!(
        shown(t),
        [
            Item::User("zero".into()),
            note("early"),
            Item::User("first".into()),
            note("boom"),
            Item::Answer("half".into()),
            note("later"),
            Item::User("third".into()),
            Item::User("fourth".into()),
            note("gone"),
        ]
    );
}

#[test]
fn a_sent_message_stays_until_its_row_is_read() {
    let mut store = opened();
    store.sent("m1", "hi");
    store.apply(&frame(json!({"type": "message.ack", "seq": 1, "sessionKey": "s1", "messageId": "x", "clientMessageId": "m1"})), 0);
    let t = store.transcript.as_mut().unwrap();
    assert!(t.pending[0].acked);
    t.set_tail(&[], None);
    assert_eq!(t.pending.len(), 1, "not stored yet");
    t.set_tail(&[row(1, Some("t"), user("hi"))], None);
    assert!(t.pending.is_empty());
}

#[test]
fn older_pages_go_first_and_the_window_drops_the_newest() {
    let mut store = opened();
    let t = store.transcript.as_mut().unwrap();
    let tail: Vec<_> = (40..60)
        .rev()
        .map(|i| row(i, None, user(&format!("m{i}"))))
        .collect();
    t.set_tail(&tail, Some("c1".into()));
    let older: Vec<_> = (1..40)
        .rev()
        .map(|i| row(i, None, user(&format!("m{i}"))))
        .collect();
    t.add_older(&older, Some("c2".into()));
    assert_eq!(t.stored.len(), MAX_ENTRIES.min(59));
    assert_eq!(t.stored.front().unwrap().item, Item::User("m1".into()));
    assert!(!t.trimmed);
    let oldest: Vec<_> = (100..120)
        .rev()
        .map(|i| row(i - 100, None, user("old")))
        .collect();
    t.add_older(&oldest, None);
    assert_eq!(t.stored.len(), MAX_ENTRIES);
    assert!(t.trimmed, "the newest went to make room");
    assert_eq!(t.stored.back().unwrap().seq, 44);
}

#[test]
fn a_truncation_drops_the_cut_rows_and_adds_the_new_tail() {
    let mut store = opened();
    store.transcript.as_mut().unwrap().set_tail(
        &[
            row(3, None, user("c")),
            row(2, None, user("b")),
            row(1, None, user("a")),
        ],
        None,
    );
    let cut = json!({
        "type": "session.truncated", "seq": 9, "sessionKey": "s1", "upToSeq": 1,
        "messages": [{"id": "x", "sessionKey": "s1", "seq": 2, "createdAtMs": 1, "message": user("B")}],
    });
    store.apply(&frame(cut), 0);
    assert_eq!(
        shown(&store),
        vec![Item::User("a".into()), Item::User("B".into())]
    );
}

#[test]
fn frames_for_another_session_change_nothing() {
    let mut store = opened();
    for f in [
        json!({"type": "session.replay", "seq": 1, "sessionKey": "s2", "complete": false, "epoch": "e"}),
        json!({"type": "session.status", "seq": 1, "sessionKey": "s2", "busy": true}),
        json!({"type": "context.usage", "seq": 1, "sessionKey": "s2", "estimatedTokens": 5, "contextWindowTokens": 9}),
        json!({"type": "session.compacted", "seq": 1, "sessionKey": "s2", "continuedKey": "s3"}),
    ] {
        assert_eq!(store.apply(&frame(f), 0), vec![]);
    }
    assert!(!store.busy && store.context.is_none());
    let compacted =
        json!({"type": "session.compacted", "seq": 1, "sessionKey": "s1", "continuedKey": "s3"});
    assert_eq!(
        store.apply(&frame(compacted), 0),
        vec![Effect::Follow("s3".into())]
    );
}

#[test]
fn the_envelope_comes_off_and_anything_else_stays() {
    assert_eq!(
        unwrap_tool_output(
            "<tool_output_deadbeef>\nhi <\\/tool_output_x>\n</tool_output_deadbeef>"
        ),
        "hi </tool_output_x>"
    );
    for kept in [
        "plain",
        "<tool_output_abc>\nshort nonce\n</tool_output_abc>",
        "<tool_output_deadbeef>\nno close",
    ] {
        assert_eq!(unwrap_tool_output(kept), kept);
    }
}

#[test]
fn a_calls_line_is_its_telling_field() {
    assert_eq!(
        summary(&json!({"path": "src/a.rs", "content": "x"})),
        "src/a.rs"
    );
    assert_eq!(
        summary(&json!({"command": ["git", "status"]})),
        "git status"
    );
    assert_eq!(summary(&json!("raw\nargs")), "raw args");
    assert_eq!(summary(&json!({})), "");
    assert_eq!(summary(&json!({"a": 1})), "{\"a\":1}");
    assert_eq!(
        summary(&json!({"query": "x".repeat(200)})).chars().count(),
        121
    );
}

#[test]
fn a_clipped_text_and_an_attachment_are_marked_on_their_entry() {
    let mut store = opened();
    let mut long = row(
        2,
        Some("t"),
        answer(
            "Long… [9000 characters truncated] …end",
            json!([{"id": "c", "name": "write", "argumentsJson": "{}"}]),
        ),
    );
    long.clipped = vec![
        Clip {
            path: "/message/toolCalls/0/argumentsJson/content".to_owned(),
            chars: 9_000,
        },
        Clip {
            path: "/message/content/0/text".to_owned(),
            chars: 9_000,
        },
    ];
    let picture = row(
        1,
        Some("t"),
        json!({"role": "user", "content": [{"type": "text", "text": "Look"}, {"type": "image", "mimeType": "image/png", "url": "/a.png"}]}),
    );
    let t = store.transcript.as_mut().unwrap();
    t.set_tail(&[long, picture], None);
    assert_eq!(t.newest, 2);
    let entries: Vec<_> = t.entries().collect();
    assert!(entries[0].attached && entries[0].clipped.is_none());
    assert_eq!(
        entries[1].clipped.as_deref(),
        Some("/message/content/0/text")
    );
    assert!(
        entries[2].clipped.is_none(),
        "a call reads whole on its own page"
    );
}

#[test]
fn a_subagents_call_keeps_its_own_turn_and_an_approval_its_shell() {
    let mut store = opened();
    store.apply(&replay(Some("t"), true), 0);
    let nested = json!({
        "type": "subagent.event", "seq": 7, "turnId": "t", "parentSessionKey": "s1", "parentCallId": "p",
        "agentId": "helper", "label": "", "sessionKey": "child", "depth": 1,
        "event": {"type": "tool.call", "turnId": "ct", "callId": "cc", "name": "read", "args": {}, "risk": "safe"},
    });
    store.apply(&frame(nested), 0);
    let call = store
        .transcript
        .as_ref()
        .unwrap()
        .entries()
        .find_map(|e| match &e.item {
            Item::Tool(t) if t.call == "cc" => Some(t.clone()),
            _ => None,
        });
    let call = call.expect("the nested call shows");
    assert_eq!(
        (call.scope.as_deref(), call.turn.as_deref()),
        (Some("child"), Some("ct"))
    );

    let shell = json!({
        "type": "tool.approvalRequest", "seq": 8, "turnId": "t", "callId": "e", "name": "exec",
        "args": {}, "risk": "exec", "expiresAtMs": 5,
        "command": {"argv": ["sh", "-c", "ls"], "shell": true},
    });
    store.apply(&frame(shell), 0);
    assert!(store.prompt.as_ref().unwrap().shell);
}

#[test]
fn reasoning_shows_as_a_thought_before_its_answer() {
    let mut store = opened();
    let mut left_out = row(
        2,
        Some("t"),
        json!({"role": "assistant", "content": [{"type": "text", "text": "Yes."}], "reasoningMs": 1_200}),
    );
    left_out.clipped.push(Clip {
        path: "/message/reasoning".to_owned(),
        chars: 40,
    });
    let read = row(
        4,
        Some("u"),
        json!({"role": "assistant", "content": [{"type": "text", "text": "No."}], "reasoning": "Hmm.", "reasoningMs": 300}),
    );
    let t = store.transcript.as_mut().unwrap();
    t.set_tail(&[read, left_out], None);
    let entries: Vec<_> = t
        .entries()
        .map(|e| (e.item.clone(), e.clipped.clone()))
        .collect();
    assert_eq!(
        entries,
        [
            (
                Item::Thought(Some(1_200), String::new()),
                Some("/message/reasoning".to_owned())
            ),
            (Item::Answer("Yes.".to_owned()), None),
            (Item::Thought(Some(300), "Hmm.".to_owned()), None),
            (Item::Answer("No.".to_owned()), None),
        ]
    );

    store.apply(&replay(Some("v"), true), 0);
    for text in ["Let me ", "see."] {
        store.apply(
            &frame(json!({"type": "reasoning.delta", "seq": 6, "turnId": "v", "text": text})),
            0,
        );
    }
    store.apply(
        &frame(json!({"type": "assistant.delta", "seq": 7, "turnId": "v", "text": "Done."})),
        0,
    );
    let live: Vec<_> = store
        .transcript
        .as_ref()
        .unwrap()
        .live
        .iter()
        .map(|e| e.item.clone())
        .collect();
    assert_eq!(
        live,
        [
            Item::Thought(None, "Let me see.".to_owned()),
            Item::Answer("Done.".to_owned())
        ]
    );
}

#[test]
fn a_call_that_delegated_knows_where_its_subagent_ran() {
    let mut store = opened();
    store.apply(&replay(Some("t"), true), 0);
    store.apply(
        &frame(json!({"type": "tool.call", "seq": 6, "turnId": "t", "callId": "p", "name": "delegate", "args": {}, "risk": "safe"})),
        0,
    );
    let nested = json!({
        "type": "subagent.event", "seq": 7, "turnId": "t", "parentSessionKey": "s1", "parentCallId": "p",
        "agentId": "helper", "label": "", "sessionKey": "child", "depth": 1,
        "event": {"type": "tool.call", "turnId": "ct", "callId": "cc", "name": "read", "args": {}, "risk": "safe"},
    });
    store.apply(&frame(nested), 0);
    let child = |store: &Store, call: &str| {
        store
            .transcript
            .as_ref()
            .unwrap()
            .entries()
            .find_map(|e| match &e.item {
                Item::Tool(t) if t.call == call => Some(t.child.clone()),
                _ => None,
            })
    };
    assert_eq!(child(&store, "p"), Some(Some("child".to_owned())));
    assert_eq!(
        child(&store, "cc"),
        Some(None),
        "only the call that delegated"
    );

    // Read back, the page of rows names the run.
    let mut store = opened();
    let t = store.transcript.as_mut().unwrap();
    t.set_tail(
        &[row(
            1,
            Some("u"),
            answer(
                "",
                json!([{"id": "d", "name": "delegate", "argumentsJson": "{}"}]),
            ),
        )],
        None,
    );
    let page: darkwire_protocol::rest::SessionMessagesResponse = serde_json::from_value(json!({
        "sessionKey": "s1", "messages": [],
        "subagentRuns": {"d": {"sessionKey": "kid", "agentId": "helper", "label": "Helper"}},
    }))
    .unwrap();
    t.link_runs(&page.subagent_runs);
    assert_eq!(child(&store, "d"), Some(Some("kid".to_owned())));
}

#[test]
fn reading_older_counts_a_thought_as_an_entry_of_its_own() {
    let mut store = opened();
    let t = store.transcript.as_mut().unwrap();
    t.set_tail(&[row(3, Some("u"), user("Next"))], Some("c".to_owned()));
    let thought = json!({"role": "assistant", "content": [{"type": "text", "text": "Yes."}], "reasoning": "Hmm.", "reasoningMs": 300});
    let added = t.add_older(
        &[row(2, Some("t"), thought), row(1, Some("t"), user("Sure?"))],
        None,
    );
    assert_eq!(added, 3);
    assert_eq!(
        shown(&store),
        [
            Item::User("Sure?".to_owned()),
            Item::Thought(Some(300), "Hmm.".to_owned()),
            Item::Answer("Yes.".to_owned()),
            Item::User("Next".to_owned()),
        ]
    );
}

#[test]
fn the_open_chats_jobs_come_from_its_status_and_go_when_another_opens() {
    let mut store = opened();
    let status = |key: &str| {
        frame(json!({
            "type": "session.status", "seq": 3, "sessionKey": key, "busy": false, "queueDepth": 0,
            "jobs": [{"id": "j", "label": "npm test", "startedAtMs": 1}],
        }))
    };
    store.apply(&status("other"), 0);
    assert!(store.jobs.is_empty(), "another chat's jobs");
    store.apply(&status("s1"), 0);
    assert_eq!(store.jobs.len(), 1);
    store.tasks = vec![serde_json::from_value(json!({"text": "Read", "status": "todo"})).unwrap()];
    store.open("s2");
    assert!(store.jobs.is_empty() && store.tasks.is_empty());
}

#[test]
fn only_a_top_level_todo_that_succeeded_asks_for_the_plan_again() {
    let mut store = opened();
    store.apply(&replay(Some("t"), true), 0);
    let call = |id: &str, name: &str| {
        frame(
            json!({"type": "tool.call", "seq": 6, "turnId": "t", "callId": id, "name": name, "args": {}, "risk": "safe"}),
        )
    };
    let result = |id: &str, ok: bool| {
        frame(
            json!({"type": "tool.result", "seq": 7, "turnId": "t", "callId": id, "ok": ok, "content": "x", "durationMs": 1}),
        )
    };
    store.apply(&call("a", "todo"), 0);
    store.apply(&call("b", "todo"), 0);
    store.apply(&call("c", "read"), 0);
    assert_eq!(store.apply(&result("a", true), 0), vec![Effect::FetchTasks]);
    assert_eq!(
        store.apply(&result("b", false), 0),
        vec![],
        "a refused write moved nothing"
    );
    assert_eq!(store.apply(&result("c", true), 0), vec![]);

    let reset = frame(json!({"type": "session.reset", "seq": 8, "sessionKey": "s1"}));
    assert_eq!(
        store.apply(&reset, 0),
        vec![Effect::FetchTail, Effect::FetchTasks]
    );
}
