//! `SessionHub` — one session, many connections, one turn at a time.
//!
//! The agent loop runs a turn. It does not know that two browser tabs are open
//! on the same conversation, that the user sent a second message while the
//! first was still running, or that a tab reloaded halfway through a tool call.
//! Those are transport problems, and this is where they are solved — once, for
//! every transport, because a channel that bridges through the hub inherits the
//! same queueing, the same approval gate and the same event stream as the web
//! UI.
//!
//! The design in five decisions:
//!
//!  - **A session runs one turn at a time, and the rest queue.** The loop will
//!    happily run two turns on one session key, and the result is two provider
//!    requests interleaving their writes into one history — which produces a
//!    transcript no model can read and no user can explain. The queue is FIFO,
//!    bounded, and the depth is reported so the UI can say what it is doing.
//!  - **Fanout belongs here, not to the message bus.** That queue is
//!    competing-consumer by design and explicitly does not broadcast; handing
//!    one session's events to it would deliver each event to exactly one of
//!    three open tabs.
//!  - **Sequenced means broadcast.** Every event carrying a `seq` goes to every
//!    subscriber of that session and into the replay ring. There is one `seq`
//!    stream per session and it means the same thing on every connection —
//!    otherwise a client's `last_seq` addresses a different event on reconnect
//!    than it did on the connection that produced it. `connected`, `pong` and
//!    `error` carry no `seq` and are the only frames sent to one client.
//!  - **`AgentEvent` + `seq` *is* `ServerMessage`.** Forwarding a turn is a
//!    counter and a broadcast, not a mapping table: the hub reaches
//!    [`darkwire_agent::AgentEvent::sequenced`] and adds nothing of its own.
//!  - **Nothing an inbound frame contains can escape from here.** Every frame is
//!    parsed fallibly and every failure is an `error` event on the socket that
//!    sent it. A hub that fails on a malformed frame is a hub a client can kill.
//!
//! The turn's cancellation is the one the turn already carries: `turn.stop`
//! cancels the token, and the same token reaches the provider request, the
//! running tool and its child process. There is no second cancellation path.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use darkwire_agent::{
    AgentEvent, CompactRequest, SteerRoute, SteeringMessage, SteeringQueue, TurnInput, TurnResult,
};
use darkwire_core::messages::Content;
use darkwire_core::messages::{FileDetails, file_part, text_part};
use darkwire_core::session_store::{
    ReadMessages, SessionRecord, StoredMessageRecord, TruncateResult, to_stored_message,
};
use darkwire_core::{Clock, ErrorKind, Result, SessionStore, SystemClock, WireError, is_steer};
use darkwire_protocol::messages::{ChatMessage, ContentPart, Delivered, StopReason, StoredMessage};
use darkwire_protocol::tools::ExecRule;
use darkwire_protocol::uuid::new_uuid;
use darkwire_protocol::ws::{
    ApprovalsPending, ApprovalsPendingTag, Attachment, ClientMessage, CompactSessionMessage,
    ConfigureSocketMessage, ConnectedEvent, ConnectedTag, EditMessage, ErrorCode, ErrorEvent,
    ErrorTag, MessageAck, MessageAckTag, MessageQueued, MessageQueuedTag, Notice, NoticeKind,
    NoticeTag, NotificationBody, PongEvent, PongTag, ProtocolVersion, RegenerateMessage, Sequenced,
    ServerMessage, SessionCompacted, SessionCompactedTag, SessionReplay, SessionReplayTag,
    SessionReset, SessionResetTag, SessionStatus, SessionStatusTag, SessionTruncated,
    SessionTruncatedTag, SocketSynced, SocketSyncedTag, SocketView, SteerMessage, ToolsChanged,
    TurnEnd, TurnEndTag, UserMessageRequest,
};
use darkwire_providers::BoxFuture;
use darkwire_security::random::{OsRandom, RandomSource};
use indexmap::IndexMap;
use lru::LruCache;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::agent_binding::agent_for_turn;
use crate::approvals::HubApprovalGate;
use crate::auth_store::Revocation;
use crate::automation_port::{RootSession, root_session};
use crate::background::BackgroundJobs;
use crate::calls::{CallKey, find_in_frames};
use crate::clip::{MIN_CLIP_CHARS, clip_message};
use crate::coalesce::{Coalescer, mergeable};
use crate::errors::{code_str, resolve_error};
use crate::exec_rules::RuleWriter;
use crate::replay::{MAX_REPLAY_BYTES, ReplayBuffer};
use crate::turn_log::TurnLog;
use crate::view::{accepted, admits, admitted, classify};
use darkwire_core::db::blocking;
use darkwire_protocol::config::HubConfig;
use darkwire_protocol::rest::{CallPart, CallSource};
use serde_json::Value;

/// How full a conversation's window has to be, in percent, before the next
/// message summarises it into a new session first.
pub const AUTO_COMPACT_PERCENT: u64 = 90;

/// The error code a failed compaction is reported under.
fn compaction_code(error: &WireError) -> ErrorCode {
    match error.kind {
        ErrorKind::InvalidInput => ErrorCode::BadRequest,
        ErrorKind::NotFound => ErrorCode::NotFound,
        ErrorKind::Config => ErrorCode::NotConfigured,
        ErrorKind::Provider | ErrorKind::Network | ErrorKind::RateLimited | ErrorKind::Timeout => {
            ErrorCode::ProviderError
        }
        _ => ErrorCode::Internal,
    }
}

/// A key for the session that continues `session_key`, kept in its channel's
/// namespace and its chat, so the channel still owns it.
fn continued_key(session_key: &str, id: &str) -> String {
    let prefix: Vec<&str> = session_key.splitn(3, ':').take(2).collect();
    if prefix.len() < 2 {
        return id.to_owned();
    }
    format!("{}:{id}", prefix.join(":"))
}

/// How many messages one session may hold while a turn runs.
///
/// A bound rather than a courtesy: the queue fills from a socket and drains
/// from a loop that may be blocked in a slow tool. Past the cap the hub answers
/// `session_busy` — the one error code in the protocol that exists for exactly
/// this, and the one honest answer to "I cannot hold any more of these".
pub const DEFAULT_MAX_QUEUE_DEPTH: usize = 8;

/// How many frames from one socket may be queued or running before the socket
/// stops being read.
///
/// Times the largest frame, this is what one connection can make the process
/// hold. A tab sends a handful at a time, so it only ever waits on a peer that
/// floods.
pub const MAX_INBOUND_FRAMES: usize = 16;

/// How many sessions keep their replay ring in memory.
///
/// Idle sessions are evicted least-recently-used first past this, and a client
/// that reconnects to an evicted session lands on the same path as one that fell
/// out of the ring: `complete: false`, and a rebuild from storage. A session
/// with a client attached, a running turn or a queue is never evicted — the cap
/// yields to anything live rather than dropping work to satisfy a number, so a
/// hub whose every session is busy holds more than the cap until one goes idle.
pub const DEFAULT_MAX_SESSIONS: usize = 64;

/// How much may sit queued for one connection before it is hung up on.
///
/// A socket that has stopped draining is indistinguishable from one that is
/// merely slow, and the difference does not matter: either way the frames pile
/// up in this process. 1013 — "try again later" — is the honest close code,
/// because the session is fine and the connection is not.
pub const DEFAULT_MAX_BUFFERED_BYTES: usize = 4 * 1024 * 1024;

/// The WebSocket close code for a connection that fell too far behind.
pub const CLOSE_TRY_AGAIN_LATER: u16 = 1013;

pub use darkwire_protocol::ws::CLOSE_SIGNED_OUT;

/// Stored messages returned when a replay could not cover the gap.
///
/// Enough to rebuild a conversation a user is actually looking at, bounded
/// because this runs on a socket rather than on a paginated route.
/// `complete: false` still says "refetch from REST" — this is what saves the
/// round trip in the common case, not a replacement for the route.
const RESUME_MESSAGE_LIMIT: usize = 200;

/// What an install with no model says, in the one place that says it.
///
/// Two paths report it: a turn that reached the runner and found none, and a
/// regenerate that checks *before* truncating. Both must say the same thing, or
/// the same install describes itself two ways.
const NO_MODEL_MESSAGE: &str = "No model is configured. Add a provider and choose a model in \
     Settings, or run `darkwire init` from a terminal.";

/// Idempotency keys remembered per session.
///
/// A client retrying after a dropped socket resends the last message or two,
/// not the last hundred. The bound is what stops a long-lived session
/// accumulating one entry per message it has ever received.
const MAX_TRACKED_CLIENT_MESSAGE_IDS: usize = 64;

/// Evicted sessions whose acked ids are kept.
///
/// A client that was away while its session was evicted resends its last
/// message on return, and without these it would run a second time.
const MAX_EVICTED_ACKS: usize = 256;

/// A frame larger than this many times its socket's clip limit is clipped
/// again with half the limit. A per-string limit misses a frame made of many
/// short strings.
const CLIPPED_FRAME_FACTOR: usize = 8;

// Seams

/// What the hub needs from a turn that is running.
///
/// Three methods, which is all the hub ever reaches for: read the next event,
/// hold the cancellation a stop frame fires, and collect the outcome.
/// [`darkwire_agent::Turn`] satisfies it as written, and a test drives the hub
/// with a scripted double instead of a provider, a jail, a registry and a store.
pub trait TurnHandle: Send {
    /// The next event, or `None` once the turn has emitted its last.
    fn next_event(&mut self) -> BoxFuture<'_, Option<AgentEvent>>;
    /// The turn's cancellation. Cancelling it stops the turn as a stop frame
    /// would, and the turn still reports its end.
    fn token(&self) -> &CancellationToken;
    /// Drains whatever is left and returns the outcome.
    fn finish(self: Box<Self>) -> BoxFuture<'static, Result<TurnResult>>;
}

impl TurnHandle for darkwire_agent::Turn {
    fn next_event(&mut self) -> BoxFuture<'_, Option<AgentEvent>> {
        Box::pin(darkwire_agent::Turn::next_event(self))
    }

    fn token(&self) -> &CancellationToken {
        darkwire_agent::Turn::token(self)
    }

    fn finish(self: Box<Self>) -> BoxFuture<'static, Result<TurnResult>> {
        Box::pin(darkwire_agent::Turn::finish(*self))
    }
}

/// What the hub needs from an agent loop.
///
/// A structural trait rather than `AgentLoop` itself: the hub uses two of its
/// methods, and stating which two is what keeps the transport testable on its
/// own.
pub trait TurnRunner: Send + Sync {
    /// Starts a turn, whose events the hub forwards and whose cancellation is
    /// the one `turn.stop` fires.
    fn run(&self, input: TurnInput, parent: &CancellationToken) -> Box<dyn TurnHandle>;

    /// Summarises a session into a new one. A runner that cannot refuses.
    fn compact<'a>(
        &'a self,
        request: &'a CompactRequest,
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<SessionRecord>> {
        let _ = (request, token);
        Box::pin(async {
            Err(WireError::new(
                ErrorKind::Internal,
                "This agent cannot summarise a conversation.",
            ))
        })
    }

    /// Whether a nearly full conversation is summarised before the next
    /// message runs.
    fn auto_compact(&self) -> bool {
        false
    }
}

/// Why an id did not name an agent that could run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMissReason {
    /// No agent by that id.
    Unknown,
    /// The agent exists and is switched off.
    Disabled,
}

/// Which agent an id actually names, and whether it is the one asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResolution {
    /// The agent a turn will run on.
    pub agent_id: String,
    /// Set when that is not the agent that was asked for.
    pub miss: Option<AgentMissReason>,
}

/// Resolves the loop a turn runs on.
///
/// A function rather than an instance for two reasons. A reconfigure replaces
/// the loops: a settings save has to move the *next* turn onto the new
/// provider, while the running one keeps the loop it started on — its request
/// is in flight and its tool definitions are already in the model's context.
/// And a turn names an agent, so which loop runs it is a per-turn question.
///
/// `Err` for an id that names an agent which exists and cannot be built, which
/// the hub reports on the one frame that asked for it. `Ok(None)` when no
/// provider and model are configured: the socket stays open and every other
/// frame keeps working, because the client's answer to that is to offer setup
/// rather than to reconnect.
pub type LoopResolver =
    Arc<dyn Fn(Option<&str>) -> Result<Option<Arc<dyn TurnRunner>>> + Send + Sync>;

/// Resolves an agent id to the agent that will actually run.
///
/// A function rather than a snapshot, for the reason [`LoopResolver`] is one: a
/// settings save has to move the *next* turn, and an agent deleted a moment ago
/// must not still resolve because the hub was built before it went.
///
/// Every id reaching this came from somewhere that could not check it — a
/// session row written months ago, a frame from a tab that has been open since
/// before the delete, a channel's configured default. Refusing them would make
/// one settings edit stop conversations that have nothing to do with it, so a
/// miss falls back and is *reported* rather than refused.
pub type AgentResolver = Arc<dyn Fn(Option<&str>) -> AgentResolution + Send + Sync>;

/// Mints turn and connection ids. Injected so a test asserts on stable values.
pub type IdSource = Arc<dyn Fn() -> String + Send + Sync>;

// The outbound side

/// One instruction for the transport that owns the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outbound {
    /// A frame to write, already JSON.
    ///
    /// The hub serialises rather than handing over a value, because the byte
    /// budget below has to count something and the transport would encode the
    /// same bytes a moment later anyway. Shared, because every tab on a session
    /// is sent the same bytes and encoding them once per tab is wasted work
    /// under the hub's lock.
    Text(Arc<str>),
    /// Close the socket with this code and stop reading it.
    Close(u16),
}

/// The transport's half of a connection: what to write, in order.
///
/// Handing a frame over is what releases its bytes from the connection's
/// budget, so "buffered" means "accepted by the hub and not yet given to the
/// socket" — which is the quantity that grows without bound when a client stops
/// draining, and the only one the hub can measure on its own.
///
/// A socket that coalesces deltas has them merged here, on the transport's
/// task and off the hub's lock. Everything this holds lives in `self`, so the
/// future [`OutboundStream::next`] returns can be dropped at any await, as a
/// `select!` does, and nothing is lost.
#[derive(Debug)]
pub struct OutboundStream {
    rx: mpsc::UnboundedReceiver<Queued>,
    buffered: Arc<AtomicUsize>,
    replayed: Arc<AtomicUsize>,
    coalescer: Coalescer,
    /// Taken off the queue and not yet handed over, in order.
    ready: VecDeque<Outbound>,
}

impl OutboundStream {
    /// The next instruction, or `None` once the hub has detached.
    pub async fn next(&mut self) -> Option<Outbound> {
        loop {
            if let Some(outbound) = self.ready.pop_front() {
                return Some(outbound);
            }
            let queued = match self.coalescer.deadline() {
                None => self.rx.recv().await,
                Some(deadline) => tokio::select! {
                    queued = self.rx.recv() => queued,
                    () = tokio::time::sleep_until(deadline) => {
                        let due = self.coalescer.due(tokio::time::Instant::now());
                        self.ready.extend(due.as_ref().and_then(encode).map(Outbound::Text));
                        continue;
                    }
                },
            };
            let Some((item, bytes, budget)) = queued else {
                // The hub let go. What is held still goes, then nothing.
                let held = self.coalescer.flush();
                return held.as_ref().and_then(encode).map(Outbound::Text);
            };
            let counter = match budget {
                Budget::Live => &self.buffered,
                Budget::Replay => &self.replayed,
            };
            counter.fetch_sub(bytes, Ordering::Relaxed);
            let mut out = Vec::new();
            match item {
                Item::Out(outbound) => {
                    out.extend(self.coalescer.flush());
                    self.ready
                        .extend(out.iter().filter_map(encode).map(Outbound::Text));
                    self.ready.push_back(outbound);
                    continue;
                }
                Item::Delta(message) => {
                    self.coalescer
                        .delta(*message, tokio::time::Instant::now(), &mut out);
                }
                Item::Window(window) => self.coalescer.set_window(window),
            }
            self.ready
                .extend(out.iter().filter_map(encode).map(Outbound::Text));
        }
    }
}

/// One instruction, and what it was charged to.
type Queued = (Item, usize, Budget);

/// What the hub queues for a connection.
#[derive(Debug)]
enum Item {
    /// Handed over as it is.
    Out(Outbound),
    /// A delta, for a socket that may merge it with the next.
    Delta(Box<ServerMessage>),
    /// The socket's coalescing window changed.
    Window(Option<Duration>),
}

/// How long a view holds a run of deltas, if it holds them at all.
fn window(view: &SocketView) -> Option<Duration> {
    (view.coalesce_ms > 0).then(|| Duration::from_millis(view.coalesce_ms))
}

