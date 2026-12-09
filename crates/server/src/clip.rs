//! Long strings shortened for a client with little memory.
//!
//! A `write` call carries its whole file in its arguments, and a tool result,
//! a posted result or a notification can be as long. A small client asks for
//! each string longer than a limit to keep its head and tail, and is told which
//! strings were cut and how long they were, so it can fetch one whole when the
//! user opens it.
//!
//! Three rules:
//!
//!  - **The shape stays.** An object keeps every key and an array every item.
//!    Only string leaves change, so a client parses a clipped frame with the
//!    schema it already has.
//!  - **The marker is the history's.** `… [K characters truncated] …`, as
//!    [`darkwire_core::history::truncate_head_tail`] writes it, so a reader
//!    sees one style of cut whichever side made it.
//!  - **Counted as JavaScript counts.** Lengths are UTF-16 units, and a cut
//!    never splits a character.
//!
//! `command` on an approval is never touched: the user judges a call by its
//! argv, and a rule is built from it.

use std::borrow::Cow;

use darkwire_protocol::messages::{ChatMessage, Clip, StoredMessage};
use darkwire_protocol::ws::{
    NestedAgentEvent, NotificationBody, Posted, Sequenced, ServerMessage, SessionTruncated, Steer,
    SubagentEventBody, ToolApprovalRequest, ToolCallStarted, ToolResult, TurnStart,
};
use darkwire_security::unwrap_tool_output;
use serde_json::Value;

/// The shortest limit a view may set. Below it the marker outweighs the text
/// it replaces.
pub const MIN_CLIP_CHARS: u64 = 256;

/// The JSON-encoded string inside a stored tool call. A path that reaches it
/// carries on into its parsed value.
const ARGUMENTS_JSON: &str = "argumentsJson";

/// `text` with its middle cut to `limit` UTF-16 units, and its length before.
///
/// `None` when it already fits.
pub fn clip_text(text: &str, limit: usize) -> Option<(String, u64)> {
    // UTF-16 never needs more units than UTF-8 needs bytes.
    if text.len() <= limit {
        return None;
    }
    let total = text.encode_utf16().count();
    if total <= limit {
        return None;
    }
    let head_units = limit.div_ceil(2);
    let tail_units = limit - head_units;

    let mut head_end = 0;
    let mut head_kept = 0;
    for (at, ch) in text.char_indices() {
        if head_kept + ch.len_utf16() > head_units {
            break;
        }
        head_kept += ch.len_utf16();
        head_end = at + ch.len_utf8();
    }
    let mut tail_start = text.len();
    let mut tail_kept = 0;
    for (at, ch) in text.char_indices().rev() {
        if tail_kept + ch.len_utf16() > tail_units || at < head_end {
            break;
        }
        tail_kept += ch.len_utf16();
        tail_start = at;
    }

    let omitted = total - head_kept - tail_kept;
    let clipped = format!(
        "{}\n\n… [{omitted} characters truncated] …\n\n{}",
        &text[..head_end],
        &text[tail_start..]
    );
    Some((clipped, u64::try_from(total).unwrap_or(u64::MAX)))
}

/// Part of a string, by UTF-16 units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slice {
    /// The part.
    pub text: String,
    /// The whole string's length.
    pub total: u64,
    /// Where the part starts.
    pub offset: u64,
    /// Where the next part starts. `None` when this one reached the end.
    pub next: Option<u64>,
}

/// Up to `limit` units of `text` from `offset` on, all of the rest when
/// `limit` is `None`.
///
/// A part never splits a character. An `offset` inside one starts at the
/// character, and a part always holds at least one character, so a client
/// walking `next` reaches the end however small its limit.
pub fn slice_text(text: &str, offset: u64, limit: Option<u64>) -> Slice {
    let mut skipped = 0u64;
    let mut start = None;
    let mut end = text.len();
    let mut taken = 0u64;
    for (at, ch) in text.char_indices() {
        let width = if ch.len_utf16() == 2 { 2 } else { 1 };
        if start.is_none() {
            if skipped + width <= offset {
                skipped += width;
                continue;
            }
            start = Some(at);
        }
        if limit.is_some_and(|limit| taken > 0 && taken + width > limit) {
            end = at;
            break;
        }
        taken += width;
    }
    let total = u64::try_from(text.encode_utf16().count()).unwrap_or(u64::MAX);
    let stop = skipped + taken;
    Slice {
        text: text[start.unwrap_or(end)..end].to_owned(),
        total,
        offset: skipped,
        next: (stop < total).then_some(stop),
    }
}

