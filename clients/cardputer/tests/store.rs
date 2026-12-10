use darkwire_cardputer::store::{
    Effect, Item, MAX_ENTRIES, Store, Tone, Tool, summary, unwrap_tool_output,
};
use darkwire_protocol::messages::StoredMessage;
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
            }),
            Item::Answer("Done".into()),
        ]
    );
    let end =
        frame(json!({"type": "turn.end", "seq": 12, "turnId": "t2", "stopReason": "complete"}));
    assert_eq!(
        store.apply(&end, 0),
        vec![Effect::FetchTail, Effect::TurnEnded]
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
        "command": {"argv": ["rm", "x"], "shell": false}, "clipped": [{"path": "/command", "chars": 9000}],
    });
    assert_eq!(
        store.apply(&frame(request.clone()), 0),
        vec![Effect::Approval]
    );
    let prompt = store.prompt.clone().unwrap();
    assert_eq!(
        (prompt.call.as_str(), prompt.clipped, prompt.argv),
        ("c", true, Some(vec!["rm".into(), "x".into()]))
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
