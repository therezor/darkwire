//! A socket with a view, beside a browser's on the same session.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::collections::HashMap;

use darkwire_protocol::tools::ToolRisk;
use darkwire_protocol::ws::{
    AssistantDelta, AssistantDeltaTag, NestedAgentEvent, ReasoningDelta, ReasoningDeltaTag,
    ServerMessage, SocketView, SubagentEventBody, SubagentEventTag, SubagentView,
    ToolApprovalRequest, ToolApprovalRequestTag, ToolCallStarted, ToolCallTag, ToolsChanged,
    ToolsChangedTag,
};
use darkwire_server::hub::{ConnectOptions, HubBounds, HubEvent};
use serde_json::json;

use crate::hub::{Harness, HarnessOptions, SESSION, TestClient, harness, started, user};

fn lean(h: &Harness, view: SocketView) -> TestClient {
    h.connect(ConnectOptions {
        view: Some(view),
        ..ConnectOptions::default()
    })
}

/// A socket that names its session, so it is attached by its own resume.
fn resuming(h: &Harness, view: Option<SocketView>) -> TestClient {
    h.connect(ConnectOptions {
        awaits_resume: true,
        view,
        ..ConnectOptions::default()
    })
}

fn resume(client: &TestClient, last_seq: u64, epoch: Option<&str>) {
    let mut frame = json!({ "type": "session.resume", "sessionKey": SESSION, "lastSeq": last_seq });
    if let Some(epoch) = epoch {
        frame["epoch"] = json!(epoch);
    }
    client.send(frame);
}

fn replay(client: &TestClient) -> (bool, Option<String>, String) {
    let ServerMessage::SessionReplay(replay) = &client.of("session.replay")[0] else {
        panic!("no session.replay");
    };
    (
        replay.event.complete,
        replay.event.resuming_turn_id.clone(),
        replay.event.epoch.clone(),
    )
}

fn epoch(client: &TestClient) -> String {
    let ServerMessage::Connected(connected) = &client.of("connected")[0] else {
        panic!("no connected");
    };
    connected.epoch.clone()
}

fn last_seq(client: &TestClient) -> u64 {
    client
        .frames()
        .iter()
        .filter_map(ServerMessage::seq)
        .max()
        .unwrap_or(0)
}

fn long_call(turn_id: &str) -> ToolCallStarted {
    ToolCallStarted {
        tag: ToolCallTag,
        turn_id: turn_id.to_owned(),
        call_id: "c1".to_owned(),
        name: "write".to_owned(),
        args: json!({ "path": "a.txt", "content": "w".repeat(5_000) }),
        risk: ToolRisk::Write,
        clipped: Vec::new(),
    }
}

fn reasoning(turn_id: &str) -> ReasoningDelta {
    ReasoningDelta {
        tag: ReasoningDeltaTag,
        turn_id: turn_id.to_owned(),
        text: "thinking".to_owned(),
    }
}

fn nested(turn_id: &str, event: NestedAgentEvent) -> SubagentEventBody {
    SubagentEventBody {
        tag: SubagentEventTag,
        turn_id: turn_id.to_owned(),
        parent_session_key: SESSION.to_owned(),
        parent_call_id: "delegate-1".to_owned(),
        agent_id: "helper".to_owned(),
        label: "Helper".to_owned(),
        session_key: "sub:1".to_owned(),
        depth: 1,
        event,
    }
}

fn approval(turn_id: &str) -> ToolApprovalRequest {
    ToolApprovalRequest {
        tag: ToolApprovalRequestTag,
        turn_id: turn_id.to_owned(),
        call_id: "c2".to_owned(),
        name: "exec".to_owned(),
        args: json!({ "argv": ["ls"] }),
        risk: ToolRisk::Exec,
        expires_at_ms: 1_700_000_060_000,
        command: None,
        clipped: Vec::new(),
    }
}

fn nested_delta(turn_id: &str) -> NestedAgentEvent {
    NestedAgentEvent::AssistantDelta(AssistantDelta {
        tag: AssistantDeltaTag,
        turn_id: "child".to_owned(),
        text: format!("from {turn_id}"),
    })
}

