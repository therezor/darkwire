#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use darkwire_protocol::messages::{ChatMessage, StoredMessage};
use darkwire_protocol::tools::{CommandPolicy, ToolRisk};
use darkwire_protocol::ws::{
    Sequenced, ServerMessage, SessionTruncated, SessionTruncatedTag, ToolApprovalRequest,
    ToolApprovalRequestTag, ToolCallStarted, ToolCallTag, ToolResult, ToolResultTag,
};
use darkwire_security::{WrapToolOutputOptions, wrap_tool_output};
use darkwire_server::clip::{Slice, clip_message, clip_stored, clip_text, slice_text, stored_at};
use serde_json::{Value, json};

fn call(args: Value) -> ServerMessage {
    ServerMessage::ToolCall(Sequenced {
        seq: 7,
        event: ToolCallStarted {
            tag: ToolCallTag,
            turn_id: "t1".to_owned(),
            call_id: "c1".to_owned(),
            name: "write".to_owned(),
            args,
            risk: ToolRisk::Write,
            clipped: Vec::new(),
        },
    })
}

fn result(content: &str) -> ServerMessage {
    ServerMessage::ToolResult(Sequenced {
        seq: 8,
        event: ToolResult {
            tag: ToolResultTag,
            turn_id: "t1".to_owned(),
            call_id: "c1".to_owned(),
            ok: true,
            content: content.to_owned(),
            truncated: false,
            duration_ms: 3,
            clipped: Vec::new(),
        },
    })
}

#[test]
fn a_short_string_is_left_alone() {
    assert_eq!(clip_text("hello", 256), None);
    assert_eq!(clip_text(&"a".repeat(256), 256), None);
}

#[test]
fn a_long_string_keeps_its_head_and_tail_and_says_how_much_went() {
    let text = format!("{}{}", "h".repeat(300), "t".repeat(300));
    let (clipped, chars) = clip_text(&text, 256).unwrap();
    assert_eq!(chars, 600);
    assert!(clipped.starts_with(&"h".repeat(128)));
    assert!(clipped.ends_with(&"t".repeat(128)));
    assert!(clipped.contains("… [344 characters truncated] …"));
}

#[test]
fn length_is_counted_in_utf16_units() {
    // Each of these is two UTF-16 units and four UTF-8 bytes.
    let text = "😀".repeat(200);
    let (clipped, chars) = clip_text(&text, 256).unwrap();
    assert_eq!(chars, 400);
    // A cut never splits a pair: what is kept is whole characters.
    assert!(clipped.starts_with(&"😀".repeat(64)));
    assert!(clipped.ends_with(&"😀".repeat(64)));
    assert!(clipped.contains("[144 characters truncated]"));
}

#[test]
fn a_tool_call_keeps_its_keys_and_lists_each_clip() {
    let long = "x".repeat(1_000);
    let frame = call(json!({ "path": "a.txt", "content": long, "lines": [long, "short"] }));
    let ServerMessage::ToolCall(clipped) = clip_message(&frame, 256).unwrap() else {
        panic!("not a tool call");
    };
    let args = &clipped.event.args;
    assert_eq!(args["path"], "a.txt");
    assert_eq!(args["lines"][1], "short");
    assert!(args["content"].as_str().unwrap().len() < 1_000);
    let paths: Vec<&str> = clipped
        .event
        .clipped
        .iter()
        .map(|clip| clip.path.as_str())
        .collect();
    assert_eq!(paths, ["/args/content", "/args/lines/0"]);
    assert!(clipped.event.clipped.iter().all(|clip| clip.chars == 1_000));
    assert_eq!(clipped.seq, 7);
}

#[test]
fn arguments_that_are_a_raw_string_are_clipped_at_the_root() {
    let frame = call(Value::String("y".repeat(1_000)));
    let ServerMessage::ToolCall(clipped) = clip_message(&frame, 256).unwrap() else {
        panic!("not a tool call");
    };
    assert_eq!(clipped.event.clipped[0].path, "/args");
}

#[test]
fn a_key_is_escaped_as_a_json_pointer() {
    let frame = call(json!({ "a/b~c": "z".repeat(1_000) }));
    let ServerMessage::ToolCall(clipped) = clip_message(&frame, 256).unwrap() else {
        panic!("not a tool call");
    };
    assert_eq!(clipped.event.clipped[0].path, "/args/a~1b~0c");
}

