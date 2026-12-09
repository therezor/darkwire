//! What the hub keeps in memory under `server.hub`, and when it lets go.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::sync::Arc;
use std::time::Duration;

use darkwire_core::Clock;
use darkwire_core::testkit::ManualClock;
use darkwire_protocol::config::HubConfig;
use darkwire_protocol::ws::ServerMessage;
use darkwire_server::hub::{ConnectOptions, HubBounds};
use serde_json::json;

use crate::hub::{Harness, HarnessOptions, TestClient, harness, until_turns, user};

fn on(h: &Harness, session_key: &str) -> TestClient {
    h.connect(ConnectOptions {
        session_key: Some(session_key.to_owned()),
        ..ConnectOptions::default()
    })
}

/// One turn on `session_key`, its answer `text`, run to its end, then the
/// tab closes and leaves the state behind.
async fn visit(h: &Harness, session_key: &str, text: &str) {
    let tab = on(h, session_key);
    tab.until_seen("connected").await;
    let index = h.runner.count();
    tab.send(user(session_key, "go"));
    until_turns(h, index + 1).await;
    let turn = h.runner.turn(index);
    turn.start();
    turn.delta(text);
    turn.end();
    tab.until_seen("turn.end").await;
    for _ in 0..2_000 {
        if !h.hub.busy(session_key) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tab.client.close();
}

fn on_clock(bounds: HubBounds) -> (Harness, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::at(1_000_000));
    let h = harness(&HarnessOptions {
        bounds,
        clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
        ..HarnessOptions::default()
    });
    (h, clock)
}

#[test]
fn a_config_that_names_nothing_builds_the_hub_as_before() {
    assert_eq!(HubBounds::from(&HubConfig::default()), HubBounds::default());
    let config: HubConfig =
        serde_json::from_value(json!({ "idleSeconds": 90, "retainedBytes": 1024 })).unwrap();
    let bounds = HubBounds::from(&config);
    assert_eq!((bounds.idle_ms, bounds.retained_bytes), (90_000, 1_024));
}

#[tokio::test]
async fn a_conversation_left_alone_keeps_its_state_until_it_has_sat_unused_too_long() {
    let (h, clock) = on_clock(HubBounds {
        idle_ms: 60_000,
        ..HubBounds::default()
    });
    visit(&h, "web:a", "hello").await;
    // Leaving is not reason enough: a reload is a leave and a return.
    assert_eq!(h.hub.session_count(), 1);

    clock.advance(Duration::from_secs(59));
    let second = on(&h, "web:b");
    second.until_seen("connected").await;
    assert_eq!(h.hub.session_count(), 2);

    clock.advance(Duration::from_secs(2));
    let third = on(&h, "web:c");
    third.until_seen("connected").await;
    // `web:a` sat a minute unused. `web:b` has a tab in it.
    assert_eq!(h.hub.session_count(), 2);
    assert!(!h.hub.busy("web:b"));
}

#[tokio::test]
async fn with_no_idle_limit_a_conversation_keeps_its_state_however_long_it_sits() {
    let (h, clock) = on_clock(HubBounds::default());
    visit(&h, "web:a", "hello").await;
    clock.advance(Duration::from_hours(365 * 24));
    let other = on(&h, "web:b");
    other.until_seen("connected").await;
    assert_eq!(h.hub.session_count(), 2);
}

#[tokio::test]
async fn past_the_byte_cap_the_least_recently_used_state_goes_first() {
    // A ring holds about 10 kB after a visit, and a running turn holds its
    // log as well. Two rings and a running turn fit. Three rings and a running
    // turn do not.
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            retained_bytes: 35_000,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    visit(&h, "web:a", &"a".repeat(10_000)).await;
    visit(&h, "web:b", &"b".repeat(10_000)).await;
    assert_eq!(h.hub.session_count(), 2);

    // Checked while the third turn still runs and its tab is open: the frame
    // that crossed the cap is what let `web:a` go.
    let tab = on(&h, "web:c");
    tab.until_seen("connected").await;
    tab.send(user("web:c", "go"));
    until_turns(&h, 3).await;
    let turn = h.runner.turn(2);
    turn.start();
    turn.delta(&"c".repeat(10_000));
    tab.until_seen("assistant.delta").await;
    assert_eq!(h.hub.session_count(), 2);
    assert!(h.hub.retained_bytes() <= 35_000);
    turn.end();
    tab.until_seen("turn.end").await;
    let back = on(&h, "web:a");
    back.until_seen("connected").await;
    back.send(json!({ "type": "session.resume", "sessionKey": "web:a", "lastSeq": 1 }));
    back.until_seen("session.replay").await;
    let ServerMessage::SessionReplay(replay) = &back.of("session.replay")[0] else {
        panic!("no session.replay");
    };
    assert!(!replay.event.complete, "web:a should have lost its ring");
}

