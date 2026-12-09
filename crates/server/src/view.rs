//! Which frames a socket with a view is sent.
//!
//! A browser gets every frame of its session. A client on a small device, or
//! one that is not on screen, asks for less with a
//! [`SocketView`](darkwire_protocol::ws::SocketView). The view drops whole
//! classes of frame and never renumbers what is left, so a cursor stays a
//! session `seq`.
//!
//! What a class is matters more than which frames are in it: `State` is
//! everything a client needs to know what the session is doing and to answer
//! it, so it always passes. A nested approval, notice or error is `State` for
//! that reason: dropping one would leave a delegation waiting out its approval
//! timeout with nobody shown the prompt.

use darkwire_protocol::ws::{
    MAX_CLIP_CHARS, MAX_COALESCE_MS, NestedAgentEvent, ServerMessage, SocketView, SubagentView,
};

/// How many classes there are, for arrays indexed by [`FrameClass::index`].
pub const CLASSES: usize = 5;

/// What a frame is for, as far as a view is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameClass {
    /// Changes what the session is or asks for an answer.
    State,
    /// The running turn's own text, tool calls and results.
    Stream,
    /// The model's reasoning.
    Reasoning,
    /// A subagent's text and progress.
    NestedDelta,
    /// A subagent's reasoning.
    NestedReasoning,
}

impl FrameClass {
    /// A stable position, for per-class bookkeeping.
    pub fn index(self) -> usize {
        match self {
            FrameClass::State => 0,
            FrameClass::Stream => 1,
            FrameClass::Reasoning => 2,
            FrameClass::NestedDelta => 3,
            FrameClass::NestedReasoning => 4,
        }
    }
}

/// The class of a frame. No wildcard arm, so a new frame is a decision.
pub fn classify(message: &ServerMessage) -> FrameClass {
    match message {
        ServerMessage::Connected(_)
        | ServerMessage::Pong(_)
        | ServerMessage::Error(_)
        | ServerMessage::MessageAck(_)
        | ServerMessage::MessageQueued(_)
        | ServerMessage::TurnStart(_)
        | ServerMessage::ToolApprovalRequest(_)
        | ServerMessage::Notice(_)
        | ServerMessage::TurnEnd(_)
        | ServerMessage::StepEnd(_)
        | ServerMessage::ContextUsage(_)
        | ServerMessage::SessionStatus(_)
        | ServerMessage::SessionReset(_)
        | ServerMessage::SessionReplay(_)
        | ServerMessage::SessionTruncated(_)
        | ServerMessage::SessionCompacted(_)
        | ServerMessage::Notification(_)
        | ServerMessage::ApprovalsPending(_)
        | ServerMessage::ToolsChanged(_)
        | ServerMessage::Steer(_)
        | ServerMessage::SocketSynced(_) => FrameClass::State,
        ServerMessage::AssistantDelta(_)
        | ServerMessage::ToolCall(_)
        | ServerMessage::ToolProgress(_)
        | ServerMessage::ToolResult(_) => FrameClass::Stream,
        ServerMessage::ReasoningDelta(_) => FrameClass::Reasoning,
        ServerMessage::Subagent(outer) => classify_nested(&outer.event.event),
    }
}

fn classify_nested(event: &NestedAgentEvent) -> FrameClass {
    match event {
        NestedAgentEvent::ToolApprovalRequest(_)
        | NestedAgentEvent::Notice(_)
        | NestedAgentEvent::Error(_) => FrameClass::State,
        NestedAgentEvent::TurnStart(_)
        | NestedAgentEvent::ToolCall(_)
        | NestedAgentEvent::ToolResult(_)
        | NestedAgentEvent::TurnEnd(_) => FrameClass::Stream,
        NestedAgentEvent::AssistantDelta(_) | NestedAgentEvent::ToolProgress(_) => {
            FrameClass::NestedDelta
        }
        NestedAgentEvent::ReasoningDelta(_) => FrameClass::NestedReasoning,
    }
}

/// Whether `view` lets a frame of `class` through.
pub fn admits(view: &SocketView, class: FrameClass) -> bool {
    let full = view.subagents == SubagentView::Full;
    match class {
        FrameClass::State => true,
        _ if view.background => false,
        FrameClass::Stream => true,
        FrameClass::Reasoning => view.reasoning,
        FrameClass::NestedDelta => full,
        FrameClass::NestedReasoning => full && view.reasoning,
    }
}

/// Every class `view` lets through, indexed by [`FrameClass::index`].
pub fn admitted(view: &SocketView) -> [bool; CLASSES] {
    [
        FrameClass::State,
        FrameClass::Stream,
        FrameClass::Reasoning,
        FrameClass::NestedDelta,
        FrameClass::NestedReasoning,
    ]
    .map(|class| admits(view, class))
}

/// `view` as the server applies it: a clip limit below
/// [`MIN_CLIP_CHARS`](crate::clip::MIN_CLIP_CHARS) is raised to it, since a
/// shorter one would leave the marker longer than the text it replaced.
pub fn accepted(view: SocketView) -> SocketView {
    SocketView {
        clip_chars: match view.clip_chars {
            0 => 0,
            chars => chars.clamp(crate::clip::MIN_CLIP_CHARS, MAX_CLIP_CHARS),
        },
        coalesce_ms: view.coalesce_ms.min(MAX_COALESCE_MS),
        ..view
    }
}