/// A frame with its long strings clipped, or `None` when nothing was long.
pub fn clip_message(message: &ServerMessage, limit: usize) -> Option<ServerMessage> {
    match message {
        ServerMessage::ToolCall(e) => clip_tool_call(&e.event, limit)
            .map(|event| ServerMessage::ToolCall(sequenced(e.seq, event))),
        ServerMessage::ToolApprovalRequest(e) => clip_approval(&e.event, limit)
            .map(|event| ServerMessage::ToolApprovalRequest(sequenced(e.seq, event))),
        ServerMessage::ToolResult(e) => clip_result(&e.event, limit)
            .map(|event| ServerMessage::ToolResult(sequenced(e.seq, event))),
        ServerMessage::TurnStart(e) => clip_turn_start(&e.event, limit)
            .map(|event| ServerMessage::TurnStart(sequenced(e.seq, event))),
        ServerMessage::Steer(e) => {
            clip_steer(&e.event, limit).map(|event| ServerMessage::Steer(sequenced(e.seq, event)))
        }
        ServerMessage::Notification(e) => clip_notification(&e.event, limit)
            .map(|event| ServerMessage::Notification(sequenced(e.seq, event))),
        ServerMessage::SessionTruncated(e) => clip_truncated(&e.event, limit)
            .map(|event| ServerMessage::SessionTruncated(sequenced(e.seq, event))),
        ServerMessage::Subagent(e) => clip_nested(&e.event.event, limit).map(|nested| {
            let outer = &e.event;
            ServerMessage::Subagent(sequenced(
                e.seq,
                SubagentEventBody {
                    tag: outer.tag,
                    turn_id: outer.turn_id.clone(),
                    parent_session_key: outer.parent_session_key.clone(),
                    parent_call_id: outer.parent_call_id.clone(),
                    agent_id: outer.agent_id.clone(),
                    label: outer.label.clone(),
                    session_key: outer.session_key.clone(),
                    depth: outer.depth,
                    event: nested,
                },
            ))
        }),
        ServerMessage::Connected(_)
        | ServerMessage::Pong(_)
        | ServerMessage::Error(_)
        | ServerMessage::MessageAck(_)
        | ServerMessage::MessageQueued(_)
        | ServerMessage::AssistantDelta(_)
        | ServerMessage::ReasoningDelta(_)
        | ServerMessage::ToolProgress(_)
        | ServerMessage::Notice(_)
        | ServerMessage::TurnEnd(_)
        | ServerMessage::StepEnd(_)
        | ServerMessage::ContextUsage(_)
        | ServerMessage::SessionStatus(_)
        | ServerMessage::SessionReset(_)
        | ServerMessage::SessionReplay(_)
        | ServerMessage::SessionCompacted(_)
        | ServerMessage::ApprovalsPending(_)
        | ServerMessage::ToolsChanged(_)
        | ServerMessage::SocketSynced(_) => None,
    }
}

/// A stored message with its long strings clipped, or `None` when nothing was
/// long. A tool call's `argumentsJson` is clipped inside its parsed value and
/// written back, so it stays JSON.
pub fn clip_stored(stored: &StoredMessage, limit: usize) -> Option<StoredMessage> {
    let mut value = serde_json::to_value(&stored.message).ok()?;
    if !has_long(&value, limit) {
        return None;
    }
    // A tool row is stored in the envelope the model read it in. Cut as it
    // stands, the envelope would count in `chars`, and the length would not
    // match the result a client fetches whole.
    if let ChatMessage::Tool(tool) = &stored.message
        && let Cow::Owned(unwrapped) = unwrap_tool_output(&tool.content)
    {
        value["content"] = Value::String(unwrapped);
    }
    let mut clips = Vec::new();
    let mut path = String::from("/message");
    clip_in_place(&mut value, limit, &mut path, &mut clips);
    if clips.is_empty() {
        return None;
    }
    let message: ChatMessage = match serde_json::from_value(value) {
        Ok(message) => message,
        Err(error) => {
            tracing::warn!(%error, "a clipped stored message no longer parsed");
            return None;
        }
    };
    Some(StoredMessage {
        id: stored.id.clone(),
        session_key: stored.session_key.clone(),
        seq: stored.seq,
        created_at_ms: stored.created_at_ms,
        turn_id: stored.turn_id.clone(),
        message,
        clipped: clips,
    })
}