#[tokio::test]
async fn a_browser_is_sent_every_frame_whole_beside_a_lean_socket() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    let small = lean(
        &h,
        SocketView {
            clip_chars: 256,
            reasoning: false,
            ..SocketView::default()
        },
    );
    plain.until_seen("connected").await;
    small.until_seen("connected").await;
    plain.send(user(SESSION, "go"));
    let turn = started(&h, &plain).await;
    let id = turn.turn_id();
    turn.emit(reasoning(&id));
    turn.emit(long_call(&id));
    turn.delta("done");
    turn.end();
    plain.until_seen("turn.end").await;
    small.until_seen("turn.end").await;

    let ServerMessage::ToolCall(whole) = &plain.of("tool.call")[0] else {
        panic!("no tool.call");
    };
    assert!(whole.event.clipped.is_empty());
    assert_eq!(whole.event.args["content"].as_str().unwrap().len(), 5_000);

    let ServerMessage::ToolCall(clipped) = &small.of("tool.call")[0] else {
        panic!("no tool.call");
    };
    assert_eq!(clipped.event.clipped[0].path, "/args/content");
    assert_eq!(clipped.event.clipped[0].chars, 5_000);
    assert!(clipped.event.args["content"].as_str().unwrap().len() < 400);

    assert_eq!(plain.of("reasoning.delta").len(), 1);
    assert!(small.of("reasoning.delta").is_empty());

    // The view never renumbers: each frame the lean socket got is the
    // browser's frame of the same seq.
    let browser: HashMap<u64, &'static str> = plain
        .frames()
        .iter()
        .filter_map(|frame| frame.seq().map(|seq| (seq, frame.tag())))
        .collect();
    for frame in small.frames() {
        if let Some(seq) = frame.seq() {
            assert_eq!(browser.get(&seq), Some(&frame.tag()), "seq {seq}");
        }
    }
}

#[tokio::test]
async fn the_background_is_sent_what_changes_state_and_nothing_that_streams() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    let behind = lean(
        &h,
        SocketView {
            background: true,
            ..SocketView::default()
        },
    );
    plain.until_seen("connected").await;
    behind.until_seen("connected").await;
    plain.send(user(SESSION, "go"));
    let turn = started(&h, &plain).await;
    let id = turn.turn_id();
    turn.delta("streamed");
    turn.emit(long_call(&id));
    turn.emit(approval(&id));
    turn.emit(nested(&id, nested_delta(&id)));
    turn.emit(nested(
        &id,
        NestedAgentEvent::ToolApprovalRequest(approval("child")),
    ));
    turn.end();
    plain.until_seen("turn.end").await;
    behind.until_seen("turn.end").await;

    let types = behind.types();
    for wanted in [
        "message.ack",
        "turn.start",
        "tool.approvalRequest",
        "subagent.event",
        "turn.end",
    ] {
        assert!(types.contains(&wanted), "{wanted} missing from {types:?}");
    }
    for unwanted in ["assistant.delta", "tool.call"] {
        assert!(!types.contains(&unwanted), "{unwanted} in {types:?}");
    }
    // Only the nested approval: a delegation's prompt still reaches a person.
    let nested_frames = behind.of("subagent.event");
    assert_eq!(nested_frames.len(), 1);
    let ServerMessage::Subagent(outer) = &nested_frames[0] else {
        panic!("not a subagent event");
    };
    assert!(matches!(
        outer.event.event,
        NestedAgentEvent::ToolApprovalRequest(_)
    ));
}

#[tokio::test]
async fn a_subagent_summary_leaves_out_its_deltas() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    let summary = lean(
        &h,
        SocketView {
            subagents: SubagentView::Summary,
            ..SocketView::default()
        },
    );
    plain.until_seen("connected").await;
    summary.until_seen("connected").await;
    plain.send(user(SESSION, "go"));
    let turn = started(&h, &plain).await;
    let id = turn.turn_id();
    turn.emit(nested(&id, nested_delta(&id)));
    turn.emit(nested(&id, NestedAgentEvent::ToolCall(long_call("child"))));
    turn.end();
    summary.until_seen("turn.end").await;

    let nested_frames = summary.of("subagent.event");
    assert_eq!(nested_frames.len(), 1);
    let ServerMessage::Subagent(outer) = &nested_frames[0] else {
        panic!("not a subagent event");
    };
    assert!(matches!(outer.event.event, NestedAgentEvent::ToolCall(_)));
    assert_eq!(plain.of("subagent.event").len(), 2);
}

