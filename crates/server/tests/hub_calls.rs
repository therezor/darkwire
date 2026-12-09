//! A call found whole in the hub, before it is stored.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::sync::Arc;
use std::time::Duration;

use darkwire_protocol::rest::{CallPart, CallSource};
use darkwire_protocol::tools::ToolRisk;
use darkwire_protocol::ws::{
    NestedAgentEvent, SubagentEventBody, SubagentEventTag, ToolCallStarted, ToolCallTag,
};
use darkwire_server::calls::CallKey;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::hub::{Harness, HarnessOptions, SESSION, harness, started, user};

fn call(turn_id: &str, call_id: &str, args: Value) -> ToolCallStarted {
    ToolCallStarted {
        tag: ToolCallTag,
        turn_id: turn_id.to_owned(),
        call_id: call_id.to_owned(),
        name: "write".to_owned(),
        args,
        risk: ToolRisk::Write,
        clipped: Vec::new(),
    }
}

fn key<'a>(call_id: &'a str, turn_id: &'a str) -> CallKey<'a> {
    CallKey {
        call_id,
        turn_id,
        scope: None,
        step: None,
    }
}

#[tokio::test]
async fn a_call_is_found_in_the_running_turn_then_in_the_ring() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "go"));
    let turn = started(&h, &client).await;
    let id = turn.turn_id();
    let args = json!({ "content": "w".repeat(5_000) });
    turn.emit(call(&id, "c1", args.clone()));
    client.until_seen("tool.call").await;
    assert_eq!(
        h.hub.find_call(SESSION, &key("c1", &id), CallPart::Args),
        Some((args.clone(), CallSource::Turn))
    );

    turn.end();
    client.until_seen("turn.end").await;
    assert_eq!(
        h.hub.find_call(SESSION, &key("c1", &id), CallPart::Args),
        Some((args, CallSource::Ring))
    );
    assert_eq!(
        h.hub
            .find_call(SESSION, &key("c1", "other"), CallPart::Args),
        None
    );
    assert_eq!(
        h.hub.find_call("web:none", &key("c1", &id), CallPart::Args),
        None
    );
}

#[tokio::test]
async fn a_subagents_call_is_found_by_its_scope() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "go"));
    let turn = started(&h, &client).await;
    turn.emit(SubagentEventBody {
        tag: SubagentEventTag,
        turn_id: turn.turn_id(),
        parent_session_key: SESSION.to_owned(),
        parent_call_id: "delegate-1".to_owned(),
        agent_id: "helper".to_owned(),
        label: "Helper".to_owned(),
        session_key: "sub:1".to_owned(),
        depth: 1,
        event: NestedAgentEvent::ToolCall(call("child", "c1", json!("nested"))),
    });
    client.until_seen("subagent.event").await;
    let scoped = CallKey {
        scope: Some("sub:1"),
        ..key("c1", "child")
    };
    assert_eq!(
        h.hub.find_call(SESSION, &scoped, CallPart::Args),
        Some((json!("nested"), CallSource::Turn))
    );
    assert_eq!(
        h.hub
            .find_call(SESSION, &key("c1", "child"), CallPart::Args),
        None
    );
    turn.end();
}

async fn park(h: &Harness, session_key: &str, args: Value) {
    let request = darkwire_agent::ApprovalRequest {
        session_key: session_key.to_owned(),
        root_session_key: SESSION.to_owned(),
        agent_id: "default".to_owned(),
        turn_id: "turn-1".to_owned(),
        call_id: "call-1".to_owned(),
        name: "write".to_owned(),
        args,
        risk: ToolRisk::Write,
        memory_key: "write".to_owned(),
        command: None,
        expires_at_ms: 4_000_000_000_000,
        token: CancellationToken::new(),
    };
    let gate = Arc::clone(&h.approvals);
    tokio::spawn(async move {
        use darkwire_agent::ApprovalGate as _;
        let _ = gate.ask(&request).await;
    });
    for _ in 0..500 {
        if h.approvals.pending_count() == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the call never parked");
}

#[tokio::test]
async fn a_parked_call_is_read_from_the_gate_whole() {
    let h = harness(&HarnessOptions::default());
    let args = json!({ "content": "a".repeat(10_000) });
    park(&h, SESSION, args.clone()).await;
    assert_eq!(
        h.hub
            .find_call(SESSION, &key("call-1", "turn-1"), CallPart::Args),
        Some((args, CallSource::Approval))
    );
    // Not its result, not another turn's, and not by step: a gate holds one.
    assert_eq!(
        h.hub
            .find_call(SESSION, &key("call-1", "turn-1"), CallPart::Result),
        None
    );
    assert_eq!(
        h.hub
            .find_call(SESSION, &key("call-1", "turn-2"), CallPart::Args),
        None
    );
    let counted = CallKey {
        step: Some(0),
        ..key("call-1", "turn-1")
    };
    assert_eq!(h.hub.find_call(SESSION, &counted, CallPart::Args), None);
}

#[tokio::test]
async fn a_subagents_parked_call_is_read_under_its_scope() {
    let h = harness(&HarnessOptions::default());
    park(&h, "sub:1", json!("nested")).await;
    let scoped = CallKey {
        scope: Some("sub:1"),
        ..key("call-1", "turn-1")
    };
    assert_eq!(
        h.hub.find_call(SESSION, &scoped, CallPart::Args),
        Some((json!("nested"), CallSource::Approval))
    );
    assert_eq!(
        h.hub
            .find_call(SESSION, &key("call-1", "turn-1"), CallPart::Args),
        None
    );
}
