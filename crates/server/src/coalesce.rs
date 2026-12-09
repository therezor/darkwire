//! Adjacent deltas merged for a socket that asked for fewer, larger frames.
//!
//! A provider streams an answer a token at a time, and the hub forwards each
//! token as a frame. A small device wakes, parses and redraws for every one.
//! A socket that sets `coalesceMs` is sent one frame per window instead, by
//! the same merge the turn log applies, so the text is identical.
//!
//! The one way this could lose text is merging across a frame that was sent
//! in between: the client's cursor would then pass text it never received.
//! So anything that is not a delta flushes the held one first, and a frame the
//! socket's view dropped never reaches here at all.

use std::time::Duration;

use darkwire_protocol::ws::ServerMessage;
use tokio::time::Instant;

use crate::turn_log::{MergeKey, append_delta, turn_id_of};

/// The most text one held delta may reach before it goes, window or not.
pub const MAX_HELD_BYTES: usize = 64 * 1024;

/// Whether `message` is a delta a coalescing socket may hold.
pub fn mergeable(message: &ServerMessage) -> bool {
    MergeKey::of(message).is_some()
}

/// The delta being held, and when it has to go.
#[derive(Debug)]
struct Held {
    message: ServerMessage,
    key: MergeKey,
    deadline: Instant,
    bytes: usize,
}

/// One socket's coalescing, as a machine with no clock of its own.
#[derive(Debug, Default)]
pub struct Coalescer {
    window: Option<Duration>,
    held: Option<Held>,
}

impl Coalescer {
    /// A coalescer that holds each run of deltas for `window`. `None` holds
    /// nothing.
    pub fn new(window: Option<Duration>) -> Coalescer {
        Coalescer { window, held: None }
    }

    /// Changes the window for the next run. A held run still goes at its own
    /// deadline, or before the next frame, whichever is first.
    pub fn set_window(&mut self, window: Option<Duration>) {
        self.window = window;
    }

    /// When the held delta has to go, if one is held.
    pub fn deadline(&self) -> Option<Instant> {
        self.held.as_ref().map(|held| held.deadline)
    }

    /// Takes a frame that may be a delta at `now`, and puts on `out`, in
    /// order, whatever has to go: the held delta when this one cannot join it,
    /// and this one when it cannot be held.
    pub fn delta(&mut self, message: ServerMessage, now: Instant, out: &mut Vec<ServerMessage>) {
        let (Some(window), Some(key)) = (self.window, MergeKey::of(&message)) else {
            out.extend(self.flush());
            out.push(message);
            return;
        };
        if let Some(held) = self.held.as_mut()
            && held.key.matches(&message)
            && turn_id_of(&held.message) == turn_id_of(&message)
            && held.bytes < MAX_HELD_BYTES
            && append_delta(&mut held.message, &message)
        {
            held.bytes = held.bytes.saturating_add(text_len(&message));
            return;
        }
        out.extend(self.flush());
        let bytes = text_len(&message);
        self.held = Some(Held {
            message,
            key,
            deadline: now + window,
            bytes,
        });
    }

    /// The held delta, if its window has closed by `now`.
    pub fn due(&mut self, now: Instant) -> Option<ServerMessage> {
        let due = self.held.as_ref().is_some_and(|held| held.deadline <= now);
        if due { self.flush() } else { None }
    }

    /// The held delta, whatever its window says. Called before any other frame
    /// goes.
    pub fn flush(&mut self) -> Option<ServerMessage> {
        self.held.take().map(|held| held.message)
    }
}

fn text_len(message: &ServerMessage) -> usize {
    match message {
        ServerMessage::AssistantDelta(delta) => delta.event.text.len(),
        ServerMessage::ReasoningDelta(delta) => delta.event.text.len(),
        ServerMessage::Subagent(outer) => match &outer.event.event {
            darkwire_protocol::ws::NestedAgentEvent::AssistantDelta(delta) => delta.text.len(),
            darkwire_protocol::ws::NestedAgentEvent::ReasoningDelta(delta) => delta.text.len(),
            _ => 0,
        },
        _ => 0,
    }
}
