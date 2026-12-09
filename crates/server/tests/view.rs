use darkwire_protocol::ws::{MAX_CLIP_CHARS, MAX_COALESCE_MS, SocketView, SubagentView};
use std::path::PathBuf;

use darkwire_protocol::ws::ServerMessage;
use darkwire_server::view::{FrameClass, accepted, admits, admitted, classify};
use serde_json::{Value, json};

const ALL: [FrameClass; 5] = [
    FrameClass::State,
    FrameClass::Stream,
    FrameClass::Reasoning,
    FrameClass::NestedDelta,
    FrameClass::NestedReasoning,
];

#[test]
fn the_default_view_lets_everything_through() {
    assert_eq!(admitted(&SocketView::default()), [true; 5]);
}

#[test]
fn the_background_lets_only_state_through() {
    let view = SocketView {
        background: true,
        ..SocketView::default()
    };
    for class in ALL {
        assert_eq!(
            admits(&view, class),
            class == FrameClass::State,
            "{class:?}"
        );
    }
}

#[test]
fn reasoning_off_drops_both_kinds_of_reasoning() {
    let view = SocketView {
        reasoning: false,
        ..SocketView::default()
    };
    assert_eq!(admitted(&view), [true, true, false, true, false]);
}

#[test]
fn a_subagent_summary_drops_its_deltas_only() {
    let view = SocketView {
        subagents: SubagentView::Summary,
        ..SocketView::default()
    };
    assert_eq!(admitted(&view), [true, true, true, false, false]);
}

#[test]
fn a_clip_limit_too_short_to_help_is_raised() {
    let asked = |clip_chars| {
        accepted(SocketView {
            clip_chars,
            ..SocketView::default()
        })
        .clip_chars
    };
    assert_eq!(asked(0), 0);
    assert_eq!(asked(10), 256);
    assert_eq!(asked(4_096), 4_096);
}

#[test]
fn a_view_past_the_maximums_is_brought_back_to_them() {
    let view = accepted(SocketView {
        clip_chars: u64::MAX,
        coalesce_ms: u64::MAX,
        ..SocketView::default()
    });
    assert_eq!(view.clip_chars, MAX_CLIP_CHARS);
    assert_eq!(view.coalesce_ms, MAX_COALESCE_MS);
}

fn frames_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/ws/frames")
}

/// Every server frame fixture, by its `type`.
fn server_frames() -> Vec<(String, Value)> {
    let mut frames: Vec<(String, Value)> = std::fs::read_dir(frames_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .map(|path| serde_json::from_str::<Value>(&std::fs::read_to_string(path).unwrap()).unwrap())
        .filter(|fixture| fixture["direction"] == "server")
        .map(|fixture| {
            let frame = fixture["frame"].clone();
            (frame["type"].as_str().unwrap().to_owned(), frame)
        })
        .collect();
    frames.sort_by(|a, b| a.0.cmp(&b.0));
    frames
}

/// What a background socket is still sent rests on this table, so every
/// server frame is in it and none is filed by a wildcard.
#[test]
fn every_server_frame_has_the_class_the_docs_give_it() {
    use FrameClass::{NestedDelta, Reasoning, State, Stream};
    let expected = [
        ("approvals.pending", State),
        ("assistant.delta", Stream),
        ("connected", State),
        ("context.usage", State),
        ("error", State),
        ("message.ack", State),
        ("message.queued", State),
        ("notice", State),
        ("notification", State),
        ("pong", State),
        ("reasoning.delta", Reasoning),
        ("session.compacted", State),
        ("session.replay", State),
        ("session.reset", State),
        ("session.status", State),
        ("session.truncated", State),
        ("socket.synced", State),
        ("steer", State),
        ("step.end", State),
        // The fixture wraps a nested delta.
        ("subagent.event", NestedDelta),
        ("tool.approvalRequest", State),
        ("tool.call", Stream),
        ("tool.progress", Stream),
        ("tool.result", Stream),
        ("tools.changed", State),
        ("turn.end", State),
        ("turn.start", State),
    ];
    let frames = server_frames();
    let types: Vec<&str> = frames.iter().map(|(kind, _)| kind.as_str()).collect();
    let listed: Vec<&str> = expected.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(
        types, listed,
        "a server frame without a fixture, or a fixture not listed"
    );
    for ((kind, frame), (_, class)) in frames.iter().zip(expected) {
        let message: ServerMessage = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(classify(&message), class, "{kind}");
    }
}

#[test]
fn a_subagent_frame_is_classed_by_what_it_wraps() {
    use FrameClass::{NestedDelta, NestedReasoning, State, Stream};
    let frames: std::collections::HashMap<String, Value> = server_frames().into_iter().collect();
    let wrapper = frames["subagent.event"].clone();
    let expected = [
        ("tool.approvalRequest", State),
        ("notice", State),
        ("error", State),
        ("turn.start", Stream),
        ("tool.call", Stream),
        ("tool.result", Stream),
        ("turn.end", Stream),
        ("assistant.delta", NestedDelta),
        ("tool.progress", NestedDelta),
        ("reasoning.delta", NestedReasoning),
    ];
    for (kind, class) in expected {
        let mut inner = frames[kind].clone();
        inner.as_object_mut().unwrap().remove("seq");
        if inner.get("turnId").is_none() {
            inner["turnId"] = json!("t2");
        }
        let mut outer = wrapper.clone();
        outer["event"] = inner;
        let message: ServerMessage =
            serde_json::from_value(outer).unwrap_or_else(|error| panic!("nested {kind}: {error}"));
        assert_eq!(classify(&message), class, "nested {kind}");
    }
}