/// What is at `pointer` in a stored row, as a clipped row names its paths: a
/// tool row's content out of its envelope, and a path through a tool call's
/// `argumentsJson` carried on into the JSON that string holds.
pub fn stored_at(stored: &StoredMessage, pointer: &str) -> Option<Value> {
    let mut value = serde_json::to_value(stored).ok()?;
    if let ChatMessage::Tool(tool) = &stored.message
        && let Cow::Owned(unwrapped) = unwrap_tool_output(&tool.content)
    {
        value["message"]["content"] = Value::String(unwrapped);
    }
    if pointer.is_empty() {
        return Some(value);
    }
    let mut tokens = pointer.strip_prefix('/')?.split('/').peekable();
    while let Some(token) = tokens.next() {
        let token = token.replace("~1", "/").replace("~0", "~");
        value = match value {
            Value::Object(mut fields) => fields.remove(&token)?,
            Value::Array(mut items) => {
                let index: usize = token.parse().ok()?;
                (index < items.len()).then(|| items.swap_remove(index))?
            }
            _ => return None,
        };
        if token == ARGUMENTS_JSON
            && tokens.peek().is_some()
            && let Value::String(json) = &value
        {
            value = serde_json::from_str(json).ok()?;
        }
    }
    Some(value)
}

fn sequenced<T>(seq: u64, event: T) -> Sequenced<T>
where
    T: schemars::JsonSchema + garde::Validate<Context = ()>,
{
    Sequenced { seq, event }
}

fn clip_tool_call(call: &ToolCallStarted, limit: usize) -> Option<ToolCallStarted> {
    let (args, clipped) = clip_value(&call.args, "/args", limit)?;
    Some(ToolCallStarted {
        tag: call.tag,
        turn_id: call.turn_id.clone(),
        call_id: call.call_id.clone(),
        name: call.name.clone(),
        args,
        risk: call.risk,
        clipped,
    })
}

fn clip_approval(request: &ToolApprovalRequest, limit: usize) -> Option<ToolApprovalRequest> {
    let (args, clipped) = clip_value(&request.args, "/args", limit)?;
    Some(ToolApprovalRequest {
        tag: request.tag,
        turn_id: request.turn_id.clone(),
        call_id: request.call_id.clone(),
        name: request.name.clone(),
        args,
        risk: request.risk,
        expires_at_ms: request.expires_at_ms,
        command: request.command.clone(),
        clipped,
    })
}

fn clip_result(result: &ToolResult, limit: usize) -> Option<ToolResult> {
    let (content, chars) = clip_text(&result.content, limit)?;
    Some(ToolResult {
        tag: result.tag,
        turn_id: result.turn_id.clone(),
        call_id: result.call_id.clone(),
        ok: result.ok,
        content,
        truncated: result.truncated,
        duration_ms: result.duration_ms,
        clipped: vec![clip("/content", chars)],
    })
}

fn clip_turn_start(start: &TurnStart, limit: usize) -> Option<TurnStart> {
    let posted = start.posted.as_ref()?;
    let (text, chars) = clip_text(&posted.text, limit)?;
    Some(TurnStart {
        tag: start.tag,
        session_key: start.session_key.clone(),
        turn_id: start.turn_id.clone(),
        first_seq: start.first_seq,
        agent_id: start.agent_id.clone(),
        model: start.model.clone(),
        provider: start.provider.clone(),
        posted: Some(Posted {
            text,
            from: posted.from.clone(),
        }),
        clipped: vec![clip("/posted/text", chars)],
    })
}

fn clip_steer(steer: &Steer, limit: usize) -> Option<Steer> {
    let (content, chars) = clip_text(&steer.content, limit)?;
    Some(Steer {
        tag: steer.tag,
        session_key: steer.session_key.clone(),
        turn_id: steer.turn_id.clone(),
        content,
        client_message_id: steer.client_message_id.clone(),
        from: steer.from.clone(),
        clipped: vec![clip("/content", chars)],
    })
}

fn clip_notification(body: &NotificationBody, limit: usize) -> Option<NotificationBody> {
    let (text, chars) = clip_text(&body.body, limit)?;
    Some(NotificationBody {
        tag: body.tag,
        id: body.id.clone(),
        title: body.title.clone(),
        body: text,
        level: body.level,
        created_at_ms: body.created_at_ms,
        session_key: body.session_key.clone(),
        job_id: body.job_id.clone(),
        clipped: vec![clip("/body", chars)],
    })
}

fn clip_truncated(event: &SessionTruncated, limit: usize) -> Option<SessionTruncated> {
    let clipped: Vec<Option<StoredMessage>> = event
        .messages
        .iter()
        .map(|stored| clip_stored(stored, limit))
        .collect();
    if clipped.iter().all(Option::is_none) {
        return None;
    }
    Some(SessionTruncated {
        tag: event.tag,
        session_key: event.session_key.clone(),
        up_to_seq: event.up_to_seq,
        messages: clipped
            .into_iter()
            .zip(&event.messages)
            .map(|(clipped, original)| clipped.unwrap_or_else(|| original.clone()))
            .collect(),
    })
}