#[tokio::test]
async fn configure_says_where_the_session_stood_and_takes_effect_there() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    // A browser socket may take a view too.
    let other = h.plain();
    plain.until_seen("connected").await;
    other.until_seen("connected").await;
    plain.send(user(SESSION, "go"));
    let turn = started(&h, &plain).await;
    turn.delta("before");
    other.until_seen("assistant.delta").await;
    let before = last_seq(&other);

    other.send(json!({ "type": "socket.configure", "background": true }));
    other.until_seen("socket.synced").await;
    let ServerMessage::SocketSynced(synced) = &other.of("socket.synced")[0] else {
        panic!("no socket.synced");
    };
    assert!(synced.event.view.background);
    assert_eq!(synced.event.epoch, epoch(&other));
    assert!(synced.seq >= before);

    turn.delta("after");
    plain.until_count("assistant.delta", 2).await;
    let after = last_seq(&plain);
    assert!(synced.seq < after);
    turn.end();
    plain.until_seen("turn.end").await;
    other.until_seen("turn.end").await;
    let texts: Vec<String> = other
        .of("assistant.delta")
        .iter()
        .map(|frame| match frame {
            ServerMessage::AssistantDelta(delta) => delta.event.text.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(texts, ["before"]);
}

#[tokio::test]
async fn a_lean_resume_replays_only_what_its_view_lets_through() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    plain.until_seen("connected").await;
    plain.send(user(SESSION, "go"));
    plain.until_seen("message.ack").await;
    let from = last_seq(&plain);
    let turn = started(&h, &plain).await;
    let id = turn.turn_id();
    turn.emit(reasoning(&id));
    turn.delta("answer");
    turn.end();
    plain.until_seen("turn.end").await;

    let small = resuming(
        &h,
        Some(SocketView {
            reasoning: false,
            ..SocketView::default()
        }),
    );
    small.until_seen("connected").await;
    resume(&small, from, Some(&epoch(&plain)));
    small.until_seen("turn.end").await;
    let (complete, _, _) = replay(&small);
    assert!(complete);
    assert!(small.of("reasoning.delta").is_empty());
    assert_eq!(small.of("assistant.delta").len(), 1);
}

#[tokio::test]
async fn a_background_resume_after_deltas_rolled_the_ring_is_still_complete() {
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            replay_frames: 4,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let plain = h.plain();
    let behind = lean(
        &h,
        SocketView {
            background: true,
            ..SocketView::default()
        },
    );
    plain.until_seen("connected").await;
    behind.until_seen("connected").await;
    plain.send(user(SESSION, "go"));
    let turn = started(&h, &plain).await;
    behind.until_seen("turn.start").await;
    for _ in 0..10 {
        turn.delta("x");
    }
    plain.until_count("assistant.delta", 10).await;
    // Where a background socket's cursor stands: the last frame it was sent.
    let cursor = plain
        .frames()
        .iter()
        .filter(|frame| frame.tag() != "assistant.delta")
        .filter_map(ServerMessage::seq)
        .max()
        .unwrap();

    let view = SocketView {
        background: true,
        ..SocketView::default()
    };
    let back = resuming(&h, Some(view));
    back.until_seen("connected").await;
    resume(&back, cursor, Some(&epoch(&plain)));
    back.until_seen("session.replay").await;
    let (complete, resuming_turn, _) = replay(&back);
    assert!(complete);
    assert_eq!(resuming_turn, None);

    // The same cursor without a view is a gap: the deltas after it are gone.
    let browser = resuming(&h, None);
    browser.until_seen("connected").await;
    resume(&browser, cursor, Some(&epoch(&plain)));
    browser.until_seen("session.replay").await;
    assert!(!replay(&browser).0);
    turn.end();
}

#[tokio::test]
async fn a_resume_from_another_epoch_is_a_gap() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    plain.until_seen("connected").await;
    plain.send(user(SESSION, "go"));
    let turn = started(&h, &plain).await;
    turn.end();
    plain.until_seen("turn.end").await;
    let cursor = last_seq(&plain) - 1;

    let same = resuming(&h, None);
    same.until_seen("connected").await;
    resume(&same, cursor, Some(&epoch(&plain)));
    same.until_seen("session.replay").await;
    let (complete, _, replayed_epoch) = replay(&same);
    assert!(complete);
    assert_eq!(replayed_epoch, epoch(&plain));

    let other = resuming(&h, None);
    other.until_seen("connected").await;
    resume(&other, cursor, Some("another-state.0"));
    other.until_seen("session.replay").await;
    assert!(!replay(&other).0);
}