/// One inbound frame, in whichever shape the transport has it.
#[derive(Debug, Clone)]
pub enum Frame {
    /// A JSON string, as a WebSocket text frame carries.
    Text(String),
    /// Bytes, as a WebSocket binary frame carries. Decoded as UTF-8.
    Binary(Vec<u8>),
    /// A value someone already parsed.
    Value(serde_json::Value),
}

// Events

/// A sequenced event as the hub builds it, before the counter is stamped on.
///
/// Two sources: a turn's own events, which arrive as [`AgentEvent`] and are
/// stamped by the agent crate, and the transport's own — an ack, a status, a
/// replay — which exist only here. The `Agent` arm forwards to
/// [`AgentEvent::sequenced`] and adds nothing, which is the whole of "the hub
/// only stamps".
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "built and consumed in one call; never stored in a collection"
)]
pub enum HubEvent {
    /// A turn's event, forwarded untouched.
    Agent(AgentEvent),
    /// A user message was accepted.
    MessageAck(MessageAck),
    /// A user message is waiting behind a running turn.
    MessageQueued(MessageQueued),
    /// Where a session stands.
    SessionStatus(SessionStatus),
    /// The conversation was cleared.
    SessionReset(SessionReset),
    /// Replayed history for a reconnecting client.
    SessionReplay(SessionReplay),
    /// A suffix of the conversation was dropped.
    SessionTruncated(SessionTruncated),
    /// The conversation carries on in another session.
    SessionCompacted(SessionCompacted),
    /// A notification, addressed to whoever is looking.
    Notification(NotificationBody),
    /// Every approval still waiting, in every session.
    ApprovalsPending(ApprovalsPending),
    /// The tool list changed.
    ToolsChanged(ToolsChanged),
}

impl HubEvent {
    /// The wire frame this becomes once the session's counter is stamped on.
    pub fn sequenced(self, seq: u64) -> ServerMessage {
        match self {
            // The agent crate owns this conversion, and the hub reaches it
            // rather than repeating it: there is no mapping table here, so
            // there is nowhere for the two shapes to drift apart.
            HubEvent::Agent(event) => event.sequenced(seq),
            HubEvent::MessageAck(event) => ServerMessage::MessageAck(Sequenced { seq, event }),
            HubEvent::MessageQueued(event) => {
                ServerMessage::MessageQueued(Sequenced { seq, event })
            }
            HubEvent::SessionStatus(event) => {
                ServerMessage::SessionStatus(Sequenced { seq, event })
            }
            HubEvent::SessionReset(event) => ServerMessage::SessionReset(Sequenced { seq, event }),
            HubEvent::SessionReplay(event) => {
                ServerMessage::SessionReplay(Sequenced { seq, event })
            }
            HubEvent::SessionCompacted(event) => {
                ServerMessage::SessionCompacted(Sequenced { seq, event })
            }
            HubEvent::SessionTruncated(event) => {
                ServerMessage::SessionTruncated(Sequenced { seq, event })
            }
            HubEvent::Notification(event) => ServerMessage::Notification(Sequenced { seq, event }),
            HubEvent::ApprovalsPending(event) => {
                ServerMessage::ApprovalsPending(Sequenced { seq, event })
            }
            HubEvent::ToolsChanged(event) => ServerMessage::ToolsChanged(Sequenced { seq, event }),
        }
    }
}

// State

/// A connection, as the hub tracks it.
struct Connection {
    tx: mpsc::UnboundedSender<Queued>,
    buffered: Arc<AtomicUsize>,
    max_buffered_bytes: usize,
    /// Replay is counted apart from live frames: one replay may be larger than
    /// the live budget, and a client resuming over and over without reading
    /// must still be hung up on.
    replayed: Arc<AtomicUsize>,
    max_replayed_bytes: usize,
    channel: String,
    /// Mutable: a `session.new` naming an agent re-points the connection.
    agent_id: Option<String>,
    /// Mutable: a `session.new` naming a workspace re-points the connection.
    workspace_id: Option<String>,
    /// Shared with the [`HubClient`], which reports where the connection is.
    session_key: Arc<Mutex<String>>,
    /// No human on the other end. See [`ConnectOptions::unattended`].
    unattended: bool,
    /// See [`ConnectOptions::awaits_resume`].
    awaits_resume: bool,
    /// Mutable: a password change carries it to the caller's new session.
    login: Option<Login>,
    /// The transport closed it. Frames it sent before that still run as this
    /// connection, and nothing is delivered to it or attached for it.
    closing: bool,
    /// What it asked to be sent. `None` is everything, as a browser gets.
    view: Option<ViewState>,
}

/// A socket's view, and what it was last told.
struct ViewState {
    view: SocketView,
    /// The last `session.status` and `approvals.pending` it was sent. Each
    /// carries the whole state, so an identical repeat tells the client
    /// nothing, and every resume by any tab sends both to every tab.
    last_status: Option<SessionStatus>,
    last_approvals: Option<ApprovalsPending>,
}

impl ViewState {
    fn new(view: SocketView) -> ViewState {
        ViewState {
            view,
            last_status: None,
            last_approvals: None,
        }
    }

    /// Whether `message` goes to this socket. Records a status or approvals
    /// list that does.
    fn admits(&mut self, message: &ServerMessage) -> bool {
        if !admits(&self.view, classify(message)) {
            return false;
        }
        match message {
            ServerMessage::SessionStatus(status) => {
                if self.last_status.as_ref() == Some(&status.event) {
                    return false;
                }
                self.last_status = Some(status.event.clone());
            }
            ServerMessage::ApprovalsPending(pending) => {
                if self.last_approvals.as_ref() == Some(&pending.event) {
                    return false;
                }
                self.last_approvals = Some(pending.event.clone());
            }
            _ => {}
        }
        true
    }

    /// Forgets what it was told, for a client that is rebuilding its state.
    fn forget(&mut self) {
        self.last_status = None;
        self.last_approvals = None;
    }
}

impl Connection {
    fn session_key(&self) -> String {
        self.session_key.lock().clone()
    }
}

/// A message accepted but not yet started.
#[derive(Debug, Clone)]
struct QueuedTurn {
    /// Acked to the client, and the `turn_id` the turn will run under.
    id: String,
    content: Content,
    agent_id: Option<String>,
    channel: String,
    /// Only ever creates; an existing session keeps the workspace it is bound
    /// to.
    workspace_id: Option<String>,
    /// The connection that asked, so an unattended stop reaches only its own.
    connection_id: String,
    /// A regenerated assistant message: carry on from the history before it,
    /// answering an existing question, instead of asking `content`.
    continuation: Option<Continuation>,
}

/// Where a continuation picks up.
#[derive(Debug, Clone, Copy)]
struct Continuation {
    /// The question it answers, which stays in history.
    question_seq: i64,
    /// The last row the cut left. Everything up to it is final from the start.
    after_seq: i64,
}

/// The turn that is running, and how to stop it.
///
/// Set by the drain that pops the turn, before the loop exists, so a second
/// frame in that gap queues behind it rather than starting a turn of its own.
struct RunningTurn {
    turn_id: String,
    token: CancellationToken,
    /// The connection that submitted it.
    connection_id: String,
    /// The last row a branch may copy while this turn runs: everything the
    /// turn's finished steps wrote, or everything before it until one has.
    /// `None` until the turn has started.
    committed: Option<u64>,
}

struct SessionState {
    key: String,
    /// Last `seq` emitted. Monotonic for the session's lifetime in this
    /// process.
    seq: u64,
    /// Names this state, so a client can tell its `seq` from the one a state
    /// made again after an eviction or a restart counts, which starts at zero.
    epoch: String,
    ring: ReplayBuffer,
    /// The turn that is running, kept whole — the ring answers across turns,
    /// this answers within one. See [`crate::turn_log`] for why one structure
    /// cannot do both.
    turn_log: TurnLog,
    /// Connection ids, in attachment order.
    clients: Vec<String>,
    queue: VecDeque<QueuedTurn>,
    running: Option<RunningTurn>,
    /// `client_message_id` to the id it was acked with, for a retry after a
    /// dropped socket. Insertion-ordered, so the bound drops the oldest.
    acked: IndexMap<String, String>,
    /// A regenerate or an edit is rewriting the history off the runtime. No
    /// turn starts until it is done, so none runs against a history that is
    /// about to change. A compaction holds the same claim.
    rewinding: bool,
    /// Stops a compaction under way, for a `turn.stop` sent while it runs.
    compacting: Option<CancellationToken>,
    /// The last `context.usage`: what the next request costs and the window.
    usage: Option<(u64, u64)>,
    /// When it last sent a frame or gained or lost a client, by the hub's clock.
    active_ms: i64,
}

impl SessionState {
    /// Nobody is in it and nothing is running or waiting to.
    fn unused(&self) -> bool {
        self.clients.is_empty()
            && self.running.is_none()
            && self.queue.is_empty()
            && !self.rewinding
    }

    fn retained_bytes(&self) -> usize {
        self.ring
            .retained_bytes()
            .saturating_add(self.turn_log.retained_bytes())
    }
}

/// Everything the hub mutates, behind one lock.
struct HubInner {
    sessions: LruCache<String, SessionState>,
    connections: HashMap<String, Connection>,
    /// The acked ids of evicted sessions, given back if one is made again.
    evicted_acks: LruCache<String, IndexMap<String, String>>,
    bounds: HubBounds,
    clock: Arc<dyn Clock>,
    /// Cleared for a session whose state is dropped.
    approvals: Arc<HubApprovalGate>,
    /// Moves when a socket opens or closes, a turn ends, or a background job
    /// starts or ends. Idle exit reads it.
    changes: u64,
}

// Options

/// How a connection attaches.
#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    /// The session this connection starts on. A fresh key is minted when
    /// absent.
    pub session_key: Option<String>,
    /// Recorded as the session's origin, so a bridged channel is not labelled
    /// `web`.
    pub channel: Option<String>,
    /// Default agent for turns from this connection; a frame may override it.
    pub agent_id: Option<String>,
    /// There is no human on the other end of this one.
    ///
    /// The scheduler drives its turns *through* the hub — deliberately, because
    /// the hub is the only thing that serialises a session — so a scheduled run
    /// has a connection attached to it like any browser tab. It is not a
    /// watcher though: it forwards events into a collector and has no way to
    /// answer anything. Counting it as one made the watcher count return 1 for
    /// every unattended run, which is precisely the case the approval gate uses
    /// it to detect, so the notification it exists to raise was never raised.
    ///
    /// A flag rather than a channel check: `telegram` is also not a browser and
    /// *can* answer an approval, so "which transport" is the wrong question.
    /// The right one is whether anybody is there, and only the caller knows.
    pub unattended: bool,
    /// The workspace a session *created* by this connection lands in.
    ///
    /// Never applied to a session that already exists — the loop reads the
    /// stored row and ignores this. A tab connects before it has sent anything,
    /// and the store holds no row until the first message lands, so this is
    /// what carries the user's chosen workspace across that gap. Moving a
    /// session that does exist is `PATCH /api/sessions/:key`, never a frame.
    pub workspace_id: Option<String>,
    /// The client sends `session.resume` before it wants frames.
    ///
    /// Such a connection is attached by that resume rather than on connect, in
    /// the same step that picks its replay, so no live frame reaches it ahead
    /// of the frames it missed.
    pub awaits_resume: bool,
    /// How much may sit queued for this connection before it is hung up on.
    pub max_buffered_bytes: Option<usize>,
    /// How much of a resume's replay may sit queued, apart from the live
    /// budget. Defaults to room for one whole replay.
    pub max_replayed_bytes: Option<usize>,
    /// The login session that authenticated the upgrade.
    ///
    /// Revoking it, or its expiry, closes the connection with
    /// [`CLOSE_SIGNED_OUT`]. `None` is a connection no login stands behind:
    /// authentication is off, or it is the scheduler's or a channel's.
    pub auth_session: Option<Login>,
    /// What this connection is sent. `None` is every frame, as a browser gets.
    pub view: Option<SocketView>,
}

/// The login session behind a connection, and when it lapses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    /// The login session's id.
    pub id: String,
    /// When it stops being accepted, in epoch milliseconds.
    pub expires_at_ms: i64,
}

/// Frames the replay ring keeps per session: enough for a reconnect to pick up
/// across turns. A reload of a running turn reads the turn log instead.
pub const DEFAULT_REPLAY_FRAMES: usize = 512;

/// Bytes of the running turn kept whole for a reload. Adjacent deltas merge, so
/// what spends it is tool output.
pub const DEFAULT_TURN_LOG_BYTES: usize = 16 * 1024 * 1024;

/// What the hub keeps in memory, and when it lets go of it. Read once, when
/// the hub is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubBounds {
    /// Sessions whose state outlives their last client.
    pub max_sessions: usize,
    /// Frames one replay ring keeps.
    pub replay_frames: usize,
    /// Bytes one replay ring keeps.
    pub replay_bytes: usize,
    /// Bytes of a running turn kept whole for a reload.
    pub turn_log_bytes: usize,
    /// Bytes one connection may have queued before it is closed with 1013.
    pub socket_bytes: usize,
    /// Replay rings and turn logs together. `0` is off.
    pub retained_bytes: usize,
    /// How long a session nobody is in keeps its state. `0` is off.
    pub idle_ms: u64,
}

impl Default for HubBounds {
    fn default() -> HubBounds {
        HubBounds {
            max_sessions: DEFAULT_MAX_SESSIONS,
            replay_frames: DEFAULT_REPLAY_FRAMES,
            replay_bytes: MAX_REPLAY_BYTES,
            turn_log_bytes: DEFAULT_TURN_LOG_BYTES,
            socket_bytes: DEFAULT_MAX_BUFFERED_BYTES,
            retained_bytes: 0,
            idle_ms: 0,
        }
    }
}

impl From<&HubConfig> for HubBounds {
    fn from(config: &HubConfig) -> HubBounds {
        let size = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
        HubBounds {
            max_sessions: size(config.max_sessions),
            replay_frames: size(config.replay_frames),
            replay_bytes: size(config.replay_bytes),
            turn_log_bytes: size(config.turn_log_bytes),
            socket_bytes: size(config.socket_bytes),
            retained_bytes: size(config.retained_bytes),
            idle_ms: config.idle_seconds.saturating_mul(1_000),
        }
    }
}

impl HubBounds {
    /// Whether a session last active at `active_ms` has sat unused too long.
    fn stale(&self, now_ms: i64, active_ms: i64) -> bool {
        self.idle_ms > 0
            && u64::try_from(now_ms.saturating_sub(active_ms)).unwrap_or(0) >= self.idle_ms
    }
}

/// How the hub is built.
#[derive(Clone)]
pub struct SessionHubOptions {
    /// What it keeps in memory, and when it lets go.
    pub bounds: HubBounds,
    /// The loop to start the next turn on, resolved once per turn.
    pub loop_for: LoopResolver,
    /// Which agent an id actually names.
    pub resolve_agent_id: AgentResolver,
    /// Read only to rebuild a transcript a replay could not cover.
    pub store: Arc<SessionStore>,
    /// Where `tool.approve` lands.
    ///
    /// Constructed by the caller rather than here, because the runtime needs it
    /// at construction and the hub needs the runtime's loop and store. Building
    /// the gate first is what unties that knot.
    pub approvals: Arc<HubApprovalGate>,
    /// The clock the `connected` and `pong` frames report, and the one a
    /// login's expiry is read against.
    pub clock: Option<Arc<dyn Clock>>,
    /// Turn and connection ids.
    pub new_id: Option<IdSource>,
    /// How many messages one session may hold while a turn runs.
    pub max_queue_depth: Option<usize>,
    /// The steering queue the loops read. The hub opens a session's queue
    /// before its turn starts and closes it after, so it alone decides what an
    /// unread steer becomes.
    pub steering: Arc<SteeringQueue>,
    /// The background jobs whose results the hub posts, and which
    /// `session.status` lists. `None` is a hub with no background jobs.
    pub jobs: Option<BackgroundJobs>,
}

/// A result the server posts into a conversation: a background job's output,
/// or a scheduled job's report to the session that created it.
#[derive(Debug, Clone)]
pub struct Post {
    /// The conversation it goes to.
    pub session_key: String,
    /// The agent the turn it wakes runs on.
    pub agent_id: Option<String>,
    /// The workspace, for a session with no row yet.
    pub workspace_id: Option<String>,
    /// What the model reads.
    pub text: String,
    /// What produced it.
    pub from: Delivered,
}

// The hub

/// Why a turn ended early, and whether anyone saw it open.
///
/// `first_seq` is what the loop reported on `turn.start`, when it got that far:
/// "did anyone see this turn open", which is what decides whether a failure can
/// be closed at an address the client already holds.
struct TurnFailure {
    error: WireError,
    first_seq: Option<u64>,
}