#[tokio::test]
async fn a_conversation_being_written_to_is_never_the_one_the_byte_cap_drops() {
    // What one visit leaves behind, measured on a hub with no cap.
    let (measure, _) = on_clock(HubBounds::default());
    visit(&measure, "web:a", "hello").await;
    let left = measure.hub.retained_bytes();

    // A cap the visit fits under, and the frame below does not.
    let (h, _) = on_clock(HubBounds {
        retained_bytes: left + 20,
        ..HubBounds::default()
    });
    visit(&h, "web:a", "hello").await;
    assert_eq!(h.hub.session_count(), 1);
    // Over the cap, alone, and nobody in it: the frame being written must not
    // take its own state with it.
    h.hub.session_cleared("web:a");
    assert!(h.hub.retained_bytes() > left + 20);
    assert_eq!(h.hub.session_count(), 1);

    let other = on(&h, "web:b");
    other.until_seen("connected").await;
    assert_eq!(h.hub.session_count(), 1, "web:a goes at the next edge");
}

/// The sizes the device package ships, with the smallest socket budget a config
/// may name.
fn device() -> HubBounds {
    HubBounds {
        max_sessions: 8,
        replay_bytes: 512 * 1024,
        turn_log_bytes: 4 * 1024 * 1024,
        socket_bytes: 1024 * 1024,
        ..HubBounds::default()
    }
}

#[tokio::test]
async fn at_device_sizes_a_full_turn_log_and_a_full_ring_replay_without_a_1013() {
    let h = harness(&HarnessOptions {
        bounds: device(),
        ..HarnessOptions::default()
    });
    let tab = on(&h, "web:a");
    tab.until_seen("connected").await;
    tab.send(user("web:a", "go"));
    until_turns(&h, 1).await;
    let turn = h.runner.turn(0);
    turn.start();
    // Paced as a stream is: each chunk read before the next is sent.
    let chunk = "x".repeat(100_000);
    for sent in 1..=38 {
        turn.delta(&chunk);
        tab.until_count("assistant.delta", sent).await;
    }

    let fresh = h.connect(ConnectOptions {
        session_key: Some("web:a".to_owned()),
        awaits_resume: true,
        ..ConnectOptions::default()
    });
    fresh.until_seen("connected").await;
    fresh.send(json!({ "type": "session.resume", "sessionKey": "web:a", "lastSeq": 0 }));
    fresh.until_seen("session.replay").await;
    fresh
        .until("the turn rebuilt", |frames| {
            frames
                .iter()
                .filter_map(|frame| match frame {
                    ServerMessage::AssistantDelta(delta) => Some(delta.event.text.len()),
                    _ => None,
                })
                .sum::<usize>()
                >= 3_800_000
        })
        .await;
    assert_eq!(fresh.closed(), None);

    turn.end();
    tab.until_seen("turn.end").await;
    let later = h.connect(ConnectOptions {
        session_key: Some("web:a".to_owned()),
        awaits_resume: true,
        ..ConnectOptions::default()
    });
    later.until_seen("connected").await;
    later.send(json!({ "type": "session.resume", "sessionKey": "web:a", "lastSeq": 1 }));
    later.until_seen("session.replay").await;
    assert_eq!(later.closed(), None);
    assert_eq!(tab.closed(), None);
}

#[tokio::test]
async fn a_tab_open_longer_than_the_idle_limit_still_finds_its_state_on_a_reload() {
    let (h, clock) = on_clock(HubBounds {
        idle_ms: 60_000,
        ..HubBounds::default()
    });
    let tab = on(&h, "web:a");
    tab.until_seen("connected").await;
    tab.send(user("web:a", "go"));
    until_turns(&h, 1).await;
    let turn = h.runner.turn(0);
    turn.start();
    turn.end();
    tab.until_seen("turn.end").await;

    // Read for ten minutes with nothing sent, then reloaded.
    clock.advance(Duration::from_mins(10));
    tab.client.close();
    assert_eq!(h.hub.session_count(), 1);
}

#[tokio::test]
async fn a_tab_moving_at_the_cap_keeps_the_state_it_moves_to() {
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            max_sessions: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let tab = on(&h, "web:a");
    tab.until_seen("connected").await;
    tab.send(json!({ "type": "session.switch", "sessionKey": "web:b" }));
    tab.until("web:b's status", |frames| {
        frames.iter().any(|frame| {
            matches!(frame, ServerMessage::SessionStatus(status) if status.event.session_key == "web:b")
        })
    })
    .await;
    assert_eq!(h.hub.session_count(), 1);
}

#[tokio::test]
async fn a_hundred_conversations_opened_and_left_in_turn_never_hold_more_than_the_cap() {
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            max_sessions: 8,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    for index in 0..100 {
        let tab = on(&h, &format!("web:{index}"));
        tab.until_seen("connected").await;
        assert!(h.hub.session_count() <= 8, "at {index}");
        tab.client.close();
        assert!(h.hub.session_count() <= 8, "after {index}");
    }
    assert_eq!(h.hub.session_count(), 8);
}