fn clip_nested(event: &NestedAgentEvent, limit: usize) -> Option<NestedAgentEvent> {
    match event {
        NestedAgentEvent::ToolCall(call) => {
            clip_tool_call(call, limit).map(NestedAgentEvent::ToolCall)
        }
        NestedAgentEvent::ToolApprovalRequest(request) => {
            clip_approval(request, limit).map(NestedAgentEvent::ToolApprovalRequest)
        }
        NestedAgentEvent::ToolResult(result) => {
            clip_result(result, limit).map(NestedAgentEvent::ToolResult)
        }
        NestedAgentEvent::TurnStart(start) => {
            clip_turn_start(start, limit).map(NestedAgentEvent::TurnStart)
        }
        NestedAgentEvent::AssistantDelta(_)
        | NestedAgentEvent::ReasoningDelta(_)
        | NestedAgentEvent::ToolProgress(_)
        | NestedAgentEvent::Notice(_)
        | NestedAgentEvent::TurnEnd(_)
        | NestedAgentEvent::Error(_) => None,
    }
}

fn clip(path: &str, chars: u64) -> Clip {
    Clip {
        path: path.to_owned(),
        chars,
    }
}

/// A copy of `value` with its long strings clipped, built without copying
/// those strings whole, and each cut with a path under `base`. `None` when
/// nothing was long.
pub fn clip_value(value: &Value, base: &str, limit: usize) -> Option<(Value, Vec<Clip>)> {
    if !has_long(value, limit) {
        return None;
    }
    let mut clips = Vec::new();
    let mut path = base.to_owned();
    let copy = clipped_copy(value, limit, &mut path, &mut clips);
    (!clips.is_empty()).then_some((copy, clips))
}

/// Whether any string in `value` might be over `limit`. Bytes, so a false
/// positive costs a copy and never a missed clip.
fn has_long(value: &Value, limit: usize) -> bool {
    match value {
        Value::String(text) => text.len() > limit,
        Value::Array(items) => items.iter().any(|item| has_long(item, limit)),
        Value::Object(fields) => fields.values().any(|field| has_long(field, limit)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn clipped_copy(value: &Value, limit: usize, path: &mut String, clips: &mut Vec<Clip>) -> Value {
    match value {
        Value::String(text) => match clip_text(text, limit) {
            Some((clipped, chars)) => {
                clips.push(clip(path, chars));
                Value::String(clipped)
            }
            None => value.clone(),
        },
        Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let len = path.len();
                    push_index(path, index);
                    let copy = clipped_copy(item, limit, path, clips);
                    path.truncate(len);
                    copy
                })
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, field)| {
                    let len = path.len();
                    push_key(path, key);
                    let copy = clipped_copy(field, limit, path, clips);
                    path.truncate(len);
                    (key.clone(), copy)
                })
                .collect(),
        ),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
    }
}

/// [`clipped_copy`] for a value that is already a copy, with the stored tool
/// call's `argumentsJson` clipped inside its parsed value.
fn clip_in_place(value: &mut Value, limit: usize, path: &mut String, clips: &mut Vec<Clip>) {
    match value {
        Value::String(text) => {
            if let Some((clipped, chars)) = clip_text(text, limit) {
                clips.push(clip(path, chars));
                *text = clipped;
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                let len = path.len();
                push_index(path, index);
                clip_in_place(item, limit, path, clips);
                path.truncate(len);
            }
        }
        Value::Object(fields) => {
            for (key, field) in fields.iter_mut() {
                let len = path.len();
                push_key(path, key);
                if key == ARGUMENTS_JSON
                    && let Value::String(json) = field
                    && let Ok(mut parsed) = serde_json::from_str::<Value>(json)
                    && (parsed.is_object() || parsed.is_array())
                {
                    let before = clips.len();
                    clip_in_place(&mut parsed, limit, path, clips);
                    if clips.len() > before
                        && let Ok(encoded) = serde_json::to_string(&parsed)
                    {
                        *json = encoded;
                    }
                } else {
                    clip_in_place(field, limit, path, clips);
                }
                path.truncate(len);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn push_index(path: &mut String, index: usize) {
    path.push('/');
    path.push_str(&index.to_string());
}

/// One JSON Pointer segment, escaped as RFC 6901 asks.
fn push_key(path: &mut String, key: &str) {
    path.push('/');
    for ch in key.chars() {
        match ch {
            '~' => path.push_str("~0"),
            '/' => path.push_str("~1"),
            other => path.push(other),
        }
    }
}