/// One session, many connections, one turn at a time.
pub struct SessionHub {
    inner: Mutex<HubInner>,
    bounds: HubBounds,
    loop_for: LoopResolver,
    resolve_agent_id: AgentResolver,
    store: Arc<SessionStore>,
    approvals: Arc<HubApprovalGate>,
    rules: RwLock<Option<RuleWriter>>,
    clock: Arc<dyn Clock>,
    new_id: IdSource,
    max_queue_depth: usize,
    steering: Arc<SteeringQueue>,
    expiry: ExpiryWatch,
    jobs: Option<BackgroundJobs>,
    /// Minted once per process, so no epoch repeats across a restart.
    boot: String,
    epochs: AtomicU64,
}

/// The one timer that closes sockets whose login lapsed.
///
/// Armed for the earliest expiry among the connections attached, and woken
/// when that set changes. Started on the first connection with a login, so a
/// hub with authentication off never runs it.
#[derive(Default)]
struct ExpiryWatch {
    rearm: Arc<Notify>,
    started: AtomicBool,
}

/// Room for one frame from a socket, held until the hub has run it.
#[derive(Debug)]
pub struct InboundRoom(OwnedSemaphorePermit);

/// One inbound instruction, for the task that runs a connection's frames in
/// order.
enum Inbound {
    /// A frame, and the room it holds when a socket sent it. The room is given
    /// back once the frame has run, not when it is taken off the queue.
    Frame(Frame, Option<OwnedSemaphorePermit>),
    /// Queued behind the frames sent before it, so they still run as this
    /// connection.
    Close,
}

impl Drop for SessionHub {
    fn drop(&mut self) {
        // The timer holds the hub weakly and has to wake to see it is gone.
        self.expiry.rearm.notify_one();
    }
}

impl std::fmt::Debug for SessionHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHub")
            .field("sessions", &self.session_count())
            .field("retained_bytes", &self.retained_bytes())
            .finish_non_exhaustive()
    }
}

/// A handle on one attached connection.
///
/// Dropping it ends the connection, as closing it does.
pub struct HubClient {
    hub: Arc<SessionHub>,
    id: String,
    session_key: Arc<Mutex<String>>,
    inbound: mpsc::UnboundedSender<Inbound>,
    /// Room for frames from a socket that the hub has not run yet.
    room: Arc<Semaphore>,
}

impl std::fmt::Debug for HubClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubClient")
            .field("id", &self.id)
            .field("session_key", &self.session_key())
            .finish_non_exhaustive()
    }
}

impl HubClient {
    /// The connection's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The session this connection is watching. Moves on `session.switch`.
    pub fn session_key(&self) -> String {
        self.session_key.lock().clone()
    }

    /// Queues one inbound frame. Never fails: a frame this cannot read
    /// becomes an `error` event on the socket that sent it.
    ///
    /// Frames run in the order they were queued, on the connection's own task,
    /// because answering some of them reads the store.
    ///
    /// Never waits, so it is for an in-process sender whose own pace bounds
    /// what it sends. A socket uses [`Self::receive_paced`].
    pub fn receive(&self, frame: Frame) {
        let _ = self.inbound.send(Inbound::Frame(frame, None));
    }

    /// [`Self::receive`] for a peer that can send faster than the hub runs
    /// frames.
    ///
    /// Waits while [`MAX_INBOUND_FRAMES`] of this connection's frames are
    /// queued or running, so a socket that floods stops being read and TCP
    /// pushes back on the sender. Same queue, so the order and the close
    /// rules are the same.
    pub async fn receive_paced(&self, frame: Frame) {
        if let Some(room) = self.room().await {
            self.receive_in(frame, room);
        }
    }

    /// Waits for room for one more frame. `None` once the connection's task
    /// has gone and nothing would run it.
    ///
    /// The two halves of [`Self::receive_paced`], for a caller that has other
    /// work to do while it waits: a socket keeps writing to its peer.
    pub async fn room(&self) -> Option<InboundRoom> {
        Arc::clone(&self.room)
            .acquire_owned()
            .await
            .ok()
            .map(InboundRoom)
    }

    /// Queues a frame into room [`Self::room`] gave. The room is given back
    /// once the frame has run.
    pub fn receive_in(&self, frame: Frame, room: InboundRoom) {
        let _ = self.inbound.send(Inbound::Frame(frame, Some(room.0)));
    }

    /// Detaches. Idempotent, so a socket's close and error can both call it.
    ///
    /// The connection stops being delivered to and counted at once. Frames it
    /// queued before this still run, so a stop sent just before the close
    /// reaches the turn it was meant for.
    pub fn close(&self) {
        self.hub.leave(&self.id);
        let _ = self.inbound.send(Inbound::Close);
    }
}

