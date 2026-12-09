#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use darkwire_protocol::messages::ChatMessage;
use darkwire_protocol::rest::CallPart;
use darkwire_protocol::ws::ServerMessage;
use darkwire_security::{WrapToolOutputOptions, wrap_tool_output};
use darkwire_server::calls::{CallKey, find_in_frames, find_in_rows};
use serde_json::{Value, json};

fn frame(value: Value) -> ServerMessage {
    serde_json::from_value(value).unwrap()
}

fn start(turn_id: &str) -> ServerMessage {
    frame(json!({
        "type": "turn.start", "seq": 1, "sessionKey": "s", "turnId": turn_id,
        "agentId": "a", "model": "m", "provider": "p",
    }))
}

fn call(turn_id: &str, call_id: &str, args: &Value) -> ServerMessage {
    frame(json!({
        "type": "tool.call", "seq": 2, "turnId": turn_id, "callId": call_id,
        "name": "write", "args": args, "risk": "write",
    }))
}

fn approval(turn_id: &str, call_id: &str, args: &Value) -> ServerMessage {
    frame(json!({
        "type": "tool.approvalRequest", "seq": 3, "turnId": turn_id, "callId": call_id,
        "name": "write", "args": args, "risk": "write", "expiresAtMs": 0,
    }))
}

fn result(turn_id: &str, call_id: &str, content: &str) -> ServerMessage {
    frame(json!({
        "type": "tool.result", "seq": 4, "turnId": turn_id, "callId": call_id,
        "ok": true, "content": content, "truncated": false, "durationMs": 1,
    }))
}

fn nested(scope: &str, event: &ServerMessage) -> ServerMessage {
    let mut inner = serde_json::to_value(event).unwrap();
    inner.as_object_mut().unwrap().remove("seq");
    frame(json!({
        "type": "subagent.event", "seq": 5, "turnId": "root",
        "parentSessionKey": "s", "parentCallId": "delegate-1", "agentId": "helper",
        "label": "Helper", "sessionKey": scope, "depth": 1, "event": inner,
    }))
}

fn key<'a>(call_id: &'a str, turn_id: &'a str, step: Option<usize>) -> CallKey<'a> {
    CallKey {
        call_id,
        turn_id,
        scope: None,
        step,
    }
}

#[test]
fn finds_the_args_and_the_result_of_one_call() {
    let frames = [
        start("t1"),
        call("t1", "c1", &json!({ "path": "a" })),
        call("t1", "c2", &json!({ "path": "b" })),
        result("t1", "c1", "done"),
    ];
    let wanted = key("c1", "t1", None);
    assert_eq!(
        find_in_frames(&frames, &wanted, CallPart::Args),
        Some(json!({ "path": "a" }))
    );
    assert_eq!(
        find_in_frames(&frames, &wanted, CallPart::Result),
        Some(json!("done"))
    );
    assert_eq!(
        find_in_frames(&frames, &key("c1", "t2", None), CallPart::Args),
        None
    );
}

#[test]
fn counts_steps_under_one_call_id_from_the_turns_start() {
    let frames = [
        start("t1"),
        call("t1", "call_0", &json!(1)),
        result("t1", "call_0", "one"),
        call("t1", "call_0", &json!(2)),
        result("t1", "call_0", "two"),
    ];
    for (step, args, content) in [(Some(0), 1, "one"), (Some(1), 2, "two"), (None, 2, "two")] {
        let wanted = key("call_0", "t1", step);
        assert_eq!(
            find_in_frames(&frames, &wanted, CallPart::Args),
            Some(json!(args))
        );
        assert_eq!(
            find_in_frames(&frames, &wanted, CallPart::Result),
            Some(json!(content))
        );
    }
    assert_eq!(
        find_in_frames(&frames, &key("call_0", "t1", Some(2)), CallPart::Args),
        None
    );
}

#[test]
fn does_not_count_steps_in_frames_that_begin_partway_through_a_turn() {
    // The ring after the turn's start rolled out.
    let frames = [
        call("t1", "call_0", &json!(2)),
        result("t1", "call_0", "two"),
    ];
    assert_eq!(
        find_in_frames(&frames, &key("call_0", "t1", Some(0)), CallPart::Args),
        None
    );
    assert_eq!(
        find_in_frames(&frames, &key("call_0", "t1", None), CallPart::Args),
        Some(json!(2))
    );
}

