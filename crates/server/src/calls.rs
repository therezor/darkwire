//! One tool call, found whole wherever it still is.
//!
//! A small client is sent a call clipped, and fetches it whole when the user
//! opens it or has to approve it. Mid-turn the call is not stored yet, so the
//! search runs over the frames the hub keeps as well as over storage. Both
//! searches here are pure, so the hub and the route share them.

use darkwire_protocol::messages::ChatMessage;
use darkwire_protocol::rest::CallPart;
use darkwire_protocol::ws::{
    NestedAgentEvent, ServerMessage, ToolApprovalRequest, ToolCallStarted, ToolResult,
};
use darkwire_security::unwrap_tool_output;
use serde_json::Value;

/// Which call, as a client names it.
#[derive(Debug, Clone, Copy)]
pub struct CallKey<'a> {
    /// The call. Unique within one step, not within a turn.
    pub call_id: &'a str,
    /// The turn the call ran in: for a subagent's call, the subagent's turn.
    pub turn_id: &'a str,
    /// The subagent session the call ran in. `None` for the conversation's own.
    pub scope: Option<&'a str>,
    /// Which of the calls under this id in the turn, counted from 0. `None`
    /// is the last.
    pub step: Option<usize>,
}

enum Event<'f> {
    Start(&'f str),
    Call(&'f ToolCallStarted),
    Approval(&'f ToolApprovalRequest),
    Result(&'f ToolResult),
}

/// The event in `frame` that runs in `scope`, if it is one a search reads.
fn event_of<'f>(frame: &'f ServerMessage, scope: Option<&str>) -> Option<Event<'f>> {
    match (frame, scope) {
        (ServerMessage::TurnStart(start), None) => Some(Event::Start(&start.event.turn_id)),
        (ServerMessage::ToolCall(call), None) => Some(Event::Call(&call.event)),
        (ServerMessage::ToolApprovalRequest(request), None) => {
            Some(Event::Approval(&request.event))
        }
        (ServerMessage::ToolResult(result), None) => Some(Event::Result(&result.event)),
        (ServerMessage::Subagent(outer), Some(scope)) if outer.event.session_key == scope => {
            match &outer.event.event {
                NestedAgentEvent::TurnStart(start) => Some(Event::Start(&start.turn_id)),
                NestedAgentEvent::ToolCall(call) => Some(Event::Call(call)),
                NestedAgentEvent::ToolApprovalRequest(request) => Some(Event::Approval(request)),
                NestedAgentEvent::ToolResult(result) => Some(Event::Result(result)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `key`'s `part` among `frames`, which run in the order they were sent.
///
/// A `step` is answered only when the frames hold the turn's start: frames
/// that begin partway through a turn cannot say which call is which. Every
/// call announces itself with `tool.call` before any prompt, so an approval is
/// read only when its `tool.call` has gone.
pub fn find_in_frames<'f>(
    frames: impl IntoIterator<Item = &'f ServerMessage>,
    key: &CallKey<'_>,
    part: CallPart,
) -> Option<Value> {
    let mut started = false;
    let mut seen = 0;
    // Held as references and copied once: this runs under the hub lock.
    let mut found: Option<Hit<'f>> = None;
    let mut asked: Option<&Value> = None;
    let wanted = |call_id: &str, turn_id: &str| call_id == key.call_id && turn_id == key.turn_id;
    for frame in frames {
        let hit = match event_of(frame, key.scope) {
            Some(Event::Start(turn_id)) => {
                started |= turn_id == key.turn_id;
                continue;
            }
            Some(Event::Approval(request)) if wanted(&request.call_id, &request.turn_id) => {
                asked = Some(&request.args);
                continue;
            }
            Some(Event::Call(call))
                if part == CallPart::Args && wanted(&call.call_id, &call.turn_id) =>
            {
                Hit::Args(&call.args)
            }
            Some(Event::Result(result))
                if part == CallPart::Result && wanted(&result.call_id, &result.turn_id) =>
            {
                Hit::Content(&result.content)
            }
            _ => continue,
        };
        if key.step.is_none_or(|step| step == seen) {
            found = Some(hit);
        }
        seen += 1;
    }
    let found = match found {
        Some(Hit::Args(args)) => Some(args.clone()),
        Some(Hit::Content(content)) => Some(Value::String(content.to_owned())),
        None => None,
    };
    match key.step {
        Some(_) if !started => None,
        Some(_) => found,
        None => found.or_else(|| asked.filter(|_| part == CallPart::Args).cloned()),
    }
}

enum Hit<'f> {
    Args(&'f Value),
    Content(&'f str),
}

/// `key`'s `part` among the rows its turn stored, oldest first.
pub fn find_in_rows<'r>(
    rows: impl IntoIterator<Item = &'r ChatMessage>,
    key: &CallKey<'_>,
    part: CallPart,
) -> Option<Value> {
    let mut seen = 0;
    let mut found = None;
    for row in rows {
        let value = match (row, part) {
            (ChatMessage::Assistant(message), CallPart::Args) => {
                for call in message
                    .tool_calls
                    .iter()
                    .filter(|call| call.id == key.call_id)
                {
                    if key.step.is_none_or(|step| step == seen) {
                        found = Some(parse_args(&call.arguments_json));
                    }
                    seen += 1;
                }
                continue;
            }
            (ChatMessage::Tool(message), CallPart::Result)
                if message.tool_call_id == key.call_id =>
            {
                Value::String(unwrap_tool_output(&message.content).into_owned())
            }
            _ => continue,
        };
        if key.step.is_none_or(|step| step == seen) {
            found = Some(value);
        }
        seen += 1;
    }
    found
}

/// The arguments as `tool.call` carried them: parsed when they are JSON, the
/// raw string otherwise.
fn parse_args(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|_| Value::String(json.to_owned()))
}