impl SessionHub {
    /// Builds a hub over the loop, store and approval gate it is handed.
    pub fn new(options: SessionHubOptions) -> Arc<SessionHub> {
        let clock = options.clock.unwrap_or_else(|| Arc::new(SystemClock));
        let new_id = options.new_id.unwrap_or_else(|| {
            let clock = Arc::clone(&clock);
            Arc::new(move || {
                let mut random = [0u8; 10];
                OsRandom.fill(&mut random);
                new_uuid(u64::try_from(clock.now_ms()).unwrap_or(0), &random)
            })
        });
        let hub = Arc::new(SessionHub {
            inner: Mutex::new(HubInner {
                // Unbounded on purpose: the cap is enforced by the eviction pass
                // below, which refuses to drop a session that is doing
                // something. A bounded cache would evict on insert with no say
                // in which entry goes.
                sessions: LruCache::unbounded(),
                connections: HashMap::new(),
                evicted_acks: LruCache::new(
                    NonZeroUsize::new(MAX_EVICTED_ACKS).unwrap_or(NonZeroUsize::MIN),
                ),
                bounds: options.bounds,
                clock: Arc::clone(&clock),
                approvals: Arc::clone(&options.approvals),
                changes: 0,
            }),
            bounds: options.bounds,
            loop_for: options.loop_for,
            resolve_agent_id: options.resolve_agent_id,
            store: options.store,
            approvals: options.approvals,
            rules: RwLock::new(None),
            clock,
            new_id,
            max_queue_depth: options.max_queue_depth.unwrap_or(DEFAULT_MAX_QUEUE_DEPTH),
            steering: options.steering,
            expiry: ExpiryWatch::default(),
            jobs: options.jobs,
            boot: boot_id(),
            epochs: AtomicU64::new(0),
        });
        if let Some(jobs) = &hub.jobs {
            jobs.attach(&hub);
        }
        let watching = Arc::downgrade(&hub);
        hub.approvals.watch(Arc::new(move || {
            let Some(hub) = watching.upgrade() else {
                return;
            };
            // From a task of its own, never inline: the gate is cleared under
            // the hub's lock when a session is evicted.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move { hub.broadcast_approvals() });
            }
        }));
        hub
    }

    /// Every approval still waiting, as a frame.
    fn approvals_event(&self) -> HubEvent {
        HubEvent::ApprovalsPending(ApprovalsPending {
            tag: ApprovalsPendingTag,
            approvals: self.approvals.snapshot(),
        })
    }

    /// Tells every tab what is waiting.
    ///
    /// The list is read with the hub locked, here and in the two below. Read
    /// before it, a list could wait on the lock while a newer one went out,
    /// and then land last: every tab would show an answered call as waiting.
    fn broadcast_approvals(&self) {
        let mut inner = self.inner.lock();
        let event = self.approvals_event();
        inner.emit_to_watched(&event);
    }

    /// Tells a session's tabs what is waiting. A broadcast skips a session
    /// nobody is in, so a tab that arrives later would otherwise not know.
    fn announce_approvals(&self, session_key: &str) {
        let mut inner = self.inner.lock();
        let event = self.approvals_event();
        inner.emit(session_key, event);
    }

    /// Puts a result into a conversation.
    ///
    /// A running turn reads it as a steer before its next step. An idle session
    /// runs it as a turn of its own, which is what wakes the agent. Never
    /// refused for a full queue: a dropped result is worse than a long queue,
    /// and the job caps already bound how many there can be. A session that no
    /// longer exists gets nothing, rather than being brought back by it.
    ///
    /// A subagent's session goes to the conversation at the top of its
    /// lineage: waking the subagent's own would start a turn nobody owns. A
    /// scheduled run's session gets nothing, for the same reason.
    pub async fn post(self: &Arc<Self>, post: Post) {
        let store = Arc::clone(&self.store);
        let key = post.session_key.clone();
        let root = blocking(move || Ok(root_session(&store, &key)))
            .await
            .ok()
            .flatten();
        let Some(RootSession {
            key,
            origin: Some(origin),
        }) = root
        else {
            tracing::info!(
                session_key = %post.session_key,
                "a result was posted to a session that is gone"
            );
            return;
        };
        if origin == darkwire_protocol::automation::AUTOMATION_ORIGIN {
            tracing::info!(session_key = %key, "a result was posted to a scheduled run");
            return;
        }
        let route = SteerRoute {
            channel: origin,
            agent_id: post.agent_id,
            workspace_id: post.workspace_id,
        };
        let id = (self.new_id)();
        let queued = {
            let mut inner = self.inner.lock();
            self.session(&mut inner, &key);
            let running = inner
                .sessions
                .peek(&key)
                .is_some_and(|state| state.running.is_some());
            // Under the hub lock, as a person's steer is: it either lands
            // before the turn closes its queue, or becomes the next turn.
            if running
                && self.steering.push(
                    &key,
                    SteeringMessage {
                        id: id.clone(),
                        content: post.text.clone(),
                        sender: String::new(),
                        route: route.clone(),
                        from: Some(post.from.clone()),
                    },
                )
            {
                return;
            }
            self.push_turn(
                &mut inner,
                "",
                &key,
                Content::Delivered(post.text, post.from),
                Some(id),
                route,
                None,
            )
        };
        if queued {
            self.announce_status(&key).await;
        } else {
            self.drain(&key);
        }
    }

    /// The session store the hub reads.
    pub(crate) fn store(&self) -> &Arc<SessionStore> {
        &self.store
    }

    /// Says a session's background jobs changed, so the strip above every
    /// open composer redraws.
    pub async fn jobs_changed(&self, session_key: &str) {
        self.inner.lock().changed();
        self.announce_status(session_key).await;
    }

    /// No socket is open, no turn runs, waits or rewinds, and no background
    /// job lives.
    pub fn quiet(&self) -> bool {
        let inner = self.inner.lock();
        // Both: a socket waiting to resume is in no session's clients yet.
        let still =
            inner.connections.is_empty() && inner.sessions.iter().all(|(_, state)| state.unused());
        drop(inner);
        still && self.jobs.as_ref().is_none_or(BackgroundJobs::is_empty)
    }

    /// A count that moves on each change [`Self::quiet`] reads, so a quiet
    /// hub that was busy a moment ago can be told from one that was not.
    pub fn changes(&self) -> u64 {
        self.inner.lock().changes
    }

    /// Stops the background jobs of a session that was deleted. Their results
    /// find no session and are dropped.
    pub fn session_deleted(&self, session_key: &str) {
        if let Some(jobs) = &self.jobs {
            jobs.stop_session(session_key);
        }
    }

    /// Where an approval that carries an `exec` rule saves it.
    ///
    /// Late, because the writer goes through the settings adapter and the
    /// adapter is built after the hub. Until it is filled, an answer carrying a
    /// rule is refused and the call stays parked.
    pub fn fill_rules(&self, writer: RuleWriter) {
        *self.rules.write() = Some(writer);
    }

    /// Sessions holding state in this process. Includes idle ones, for their
    /// rings.
    pub fn session_count(&self) -> usize {
        self.inner.lock().sessions.len()
    }

    /// What it keeps in memory, as it was built.
    pub fn bounds(&self) -> HubBounds {
        self.bounds
    }

    /// Replay rings and turn logs together, as `server.hub.retainedBytes`
    /// counts them.
    pub fn retained_bytes(&self) -> usize {
        self.inner.lock().retained_bytes()
    }

    /// Whether a turn is running on this session.
    pub fn busy(&self, session_key: &str) -> bool {
        self.inner
            .lock()
            .sessions
            .peek(session_key)
            .is_some_and(|state| state.running.is_some())
    }

    /// `key`'s `part` from a call parked for an answer, the running turn or
    /// the ring, and which of them had it. `None` sends the caller to storage.
    pub fn find_call(
        &self,
        session_key: &str,
        key: &CallKey<'_>,
        part: CallPart,
    ) -> Option<(Value, CallSource)> {
        if part == CallPart::Args
            && key.step.is_none()
            && let Some(request) = self.approvals.pending(session_key, key.call_id)
            && request.turn_id == key.turn_id
            && request.session_key == key.scope.unwrap_or(session_key)
        {
            return Some((request.args, CallSource::Approval));
        }
        let inner = self.inner.lock();
        let state = inner.sessions.peek(session_key)?;
        find_in_frames(state.turn_log.frames(), key, part)
            .map(|value| (value, CallSource::Turn))
            .or_else(|| {
                find_in_frames(state.ring.frames(), key, part)
                    .map(|value| (value, CallSource::Ring))
            })
    }

    /// Whether a branch at `seq` copies only rows that are already final.
    ///
    /// Always, on an idle session. While a turn runs, up to the end of its last
    /// finished step: those rows are committed and append-only, so a copy taken
    /// now is the copy it would be after the turn ends.
    pub fn can_branch_at(&self, session_key: &str, seq: u64) -> bool {
        self.inner
            .lock()
            .sessions
            .peek(session_key)
            .and_then(|state| state.running.as_ref())
            .is_none_or(|running| running.committed.is_some_and(|committed| seq <= committed))
    }

    /// How many clients are looking at this session right now.
    ///
    /// Exists for the approval gate, and the question it really answers is "can
    /// anyone answer a prompt on this session". Zero is the unattended case: a
    /// scheduled run, or a conversation whose tab was closed mid-turn. The gate
    /// turns that into a notification, because a request parked against nobody
    /// is a five-minute wait for a denial that was certain from the start.
    ///
    /// A count rather than a boolean so a caller can tell "nobody" from "one
    /// tab" without a second method.
    pub fn watchers(&self, session_key: &str) -> usize {
        let inner = self.inner.lock();
        let Some(state) = inner.sessions.peek(session_key) else {
            return 0;
        };
        // Not the client count. The scheduler's own connection is in this list
        // for the whole of a run, so counting it made every unattended turn look
        // watched.
        state
            .clients
            .iter()
            .filter(|id| {
                inner
                    .connections
                    .get(*id)
                    .is_some_and(|connection| !connection.unattended)
            })
            .count()
    }

    /// One frame to every attached client, on every session.
    ///
    /// What this exists for: the scheduler raises notifications about turns
    /// nobody started, and there is no session they belong to — a nightly job's
    /// result is addressed to whoever is looking, not to a conversation.
    ///
    /// `seq` is per session, so this stamps each session's own counter rather
    /// than inventing a second sequence space the replay ring would not
    /// understand.
    ///
    /// **Sessions with no client attached are skipped**, and that is the part
    /// that keeps the `seq` contract honest rather than being an optimisation:
    /// bumping a counter nobody is reading would leave a session that reconnects
    /// later resuming at a `last_seq` accounting for an event it was never sent,
    /// which is exactly the gap the replay buffer reports as incomplete.
    ///
    /// The accepted cost is the mirror of that: a tab reconnecting mid-turn
    /// replays the ring and sees the notification a second time. A duplicate
    /// toast is worth less than a false gap.
    pub fn broadcast(&self, event: &HubEvent) {
        self.inner.lock().emit_to_watched(event);
    }

    /// Attaches a connection and greets it.
    ///
    /// The `connected` frame carries `last_seq` so a fresh client knows where
    /// the session is before it has seen anything, and a reconnecting one can
    /// tell immediately whether it missed anything at all.
    ///
    /// The connection is known at once, so a revocation finds it, and joins its
    /// session when the greeting goes out: the greeting reads the stored
    /// workspace, and nothing is sent to a connection before it.
    pub fn connect(self: &Arc<Self>, options: ConnectOptions) -> (HubClient, OutboundStream) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (inbound, frames) = mpsc::unbounded_channel();
        let room = Arc::new(Semaphore::new(MAX_INBOUND_FRAMES));
        let buffered = Arc::new(AtomicUsize::new(0));
        let replayed = Arc::new(AtomicUsize::new(0));
        let id = (self.new_id)();
        // A fresh tab with no `?session=` gets its key here.
        let session_key = Arc::new(Mutex::new(
            options.session_key.unwrap_or_else(|| (self.new_id)()),
        ));
        let signed_in = options.auth_session.is_some();
        let view = options.view.map(accepted);
        let coalescing = view.as_ref().and_then(window);

        let max_buffered_bytes = options
            .max_buffered_bytes
            .unwrap_or(self.bounds.socket_bytes);
        let connection = Connection {
            tx,
            buffered: Arc::clone(&buffered),
            max_buffered_bytes,
            replayed: Arc::clone(&replayed),
            // One whole replay: the ring, or the turn log encoded (escaping can
            // double its payload), and the stored tail in the envelope, which
            // the live budget stands in for.
            max_replayed_bytes: options.max_replayed_bytes.unwrap_or_else(|| {
                self.bounds
                    .turn_log_bytes
                    .saturating_mul(2)
                    .max(self.bounds.replay_bytes)
                    .saturating_add(max_buffered_bytes)
            }),
            channel: options.channel.unwrap_or_else(|| "web".to_owned()),
            awaits_resume: options.awaits_resume,
            agent_id: options.agent_id,
            workspace_id: options.workspace_id,
            session_key: Arc::clone(&session_key),
            unattended: options.unattended,
            login: options.auth_session,
            closing: false,
            view: view.map(ViewState::new),
        };
        {
            let mut inner = self.inner.lock();
            inner.connections.insert(id.clone(), connection);
            inner.changed();
        }
        if signed_in {
            self.watch_expiry();
        }

        tracing::debug!(connection_id = %id, "hub connection opened");

        let hub = Arc::clone(self);
        let task_id = id.clone();
        let task_room = Arc::clone(&room);
        tokio::spawn(async move { hub.serve_connection(task_id, frames, task_room).await });

        (
            HubClient {
                hub: Arc::clone(self),
                id,
                session_key,
                inbound,
                room,
            },
            OutboundStream {
                rx,
                buffered,
                replayed,
                coalescer: Coalescer::new(coalescing),
                ready: VecDeque::new(),
            },
        )
    }

    /// Greets a connection, then runs its frames one at a time until it goes.
    async fn serve_connection(
        self: Arc<Self>,
        id: String,
        mut frames: mpsc::UnboundedReceiver<Inbound>,
        room: Arc<Semaphore>,
    ) {
        self.greet(&id).await;
        while let Some(Inbound::Frame(frame, permit)) = frames.recv().await {
            // Revoked, expired or hung up on while this frame waited: nothing
            // it asks for runs.
            if !self.inner.lock().connections.contains_key(&id) {
                break;
            }
            self.receive(&id, frame).await;
            drop(permit);
        }
        // A socket waiting for room would otherwise wait for good.
        room.close();
        self.disconnect(&id);
    }

    /// Attaches a connection to its session and sends `connected`, under one
    /// lock, so no frame of the session reaches it first.
    async fn greet(&self, id: &str) {
        let Some(key) = self
            .inner
            .lock()
            .connections
            .get(id)
            .map(Connection::session_key)
        else {
            return;
        };
        let stored = self.stored_workspace(&key).await;

        let mut inner = self.inner.lock();
        let Some(connection) = inner.connections.get(id).filter(|c| !c.closing) else {
            return;
        };
        // Nothing to report for a session with no row and no workspace asked
        // for: the switcher keeps the user's own choice until there is one.
        let workspace_id = stored.or_else(|| connection.workspace_id.clone());
        let attach = !connection.awaits_resume;
        let view = connection.view.as_ref().map(|state| state.view);
        self.session(&mut inner, &key);
        let (last_seq, epoch) = match inner.sessions.get_mut(&key) {
            Some(state) => {
                if attach {
                    state.clients.push(id.to_owned());
                }
                (state.seq, state.epoch.clone())
            }
            None => (0, self.next_epoch()),
        };
        tracing::debug!(connection_id = %id, session_key = %key, "hub connection greeted");
        // A turn already running is the one thing the handshake cannot say. A
        // tab that opens now never sees it start, so without this it offers no
        // Stop and reads the turn's stored messages as a finished turn.
        // Stamped with the current seq, like a replay: a number only this tab
        // received would leave a gap in every other tab's next resume.
        let running = inner
            .sessions
            .peek(&key)
            .map(|state| self.status_event(state, workspace_id.clone()))
            .filter(|status| {
                matches!(status, HubEvent::SessionStatus(status) if status.busy || !status.jobs.is_empty())
            })
            .map(|status| status.sequenced(last_seq));
        // The same for a prompt waiting anywhere. An empty list says nothing a
        // fresh tab does not already assume.
        let waiting = Some(self.approvals_event())
            .filter(|event| {
                matches!(event, HubEvent::ApprovalsPending(event) if !event.approvals.is_empty())
            })
            .filter(|_| attach)
            .map(|event| event.sequenced(last_seq));
        inner.deliver(
            id,
            &ServerMessage::Connected(ConnectedEvent {
                tag: ConnectedTag,
                protocol_version: ProtocolVersion,
                session_key: key,
                server_time_ms: u64::try_from(self.clock.now_ms()).unwrap_or(0),
                last_seq,
                epoch,
                workspace_id,
                view,
            }),
        );
        if let Some(status) = running {
            inner.deliver(id, &status);
        }
        if let Some(waiting) = waiting {
            inner.deliver(id, &waiting);
        }
    }

    /// Stops every turn and drops every session.
    ///
    /// Sockets are not closed here — the transport that opened them owns that,
    /// and a hub that closed them would race the server's own shutdown.
    pub fn close(&self) {
        let keys: Vec<String> = {
            let mut inner = self.inner.lock();
            let keys: Vec<String> = inner.sessions.iter().map(|(key, _)| key.clone()).collect();
            for key in &keys {
                if let Some(state) = inner.sessions.get_mut(key) {
                    if let Some(running) = state.running.take() {
                        running.token.cancel();
                    }
                    state.queue.clear();
                }
            }
            inner.sessions.clear();
            keys
        };
        for key in keys {
            self.approvals.clear_session(&key);
        }
        if let Some(jobs) = &self.jobs {
            jobs.close();
        }
    }

    /// Closes every connection a revoked login authenticated.
    ///
    /// The check at the upgrade is otherwise the last one a socket sees, so a
    /// tab left open would keep driving an agent after its owner signed out.
    /// A carried session keeps its connections: they now belong to the
    /// session issued in its place, and lapse when that one does.
    pub fn revoke(&self, revocation: &Revocation) {
        let mut inner = self.inner.lock();
        let mut closing = Vec::new();
        let mut carried_any = false;
        for (id, connection) in &mut inner.connections {
            let Some(login) = connection.login.as_ref() else {
                continue;
            };
            match revocation {
                Revocation::Sessions(ids) => {
                    if ids.contains(&login.id) {
                        closing.push(id.clone());
                    }
                }
                Revocation::All { carried } => match carried {
                    Some(carried) if carried.from == login.id => {
                        connection.login = Some(Login {
                            id: carried.to.clone(),
                            expires_at_ms: carried.expires_at_ms,
                        });
                        carried_any = true;
                    }
                    _ => closing.push(id.clone()),
                },
            }
        }
        for id in closing {
            inner.sign_out(&id);
            tracing::info!(connection_id = %id, "socket closed: its login was revoked");
        }
        drop(inner);
        if carried_any {
            self.expiry.rearm.notify_one();
        }
    }

    /// Starts the expiry timer once, or wakes it to re-read the earliest
    /// expiry.
    fn watch_expiry(self: &Arc<Self>) {
        if self.expiry.started.swap(true, Ordering::SeqCst) {
            self.expiry.rearm.notify_one();
            return;
        }
        let hub = Arc::downgrade(self);
        let rearm = Arc::clone(&self.expiry.rearm);
        tokio::spawn(async move { expire_logins(hub, rearm).await });
    }

    /// Closes every connection whose login has lapsed, and says how long until
    /// the next one does.
    fn close_expired(&self) -> Option<Duration> {
        let now = self.clock.now_ms();
        let mut inner = self.inner.lock();
        let expired: Vec<String> = inner
            .connections
            .iter()
            .filter(|(_, connection)| {
                connection
                    .login
                    .as_ref()
                    .is_some_and(|login| login.expires_at_ms <= now)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            inner.sign_out(&id);
            tracing::info!(connection_id = %id, "socket closed: its login expired");
        }
        inner
            .connections
            .values()
            .filter_map(|connection| connection.login.as_ref())
            .map(|login| login.expires_at_ms)
            .min()
            .map(|at| Duration::from_millis(u64::try_from(at - now).unwrap_or(0)))
    }

    /// Re-announces a session's workspace after something moved it.
    ///
    /// Called by `PATCH /api/sessions/:key`, so a second tab — or the Files page
    /// beside the conversation — learns about the move now rather than at the
    /// next turn. The route performs the write and then says so in one verb; the
    /// hub is not handed the new id, because the status frame re-reads the
    /// stored row itself. Route and hub therefore cannot disagree about what was
    /// written.
    ///
    /// A peek rather than the allocating lookup: the latter creates state with a
    /// replay ring and runs an eviction pass, and a PATCH for a conversation
    /// nobody has open must not bring hub state into existence for it.
    ///
    /// Sessions with no client attached are skipped for the reason
    /// [`SessionHub::broadcast`] gives at length.
    pub async fn session_moved(&self, session_key: &str) {
        let watched = self
            .inner
            .lock()
            .sessions
            .peek(session_key)
            .is_some_and(|state| !state.clients.is_empty());
        if watched {
            self.announce_status(session_key).await;
        }
    }

    /// Announces that a session's history is gone.
    ///
    /// Called by `DELETE /api/sessions/:key/messages`, and the same shape as
    /// [`SessionHub::session_moved`] for the same reason: the route performs the
    /// write and then says so in one verb, so route and hub cannot disagree
    /// about what happened. Without it a tab that cleared its own conversation
    /// carries on rendering it, and a second tab never finds out at all.
    ///
    /// `session.reset` rather than a status: a transcript that is now empty is
    /// not something `busy` and `queue_depth` can express, and every client
    /// already knows what the event means.
    ///
    /// Emitted with no tab attached too. The ring still holds the cleared
    /// turns, and a tab that reconnects later would otherwise be told it
    /// missed nothing and keep showing them.
    pub fn session_cleared(&self, session_key: &str) {
        let mut inner = self.inner.lock();
        let Some(state) = inner.sessions.get_mut(session_key) else {
            return;
        };
        // Before the event, so a resume racing it cannot be handed the frames of
        // a turn whose conversation no longer exists.
        state.turn_log.clear();
        inner.emit(
            session_key,
            HubEvent::SessionReset(SessionReset {
                tag: SessionResetTag,
                session_key: session_key.to_owned(),
            }),
        );
    }

    // Inbound

    async fn receive(self: &Arc<Self>, connection_id: &str, frame: Frame) {
        let value = match decode_frame(frame) {
            Ok(value) => value,
            Err(message) => {
                self.error(connection_id, ErrorCode::BadRequest, &message, false);
                return;
            }
        };

        let message = match parse_client_message(value) {
            Ok(message) => message,
            Err(message) => {
                self.error(connection_id, ErrorCode::BadRequest, &message, false);
                return;
            }
        };

        self.dispatch(connection_id, message).await;
    }

    /// Exhaustive on purpose: a client message added without a handler is a
    /// compile error.
    async fn dispatch(self: &Arc<Self>, connection_id: &str, message: ClientMessage) {
        match message {
            ClientMessage::Ping(_) => {
                self.inner.lock().deliver(
                    connection_id,
                    &ServerMessage::Pong(PongEvent {
                        tag: PongTag,
                        server_time_ms: u64::try_from(self.clock.now_ms()).unwrap_or(0),
                    }),
                );
            }
            ClientMessage::UserMessage(message) => self.submit(connection_id, &message).await,
            ClientMessage::Regenerate(message) => self.regenerate(connection_id, &message).await,
            ClientMessage::Edit(message) => self.edit(connection_id, &message).await,
            ClientMessage::StopTurn(message) => {
                self.stop_turn(
                    connection_id,
                    &message.session_key,
                    message.turn_id.as_deref(),
                )
                .await;
            }
            ClientMessage::Steer(message) => self.steer(connection_id, message).await,
            ClientMessage::CompactSession(message) => self.compact(connection_id, &message),
            ClientMessage::StopJob(message) => {
                // A job that ended a moment ago is not an error: its result
                // is on its way.
                if let Some(jobs) = &self.jobs {
                    jobs.stop(&message.session_key, &message.id);
                }
            }
            ClientMessage::NewSession(message) => {
                {
                    let mut inner = self.inner.lock();
                    if let Some(connection) = inner.connections.get_mut(connection_id) {
                        // A `session.new` naming a workspace re-points this
                        // connection, so the conversation it is about to start
                        // lands there rather than in whatever the tab was opened
                        // with.
                        if message.workspace_id.is_some() {
                            connection.workspace_id.clone_from(&message.workspace_id);
                        }
                        // And the same for the agent it names. Without this the
                        // field was read off the frame and dropped: the
                        // connection's agent was only ever set at connect time,
                        // so the fallback when a turn is submitted could never
                        // see anything a client chose later. The web UI happens
                        // to resend it on every message, which is what hid it —
                        // a channel does not.
                        if message.agent_id.is_some() {
                            connection.agent_id.clone_from(&message.agent_id);
                        }
                    }
                }
                let key = message.session_key.unwrap_or_else(|| (self.new_id)());
                self.move_to(connection_id, &key).await;
            }
            ClientMessage::SwitchSession(message) => {
                self.move_to(connection_id, &message.session_key).await;
            }
            ClientMessage::ResumeSession(message) => {
                self.resume(
                    connection_id,
                    &message.session_key,
                    message.last_seq,
                    message.epoch.as_deref(),
                )
                .await;
            }
            ClientMessage::ConfigureSocket(message) => self.configure(connection_id, &message),
            ClientMessage::ToolApprove(message) => {
                // The frame names no session, so the sender's own decides
                // which conversation's call it answers.
                let Some(session_key) = self
                    .inner
                    .lock()
                    .connections
                    .get(connection_id)
                    .map(Connection::session_key)
                else {
                    return;
                };
                if let Some(rule) = &message.rule
                    && let Err(error) =
                        self.save_rule(&session_key, &message.call_id, message.approved, rule)
                {
                    self.error_for_call(connection_id, &message.call_id, &error);
                    return;
                }
                let answered = self.approvals.resolve(
                    &session_key,
                    &message.call_id,
                    message.approved,
                    message.scope,
                );
                // An unanswered `call_id` is the normal two-tab race, an
                // answer to a call whose turn was stopped, or a call in another
                // conversation. None is worth an error frame.
                if !answered {
                    tracing::debug!(call_id = %message.call_id, "approval answered too late");
                }
            }
        }
    }

    /// Accepts a user message: ack, queue, and start it if nothing is running.
    ///
    /// The ack carries the id the turn will run under. It is deliberately not
    /// the stored message's row id — a queued message has not been persisted
    /// yet, and an ack that waited for persistence would be an ack that waits
    /// for the turn in front of it to finish, which is the one moment the client
    /// needs it.
    async fn submit(self: &Arc<Self>, connection_id: &str, message: &UserMessageRequest) {
        {
            let mut inner = self.inner.lock();
            self.session(&mut inner, &message.session_key);
            if let Some(client_message_id) = message.client_message_id.as_deref() {
                let known = inner
                    .sessions
                    .peek(&message.session_key)
                    .and_then(|state| state.acked.get(client_message_id))
                    .cloned();
                if let Some(known) = known {
                    // A retry after a dropped socket. It is acked again, with
                    // the id the first attempt got and no second turn queued —
                    // the ack is idempotent because the client keys on the
                    // message id, and re-acking is what tells a reconnecting tab
                    // its message did land.
                    tracing::debug!(
                        session_key = %message.session_key,
                        client_message_id,
                        "duplicate client message id, not re-queued"
                    );
                    inner.emit(
                        &message.session_key,
                        HubEvent::MessageAck(MessageAck {
                            tag: MessageAckTag,
                            session_key: message.session_key.clone(),
                            message_id: known,
                            client_message_id: Some(client_message_id.to_owned()),
                        }),
                    );
                    return;
                }
            }
        }

        if message.content.is_empty() && message.attachments.is_empty() {
            self.error(
                connection_id,
                ErrorCode::BadRequest,
                "Message is empty",
                false,
            );
            return;
        }

        // The same re-pointing a `session.new` does, for a tab that never sent
        // one: it is what decides where a session with no row is created, and
        // a session that has one ignores it.
        if let Some(workspace_id) = &message.workspace_id
            && let Some(connection) = self.inner.lock().connections.get_mut(connection_id)
        {
            connection.workspace_id = Some(workspace_id.clone());
        }

        // A nearly full session is summarised first. The message waits in its
        // queue under the claim, so it moves with the conversation and runs
        // first in the new session, or here if the summary fails.
        let compacting = self.needs_compacting(&message.session_key).await
            && self.begin_rewind(&message.session_key);
        self.enqueue(
            connection_id,
            &message.session_key,
            to_content(&message.content, &message.attachments),
            message.client_message_id.clone(),
            message.agent_id.clone(),
        )
        .await;
        if compacting {
            let hub = Arc::clone(self);
            let session_key = message.session_key.clone();
            tokio::spawn(async move { hub.compact_for_message(&session_key).await });
        }
    }

    /// The queue rules, in the one place that has them.
    ///
    /// Submit, regenerate, edit and a steer no turn reads all end here. That
    /// is exactly why this is one method: the depth cap, the ack and the
    /// drain-or-queue decision are the contract a client renders against, and
    /// a copy each would be a chance for a retry path to behave unlike the
    /// path it retries.
    async fn enqueue(
        self: &Arc<Self>,
        connection_id: &str,
        session_key: &str,
        content: Content,
        client_message_id: Option<String>,
        agent_id: Option<String>,
    ) {
        let queued = {
            let mut inner = self.inner.lock();
            self.session(&mut inner, session_key);
            let depth = self.waiting(&inner, session_key);
            if depth >= self.max_queue_depth {
                drop(inner);
                self.refuse_full(connection_id, depth, client_message_id);
                return;
            }
            let route = route_for(&inner, connection_id, agent_id);
            self.push_turn(
                &mut inner,
                connection_id,
                session_key,
                content,
                client_message_id,
                route,
                None,
            )
        };

        if queued {
            self.announce_status(session_key).await;
        } else {
            self.drain(session_key);
        }
    }

    /// Answers a message or steer the session has no room for, naming it so
    /// the sender's bubble stops waiting for an ack that will not come.
    fn refuse_full(&self, connection_id: &str, depth: usize, client_message_id: Option<String>) {
        self.inner.lock().deliver(
            connection_id,
            &ServerMessage::Error(ErrorEvent {
                tag: ErrorTag,
                code: ErrorCode::SessionBusy,
                message: format!(
                    "This session already has {depth} messages waiting. Let it catch up."
                ),
                retryable: true,
                turn_id: None,
                call_id: None,
                client_message_id,
            }),
        );
    }

    /// Queues a turn and acks it, under the caller's lock. Says whether a turn
    /// is running, in which case the new one waits behind it.
    fn push_turn(
        &self,
        inner: &mut HubInner,
        connection_id: &str,
        session_key: &str,
        content: Content,
        client_message_id: Option<String>,
        route: SteerRoute,
        continuation: Option<Continuation>,
    ) -> bool {
        let id = (self.new_id)();

        if let Some(state) = inner.sessions.get_mut(session_key) {
            if let Some(client_message_id) = client_message_id.as_ref() {
                state.acked.insert(client_message_id.clone(), id.clone());
                while state.acked.len() > MAX_TRACKED_CLIENT_MESSAGE_IDS {
                    state.acked.shift_remove_index(0);
                }
            }
            state.queue.push_back(QueuedTurn {
                id: id.clone(),
                content,
                agent_id: route.agent_id,
                channel: route.channel,
                workspace_id: route.workspace_id,
                connection_id: connection_id.to_owned(),
                continuation,
            });
        }

        inner.emit(
            session_key,
            HubEvent::MessageAck(MessageAck {
                tag: MessageAckTag,
                session_key: session_key.to_owned(),
                message_id: id,
                client_message_id,
            }),
        );

        let running = inner
            .sessions
            .peek(session_key)
            .is_some_and(|state| state.running.is_some());
        if running {
            let depth = inner
                .sessions
                .peek(session_key)
                .map_or(0, |state| state.queue.len());
            inner.emit(
                session_key,
                HubEvent::MessageQueued(MessageQueued {
                    tag: MessageQueuedTag,
                    session_key: session_key.to_owned(),
                    queue_depth: depth as u64,
                }),
            );
        }
        running
    }

    /// Re-runs a turn, discarding the answer it produced.
    ///
    /// The guard order is the design, not decoration. **The unconfigured check
    /// comes before the truncation**: discovering there is no model *after*
    /// deleting the answer would destroy what the user had and give nothing
    /// back, and it is the one ordering mistake here that is not recoverable.
    async fn regenerate(self: &Arc<Self>, connection_id: &str, message: &RegenerateMessage) {
        if matches!((self.loop_for)(None), Ok(None)) {
            self.error(
                connection_id,
                ErrorCode::NotConfigured,
                NO_MODEL_MESSAGE,
                false,
            );
            return;
        }

        if !self.begin_rewind(&message.session_key) {
            self.error(
                connection_id,
                ErrorCode::SessionBusy,
                "A turn is running on this session. Stop it, then try again.",
                true,
            );
            return;
        }

        let store = Arc::clone(&self.store);
        let key = message.session_key.clone();
        let seq = message.seq;
        // Lookup and truncation in one call, so nothing lands between them.
        let found = blocking(move || {
            let target = match seq {
                None => last_question(&store, &key),
                Some(seq) => message_at(&store, &key, seq),
            };
            Ok(target.and_then(|target| {
                // Read before the delete, because the delete is what removes
                // it.
                let rerun = match &target.message {
                    ChatMessage::User(user) => Rerun::Ask(user.content.clone()),
                    // One answer, not the whole turn: what came before it
                    // stays, and the loop carries on from there.
                    ChatMessage::Assistant(_) => Rerun::Continue {
                        question_seq: question_before(&store, &key, target.seq)?,
                    },
                    _ => return None,
                };
                Some((rerun, truncated(&store, &key, target.seq)))
            }))
        })
        .await
        .ok()
        .flatten();

        let Some((rerun, cut)) = found else {
            self.end_rewind(&message.session_key);
            self.error(
                connection_id,
                ErrorCode::BadRequest,
                "There is nothing to regenerate on this session.",
                false,
            );
            // Another tab's message may have queued behind the claim.
            self.drain(&message.session_key);
            return;
        };
        let after_seq = cut.as_ref().map(|(result, _)| result.seq);
        if let Some((result, tail)) = cut {
            self.announce_truncation(&message.session_key, result, tail);
        }
        let (content, continuation) = match rerun {
            Rerun::Ask(content) => (Content::Parts(content), None),
            Rerun::Continue { question_seq } => (
                Content::Parts(Vec::new()),
                Some(Continuation {
                    question_seq,
                    after_seq: after_seq.unwrap_or(question_seq),
                }),
            ),
        };
        self.rerun(
            connection_id,
            &message.session_key,
            content,
            // Forwarded exactly as an edit does. The rewind above deletes the
            // question and the loop appends it again, so the asking client is
            // showing an optimistic bubble in the gap; this is what the ack uses
            // to claim it.
            message.client_message_id.clone(),
            None,
            continuation,
        );
    }

    /// Queues a rewind's rerun ahead of whatever another tab sent while the
    /// claim was held, then releases the claim and starts it.
    ///
    /// Not through the depth cap: the history is already cut, and refusing
    /// now would leave the question deleted with nothing to answer it.
    fn rerun(
        self: &Arc<Self>,
        connection_id: &str,
        session_key: &str,
        content: Content,
        client_message_id: Option<String>,
        agent_id: Option<String>,
        continuation: Option<Continuation>,
    ) {
        {
            let mut inner = self.inner.lock();
            let route = route_for(&inner, connection_id, agent_id);
            self.push_turn(
                &mut inner,
                connection_id,
                session_key,
                content,
                client_message_id,
                route,
                continuation,
            );
            if let Some(state) = inner.sessions.get_mut(session_key) {
                if let Some(rerun) = state.queue.pop_back() {
                    state.queue.push_front(rerun);
                }
                state.rewinding = false;
            }
        }
        self.drain(session_key);
    }

    /// Messages waiting to run on a session: its queue, and each steer the
    /// running turn has not read, since an unread one runs as a turn of its own.
    fn waiting(&self, inner: &HubInner, session_key: &str) -> usize {
        inner
            .sessions
            .peek(session_key)
            .map_or(0, |state| state.queue.len())
            + self.steering.pending(session_key)
    }

    /// Hands a correction to the running turn, or runs it as the next one.
    ///
    /// Never silently dropped. With no turn to read it, it is an ordinary
    /// message under the same `clientMessageId`. Accepted, it is in the queue
    /// the hub closes when the turn ends, and whatever is left there runs next.
    /// So it counts against the queue bound from the start.
    async fn steer(self: &Arc<Self>, connection_id: &str, message: SteerMessage) {
        let id = message
            .client_message_id
            .clone()
            .unwrap_or_else(|| (self.new_id)());
        let key = message.session_key;
        {
            let mut inner = self.inner.lock();
            if let Some(sent) = message.client_message_id.as_deref() {
                let known = inner
                    .sessions
                    .peek(&key)
                    .and_then(|state| state.acked.get(sent))
                    .cloned();
                if let Some(known) = known {
                    // A resend after a dropped socket. One that ran as a turn
                    // is acked again, as a message is; one still queued, or
                    // already read, is answered by its `steer` frame.
                    if known != sent {
                        inner.emit(
                            &key,
                            HubEvent::MessageAck(MessageAck {
                                tag: MessageAckTag,
                                session_key: key.clone(),
                                message_id: known,
                                client_message_id: Some(sent.to_owned()),
                            }),
                        );
                    }
                    return;
                }
            }
            let running = inner
                .sessions
                .peek(&key)
                .is_some_and(|state| state.running.is_some());
            let depth = self.waiting(&inner, &key);
            if running && depth >= self.max_queue_depth {
                drop(inner);
                self.refuse_full(connection_id, depth, message.client_message_id);
                return;
            }
            // Under the hub lock, as the close at turn end is: a push either
            // lands before it and comes back from it, or is refused after.
            let route = route_for(&inner, connection_id, None);
            let accepted = running
                && self.steering.push(
                    &key,
                    SteeringMessage {
                        id: id.clone(),
                        content: message.content.clone(),
                        sender: connection_id.to_owned(),
                        route,
                        from: None,
                    },
                );
            if accepted {
                if let Some(state) = inner.sessions.get_mut(&key) {
                    state.acked.insert(id.clone(), id);
                    while state.acked.len() > MAX_TRACKED_CLIENT_MESSAGE_IDS {
                        state.acked.shift_remove_index(0);
                    }
                }
                return;
            }
        }
        self.enqueue(
            connection_id,
            &key,
            Content::Text(message.content),
            Some(id),
            None,
        )
        .await;
    }

    /// Replaces a message and re-runs from it. Same guards as a regenerate.
    async fn edit(self: &Arc<Self>, connection_id: &str, message: &EditMessage) {
        if matches!((self.loop_for)(None), Ok(None)) {
            self.error(
                connection_id,
                ErrorCode::NotConfigured,
                NO_MODEL_MESSAGE,
                false,
            );
            return;
        }

        if !self.begin_rewind(&message.session_key) {
            self.error(
                connection_id,
                ErrorCode::SessionBusy,
                "A turn is running on this session. Stop it, then try again.",
                true,
            );
            return;
        }

        let store = Arc::clone(&self.store);
        let key = message.session_key.clone();
        let seq = message.seq;
        let empty = message.content.is_empty() && message.attachments.is_empty();
        let outcome = blocking(move || {
            if user_message_at(&store, &key, seq).is_none() {
                return Ok(Edited::NotEditable);
            }
            if empty {
                return Ok(Edited::Empty);
            }
            let seq = i64::try_from(seq).unwrap_or(i64::MAX);
            Ok(Edited::Rewound(truncated(&store, &key, seq)))
        })
        .await
        .unwrap_or(Edited::NotEditable);

        match outcome {
            Edited::NotEditable => {
                self.end_rewind(&message.session_key);
                self.error(
                    connection_id,
                    ErrorCode::BadRequest,
                    "That message cannot be edited.",
                    false,
                );
                self.drain(&message.session_key);
                return;
            }
            Edited::Empty => {
                self.end_rewind(&message.session_key);
                self.error(
                    connection_id,
                    ErrorCode::BadRequest,
                    "Message is empty",
                    false,
                );
                self.drain(&message.session_key);
                return;
            }
            Edited::Rewound(Some((result, tail))) => {
                self.announce_truncation(&message.session_key, result, tail);
            }
            Edited::Rewound(None) => {}
        }
        self.rerun(
            connection_id,
            &message.session_key,
            to_content(&message.content, &message.attachments),
            message.client_message_id.clone(),
            message.agent_id.clone(),
            None,
        );
    }

    /// Claims a session for a rewind, or `false` when a turn is running or
    /// waiting, or another rewind is under way.
    ///
    /// A queued message would otherwise run against a history that is about
    /// to change underneath it. The claim holds across the store call, so a
    /// frame from another tab cannot start a turn in that gap either.
    fn begin_rewind(&self, session_key: &str) -> bool {
        let mut inner = self.inner.lock();
        self.session(&mut inner, session_key);
        let Some(state) = inner.sessions.get_mut(session_key) else {
            return false;
        };
        if state.running.is_some() || !state.queue.is_empty() || state.rewinding {
            return false;
        }
        state.rewinding = true;
        true
    }

    fn end_rewind(&self, session_key: &str) {
        if let Some(state) = self.inner.lock().sessions.get_mut(session_key) {
            state.rewinding = false;
        }
    }

    /// Summarises the conversation into a new session, on request.
    ///
    /// The summary runs on a task of its own: it can take a minute, and this
    /// connection's pings and its `turn.stop` must not wait behind it.
    fn compact(self: &Arc<Self>, connection_id: &str, message: &CompactSessionMessage) {
        if matches!((self.loop_for)(None), Ok(None)) {
            self.error(
                connection_id,
                ErrorCode::NotConfigured,
                NO_MODEL_MESSAGE,
                false,
            );
            return;
        }
        if !self.begin_rewind(&message.session_key) {
            self.error(
                connection_id,
                ErrorCode::SessionBusy,
                "A turn is running on this session. Stop it, then try again.",
                true,
            );
            return;
        }
        let hub = Arc::clone(self);
        let connection_id = connection_id.to_owned();
        let session_key = message.session_key.clone();
        let instructions = message.instructions.clone();
        tokio::spawn(async move {
            if let Err(error) = hub.compact_claimed(&session_key, instructions).await {
                hub.error(
                    &connection_id,
                    compaction_code(&error),
                    &error.message,
                    error.retryable,
                );
            }
        });
    }

    /// Summarises a claimed session into a new one and moves everything on it
    /// there, letting the claim go on every path.
    ///
    /// Messages that queued meanwhile move with it, in order, and run there
    /// first.
    async fn compact_claimed(
        self: &Arc<Self>,
        session_key: &str,
        instructions: Option<String>,
    ) -> Result<String> {
        let token = CancellationToken::new();
        if let Some(state) = self.inner.lock().sessions.get_mut(session_key) {
            state.compacting = Some(token.clone());
        }
        let new_key = continued_key(session_key, &(self.new_id)());
        let compacted = match self.runner_for(session_key).await {
            Ok(runner) => {
                let request = CompactRequest {
                    session_key: session_key.to_owned(),
                    new_key: new_key.clone(),
                    instructions,
                };
                runner.compact(&request, &token).await
            }
            Err(error) => Err(error),
        };

        let clients = {
            let mut inner = self.inner.lock();
            let mut waiting = VecDeque::new();
            let mut acked = IndexMap::new();
            let mut clients = Vec::new();
            if let Some(state) = inner.sessions.get_mut(session_key) {
                state.compacting = None;
                state.rewinding = false;
                if compacted.is_ok() {
                    waiting = std::mem::take(&mut state.queue);
                    acked = std::mem::take(&mut state.acked);
                    clients.clone_from(&state.clients);
                    // Measured before the summary, and true of nothing now.
                    state.usage = None;
                }
            }
            if let Err(error) = compacted {
                drop(inner);
                self.drain(session_key);
                return Err(error);
            }
            inner.emit(
                session_key,
                HubEvent::SessionCompacted(SessionCompacted {
                    tag: SessionCompactedTag,
                    session_key: session_key.to_owned(),
                    continued_key: new_key.clone(),
                }),
            );
            self.session(&mut inner, &new_key);
            if let Some(state) = inner.sessions.get_mut(&new_key) {
                state.queue.extend(waiting);
                // So a resend of a message that moved is acked, not run twice.
                state.acked.extend(acked);
            }
            clients
        };
        for client in clients {
            self.move_to(&client, &new_key).await;
        }
        self.drain(&new_key);
        Ok(new_key)
    }

    /// Whether a message about to run on this session should wait for it to
    /// be summarised first.
    ///
    /// Only an idle session is checked: a message queued behind a running turn
    /// runs where it is. A conversation the hub has no usage for yet, which is
    /// the first message after a restart, is left alone until a turn reports
    /// one.
    async fn needs_compacting(&self, session_key: &str) -> bool {
        let full = {
            let inner = self.inner.lock();
            inner.sessions.peek(session_key).is_some_and(|state| {
                state.running.is_none()
                    && state.queue.is_empty()
                    && !state.rewinding
                    && state.usage.is_some_and(|(used, window)| {
                        used.saturating_mul(100) >= window.saturating_mul(AUTO_COMPACT_PERCENT)
                    })
            })
        };
        if !full {
            return false;
        }
        let store = Arc::clone(&self.store);
        let key = session_key.to_owned();
        let origin = blocking(move || store.get_session(&key))
            .await
            .ok()
            .flatten()
            .map(|record| record.origin);
        let delegated = origin.as_deref().is_none_or(|origin| {
            origin == darkwire_protocol::automation::AUTOMATION_ORIGIN
                || origin == darkwire_protocol::subagent::SUBAGENT_ORIGIN
        });
        !delegated
            && self
                .runner_for(session_key)
                .await
                .is_ok_and(|runner| runner.auto_compact())
    }

    /// Summarises a session a message is waiting on, and says how it went.
    async fn compact_for_message(self: &Arc<Self>, session_key: &str) {
        match self.compact_claimed(session_key, None).await {
            Ok(new_key) => self.notice(
                &new_key,
                NoticeKind::Compacted,
                "This session was near the end of its context window, so it was \
                 summarised into this new one.",
            ),
            Err(error) => self.notice(
                session_key,
                NoticeKind::Compacted,
                &format!(
                    "This session is near the end of its context window and could not be \
                     summarised: {}",
                    error.message
                ),
            ),
        }
    }

    /// A notice about the session rather than about any turn on it.
    fn notice(&self, session_key: &str, kind: NoticeKind, message: &str) {
        self.inner.lock().emit(
            session_key,
            HubEvent::Agent(AgentEvent::from(Notice {
                tag: NoticeTag,
                kind,
                message: message.to_owned(),
                turn_id: None,
                call_id: None,
            })),
        );
    }

    /// The runner a turn on this session would run on.
    async fn runner_for(&self, session_key: &str) -> Result<Arc<dyn TurnRunner>> {
        let store = Arc::clone(&self.store);
        let key = session_key.to_owned();
        let stored = blocking(move || store.get_session(&key))
            .await
            .ok()
            .flatten()
            .and_then(|record| record.agent_id);
        let resolver = Arc::clone(&self.resolve_agent_id);
        let requested = agent_for_turn(stored.as_deref(), None, &|agent_id| {
            resolver(Some(agent_id)).miss.is_none()
        });
        let resolution = (self.resolve_agent_id)(requested.as_deref());
        (self.loop_for)(Some(&resolution.agent_id))?
            .ok_or_else(|| WireError::new(ErrorKind::Config, NO_MODEL_MESSAGE))
    }

    /// Says that a suffix of the conversation was dropped.
    fn announce_truncation(
        &self,
        session_key: &str,
        result: TruncateResult,
        tail: Vec<StoredMessage>,
    ) {
        let mut inner = self.inner.lock();
        // The turn the log was holding is part of what was just deleted. Cleared
        // before the event, so a resume racing it cannot be sent frames
        // describing messages that are no longer in the store.
        if let Some(state) = inner.sessions.get_mut(session_key) {
            state.turn_log.clear();
        }
        inner.emit(
            session_key,
            HubEvent::SessionTruncated(SessionTruncated {
                tag: SessionTruncatedTag,
                session_key: session_key.to_owned(),
                up_to_seq: u64::try_from(result.seq).unwrap_or(0),
                // The surviving tail, so a client rebuilds from this frame
                // rather than racing a refetch against the turn that is about to
                // start. Sequenced, so every other attached tab corrects itself
                // with no code of its own.
                messages: tail,
            }),
        );
    }

    // Turns

    /// Starts the next queued turn if the session is free.
    ///
    /// The session is marked busy here, under the same lock as the pop. The
    /// loop starts on another task, and a frame arriving before it would
    /// otherwise see an idle session and start a second turn beside it.
    fn drain(self: &Arc<Self>, session_key: &str) -> bool {
        let next = {
            let mut inner = self.inner.lock();
            let Some(state) = inner.sessions.get_mut(session_key) else {
                return false;
            };
            if state.running.is_some() || state.rewinding {
                return false;
            }
            let Some(next) = state.queue.pop_front() else {
                return false;
            };
            let token = CancellationToken::new();
            // Open before the turn exists, so a steer sent the moment it is
            // announced is accepted.
            self.steering.open(session_key);
            state.running = Some(RunningTurn {
                turn_id: next.id.clone(),
                token: token.clone(),
                connection_id: next.connection_id.clone(),
                // A continuation writes no question, so what the cut left is
                // final before its first step.
                committed: next
                    .continuation
                    .and_then(|continuation| u64::try_from(continuation.after_seq).ok()),
            });
            (next, token)
        };
        let (next, token) = next;
        let hub = Arc::clone(self);
        let key = session_key.to_owned();
        tokio::spawn(async move { hub.run_turn(key, next, token).await });
        true
    }

    /// Stops the running turn, or the one `turn_id` names.
    ///
    /// A named stop reaches only that turn: running, it is cancelled, and
    /// queued, it is withdrawn. A stop sent as one turn ends must not land on
    /// the next one to start.
    ///
    /// A connection with nobody on it (a scheduled run) may stop only what it
    /// submitted: its time limit is not a reason to cancel a turn somebody else
    /// started on a shared session. It also withdraws what it still has
    /// queued, since the run that asked for it has already given up.
    async fn stop_turn(&self, connection_id: &str, session_key: &str, turn_id: Option<&str>) {
        let withdrawn = {
            let mut inner = self.inner.lock();
            let unattended = inner
                .connections
                .get(connection_id)
                .is_some_and(|connection| connection.unattended);
            // A stop with nothing running is the user clicking as the turn
            // ends. Answering it with an error would be reporting a race as
            // a mistake.
            let Some(state) = inner.sessions.get_mut(session_key) else {
                return;
            };
            let before = state.queue.len();
            state.queue.retain(|turn| {
                let owned = !unattended || turn.connection_id == connection_id;
                let withdraw = match turn_id {
                    Some(id) => turn.id == id && owned,
                    // Unnamed, only an unattended run withdraws, and only its
                    // own.
                    None => unattended && owned,
                };
                !withdraw
            });
            if let Some(running) = state.running.as_ref()
                && turn_id.is_none_or(|id| running.turn_id == id)
                && (!unattended || running.connection_id == connection_id)
            {
                tracing::info!(
                    session_key = %state.key,
                    turn_id = %running.turn_id,
                    "turn stopped by client"
                );
                running.token.cancel();
            }
            if turn_id.is_none()
                && !unattended
                && let Some(compacting) = state.compacting.as_ref()
            {
                compacting.cancel();
            }
            state.queue.len() != before
        };
        if withdrawn {
            self.announce_status(session_key).await;
        }
    }

    /// Runs one turn to completion. Never fails outward.
    ///
    /// A turn this hub started is a turn this hub closes: if the loop fails
    /// instead of emitting `turn.end`, the client is holding an open turn it
    /// will render as a spinner forever, so the failure path emits both the
    /// error and the close.
    async fn run_turn(
        self: Arc<Self>,
        session_key: String,
        turn: QueuedTurn,
        token: CancellationToken,
    ) {
        let outcome = self.open_turn(&session_key, &turn, &token).await;
        // Closed before anything below acks a steer, so a client sees the turn
        // end first.
        if let Err(failure) = outcome {
            self.fail_turn(&session_key, &turn.id, &failure);
        }

        {
            let mut inner = self.inner.lock();
            // Only this turn's own marker. A close may have taken it already,
            // and whatever holds the slot now is somebody else's.
            let unread = match inner.sessions.get_mut(&session_key) {
                Some(state)
                    if state
                        .running
                        .as_ref()
                        .is_some_and(|running| running.turn_id == turn.id) =>
                {
                    state.running = None;
                    self.steering.close(&session_key)
                }
                _ => Vec::new(),
            };
            inner.changed();
            // Whatever the turn ended on, a steer it never read is still owed
            // an answer, so it runs next rather than vanishing with the turn.
            // Under the lock that took them, so the room each was counted
            // against when it was accepted cannot be taken in between.
            for steer in unread {
                let content = match steer.from {
                    Some(from) => Content::Delivered(steer.content, from),
                    None => Content::Text(steer.content),
                };
                self.push_turn(
                    &mut inner,
                    &steer.sender,
                    &session_key,
                    content,
                    Some(steer.id),
                    steer.route,
                    None,
                );
            }
        }
        // Others only: this session's status is still to be announced.
        self.inner.lock().evict(&session_key);
        // The next turn's own `turn.start` and status say the session is busy
        // again; announcing idle first would make a queue look like a gap.
        if !self.drain(&session_key) {
            self.announce_status(&session_key).await;
        }
    }

    /// The body of a turn, up to the point something goes wrong.
    ///
    /// The `Option<u64>` in the error is the `first_seq` the loop reported on
    /// `turn.start`, when it got that far: "did anyone see this turn open", which
    /// is what decides whether a failure can be closed at an address the client
    /// already holds.
    async fn open_turn(
        self: &Arc<Self>,
        session_key: &str,
        turn: &QueuedTurn,
        token: &CancellationToken,
    ) -> std::result::Result<(), TurnFailure> {
        // An id naming no runnable agent — deleted, switched off, or never real
        // — becomes the default agent rather than a refusal. A conversation must
        // not stop working because an agent it was bound to was deleted, and the
        // binding is left alone, so re-creating that agent silently restores it.
        let store = Arc::clone(&self.store);
        let key = session_key.to_owned();
        let stored = blocking(move || store.get_session(&key))
            .await
            .ok()
            .flatten()
            .and_then(|record| record.agent_id);
        let resolver = Arc::clone(&self.resolve_agent_id);
        let requested = agent_for_turn(stored.as_deref(), turn.agent_id.as_deref(), &|agent_id| {
            resolver(Some(agent_id)).miss.is_none()
        });
        let resolution = (self.resolve_agent_id)(requested.as_deref());
        self.announce_fallback(session_key, requested.as_deref(), &resolution);

        let runner = match (self.loop_for)(Some(&resolution.agent_id)) {
            // Not a missing agent any more — the resolver just ruled that out —
            // but an agent that exists and cannot be built, which is a real
            // fault. Reported on the frame that asked for it: the connection is
            // fine, and every other session on it keeps working.
            Err(error) => {
                return Err(TurnFailure {
                    error,
                    first_seq: None,
                });
            }
            Ok(None) => {
                // Not a failure of this turn so much as of the install. It is
                // reported where the turn would have been, and `turn.end` is
                // *not* emitted, because no turn ever started — a client that
                // saw one close would render an empty assistant message for a
                // request nothing ran.
                self.inner.lock().broadcast_to_session(
                    session_key,
                    &ServerMessage::Error(ErrorEvent {
                        tag: ErrorTag,
                        code: ErrorCode::NotConfigured,
                        message: NO_MODEL_MESSAGE.to_owned(),
                        retryable: false,
                        turn_id: Some(turn.id.clone()),
                        call_id: None,
                        client_message_id: None,
                    }),
                );
                return Ok(());
            }
            Ok(Some(runner)) => runner,
        };

        let mut running_turn = runner.run(
            TurnInput {
                session_key: session_key.to_owned(),
                content: turn.content.clone(),
                channel: Some(turn.channel.clone()),
                // The *resolved* id, so the loop that runs and the binding it
                // writes agree. Passing the frame's raw id would let a turn run
                // on the default while the loop recorded a session bound to an
                // agent that does not exist — the exact disagreement
                // `agent_for_turn` exists to prevent.
                //
                // Still conditional on the frame having named one at all: an
                // absent agent means "do not bind", and substituting the default
                // here would turn every unbound conversation into an
                // explicitly-bound one.
                agent_id: turn.agent_id.as_ref().map(|_| resolution.agent_id.clone()),
                workspace_id: turn.workspace_id.clone(),
                turn_id: Some(turn.id.clone()),
                chain: Vec::new(),
                root_session_key: None,
                // A turn a person started has no caller to inherit from.
                inherited_environment: None,
                continue_from: turn
                    .continuation
                    .map(|continuation| continuation.question_seq),
            },
            token,
        );
        let workspace = self.stored_workspace(session_key).await;

        {
            let mut inner = self.inner.lock();
            if let Some(running) = inner
                .sessions
                .get_mut(session_key)
                .and_then(|state| state.running.as_mut())
                .filter(|running| running.turn_id == turn.id)
            {
                // The handle's own token as well as the parent: a runner is
                // free to hand back one that is not a child of it.
                running.token = running_turn.token().clone();
            }
            let status = inner
                .sessions
                .peek(session_key)
                .map(|state| self.status_event(state, workspace));
            if let Some(status) = status {
                inner.emit(session_key, status);
            }
        }

        // Remembered so a failure below can close the turn at the same address
        // the client already has. The loop opens the turn before anything that
        // can fail, so in practice this is set whenever the loop ran at all.
        let mut opened: Option<u64> = None;
        while let Some(event) = running_turn.next_event().await {
            if let AgentEvent::Nested(darkwire_protocol::ws::NestedAgentEvent::TurnStart(start)) =
                &event
            {
                opened = start.first_seq;
            }
            self.forward(session_key, event);
        }

        match running_turn.finish().await {
            Ok(_) => Ok(()),
            Err(error) => Err(TurnFailure {
                error,
                first_seq: opened,
            }),
        }
    }

    /// Says out loud that the agent a session names is not the one running it.
    ///
    /// Every turn, not once. The fallback is re-decided each time — nothing is
    /// written to make it stick — so a notice that fired once would describe a
    /// state the operator could no longer see. It also matters that they see it:
    /// the default agent may allow tools the departed one did not, so this
    /// widens what the turn can do.
    ///
    /// Deliberately carries **no `turn_id`**. This is a statement about the
    /// conversation's binding rather than about anything the turn did, and the
    /// turn it would name has not started yet — a notice addressed to a turn the
    /// transcript has no item for is one the client silently drops.
    fn announce_fallback(
        &self,
        session_key: &str,
        requested: Option<&str>,
        resolution: &AgentResolution,
    ) {
        let Some(miss) = resolution.miss else {
            return;
        };
        let named = requested.unwrap_or(&resolution.agent_id);
        let running = &resolution.agent_id;
        let message = match miss {
            AgentMissReason::Disabled => format!(
                "This session runs on \"{named}\", which is switched off. Using \"{running}\" \
                 instead."
            ),
            AgentMissReason::Unknown => format!(
                "This session runs on \"{named}\", which no longer exists. Using \"{running}\" \
                 instead."
            ),
        };
        self.inner.lock().emit(
            session_key,
            HubEvent::Agent(AgentEvent::from(Notice {
                tag: NoticeTag,
                kind: NoticeKind::AgentFallback,
                message,
                turn_id: None,
                call_id: None,
            })),
        );
    }

    /// Closes a turn that failed.
    ///
    /// `opened` carries the `first_seq` the loop reported on `turn.start`, when
    /// it got that far. Restating it here is what keeps a failed turn re-runnable
    /// through a reconnect: the client reads the message's own `first_seq` or the
    /// turn's, so a replay that has lost the original `turn.start` out of the
    /// ring buffer would otherwise rebuild a turn with no address and offer no
    /// Regenerate.
    fn fail_turn(&self, session_key: &str, turn_id: &str, failure: &TurnFailure) {
        let TurnFailure { error, first_seq } = failure;
        let first_seq = *first_seq;

        if error.is_aborted() {
            // The loop normally emits `turn.end` with `aborted` itself; a
            // failure here means it unwound before it could, and the turn still
            // has to close.
            self.inner.lock().emit(
                session_key,
                HubEvent::Agent(AgentEvent::from(turn_end(
                    turn_id,
                    StopReason::Aborted,
                    first_seq,
                ))),
            );
            return;
        }

        // The same mapping the REST error handler uses, so one failure cannot be
        // a `provider_error` on a socket and a 500 with a different code on a
        // route. It also decides what is safe to say: an unexpected failure's
        // message was written for a backtrace, not for whoever is connected.
        let retryable = error.retryable;
        let resolved = resolve_error(clone_error(error), true);
        tracing::error!(session_key, turn_id, "turn failed");
        self.inner.lock().broadcast_to_session(
            session_key,
            &ServerMessage::Error(ErrorEvent {
                tag: ErrorTag,
                code: resolved.code,
                message: resolved.message.clone(),
                retryable,
                turn_id: Some(turn_id.to_owned()),
                call_id: None,
                client_message_id: None,
            }),
        );
        self.inner.lock().emit(
            session_key,
            HubEvent::Agent(AgentEvent::from(turn_end(
                turn_id,
                StopReason::Error,
                first_seq,
            ))),
        );
    }

    /// One turn event onto the wire.
    ///
    /// `error` is the only event the protocol leaves unsequenced — it is scoped
    /// to a connection or a turn rather than to a session's replayable history —
    /// so it broadcasts without a counter and never enters the ring.
    fn forward(&self, session_key: &str, event: AgentEvent) {
        if let AgentEvent::Nested(darkwire_protocol::ws::NestedAgentEvent::Error(body)) = event {
            self.inner
                .lock()
                .broadcast_to_session(session_key, &ServerMessage::Error(body));
            return;
        }
        self.inner.lock().emit(session_key, HubEvent::Agent(event));
    }

    // Sessions and replay

    /// Finds or creates a session's state, promoting it to most-recently-used.
    fn session(&self, inner: &mut HubInner, key: &str) {
        if inner.sessions.get_mut(key).is_some() {
            return;
        }
        let acked = inner.evicted_acks.pop(key).unwrap_or_default();
        inner.sessions.put(
            key.to_owned(),
            SessionState {
                key: key.to_owned(),
                seq: 0,
                epoch: self.next_epoch(),
                ring: ReplayBuffer::new(self.bounds.replay_frames, self.bounds.replay_bytes),
                turn_log: TurnLog::new(self.bounds.turn_log_bytes),
                clients: Vec::new(),
                queue: VecDeque::new(),
                running: None,
                acked,
                rewinding: false,
                compacting: None,
                usage: None,
                active_ms: self.clock.now_ms(),
            },
        );
        // Excluded from its own eviction: nothing has attached to it yet, so by
        // every measure of "idle" it is the best victim in the map — and
        // evicting the session a client is in the middle of opening would drop
        // the state that call is about to use.
        inner.evict(key);
    }

    /// Moves a connection onto another session and reports where it landed.
    ///
    /// A connection its transport has closed is not attached anywhere, so a
    /// switch it queued before closing cannot bring it back.
    async fn move_to(self: &Arc<Self>, connection_id: &str, session_key: &str) {
        {
            let mut inner = self.inner.lock();
            self.session(&mut inner, session_key);
            inner.attach(connection_id, session_key);
            inner.forget_told(connection_id);
        }
        self.announce_status(session_key).await;
        self.announce_approvals(session_key);
    }

    /// Attaches a client and sends what it missed.
    ///
    /// The attach and the choice of frames happen under one lock, and the
    /// frames are queued before the lock is let go, so no live frame reaches
    /// the connection ahead of its replay.
    ///
    /// Three answers. Covered by the ring: the frames after `last_seq`,
    /// `complete: true`. A fresh attach (`last_seq` 0) or a gap past the ring:
    /// `complete: false`, and the client fetches the stored history itself;
    /// if a turn is running and its log is whole, `resuming_turn_id` names it
    /// and the log's frames follow, since storage does not hold a turn that has
    /// not finished. A log that overran its budget holds a middle, and a middle
    /// over a stored history would render a turn that began halfway through,
    /// so then nothing follows.
    ///
    /// A socket with a view is covered when every frame it would be sent is
    /// still held, and is sent those only. One in the background is never sent
    /// the running turn's log: it would drop most of it.
    async fn resume(
        self: &Arc<Self>,
        connection_id: &str,
        session_key: &str,
        last_seq: u64,
        epoch: Option<&str>,
    ) {
        {
            let mut inner = self.inner.lock();
            self.session(&mut inner, session_key);
            inner.attach(connection_id, session_key);
            inner.forget_told(connection_id);
            let view = inner
                .connections
                .get(connection_id)
                .and_then(|connection| connection.view.as_ref())
                .map(|state| state.view);
            let Some(state) = inner.sessions.peek(session_key) else {
                return;
            };
            let same_epoch = epoch.is_none_or(|epoch| epoch == state.epoch);
            let complete = last_seq > 0
                && same_epoch
                && match &view {
                    None => state.ring.covers(last_seq),
                    Some(view) => state.ring.covers_for(last_seq, admitted(view)),
                };
            let background = view.is_some_and(|view| view.background);
            let resuming = if complete || background || !state.turn_log.complete() {
                None
            } else {
                state.turn_log.open_turn_id().map(str::to_owned)
            };
            let wanted =
                |frame: &ServerMessage| view.is_none_or(|view| admits(&view, classify(frame)));
            let frames: Vec<ServerMessage> = if complete {
                state.ring.after_matching(last_seq, wanted)
            } else if resuming.is_some() {
                state
                    .turn_log
                    .frames()
                    .iter()
                    .filter(|frame| wanted(frame))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            // Stamped with the current seq rather than a new one: a number no
            // other tab receives would leave a gap in their next resume.
            let replay = HubEvent::SessionReplay(SessionReplay {
                tag: SessionReplayTag,
                session_key: session_key.to_owned(),
                complete,
                resuming_turn_id: resuming.clone(),
                epoch: state.epoch.clone(),
            })
            .sequenced(state.seq);
            if !complete {
                tracing::info!(session_key, last_seq, resuming_turn_id = ?resuming, "resume outside the replay buffer");
            }
            // Re-sends, not new events: the same frames with the same `seq`.
            // Not counted against the live budget, which one replay may
            // legitimately exceed.
            for frame in std::iter::once(replay).chain(frames) {
                inner.send_viewed(connection_id, &mut Encoded::new(&frame), Budget::Replay);
            }
        }
        self.announce_status(session_key).await;
        self.announce_approvals(session_key);
    }

    /// Says where a session stands, with its workspace read fresh from the
    /// stored row before the hub is locked.
    async fn announce_status(&self, session_key: &str) {
        let workspace = self.stored_workspace(session_key).await;
        let mut inner = self.inner.lock();
        let Some(state) = inner.sessions.peek(session_key) else {
            return;
        };
        let event = self.status_event(state, workspace);
        inner.emit(session_key, event);
    }

    /// The status frame for a session. The jobs are read from the registry
    /// rather than kept here, so evicting a session's state cannot lose them.
    fn status_event(&self, state: &SessionState, workspace_id: Option<String>) -> HubEvent {
        HubEvent::SessionStatus(SessionStatus {
            tag: SessionStatusTag,
            session_key: state.key.clone(),
            busy: state.running.is_some(),
            queue_depth: state.queue.len() as u64,
            workspace_id,
            turn_id: state
                .running
                .as_ref()
                .map(|running| running.turn_id.clone()),
            jobs: self
                .jobs
                .as_ref()
                .map(|jobs| jobs.running(&state.key))
                .unwrap_or_default(),
        })
    }

    /// The workspace a session is bound to, or `None` before its first turn.
    async fn stored_workspace(&self, session_key: &str) -> Option<String> {
        let store = Arc::clone(&self.store);
        let key = session_key.to_owned();
        blocking(move || store.get_session(&key))
            .await
            .ok()
            .flatten()
            .map(|record| record.workspace_id)
    }

    /// Changes what a socket is sent, and says where its session stood when
    /// the change took effect.
    ///
    /// Under the hub's lock, so every frame up to the `socket.synced` went out
    /// under the old view and every frame after it under the new one.
    fn configure(&self, connection_id: &str, patch: &ConfigureSocketMessage) {
        let mut inner = self.inner.lock();
        let Some(key) = inner
            .connections
            .get(connection_id)
            .filter(|connection| !connection.closing)
            .map(Connection::session_key)
        else {
            return;
        };
        self.session(&mut inner, &key);
        let Some(connection) = inner.connections.get_mut(connection_id) else {
            return;
        };
        let current = connection
            .view
            .as_ref()
            .map_or_else(SocketView::default, |state| state.view);
        let view = accepted(current.patched(patch));
        match connection.view.as_mut() {
            Some(state) => state.view = view,
            None => connection.view = Some(ViewState::new(view)),
        }
        if window(&current) != window(&view) {
            inner.enqueue(connection_id, Item::Window(window(&view)), 0, Budget::Live);
        }
        let Some(state) = inner.sessions.peek(&key) else {
            return;
        };
        let synced = ServerMessage::SocketSynced(Sequenced {
            seq: state.seq,
            event: SocketSynced {
                tag: SocketSyncedTag,
                session_key: key.clone(),
                epoch: state.epoch.clone(),
                view,
            },
        });
        inner.deliver(connection_id, &synced);
    }

    /// A name for a session state no other state in any process has had.
    fn next_epoch(&self) -> String {
        format!(
            "{}.{}",
            self.boot,
            self.epochs.fetch_add(1, Ordering::Relaxed)
        )
    }

    // Outbound

    fn error(&self, connection_id: &str, code: ErrorCode, message: &str, retryable: bool) {
        self.inner.lock().deliver(
            connection_id,
            &ServerMessage::Error(ErrorEvent {
                tag: ErrorTag,
                code,
                message: message.to_owned(),
                retryable,
                turn_id: None,
                call_id: None,
                client_message_id: None,
            }),
        );
    }

    /// Saves the rule an approval carries, before the approval releases the
    /// call.
    ///
    /// A call no longer parked is the two-tab race, and saves nothing: the
    /// rule was chosen for a prompt that has gone. So is a call parked in
    /// another conversation than `session_key`.
    fn save_rule(
        &self,
        session_key: &str,
        call_id: &str,
        approved: bool,
        rule: &ExecRule,
    ) -> Result<()> {
        if !approved {
            return Err(WireError::new(
                ErrorKind::InvalidInput,
                "A rule can only be saved with an approval.",
            ));
        }
        let Some(request) = self.approvals.pending(session_key, call_id) else {
            return Ok(());
        };
        let Some(command) = &request.command else {
            return Err(WireError::new(
                ErrorKind::InvalidInput,
                format!("\"{}\" takes no command rules.", request.name),
            ));
        };
        let writer = self.rules.read().clone();
        let Some(writer) = writer else {
            return Err(WireError::new(
                ErrorKind::Internal,
                "This server cannot save rules.",
            ));
        };
        writer(&request.agent_id, command, rule)
    }

    /// An error answering one `tool.approve`, so the prompt it came from can
    /// show it.
    fn error_for_call(&self, connection_id: &str, call_id: &str, error: &WireError) {
        tracing::info!(call_id, err = %error.message, "approval rule refused");
        let code = match error.kind {
            ErrorKind::InvalidInput => ErrorCode::BadRequest,
            ErrorKind::Config => ErrorCode::ConfigInvalid,
            ErrorKind::NotFound => ErrorCode::NotFound,
            _ => ErrorCode::Internal,
        };
        self.inner.lock().deliver(
            connection_id,
            &ServerMessage::Error(ErrorEvent {
                tag: ErrorTag,
                code,
                message: error.message.clone(),
                retryable: false,
                turn_id: None,
                call_id: Some(call_id.to_owned()),
                client_message_id: None,
            }),
        );
    }

    /// Stops delivering to a connection and counting it, and keeps its record
    /// for the frames it queued before closing.
    fn leave(&self, connection_id: &str) {
        let mut inner = self.inner.lock();
        let Some(connection) = inner.connections.get_mut(connection_id) else {
            return;
        };
        connection.closing = true;
        let key = connection.session_key();
        inner.remove_client(&key, connection_id);
    }

    fn disconnect(&self, connection_id: &str) {
        let signed_in = {
            let mut inner = self.inner.lock();
            let signed_in = inner
                .connections
                .get(connection_id)
                .is_some_and(|connection| connection.login.is_some());
            inner.detach(connection_id);
            signed_in
        };
        if signed_in {
            self.expiry.rearm.notify_one();
        }
    }
}

impl HubInner {
    fn changed(&mut self) {
        self.changes = self.changes.wrapping_add(1);
    }

    /// Stamps the session's counter on an event and sends it everywhere it
    /// belongs.
    /// Emits `event` on every session somebody is in. See
    /// [`SessionHub::broadcast`] for why the others are skipped.
    fn emit_to_watched(&mut self, event: &HubEvent) {
        let keys: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, state)| !state.clients.is_empty())
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.emit(&key, event.clone());
        }
    }

    fn emit(&mut self, session_key: &str, event: HubEvent) {
        let now = self.clock.now_ms();
        let Some(state) = self.sessions.get_mut(session_key) else {
            return;
        };
        state.active_ms = now;
        state.seq += 1;
        let message = event.sequenced(state.seq);
        Self::account(state, &message);
        let Some(text) = encode(&message) else {
            return;
        };
        let bytes = text.len();
        // Sent before the ring takes it: a view needs the frame, not only its
        // bytes. Nothing can resume in between, since the lock is held.
        self.send_to_session(session_key, &mut Encoded::with_text(&message, text));
        if let Some(state) = self.sessions.peek_mut(session_key) {
            state.ring.push(message, bytes);
        }
        if self.bounds.retained_bytes > 0 && self.retained_bytes() > self.bounds.retained_bytes {
            self.evict(session_key);
        }
    }

    /// Replay rings and turn logs together. Summed when asked rather than
    /// kept as a running total, which every clear and overflow would have to
    /// keep honest.
    fn retained_bytes(&self) -> usize {
        self.sessions
            .iter()
            .map(|(_, state)| state.retained_bytes())
            .fold(0, usize::saturating_add)
    }

    /// Drops the state of sessions nobody is using, least recently used first:
    /// while there are more than the cap, while all of them hold more than
    /// their byte cap, and any that sat unused past the idle limit.
    ///
    /// Stops when nothing unused is left, which can leave the hub over a cap:
    /// the alternative is dropping the replay ring of a conversation someone
    /// is watching, or killing a turn, to satisfy a number that exists to
    /// bound *idle* memory.
    ///
    /// Clears the approval gate under the hub's lock. The gate never takes the
    /// hub's lock while holding its own, so the order is hub, then gate.
    fn evict(&mut self, exclude: &str) {
        let now = self.clock.now_ms();
        loop {
            let crowded = self.sessions.len() > self.bounds.max_sessions
                || (self.bounds.retained_bytes > 0
                    && self.retained_bytes() > self.bounds.retained_bytes);
            let victim = self
                .sessions
                .iter()
                .rev()
                .find(|(key, state)| {
                    key.as_str() != exclude
                        && state.unused()
                        && (crowded || self.bounds.stale(now, state.active_ms))
                })
                .map(|(key, _)| key.clone());
            let Some(victim) = victim else {
                return;
            };
            if let Some(state) = self.sessions.pop(&victim)
                && !state.acked.is_empty()
            {
                self.evicted_acks.put(victim.clone(), state.acked);
            }
            self.approvals.clear_session(&victim);
            tracing::debug!(session_key = %victim, "evicted idle session state");
        }
    }

    /// What an emitted frame changes in its session's own state.
    fn account(state: &mut SessionState, message: &ServerMessage) {
        state.turn_log.push(message);
        if let ServerMessage::ContextUsage(usage) = message {
            state.usage = Some((
                usage.event.estimated_tokens,
                usage.event.context_window_tokens,
            ));
        }
        if let Some(running) = state.running.as_mut() {
            match message {
                // Only a turn that wrote a question moves the boundary here. A
                // continuation has none, and its boundary was set at the pop.
                ServerMessage::TurnStart(start) if start.event.turn_id == running.turn_id => {
                    if let Some(seq) = start.event.first_seq {
                        running.committed = Some(seq.saturating_sub(1));
                    }
                }
                ServerMessage::StepEnd(step) if step.event.turn_id == running.turn_id => {
                    running.committed = Some(step.event.last_seq);
                }
                _ => {}
            }
        }
    }

    fn broadcast_to_session(&mut self, session_key: &str, message: &ServerMessage) {
        self.send_to_session(session_key, &mut Encoded::new(message));
    }

    /// A copy of the list, because a failing send detaches the connection
    /// mid-loop.
    fn send_to_session(&mut self, session_key: &str, frame: &mut Encoded<'_>) {
        let Some(state) = self.sessions.peek(session_key) else {
            return;
        };
        let clients = state.clients.clone();
        for connection_id in clients {
            self.send_viewed(&connection_id, frame, Budget::Live);
        }
    }

    /// One frame to one connection, as its view has it.
    fn send_viewed(&mut self, connection_id: &str, frame: &mut Encoded<'_>, budget: Budget) {
        let Some(connection) = self
            .connections
            .get_mut(connection_id)
            .filter(|connection| !connection.closing)
        else {
            return;
        };
        let (text, coalescing) = match connection.view.as_mut() {
            None => (frame.plain(), false),
            Some(state) => {
                if !state.admits(frame.message) {
                    return;
                }
                (frame.for_view(&state.view), state.view.coalesce_ms > 0)
            }
        };
        let Some(text) = text else {
            return;
        };
        if coalescing && mergeable(frame.message) {
            let bytes = text.len();
            self.enqueue(
                connection_id,
                Item::Delta(Box::new(frame.message.clone())),
                bytes,
                budget,
            );
        } else {
            self.send_text(connection_id, text, budget);
        }
    }

    /// Lets a connection be sent the status and approvals it was last sent
    /// again, because it is rebuilding what it shows.
    fn forget_told(&mut self, connection_id: &str) {
        if let Some(state) = self
            .connections
            .get_mut(connection_id)
            .and_then(|connection| connection.view.as_mut())
        {
            state.forget();
        }
    }

    /// Puts a connection on `session_key`, off whatever session it was on.
    fn attach(&mut self, connection_id: &str, session_key: &str) {
        let Some(previous) = self
            .connections
            .get(connection_id)
            .filter(|connection| !connection.closing)
            .map(Connection::session_key)
        else {
            return;
        };
        let now = self.clock.now_ms();
        if let Some(state) = self.sessions.get_mut(session_key)
            && !state.clients.iter().any(|id| id == connection_id)
        {
            state.active_ms = now;
            state.clients.push(connection_id.to_owned());
        }
        // Counted in the new session first, so the old one emptying cannot
        // evict the state this connection is moving to.
        if previous != session_key {
            self.remove_client(&previous, connection_id);
            if let Some(connection) = self.connections.get(connection_id) {
                session_key.clone_into(&mut connection.session_key.lock());
            }
        }
    }

    fn deliver(&mut self, connection_id: &str, message: &ServerMessage) {
        self.send_viewed(connection_id, &mut Encoded::new(message), Budget::Live);
    }

    fn send_text(&mut self, connection_id: &str, text: Arc<str>, budget: Budget) {
        let bytes = text.len();
        self.enqueue(
            connection_id,
            Item::Out(Outbound::Text(text)),
            bytes,
            budget,
        );
    }

    /// Queues one item for a connection, charged `bytes` to `budget`, and
    /// hangs up on it past the budget.
    fn enqueue(&mut self, connection_id: &str, item: Item, bytes: usize, budget: Budget) {
        let Some(connection) = self
            .connections
            .get(connection_id)
            .filter(|connection| !connection.closing)
        else {
            return;
        };
        let (counter, cap) = match budget {
            Budget::Live => (&connection.buffered, connection.max_buffered_bytes),
            Budget::Replay => (&connection.replayed, connection.max_replayed_bytes),
        };
        let buffered = counter.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if buffered > cap {
            tracing::warn!(
                connection_id,
                buffered,
                "connection fell too far behind, closing"
            );
            let _ = connection.tx.send((
                Item::Out(Outbound::Close(CLOSE_TRY_AGAIN_LATER)),
                0,
                Budget::Live,
            ));
            self.detach(connection_id);
            return;
        }
        if connection.tx.send((item, bytes, budget)).is_err() {
            self.detach(connection_id);
        }
    }

    /// Closes a connection with [`CLOSE_SIGNED_OUT`] and drops it.
    fn sign_out(&mut self, connection_id: &str) {
        if let Some(connection) = self.connections.get(connection_id) {
            let _ = connection.tx.send((
                Item::Out(Outbound::Close(CLOSE_SIGNED_OUT)),
                0,
                Budget::Live,
            ));
        }
        self.detach(connection_id);
    }

    /// Drops a connection. Idempotent.
    ///
    /// The session state stays: the case a replay buffer exists for is a tab
    /// that reloads, which is a disconnect followed by a reconnect a second
    /// later. Eviction is what eventually reclaims it.
    fn detach(&mut self, connection_id: &str) {
        let Some(connection) = self.connections.remove(connection_id) else {
            return;
        };
        self.changed();
        let key = connection.session_key();
        self.remove_client(&key, connection_id);
        tracing::debug!(connection_id, session_key = %key, "hub connection closed");
    }

    /// Takes a connection out of a session. The last one out is when the
    /// hub looks for state nobody is using.
    fn remove_client(&mut self, session_key: &str, connection_id: &str) {
        let now = self.clock.now_ms();
        let Some(state) = self.sessions.get_mut(session_key) else {
            return;
        };
        let before = state.clients.len();
        state.clients.retain(|id| id != connection_id);
        if state.clients.len() == before {
            return;
        }
        state.active_ms = now;
        if state.clients.is_empty() {
            self.evict("");
        }
    }
}

