#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::time::Duration;

use darkwire_protocol::tools::ToolRisk;
use darkwire_protocol::ws::{
    AssistantDelta, AssistantDeltaTag, NestedAgentEvent, ReasoningDelta, ReasoningDeltaTag,
    Sequenced, ServerMessage, SocketView, SubagentEventBody, SubagentEventTag, ToolCallStarted,
    ToolCallTag,
};
use darkwire_server::coalesce::{Coalescer, MAX_HELD_BYTES};
use darkwire_server::hub::{ConnectOptions, Frame, Outbound, OutboundStream};
use serde_json::json;
use tokio::time::Instant;

use crate::hub::{HarnessOptions, SESSION, harness, until_turns, user};

const WINDOW: Duration = Duration::from_millis(150);

fn delta(seq: u64, turn_id: &str, text: &str) -> ServerMessage {
    ServerMessage::AssistantDelta(Sequenced {
        seq,
        event: AssistantDelta {
            tag: AssistantDeltaTag,
            turn_id: turn_id.to_owned(),
            text: text.to_owned(),
        },
    })
}

fn thought(seq: u64, text: &str) -> ServerMessage {
    ServerMessage::ReasoningDelta(Sequenced {
        seq,
        event: ReasoningDelta {
            tag: ReasoningDeltaTag,
            turn_id: "t1".to_owned(),
            text: text.to_owned(),
        },
    })
}

fn text_and_seq(message: &ServerMessage) -> (String, u64) {
    match message {
        ServerMessage::AssistantDelta(delta) => (delta.event.text.clone(), delta.seq),
        ServerMessage::ReasoningDelta(delta) => (delta.event.text.clone(), delta.seq),
        other => panic!("not a delta: {other:?}"),
    }
}

#[test]
fn merges_a_run_and_keeps_the_later_seq() {
    let now = Instant::now();
    let mut coalescer = Coalescer::new(Some(WINDOW));
    let mut out = Vec::new();
    coalescer.delta(delta(1, "t1", "a"), now, &mut out);
    coalescer.delta(delta(2, "t1", "b"), now, &mut out);
    coalescer.delta(delta(3, "t1", "c"), now, &mut out);
    assert!(out.is_empty());
    assert_eq!(coalescer.deadline(), Some(now + WINDOW));
    let merged = coalescer.flush().unwrap();
    assert_eq!(text_and_seq(&merged), ("abc".to_owned(), 3));
}

#[test]
fn holds_until_the_window_closes_and_not_after() {
    let now = Instant::now();
    let mut coalescer = Coalescer::new(Some(WINDOW));
    coalescer.delta(delta(1, "t1", "a"), now, &mut Vec::new());
    assert_eq!(coalescer.due(now + WINDOW - Duration::from_millis(1)), None);
    assert!(coalescer.due(now + WINDOW).is_some());
    assert_eq!(coalescer.deadline(), None);
}

#[test]
fn another_stream_lets_the_held_run_go_first() {
    let now = Instant::now();
    let mut coalescer = Coalescer::new(Some(WINDOW));
    let mut out = Vec::new();
    coalescer.delta(delta(1, "t1", "a"), now, &mut out);
    coalescer.delta(thought(2, "hm"), now, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(text_and_seq(&out[0]), ("a".to_owned(), 1));
    assert_eq!(
        text_and_seq(&coalescer.flush().unwrap()),
        ("hm".to_owned(), 2)
    );
}

#[test]
fn another_turn_is_another_run() {
    let now = Instant::now();
    let mut coalescer = Coalescer::new(Some(WINDOW));
    let mut out = Vec::new();
    coalescer.delta(delta(1, "t1", "a"), now, &mut out);
    coalescer.delta(delta(2, "t2", "b"), now, &mut out);
    assert_eq!(out.len(), 1);
}

#[test]
fn a_frame_that_is_not_a_delta_goes_after_the_held_run() {
    let now = Instant::now();
    let mut coalescer = Coalescer::new(Some(WINDOW));
    let mut out = Vec::new();
    coalescer.delta(delta(1, "t1", "a"), now, &mut out);
    let call = ServerMessage::ToolCall(Sequenced {
        seq: 2,
        event: ToolCallStarted {
            tag: ToolCallTag,
            turn_id: "t1".to_owned(),
            call_id: "c1".to_owned(),
            name: "read".to_owned(),
            args: json!({}),
            risk: ToolRisk::Safe,
            clipped: Vec::new(),
        },
    });
    coalescer.delta(call, now, &mut out);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].tag(), "assistant.delta");
    assert_eq!(out[1].tag(), "tool.call");
    assert_eq!(coalescer.deadline(), None);
}

