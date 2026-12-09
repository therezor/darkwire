//! What the hub keeps straight across an eviction or a clear nobody saw.

#![allow(
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::time::Duration;

use darkwire_protocol::ws::ServerMessage;
use darkwire_server::hub::{ConnectOptions, HubBounds};
use serde_json::json;

use crate::hub::{Harness, HarnessOptions, SESSION, TestClient, harness, until_turns, user};

fn on(h: &Harness, session_key: &str, awaits_resume: bool) -> TestClient {
    h.connect(ConnectOptions {
        session_key: Some(session_key.to_owned()),
        awaits_resume,
        ..ConnectOptions::default()
    })
}

fn epoch(client: &TestClient) -> String {
    let ServerMessage::Connected(connected) = &client.of("connected")[0] else {
        panic!("no connected");
    };
    connected.epoch.clone()
}

fn replay(client: &TestClient) -> (bool, String) {
    let ServerMessage::SessionReplay(replay) = &client.of("session.replay")[0] else {
        panic!("no session.replay");
    };
    (replay.event.complete, replay.event.epoch.clone())
}

fn last_seq(client: &TestClient) -> u64 {
    client
        .frames()
        .iter()
        .filter_map(ServerMessage::seq)
        .max()
        .unwrap_or(0)
}

async fn until_idle(h: &Harness, session_key: &str) {
    for _ in 0..2_000 {
        if !h.hub.busy(session_key) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("{session_key} never went idle");
}

/// Runs one turn to its end on `SESSION`, sent with `client_message_id`.
async fn one_turn(h: &Harness, client: &TestClient, client_message_id: &str) {
    let mut message = user(SESSION, "go");
    message["clientMessageId"] = json!(client_message_id);
    let index = h.runner.count();
    let ends = client.of("turn.end").len();
    client.send(message);
    until_turns(h, index + 1).await;
    let turn = h.runner.turn(index);
    turn.start();
    turn.end();
    client
        .until("turn.end", |frames| {
            frames
                .iter()
                .filter(|frame| frame.tag() == "turn.end")
                .count()
                > ends
        })
        .await;
    until_idle(h, SESSION).await;
}

#[tokio::test]
async fn a_conversation_cleared_with_no_tab_open_is_cleared_for_the_tab_that_returns() {
    let h = harness(&HarnessOptions::default());
    let tab = h.plain();
    tab.until_seen("connected").await;
    one_turn(&h, &tab, "c1").await;
    let cursor = last_seq(&tab);
    let seen = epoch(&tab);
    tab.client.close();

    h.hub.session_cleared(SESSION);

    let back = on(&h, SESSION, true);
    back.until_seen("connected").await;
    back.send(json!({
        "type": "session.resume",
        "sessionKey": SESSION,
        "lastSeq": cursor,
        "epoch": seen,
    }));
    back.until_seen("session.reset").await;
    assert!(replay(&back).0);
}

#[tokio::test]
async fn a_resend_after_an_eviction_is_acked_rather_than_run_again() {
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            max_sessions: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let tab = h.plain();
    tab.until_seen("connected").await;
    one_turn(&h, &tab, "c1").await;
    let ServerMessage::MessageAck(first) = &tab.of("message.ack")[0] else {
        panic!("no message.ack");
    };
    let acked = first.event.message_id.clone();
    tab.client.close();

    // Opening another conversation evicts the idle one.
    let elsewhere = on(&h, "web:2", false);
    elsewhere.until_seen("connected").await;
    assert_eq!(h.hub.session_count(), 1);

    let back = h.plain();
    back.until_seen("connected").await;
    let mut resent = user(SESSION, "go");
    resent["clientMessageId"] = json!("c1");
    back.send(resent);
    back.until_seen("message.ack").await;
    let ServerMessage::MessageAck(again) = &back.of("message.ack")[0] else {
        panic!("no message.ack");
    };
    assert_eq!(again.event.message_id, acked);
    assert_eq!(h.runner.count(), 1);
}

#[tokio::test]
async fn a_state_made_again_after_an_eviction_counts_in_a_new_epoch() {
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            max_sessions: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let tab = h.plain();
    tab.until_seen("connected").await;
    one_turn(&h, &tab, "c1").await;
    let cursor = last_seq(&tab);
    let seen = epoch(&tab);
    tab.client.close();

    let elsewhere = on(&h, "web:2", false);
    elsewhere.until_seen("connected").await;

    // The new state reaches past the old cursor before the tab comes back, so
    // the numbers alone would say nothing was missed.
    let busy = h.plain();
    busy.until_seen("connected").await;
    for index in 0..3 {
        one_turn(&h, &busy, &format!("d{index}")).await;
    }
    assert!(last_seq(&busy) > cursor);

    let back = on(&h, SESSION, true);
    back.until_seen("connected").await;
    back.send(json!({
        "type": "session.resume",
        "sessionKey": SESSION,
        "lastSeq": cursor,
        "epoch": seen,
    }));
    back.until_seen("session.replay").await;
    let (complete, now) = replay(&back);
    assert!(!complete);
    assert_ne!(now, seen);
}