// Helpers

/// The expiry timer. Holds the hub weakly, so a dropped hub ends it.
async fn expire_logins(hub: Weak<SessionHub>, rearm: Arc<Notify>) {
    loop {
        let next = match hub.upgrade() {
            Some(hub) => hub.close_expired(),
            None => return,
        };
        match next {
            Some(wait) => {
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = rearm.notified() => {}
                }
            }
            None => rearm.notified().await,
        }
    }
}

/// Whether a frame counts against the connection's live budget.
#[derive(Debug, Clone, Copy)]
enum Budget {
    Live,
    /// A resume. Bounded by the ring and the turn log rather than by the
    /// socket's budget.
    Replay,
}

/// One frame and its encodings, each made once however many sockets need it.
struct Encoded<'a> {
    message: &'a ServerMessage,
    /// Empty until a socket needs it; `None` inside when it would not encode.
    plain: std::cell::OnceCell<Option<Arc<str>>>,
    /// Per clip limit and tool elision.
    viewed: Vec<(usize, bool, Option<Arc<str>>)>,
}

impl<'a> Encoded<'a> {
    fn new(message: &'a ServerMessage) -> Self {
        Encoded {
            message,
            plain: std::cell::OnceCell::new(),
            viewed: Vec::new(),
        }
    }