/// Waits until every frame queued for `client` before now has arrived.
async fn drained(client: &TestClient) {
    let pongs = client.of("pong").len();
    client.send(json!({ "type": "ping" }));
    client.until_count("pong", pongs + 1).await;
}

#[tokio::test]
async fn a_lean_socket_is_not_sent_a_status_it_already_has() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    let small = lean(&h, SocketView::default());
    plain.until_seen("connected").await;
    small.until_seen("connected").await;

    let first = resuming(&h, None);
    resume(&first, 0, None);
    first.until_seen("session.status").await;
    drained(&plain).await;
    drained(&small).await;
    let browser = plain.of("session.status").len();
    assert_eq!(small.of("session.status").len(), 1);

    let second = resuming(&h, None);
    resume(&second, 0, None);
    second.until_seen("session.status").await;
    drained(&plain).await;
    drained(&small).await;
    assert_eq!(plain.of("session.status").len(), browser + 1);
    assert_eq!(small.of("session.status").len(), 1);

    // A socket rebuilding its own state is sent it again.
    small.send(json!({ "type": "session.resume", "sessionKey": SESSION, "lastSeq": 0 }));
    small.until_seen("session.replay").await;
    drained(&small).await;
    assert_eq!(small.of("session.status").len(), 2);
}

#[tokio::test]
async fn a_socket_that_asked_for_no_tool_definitions_is_told_the_list_changed() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    let small = lean(
        &h,
        SocketView {
            elide_tools: true,
            ..SocketView::default()
        },
    );
    plain.until_seen("connected").await;
    small.until_seen("connected").await;
    h.hub.broadcast(&HubEvent::ToolsChanged(ToolsChanged {
        tag: ToolsChangedTag,
        tools: serde_json::from_value(json!([{
            "name": "read",
            "description": "Reads a file.",
            "parameters": { "type": "object" },
            "risk": "safe",
            "source": "builtin",
        }]))
        .unwrap(),
        elided: None,
    }));
    plain.until_seen("tools.changed").await;
    small.until_seen("tools.changed").await;
    let ServerMessage::ToolsChanged(elided) = &small.of("tools.changed")[0] else {
        panic!("no tools.changed");
    };
    assert!(elided.event.tools.is_empty());
    assert_eq!(elided.event.elided, Some(true));
    let ServerMessage::ToolsChanged(whole) = &plain.of("tools.changed")[0] else {
        panic!("no tools.changed");
    };
    assert_eq!(whole.event.tools.len(), 1);
    assert_eq!(whole.event.elided, None);
}

#[tokio::test]
async fn connected_echoes_the_view_a_socket_was_given() {
    let h = harness(&HarnessOptions::default());
    let small = lean(
        &h,
        SocketView {
            clip_chars: 10,
            ..SocketView::default()
        },
    );
    small.until_seen("connected").await;
    let ServerMessage::Connected(connected) = &small.of("connected")[0] else {
        panic!("no connected");
    };
    assert_eq!(connected.view.unwrap().clip_chars, 256);
    let plain = h.plain();
    plain.until_seen("connected").await;
    let ServerMessage::Connected(connected) = &plain.of("connected")[0] else {
        panic!("no connected");
    };
    assert_eq!(connected.view, None);
}

fn delta_text(client: &TestClient) -> String {
    client
        .of("assistant.delta")
        .iter()
        .map(|frame| match frame {
            ServerMessage::AssistantDelta(delta) => delta.event.text.clone(),
            _ => String::new(),
        })
        .collect()
}

async fn leave_the_background_mid_turn(coalesce_ms: u64) {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    let small = resuming(
        &h,
        Some(SocketView {
            background: true,
            clip_chars: 256,
            reasoning: false,
            coalesce_ms,
            ..SocketView::default()
        }),
    );
    plain.until_seen("connected").await;
    small.until_seen("connected").await;
    resume(&small, 0, None);
    small.until_seen("session.replay").await;
    plain.send(user(SESSION, "go"));
    let turn = started(&h, &plain).await;
    let id = turn.turn_id();
    turn.delta("one ");
    turn.emit(reasoning(&id));
    turn.emit(long_call(&id));
    plain.until_seen("tool.call").await;
    drained(&small).await;
    assert!(small.of("tool.call").is_empty());

    small.send(json!({ "type": "socket.configure", "background": false }));
    small.until_seen("socket.synced").await;
    small.reset();
    resume(&small, 0, Some(&epoch(&plain)));
    small.until_seen("tool.call").await;
    let (complete, resuming_turn, _) = replay(&small);
    assert!(!complete);
    assert_eq!(resuming_turn.as_deref(), Some(id.as_str()));
    let ServerMessage::ToolCall(call) = &small.of("tool.call")[0] else {
        panic!("no tool.call");
    };
    assert_eq!(call.event.clipped[0].path, "/args/content");
    assert!(small.of("reasoning.delta").is_empty());

    turn.delta("two");
    turn.end();
    plain.until_seen("turn.end").await;
    small.until_seen("turn.end").await;
    assert_eq!(delta_text(&small), "one two");
    assert_eq!(delta_text(&plain), "one two");
}