#[test]
fn a_frame_with_nothing_long_is_not_copied() {
    assert_eq!(clip_message(&call(json!({ "path": "a.txt" })), 256), None);
    assert_eq!(clip_message(&result("fine"), 256), None);
}

#[test]
fn a_tool_result_is_clipped_in_its_content() {
    let ServerMessage::ToolResult(clipped) = clip_message(&result(&"r".repeat(500)), 256).unwrap()
    else {
        panic!("not a tool result");
    };
    assert_eq!(clipped.event.clipped[0].path, "/content");
    assert_eq!(clipped.event.clipped[0].chars, 500);
    // Not the model's cut: the whole value is still there to fetch.
    assert!(!clipped.event.truncated);
}

#[test]
fn an_approval_keeps_its_command_whole() {
    let argv = vec!["sh".to_owned(), "-c".to_owned(), "q".repeat(1_000)];
    let frame = ServerMessage::ToolApprovalRequest(Sequenced {
        seq: 9,
        event: ToolApprovalRequest {
            tag: ToolApprovalRequestTag,
            turn_id: "t1".to_owned(),
            call_id: "c1".to_owned(),
            name: "exec".to_owned(),
            args: json!({ "command": "q".repeat(1_000) }),
            risk: ToolRisk::Exec,
            expires_at_ms: 1,
            command: Some(CommandPolicy {
                argv: argv.clone(),
                shell: true,
                rule: None,
            }),
            clipped: Vec::new(),
        },
    });
    let ServerMessage::ToolApprovalRequest(clipped) = clip_message(&frame, 256).unwrap() else {
        panic!("not an approval");
    };
    assert_eq!(clipped.event.clipped[0].path, "/args/command");
    assert_eq!(clipped.event.command.unwrap().argv, argv);
}

fn stored(message: Value) -> StoredMessage {
    StoredMessage {
        id: "m1".to_owned(),
        session_key: "web:1".to_owned(),
        seq: 4,
        created_at_ms: 0,
        turn_id: Some("t1".to_owned()),
        message: serde_json::from_value::<ChatMessage>(message).unwrap(),
        clipped: Vec::new(),
    }
}