    fn with_text(message: &'a ServerMessage, text: Arc<str>) -> Self {
        Encoded {
            message,
            plain: std::cell::OnceCell::from(Some(text)),
            viewed: Vec::new(),
        }
    }

    /// The frame as a browser is sent it.
    fn plain(&mut self) -> Option<Arc<str>> {
        self.plain.get_or_init(|| encode(self.message)).clone()
    }

    /// The frame as `view` has it. Shares the plain bytes when the view
    /// changes nothing.
    fn for_view(&mut self, view: &SocketView) -> Option<Arc<str>> {
        let limit = usize::try_from(view.clip_chars).unwrap_or(usize::MAX);
        let elide = view.elide_tools && matches!(self.message, ServerMessage::ToolsChanged(_));
        if limit == 0 && !elide {
            return self.plain();
        }
        if let Some((_, _, text)) = self
            .viewed
            .iter()
            .find(|(at, elided, _)| *at == limit && *elided == elide)
        {
            return text.clone();
        }
        let text = if elide {
            encode(&without_tools(self.message))
        } else {
            self.clipped(limit)
        };
        self.viewed.push((limit, elide, text.clone()));
        text
    }

    fn clipped(&mut self, limit: usize) -> Option<Arc<str>> {
        let floor = usize::try_from(MIN_CLIP_CHARS).unwrap_or(usize::MAX);
        // Only frames carrying free-form JSON can be large through many short
        // strings; for the rest one pass is the answer.
        let arguments = matches!(
            self.message,
            ServerMessage::ToolCall(_)
                | ServerMessage::ToolApprovalRequest(_)
                | ServerMessage::Subagent(_)
        );
        let mut limit = limit;
        loop {
            let text = match clip_message(self.message, limit) {
                Some(clipped) => encode(&clipped),
                None => self.plain(),
            }?;
            if !arguments
                || limit <= floor
                || text.len() <= limit.saturating_mul(CLIPPED_FRAME_FACTOR)
            {
                return Some(text);
            }
            limit = (limit / 2).max(floor);
        }
    }
}