#[test]
fn a_held_run_stops_growing_at_its_cap() {
    let now = Instant::now();
    let mut coalescer = Coalescer::new(Some(WINDOW));
    let mut out = Vec::new();
    coalescer.delta(delta(1, "t1", &"x".repeat(MAX_HELD_BYTES)), now, &mut out);
    coalescer.delta(delta(2, "t1", "y"), now, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(text_and_seq(&out[0]).1, 1);
}

#[test]
fn with_the_window_ended_a_delta_goes_at_once_after_the_held_run() {
    let now = Instant::now();
    let mut coalescer = Coalescer::new(Some(WINDOW));
    coalescer.delta(delta(1, "t1", "a"), now, &mut Vec::new());
    coalescer.set_window(None);
    let mut out = Vec::new();
    coalescer.delta(delta(2, "t1", "b"), now, &mut out);
    let sent: Vec<(String, u64)> = out.iter().map(text_and_seq).collect();
    assert_eq!(sent, [("a".to_owned(), 1), ("b".to_owned(), 2)]);
    assert_eq!(coalescer.deadline(), None);
}

fn nested(seq: u64, text: &str) -> ServerMessage {
    ServerMessage::Subagent(Sequenced {
        seq,
        event: SubagentEventBody {
            tag: SubagentEventTag,
            turn_id: "t1".to_owned(),
            parent_session_key: SESSION.to_owned(),
            parent_call_id: "delegate-1".to_owned(),
            agent_id: "helper".to_owned(),
            label: "Helper".to_owned(),
            session_key: "sub:1".to_owned(),
            depth: 1,
            event: NestedAgentEvent::AssistantDelta(AssistantDelta {
                tag: AssistantDeltaTag,
                turn_id: "child".to_owned(),
                text: text.to_owned(),
            }),
        },
    })
}

#[test]
fn merges_a_subagent_run_inside_its_wrapper() {
    let now = Instant::now();
    let mut coalescer = Coalescer::new(Some(WINDOW));
    let mut out = Vec::new();
    coalescer.delta(nested(1, "x"), now, &mut out);
    coalescer.delta(nested(2, "y"), now, &mut out);
    coalescer.delta(delta(3, "t1", "root"), now, &mut out);
    assert_eq!(out.len(), 1);
    let ServerMessage::Subagent(outer) = &out[0] else {
        panic!("not a subagent event");
    };
    assert_eq!(outer.seq, 2);
    let NestedAgentEvent::AssistantDelta(inner) = &outer.event.event else {
        panic!("not a nested delta");
    };
    assert_eq!(inner.text, "xy");
}

/// Reads frames until one of `tag` arrives, and returns every one read.
async fn read_until(stream: &mut OutboundStream, tag: &str) -> Vec<ServerMessage> {
    let mut seen = Vec::new();
    while let Some(Outbound::Text(text)) = stream.next().await {
        let message: ServerMessage = serde_json::from_str(&text).unwrap();
        let done = message.tag() == tag;
        seen.push(message);
        if done {
            return seen;
        }
    }
    panic!("the stream ended before {tag}");
}

fn deltas(frames: &[ServerMessage]) -> Vec<String> {
    frames
        .iter()
        .filter(|frame| frame.tag() == "assistant.delta")
        .map(|frame| text_and_seq(frame).0)
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_read_dropped_mid_window_loses_no_text() {
    let h = harness(&HarnessOptions::default());
    let (client, mut stream) = h.hub.connect(ConnectOptions {
        session_key: Some(SESSION.to_owned()),
        view: Some(SocketView {
            coalesce_ms: 150,
            ..SocketView::default()
        }),
        ..ConnectOptions::default()
    });
    read_until(&mut stream, "connected").await;
    client.receive(Frame::Value(user(SESSION, "go")));
    until_turns(&h, 1).await;
    let turn = h.runner.turn(0);
    turn.start();
    read_until(&mut stream, "turn.start").await;
    turn.delta("one ");
    turn.delta("two ");
    turn.delta("three");

    // Gives up partway through the window, as a `select!` does when another
    // branch wins.
    let early = tokio::time::timeout(Duration::from_millis(10), stream.next()).await;
    assert!(early.is_err(), "nothing goes before the window closes");

    turn.end();
    let frames = read_until(&mut stream, "turn.end").await;
    assert_eq!(deltas(&frames), ["one two three"]);
}

#[tokio::test(start_paused = true)]
async fn a_frame_between_deltas_splits_the_run_in_order() {
    let h = harness(&HarnessOptions::default());
    let (client, mut stream) = h.hub.connect(ConnectOptions {
        session_key: Some(SESSION.to_owned()),
        view: Some(SocketView {
            coalesce_ms: 150,
            ..SocketView::default()
        }),
        ..ConnectOptions::default()
    });
    read_until(&mut stream, "connected").await;
    client.receive(Frame::Value(user(SESSION, "go")));
    until_turns(&h, 1).await;
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta("a");
    turn.delta("b");
    turn.emit(ToolCallStarted {
        tag: ToolCallTag,
        turn_id: turn.turn_id(),
        call_id: "c1".to_owned(),
        name: "read".to_owned(),
        args: json!({}),
        risk: ToolRisk::Safe,
        clipped: Vec::new(),
    });
    turn.delta("c");
    turn.end();
    let frames = read_until(&mut stream, "turn.end").await;
    let order: Vec<&str> = frames
        .iter()
        .map(ServerMessage::tag)
        .filter(|tag| matches!(*tag, "assistant.delta" | "tool.call"))
        .collect();
    assert_eq!(order, ["assistant.delta", "tool.call", "assistant.delta"]);
    assert_eq!(deltas(&frames), ["ab", "c"]);
}

/// Opens a coalescing socket on `SESSION`, with a turn started and read up to
/// its `turn.start`.
async fn coalescing(
    h: &crate::hub::Harness,
) -> (
    darkwire_server::hub::HubClient,
    OutboundStream,
    std::sync::Arc<crate::hub::TurnControl>,
) {
    let (client, mut stream) = h.hub.connect(ConnectOptions {
        session_key: Some(SESSION.to_owned()),
        view: Some(SocketView {
            coalesce_ms: 150,
            ..SocketView::default()
        }),
        ..ConnectOptions::default()
    });
    read_until(&mut stream, "connected").await;
    client.receive(Frame::Value(user(SESSION, "go")));
    until_turns(h, 1).await;
    let turn = h.runner.turn(0);
    turn.start();
    read_until(&mut stream, "turn.start").await;
    (client, stream, turn)
}

#[tokio::test(start_paused = true)]
async fn a_lone_delta_goes_when_its_window_closes() {
    let h = harness(&HarnessOptions::default());
    let (_client, mut stream, turn) = coalescing(&h).await;
    let before = Instant::now();
    turn.delta("solo");
    let frames = read_until(&mut stream, "assistant.delta").await;
    let waited = Instant::now() - before;
    assert!(waited >= WINDOW, "went after {waited:?}");
    assert!(waited < WINDOW * 2, "went after {waited:?}");
    assert_eq!(deltas(&frames), ["solo"]);
    turn.end();
}

#[tokio::test(start_paused = true)]
async fn turning_coalescing_off_lets_the_held_run_go_before_the_answer() {
    let h = harness(&HarnessOptions::default());
    let (client, mut stream, turn) = coalescing(&h).await;
    let before = Instant::now();
    turn.delta("a");
    client.receive(Frame::Value(
        json!({ "type": "socket.configure", "coalesceMs": 0 }),
    ));
    let frames = read_until(&mut stream, "socket.synced").await;
    assert!(Instant::now() - before < WINDOW, "it waited out the window");
    assert_eq!(deltas(&frames), ["a"]);
    let order: Vec<&str> = frames.iter().map(ServerMessage::tag).collect();
    assert_eq!(order.last(), Some(&"socket.synced"));

    // Off: each delta goes as it comes.
    let before = Instant::now();
    turn.delta("b");
    let frames = read_until(&mut stream, "assistant.delta").await;
    assert_eq!(Instant::now() - before, Duration::ZERO);
    assert_eq!(deltas(&frames), ["b"]);

    // On again: a run merges.
    client.receive(Frame::Value(
        json!({ "type": "socket.configure", "coalesceMs": 150 }),
    ));
    read_until(&mut stream, "socket.synced").await;
    turn.delta("c");
    turn.delta("d");
    let frames = read_until(&mut stream, "assistant.delta").await;
    assert_eq!(deltas(&frames), ["cd"]);
    turn.end();
}