#[test]
fn a_stored_tool_call_stays_json_once_clipped() {
    let arguments = json!({ "path": "a.txt", "content": "w".repeat(1_000) }).to_string();
    let row = stored(json!({
        "role": "assistant",
        "content": [],
        "toolCalls": [{ "id": "c1", "name": "write", "argumentsJson": arguments }],
    }));
    let clipped = clip_stored(&row, 256).unwrap();
    assert_eq!(
        clipped.clipped[0].path,
        "/message/toolCalls/0/argumentsJson/content"
    );
    let value = serde_json::to_value(&clipped.message).unwrap();
    let parsed: Value =
        serde_json::from_str(value["toolCalls"][0]["argumentsJson"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["path"], "a.txt");
}

#[test]
fn a_truncation_clips_each_row_it_carries() {
    let frame = ServerMessage::SessionTruncated(Sequenced {
        seq: 3,
        event: SessionTruncated {
            tag: SessionTruncatedTag,
            session_key: "web:1".to_owned(),
            up_to_seq: 2,
            messages: vec![
                stored(json!({ "role": "user", "content": [{ "type": "text", "text": "short" }] })),
                stored(json!({
                    "role": "user",
                    "content": [{ "type": "text", "text": "u".repeat(1_000) }],
                })),
            ],
        },
    });
    let ServerMessage::SessionTruncated(clipped) = clip_message(&frame, 256).unwrap() else {
        panic!("not a truncation");
    };
    assert!(clipped.event.messages[0].clipped.is_empty());
    assert_eq!(
        clipped.event.messages[1].clipped[0].path,
        "/message/content/0/text"
    );
}

fn frame(value: Value) -> ServerMessage {
    serde_json::from_value(value).unwrap()
}

fn clipped_paths(message: &ServerMessage) -> Vec<String> {
    let value = serde_json::to_value(message).unwrap();
    value["clipped"]
        .as_array()
        .map(|clips| {
            clips
                .iter()
                .map(|clip| clip["path"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_string_long_in_bytes_and_short_in_characters_is_left_alone() {
    // 200 two-byte characters: 400 bytes, 200 UTF-16 units.
    assert_eq!(clip_text(&"é".repeat(200), 256), None);
}

#[test]
fn a_posted_turn_start_is_clipped_in_its_text() {
    let start = frame(json!({
        "type": "turn.start", "seq": 1, "sessionKey": "s", "turnId": "t1",
        "agentId": "a", "model": "m", "provider": "p",
        "posted": { "text": "j".repeat(600), "from": { "kind": "exec", "id": "2", "label": "x", "status": "ok" } },
    }));
    let clipped = clip_message(&start, 256).unwrap();
    assert_eq!(clipped_paths(&clipped), ["/posted/text"]);

    let unposted = frame(json!({
        "type": "turn.start", "seq": 1, "sessionKey": "s", "turnId": "t1",
        "agentId": "a", "model": "m", "provider": "p",
    }));
    assert!(clip_message(&unposted, 256).is_none());
}

#[test]
fn a_steer_and_a_notification_are_clipped_in_their_text() {
    let steer = frame(json!({
        "type": "steer", "seq": 2, "sessionKey": "s", "turnId": "t1",
        "content": "s".repeat(600), "clientMessageId": "c",
    }));
    assert_eq!(
        clipped_paths(&clip_message(&steer, 256).unwrap()),
        ["/content"]
    );

    let notification = frame(json!({
        "type": "notification", "seq": 3, "id": "n1", "title": "Done",
        "body": "b".repeat(600), "level": "success", "createdAtMs": 0,
    }));
    assert_eq!(
        clipped_paths(&clip_message(&notification, 256).unwrap()),
        ["/body"]
    );
}

#[test]
fn a_subagent_frame_is_clipped_inside_its_wrapper() {
    let wrapper = |event: Value| {
        frame(json!({
            "type": "subagent.event", "seq": 4, "turnId": "t1",
            "parentSessionKey": "web:abc", "parentCallId": "c3", "agentId": "r",
            "label": "R", "sessionKey": "sub-1", "depth": 1, "event": event,
        }))
    };
    let nested_call = wrapper(json!({
        "type": "tool.call", "turnId": "t2", "callId": "c1", "name": "write",
        "args": { "content": "w".repeat(600), "mode": 420, "append": false, "note": null },
        "risk": "write",
    }));
    let clipped = serde_json::to_value(clip_message(&nested_call, 256).unwrap()).unwrap();
    assert_eq!(clipped["parentCallId"], "c3");
    assert_eq!(clipped["event"]["clipped"][0]["path"], "/args/content");
    assert_eq!(clipped["event"]["args"]["mode"], 420);

    for event in [
        json!({ "type": "tool.result", "turnId": "t2", "callId": "c1", "ok": true,
                "content": "r".repeat(600), "truncated": false, "durationMs": 1 }),
        json!({ "type": "tool.approvalRequest", "turnId": "t2", "callId": "c1",
                "name": "write", "args": { "content": "a".repeat(600) }, "risk": "write",
                "expiresAtMs": 0 }),
        json!({ "type": "turn.start", "sessionKey": "sub-1", "turnId": "t2", "agentId": "a",
                "model": "m", "provider": "p",
                "posted": { "text": "p".repeat(600), "from": { "kind": "exec", "id": "2", "label": "x", "status": "ok" } } }),
    ] {
        assert!(clip_message(&wrapper(event), 256).is_some());
    }
    let delta =
        wrapper(json!({ "type": "assistant.delta", "turnId": "t2", "text": "d".repeat(600) }));
    assert!(clip_message(&delta, 256).is_none());
}

#[test]
fn stored_arguments_that_are_not_an_object_are_clipped_as_a_string() {
    let row = stored(json!({
        "role": "assistant",
        "content": [],
        "toolCalls": [
            { "id": "c1", "name": "write", "argumentsJson": "x".repeat(600) },
            { "id": "c2", "name": "read", "argumentsJson": "{\"path\":\"a\",\"n\":1,\"all\":true}" },
        ],
    }));
    let clipped = clip_stored(&row, 256).unwrap();
    let paths: Vec<&str> = clipped
        .clipped
        .iter()
        .map(|clip| clip.path.as_str())
        .collect();
    assert_eq!(paths, ["/message/toolCalls/0/argumentsJson"]);
    let ChatMessage::Assistant(message) = &clipped.message else {
        panic!("not an assistant message");
    };
    assert_eq!(
        message.tool_calls[1].arguments_json,
        "{\"path\":\"a\",\"n\":1,\"all\":true}"
    );
}

#[test]
fn slices_joined_give_back_the_string_and_never_split_a_character() {
    let text = format!("{}😀{}é{}", "a".repeat(9), "b".repeat(7), "c".repeat(5));
    for limit in [1, 2, 3, 10, 100] {
        let mut joined = String::new();
        let mut offset = 0;
        loop {
            let slice = slice_text(&text, offset, Some(limit));
            assert_eq!(slice.offset, offset);
            assert_eq!(slice.total, 24);
            joined.push_str(&slice.text);
            match slice.next {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(joined, text, "limit {limit}");
    }
}

#[test]
fn a_slice_that_starts_inside_a_character_starts_at_the_character() {
    let text = "ab😀cd";
    assert_eq!(
        slice_text(text, 3, Some(2)),
        Slice {
            text: "😀".to_owned(),
            total: 6,
            offset: 2,
            next: Some(4),
        }
    );
}

#[test]
fn a_slice_past_the_end_is_empty_and_the_rest_is_all_of_it() {
    assert_eq!(slice_text("abc", 10, Some(2)).text, "");
    assert_eq!(slice_text("abc", 10, Some(2)).next, None);
    let rest = slice_text("abcdef", 2, None);
    assert_eq!((rest.text.as_str(), rest.next), ("cdef", None));
}

#[test]
fn a_slice_counts_the_same_length_a_clip_reports() {
    let text = "é😀".repeat(300);
    let (_, chars) = clip_text(&text, 256).unwrap();
    assert_eq!(slice_text(&text, 0, Some(1)).total, chars);
}

fn tool_row(content: &str) -> StoredMessage {
    stored(json!({ "role": "tool", "toolCallId": "c1", "name": "read", "content": content }))
}

#[test]
fn a_long_stored_result_is_clipped_out_of_its_envelope() {
    let output = "r".repeat(1_000);
    let wrapped = wrap_tool_output(
        &output,
        &WrapToolOutputOptions::new("read", "a1b2c3d4e5f60718"),
    )
    .unwrap()
    .text;
    let clipped = clip_stored(&tool_row(&wrapped), 256).unwrap();
    assert_eq!(clipped.clipped[0].path, "/message/content");
    assert_eq!(clipped.clipped[0].chars, 1_000);
    let ChatMessage::Tool(message) = &clipped.message else {
        panic!("not a tool message");
    };
    assert!(!message.content.contains("tool_output_"));
}

#[test]
fn a_short_stored_result_keeps_its_envelope() {
    let wrapped = wrap_tool_output(
        "short",
        &WrapToolOutputOptions::new("read", "a1b2c3d4e5f60718"),
    )
    .unwrap()
    .text;
    assert!(clip_stored(&tool_row(&wrapped), 256).is_none());
    // Long only because of the envelope: nothing to cut once it is off.
    let output = "s".repeat(240);
    let wrapped = wrap_tool_output(
        &output,
        &WrapToolOutputOptions::new("read", "a1b2c3d4e5f60718"),
    )
    .unwrap()
    .text;
    assert!(wrapped.len() > 256);
    assert!(clip_stored(&tool_row(&wrapped), 256).is_none());
}

#[test]
fn a_clipped_path_reads_through_a_rows_tool_call_json() {
    let row = stored(json!({ "role": "assistant", "content": [], "toolCalls": [
        { "id": "c1", "name": "write", "argumentsJson": "{\"a/b\":[\"x\",\"y\"]}" },
        { "id": "c2", "name": "exec", "argumentsJson": "not json" },
    ] }));
    let at = |pointer: &str| stored_at(&row, pointer);
    assert_eq!(
        at("/message/toolCalls/0/argumentsJson/a~1b/1"),
        Some(json!("y"))
    );
    assert_eq!(
        at("/message/toolCalls/1/argumentsJson"),
        Some(json!("not json"))
    );
    assert_eq!(at("/message/toolCalls/0/name"), Some(json!("write")));
    assert_eq!(at("").unwrap()["seq"], 4);
    for missing in [
        "message",
        "/message/toolCalls/2",
        "/message/toolCalls/x",
        "/message/toolCalls/1/argumentsJson/a",
        "/message/toolCalls/0/name/more",
        "/nope",
    ] {
        assert_eq!(at(missing), None, "{missing}");
    }
}