/// `tools.changed` with its definitions left out.
fn without_tools(message: &ServerMessage) -> ServerMessage {
    match message {
        ServerMessage::ToolsChanged(changed) => ServerMessage::ToolsChanged(Sequenced {
            seq: changed.seq,
            event: ToolsChanged {
                tag: changed.event.tag,
                tools: Vec::new(),
                elided: Some(true),
            },
        }),
        other => other.clone(),
    }
}

/// Eight random bytes, as hex. What makes an epoch unique across restarts.
fn boot_id() -> String {
    use std::fmt::Write as _;
    let mut bytes = [0u8; 8];
    OsRandom.fill(&mut bytes);
    bytes
        .iter()
        .fold(String::with_capacity(16), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// A frame as the transport writes it.
fn encode(message: &ServerMessage) -> Option<Arc<str>> {
    match serde_json::to_string(message) {
        Ok(text) => Some(Arc::from(text)),
        Err(error) => {
            // A frame this crate built that will not serialise is an invariant
            // failure, not a client problem; dropping it beats taking down the
            // socket that was about to receive it.
            tracing::error!(%error, "could not serialise a server frame");
            None
        }
    }
}

/// Where a turn a connection asks for runs: its channel, agent and workspace,
/// read now so the turn still runs as the sender after the sender has gone.
fn route_for(inner: &HubInner, connection_id: &str, agent_id: Option<String>) -> SteerRoute {
    match inner.connections.get(connection_id) {
        None => SteerRoute {
            channel: "web".to_owned(),
            agent_id,
            workspace_id: None,
        },
        Some(connection) => SteerRoute {
            channel: connection.channel.clone(),
            agent_id: agent_id.or_else(|| connection.agent_id.clone()),
            workspace_id: connection.workspace_id.clone(),
        },
    }
}

/// What an edit's store call found.
enum Edited {
    NotEditable,
    Empty,
    Rewound(Option<(TruncateResult, Vec<StoredMessage>)>),
}

/// The stored row at `seq`, if it is a message the user wrote.
fn user_message_at(
    store: &SessionStore,
    session_key: &str,
    seq: u64,
) -> Option<StoredMessageRecord> {
    let seq = i64::try_from(seq).unwrap_or(i64::MAX);
    let records = store
        .messages(
            session_key,
            &ReadMessages {
                after_seq: Some(seq - 1),
                before_seq: Some(seq + 1),
                ..ReadMessages::default()
            },
        )
        .ok()?;
    records
        .into_iter()
        .next()
        .filter(|record| matches!(record.message, ChatMessage::User(_)))
}

/// The stored row at `seq`, whoever wrote it.
fn message_at(store: &SessionStore, session_key: &str, seq: u64) -> Option<StoredMessageRecord> {
    let seq = i64::try_from(seq).unwrap_or(i64::MAX);
    store
        .messages(
            session_key,
            &ReadMessages {
                after_seq: Some(seq - 1),
                before_seq: Some(seq + 1),
                ..ReadMessages::default()
            },
        )
        .ok()?
        .into_iter()
        .next()
}

/// The question an assistant row at `seq` answers: the newest user row before
/// it that is not a steer.
fn question_before(store: &SessionStore, session_key: &str, seq: i64) -> Option<i64> {
    store
        .messages(
            session_key,
            &ReadMessages {
                before_seq: Some(seq),
                ..ReadMessages::default()
            },
        )
        .ok()?
        .into_iter()
        .rev()
        .find(|record| matches!(record.message, ChatMessage::User(_)) && !is_steer(&record.message))
        .map(|record| record.seq)
}

/// What a regenerate runs once the cut is made.
enum Rerun {
    /// The question again, which the loop writes back.
    Ask(Vec<ContentPart>),
    /// The loop carries on from history, answering the question at this seq.
    Continue { question_seq: i64 },
}

/// The question that started the most recent turn.
///
/// The *earliest* user row of that turn, not the latest: steering appends
/// user rows mid-turn under the same turn id, and the last of those is a
/// correction to the answer rather than the question that asked for it.
fn last_question(store: &SessionStore, session_key: &str) -> Option<StoredMessageRecord> {
    store.last_turn_question(session_key).ok()?
}

/// Drops the question at `seq` and everything after it, and reads the tail
/// that survives. `None` when the store refused.
///
/// **Minus one is load-bearing.** The loop appends the user message
/// unconditionally at the top of every turn, so truncating *to* `seq` and
/// then re-running would write the same question twice: once from history
/// and once from the loop. The question is deleted here and rewritten there.
fn truncated(
    store: &SessionStore,
    session_key: &str,
    seq: i64,
) -> Option<(TruncateResult, Vec<StoredMessage>)> {
    let result = store.truncate_after(session_key, seq - 1).ok()?;
    Some((result, tail(store, session_key)))
}

/// The last messages of a conversation, as a replay or a truncation reports
/// them.
fn tail(store: &SessionStore, session_key: &str) -> Vec<StoredMessage> {
    store
        .messages(
            session_key,
            &ReadMessages {
                limit: Some(RESUME_MESSAGE_LIMIT),
                from_end: true,
                ..ReadMessages::default()
            },
        )
        .unwrap_or_default()
        .into_iter()
        .map(to_stored_message)
        .collect()
}

/// Bytes from a socket, a JSON string, or a value someone already parsed.
fn decode_frame(frame: Frame) -> std::result::Result<serde_json::Value, String> {
    let text = match frame {
        Frame::Value(value) => return Ok(value),
        Frame::Text(text) => text,
        Frame::Binary(bytes) => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => return Err("Frame is not valid UTF-8".to_owned()),
        },
    };
    serde_json::from_str(&text).map_err(|_| "Frame is not valid JSON".to_owned())
}

/// A client message, or the first complaint short enough to put on a wire.
fn parse_client_message(value: serde_json::Value) -> std::result::Result<ClientMessage, String> {
    let message: ClientMessage = serde_path_to_error::deserialize(value).map_err(|error| {
        let path = error.path().to_string();
        if path.is_empty() || path == "." {
            "Frame did not match any client message".to_owned()
        } else {
            format!("{path}: {}", error.inner())
        }
    })?;
    // The schema's own bounds, which deserialisation does not check: an empty
    // session key parses as a string and addresses no conversation.
    if let Err(report) = garde::Validate::validate(&message) {
        if let Some((path, error)) = report.iter().next() {
            return Err(format!("{path}: {error}"));
        }
        return Err("Frame did not match any client message".to_owned());
    }
    Ok(message)
}

/// What the user sent, as the loop wants it.
///
/// A plain string when there is nothing but text — the common case.
///
/// Every attachment becomes a file part, with no branch on the MIME type. This
/// layer's job is to record *what was attached*, and a path does that for a
/// screenshot and a 200 MB archive alike; deciding what a model can be shown of
/// it needs bytes off the disk and belongs at request time, where the jail is.
/// Branching here is how images ended up carrying a signed URL that expired ten
/// minutes later and that no provider could resolve in the first place.
fn to_content(text: &str, attachments: &[Attachment]) -> Content {
    if attachments.is_empty() {
        return Content::Text(text.to_owned());
    }

    let mut parts: Vec<ContentPart> = Vec::new();
    if !text.is_empty() {
        parts.push(text_part(text));
    }
    for attachment in attachments {
        parts.push(file_part(
            attachment.path.clone(),
            attachment.mime_type.clone(),
            FileDetails {
                name: attachment.name.clone(),
                size_bytes: attachment.size_bytes,
            },
        ));
    }
    Content::Parts(parts)
}

/// A `turn.end` for a turn that did not emit its own.
///
/// `first_seq` is restated when the loop got far enough to report it, which is
/// what keeps a failed turn re-runnable through a reconnect: a replay that has
/// lost the original `turn.start` out of the ring would otherwise rebuild a turn
/// with no storage address and offer no Regenerate.
fn turn_end(turn_id: &str, stop_reason: StopReason, first_seq: Option<u64>) -> TurnEnd {
    TurnEnd {
        tag: TurnEndTag,
        turn_id: turn_id.to_owned(),
        stop_reason,
        usage: None,
        iterations: 0,
        elapsed_ms: None,
        generation_ms: None,
        generation_tokens: None,
        first_token_ms: None,
        first_seq,
        last_seq: None,
    }
}

/// A shallow copy of an error, for the one place that needs to both log it and
/// map it.
fn clone_error(error: &WireError) -> WireError {
    WireError::new(error.kind, error.message.clone())
        .with_retryable(error.retryable)
        .with_details(error.details.clone())
}

/// The wire spelling of an error code, re-exported for the transport's use.
pub fn error_code_str(code: ErrorCode) -> &'static str {
    code_str(code)
}