#[tokio::test]
async fn leaving_the_background_mid_turn_rebuilds_the_turn_through_the_view() {
    leave_the_background_mid_turn(0).await;
}

#[tokio::test]
async fn leaving_the_background_mid_turn_rebuilds_it_when_deltas_coalesce_too() {
    leave_the_background_mid_turn(150).await;
}

#[tokio::test]
async fn a_frame_of_many_long_strings_is_clipped_harder_until_it_fits() {
    let h = harness(&HarnessOptions::default());
    let plain = h.plain();
    let small = lean(
        &h,
        SocketView {
            clip_chars: 1_024,
            ..SocketView::default()
        },
    );
    plain.until_seen("connected").await;
    small.until_seen("connected").await;
    plain.send(user(SESSION, "go"));
    let turn = started(&h, &plain).await;
    let lines: Vec<String> = (0..100).map(|_| "z".repeat(1_100)).collect();
    turn.emit(ToolCallStarted {
        tag: ToolCallTag,
        turn_id: turn.turn_id(),
        call_id: "c1".to_owned(),
        name: "write".to_owned(),
        args: json!({ "lines": lines }),
        risk: ToolRisk::Write,
        clipped: Vec::new(),
    });
    turn.end();
    small.until_seen("turn.end").await;
    let ServerMessage::ToolCall(call) = &small.of("tool.call")[0] else {
        panic!("no tool.call");
    };
    assert_eq!(call.event.clipped.len(), 100);
    assert!(call.event.clipped.iter().all(|clip| clip.chars == 1_100));
    // At 1,024 each line would be kept almost whole; the frame would be 100 KB.
    let kept = call.event.args["lines"][0].as_str().unwrap().len();
    assert!(kept < 400, "kept {kept}");
}

#[tokio::test]
async fn sockets_with_one_view_share_its_frames_and_another_view_gets_its_own() {
    let h = harness(&HarnessOptions::default());
    let clipped = SocketView {
        clip_chars: 256,
        ..SocketView::default()
    };
    let first = lean(&h, clipped);
    let second = lean(&h, clipped);
    let elided = lean(
        &h,
        SocketView {
            elide_tools: true,
            ..clipped
        },
    );
    for client in [&first, &second, &elided] {
        client.until_seen("connected").await;
    }
    first.send(user(SESSION, "go"));
    let turn = started(&h, &first).await;
    turn.emit(long_call(&turn.turn_id()));
    h.hub.broadcast(&HubEvent::ToolsChanged(ToolsChanged {
        tag: ToolsChangedTag,
        tools: serde_json::from_value(json!([{
            "name": "read",
            "description": "Reads a file.",
            "parameters": { "type": "object" },
            "risk": "safe",
            "source": "builtin",
        }]))
        .unwrap(),
        elided: None,
    }));
    turn.end();
    for client in [&first, &second, &elided] {
        client.until_seen("turn.end").await;
        client.until_seen("tools.changed").await;
    }
    assert_eq!(first.of("tool.call"), second.of("tool.call"));
    assert_eq!(first.of("tool.call"), elided.of("tool.call"));
    let ServerMessage::ToolCall(call) = &first.of("tool.call")[0] else {
        panic!("no tool.call");
    };
    assert_eq!(call.event.clipped.len(), 1);
    let tools = |client: &TestClient| match &client.of("tools.changed")[0] {
        ServerMessage::ToolsChanged(changed) => (changed.event.tools.len(), changed.event.elided),
        other => panic!("not tools.changed: {other:?}"),
    };
    assert_eq!(tools(&first), (1, None));
    assert_eq!(tools(&second), (1, None));
    assert_eq!(tools(&elided), (0, Some(true)));
}