#[test]
fn reads_an_approval_only_when_its_call_has_gone() {
    let asked = [approval("t1", "c1", &json!({ "argv": ["ls"] }))];
    let wanted = key("c1", "t1", None);
    assert_eq!(
        find_in_frames(&asked, &wanted, CallPart::Args),
        Some(json!({ "argv": ["ls"] }))
    );
    assert_eq!(find_in_frames(&asked, &wanted, CallPart::Result), None);
    assert_eq!(
        find_in_frames(&asked, &key("c1", "t1", Some(0)), CallPart::Args),
        None
    );

    let both = [
        call("t1", "c1", &json!({ "from": "call" })),
        approval("t1", "c1", &json!({ "from": "approval" })),
    ];
    assert_eq!(
        find_in_frames(&both, &wanted, CallPart::Args),
        Some(json!({ "from": "call" }))
    );
}

#[test]
fn a_scoped_call_is_found_inside_its_subagents_frames_only() {
    let frames = [
        call("child", "c1", &json!("root's")),
        nested("sub:1", &start("child")),
        nested("sub:1", &call("child", "c1", &json!("sub's"))),
        nested("sub:2", &call("child", "c1", &json!("other's"))),
        nested("sub:1", &result("child", "c1", "sub result")),
    ];
    let scoped = CallKey {
        scope: Some("sub:1"),
        ..key("c1", "child", Some(0))
    };
    assert_eq!(
        find_in_frames(&frames, &scoped, CallPart::Args),
        Some(json!("sub's"))
    );
    assert_eq!(
        find_in_frames(&frames, &scoped, CallPart::Result),
        Some(json!("sub result"))
    );
    assert_eq!(
        find_in_frames(&frames, &key("c1", "child", None), CallPart::Args),
        Some(json!("root's"))
    );
}

fn row(value: Value) -> ChatMessage {
    serde_json::from_value(value).unwrap()
}

#[test]
fn finds_a_stored_call_and_its_result_out_of_the_envelope() {
    let wrapped = wrap_tool_output(
        "the output",
        &WrapToolOutputOptions::new("write", "a1b2c3d4e5f60718"),
    )
    .unwrap()
    .text;
    let rows = [
        row(json!({ "role": "user", "content": [{ "type": "text", "text": "go" }] })),
        row(json!({ "role": "assistant", "content": [], "toolCalls": [
            { "id": "c1", "name": "write", "argumentsJson": "{\"path\":\"a\"}" },
            { "id": "c2", "name": "exec", "argumentsJson": "not json" },
        ] })),
        row(json!({ "role": "tool", "toolCallId": "c1", "name": "write", "content": wrapped })),
    ];
    let args = |call_id| find_in_rows(&rows, &key(call_id, "t1", None), CallPart::Args);
    assert_eq!(args("c1"), Some(json!({ "path": "a" })));
    assert_eq!(args("c2"), Some(json!("not json")));
    assert_eq!(args("c3"), None);
    assert_eq!(
        find_in_rows(&rows, &key("c1", "t1", None), CallPart::Result),
        Some(json!("the output"))
    );
}

#[test]
fn counts_stored_steps_under_one_call_id() {
    let step = |n: u32| {
        row(json!({ "role": "assistant", "content": [], "toolCalls": [
            { "id": "call_0", "name": "read", "argumentsJson": n.to_string() },
        ] }))
    };
    let answer = |text: &str| {
        row(json!({ "role": "tool", "toolCallId": "call_0", "name": "read", "content": text }))
    };
    let rows = [step(1), answer("one"), step(2), answer("two")];
    for (wanted, args, content) in [(Some(0), 1, "one"), (Some(1), 2, "two"), (None, 2, "two")] {
        let wanted = key("call_0", "t1", wanted);
        assert_eq!(
            find_in_rows(&rows, &wanted, CallPart::Args),
            Some(json!(args))
        );
        assert_eq!(
            find_in_rows(&rows, &wanted, CallPart::Result),
            Some(json!(content))
        );
    }
}

#[test]
fn a_subagents_approval_answers_when_its_call_has_gone() {
    let delta =
        frame(json!({ "type": "assistant.delta", "seq": 6, "turnId": "child", "text": "hm" }));
    let frames = [
        nested("sub:1", &delta),
        nested(
            "sub:1",
            &approval("child", "c1", &json!({ "argv": ["ls"] })),
        ),
    ];
    let scoped = CallKey {
        scope: Some("sub:1"),
        ..key("c1", "child", None)
    };
    assert_eq!(
        find_in_frames(&frames, &scoped, CallPart::Args),
        Some(json!({ "argv": ["ls"] }))
    );
}
