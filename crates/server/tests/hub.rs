//! `SessionHub` — one session, many connections, one turn at a time.
//!
//! The hub's whole job is what happens *between* a turn's events — a second
//! message arriving mid-turn, a stop, a reload — so the turn here is
//! suspendable at any point rather than replayed from a fixed script.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use darkwire_agent::{AgentEvent, CompactRequest, SteeringQueue, TurnInput, TurnResult};
use darkwire_core::messages::Content;
use darkwire_core::messages::{AssistantOptions, assistant_message, user_message};
use darkwire_core::session_store::{AppendOptions, CreateSession, SessionRecord};
use darkwire_core::testkit::ManualClock;
use darkwire_core::{Clock, Database, ErrorKind, Result, SessionStore, SystemClock, WireError};
use darkwire_protocol::automation::AUTOMATION_ORIGIN;
use darkwire_protocol::messages::{
    ChatMessage, Delivered, DeliveredKind, DeliveredStatus, StopReason, Usage,
};
use darkwire_protocol::subagent::{SUBAGENT_METADATA_KEY, SUBAGENT_ORIGIN, SubagentLineage};
use darkwire_protocol::tools::{ApprovalScope, CommandPolicy, ToolRisk};
use darkwire_protocol::ws::{
    AssistantDelta, AssistantDeltaTag, ContextUsage, ContextUsageTag, ErrorCode, ErrorEvent,
    ErrorTag, NoticeKind, NoticeTag, NotificationTag, PROTOCOL_VERSION, ServerMessage, Steer,
    SteerEventTag, StepEnd, StepEndTag, ToolApprovalRequest, ToolApprovalRequestTag, TurnEnd,
    TurnEndTag, TurnStart, TurnStartTag,
};
use darkwire_providers::BoxFuture;
use darkwire_server::BackgroundJobs;
use darkwire_server::approvals::{HubApprovalGate, HubApprovalGateOptions};
use darkwire_server::auth_store::{Carried, Revocation};
use darkwire_server::hub::{
    AgentMissReason, AgentResolution, CLOSE_SIGNED_OUT, ConnectOptions, Frame, HubBounds,
    HubClient, HubEvent, Login, MAX_INBOUND_FRAMES, Outbound, Post, SessionHub, SessionHubOptions,
    TurnHandle, TurnRunner,
};
use futures::FutureExt as _;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(crate) const SESSION: &str = "web:1";

// A scripted turn

/// One `run()` call, driven from the test.
pub(crate) struct TurnControl {
    pub(crate) input: TurnInput,
    pub(crate) events: Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>,
    pub(crate) result: Mutex<Option<oneshot::Sender<Result<TurnResult>>>>,
    pub(crate) token: CancellationToken,
}

impl TurnControl {
    pub(crate) fn turn_id(&self) -> String {
        self.input
            .turn_id
            .clone()
            .unwrap_or_else(|| "unknown".to_owned())
    }

    pub(crate) fn emit(&self, event: impl Into<AgentEvent>) {
        if let Some(tx) = self.events.lock().as_ref() {
            let _ = tx.send(event.into());
        }
    }

    pub(crate) fn delta(&self, text: &str) {
        self.emit(AssistantDelta {
            tag: AssistantDeltaTag,
            turn_id: self.turn_id(),
            text: text.to_owned(),
        });
    }

    pub(crate) fn start(&self) {
        self.emit(TurnStart {
            clipped: Vec::new(),
            tag: TurnStartTag,
            session_key: self.input.session_key.clone(),
            turn_id: self.turn_id(),
            first_seq: None,
            agent_id: "default".to_owned(),
            model: "test-model".to_owned(),
            provider: "test".to_owned(),
            posted: None,
        });
    }

    /// Ends the turn the way the loop does: a `turn.end`, then the outcome.
    pub(crate) fn end(&self) {
        self.end_with(StopReason::Complete);
    }

    pub(crate) fn end_with(&self, stop_reason: StopReason) {
        self.emit(TurnEnd {
            tag: TurnEndTag,
            turn_id: self.turn_id(),
            stop_reason,
            usage: None,
            iterations: 1,
            elapsed_ms: None,
            generation_ms: None,
            generation_tokens: None,
            first_token_ms: None,
            first_seq: None,
            last_seq: None,
        });
        self.settle(Ok(TurnResult {
            turn_id: self.turn_id(),
            stop_reason,
            iterations: 1,
            usage: Usage::default(),
            text: String::new(),
        }));
    }

    /// Unwinds without a `turn.end`, which is what a loop that fails does.
    pub(crate) fn fail(&self, error: WireError) {
        self.settle(Err(error));
    }

    pub(crate) fn settle(&self, outcome: Result<TurnResult>) {
        *self.events.lock() = None;
        if let Some(tx) = self.result.lock().take() {
            let _ = tx.send(outcome);
        }
    }
}

struct ScriptedHandle {
    events: mpsc::UnboundedReceiver<AgentEvent>,
    result: Option<oneshot::Receiver<Result<TurnResult>>>,
    token: CancellationToken,
}

impl TurnHandle for ScriptedHandle {
    fn next_event(&mut self) -> BoxFuture<'_, Option<AgentEvent>> {
        Box::pin(self.events.recv())
    }

    fn token(&self) -> &CancellationToken {
        &self.token
    }

    fn finish(mut self: Box<Self>) -> BoxFuture<'static, Result<TurnResult>> {
        Box::pin(async move {
            while self.events.recv().await.is_some() {}
            match self.result.take() {
                Some(rx) => rx.await.unwrap_or_else(|_| Err(WireError::aborted("Turn"))),
                None => Err(WireError::aborted("Turn")),
            }
        })
    }
}

#[derive(Default)]
pub(crate) struct ScriptedRunner {
    pub(crate) turns: Mutex<Vec<Arc<TurnControl>>>,
    /// Where a compaction creates its session.
    pub(crate) store: Mutex<Option<Arc<SessionStore>>>,
    pub(crate) compactions: Mutex<Vec<CompactRequest>>,
    /// Fails the next compaction with this.
    pub(crate) refuse_compaction: Mutex<Option<WireError>>,
    /// Holds every compaction until notified.
    pub(crate) hold_compaction: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(crate) auto: std::sync::atomic::AtomicBool,
}

impl ScriptedRunner {
    pub(crate) fn turn(&self, index: usize) -> Arc<TurnControl> {
        self.turns
            .lock()
            .get(index)
            .cloned()
            .unwrap_or_else(|| panic!("no turn {index} has started"))
    }

    pub(crate) fn count(&self) -> usize {
        self.turns.lock().len()
    }
}

impl TurnRunner for ScriptedRunner {
    fn run(&self, input: TurnInput, _parent: &CancellationToken) -> Box<dyn TurnHandle> {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (result_tx, result_rx) = oneshot::channel();
        let token = CancellationToken::new();
        self.turns.lock().push(Arc::new(TurnControl {
            input,
            events: Mutex::new(Some(events_tx)),
            result: Mutex::new(Some(result_tx)),
            token: token.clone(),
        }));
        Box::new(ScriptedHandle {
            events: events_rx,
            result: Some(result_rx),
            token,
        })
    }

    fn compact<'a>(
        &'a self,
        request: &'a CompactRequest,
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<SessionRecord>> {
        Box::pin(async move {
            self.compactions.lock().push(request.clone());
            let hold = self.hold_compaction.lock().clone();
            if let Some(hold) = hold {
                tokio::select! {
                    () = hold.notified() => {}
                    () = token.cancelled() => return Err(WireError::aborted("Summary")),
                }
            }
            if let Some(error) = self.refuse_compaction.lock().take() {
                return Err(error);
            }
            let store = self.store.lock().clone().expect("a store");
            store.ensure_session(&request.new_key, CreateSession::default())
        })
    }

    fn auto_compact(&self) -> bool {
        self.auto.load(Ordering::SeqCst)
    }
}

// Harness

/// Every frame one connection was sent, plus the close code if it got one.
pub(crate) struct TestClient {
    pub(crate) client: HubClient,
    pub(crate) frames: Arc<Mutex<Vec<ServerMessage>>>,
    pub(crate) closed: Arc<Mutex<Option<u16>>>,
}

impl TestClient {
    pub(crate) fn frames(&self) -> Vec<ServerMessage> {
        self.frames.lock().clone()
    }

    pub(crate) fn types(&self) -> Vec<&'static str> {
        self.frames().iter().map(ServerMessage::tag).collect()
    }

    /// Frames of one type, which is what most assertions actually want.
    pub(crate) fn of(&self, tag: &str) -> Vec<ServerMessage> {
        self.frames()
            .into_iter()
            .filter(|frame| frame.tag() == tag)
            .collect()
    }

    /// Drops what has been asserted, so the next assertion reads a clean slate.
    pub(crate) fn reset(&self) {
        self.frames.lock().clear();
    }

    pub(crate) fn closed(&self) -> Option<u16> {
        *self.closed.lock()
    }

    pub(crate) fn send(&self, frame: serde_json::Value) {
        self.client.receive(Frame::Value(frame));
    }

    /// Waits until the frames satisfy `predicate`.
    ///
    /// A condition rather than a fixed number of yields: a turn crosses several
    /// tasks, and a count that passes on an idle machine fails on a loaded one.
    pub(crate) async fn until(&self, what: &str, predicate: impl Fn(&[ServerMessage]) -> bool) {
        for _ in 0..2_000 {
            if predicate(&self.frames()) {
                return;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("timed out waiting for {what}; saw {:?}", self.types());
    }

    pub(crate) async fn until_seen(&self, tag: &'static str) {
        self.until(tag, |frames| frames.iter().any(|f| f.tag() == tag))
            .await;
    }

    pub(crate) async fn until_count(&self, tag: &'static str, count: usize) {
        self.until(tag, |frames| {
            frames.iter().filter(|f| f.tag() == tag).count() >= count
        })
        .await;
    }
}

pub(crate) struct Harness {
    pub(crate) jobs: Option<BackgroundJobs>,
    pub(crate) hub: Arc<SessionHub>,
    pub(crate) runner: Arc<ScriptedRunner>,
    /// The queue the hub pushes steers into, as a loop would read it.
    pub(crate) steering: Arc<SteeringQueue>,
    pub(crate) store: Arc<SessionStore>,
    pub(crate) approvals: Arc<HubApprovalGate>,
    pub(crate) ids: Arc<AtomicU64>,
}

#[derive(Default)]
pub(crate) struct HarnessOptions {
    pub(crate) bounds: HubBounds,
    /// Agent ids an operator has configured, and whether each is enabled.
    pub(crate) agents: Vec<(&'static str, bool)>,
    pub(crate) max_queue_depth: Option<usize>,
    /// Overrides the loop resolver; `None` uses the scripted runner for every
    /// agent.
    pub(crate) unconfigured: bool,
    /// An agent id whose loop cannot be built.
    pub(crate) unbuildable: Option<&'static str>,
    /// The clock a login's expiry is read against. The host's when absent.
    pub(crate) clock: Option<Arc<dyn Clock>>,
    /// Gives the hub a background job registry.
    pub(crate) background: bool,
}

pub(crate) fn harness(options: &HarnessOptions) -> Harness {
    let db = Database::in_memory().unwrap();
    let store_ids = AtomicU64::new(0);
    let store = Arc::new(
        SessionStore::new(
            db,
            Arc::new(SystemClock),
            Box::new(move || format!("row-{}", store_ids.fetch_add(1, Ordering::SeqCst) + 1)),
        )
        .unwrap(),
    );
    let runner: Arc<ScriptedRunner> = Arc::new(ScriptedRunner::default());
    *runner.store.lock() = Some(Arc::clone(&store));
    let steering = Arc::new(SteeringQueue::new());
    let approvals = Arc::new(HubApprovalGate::new(HubApprovalGateOptions::default()));
    let ids = Arc::new(AtomicU64::new(0));

    let agents = options.agents.clone();
    let loop_runner = Arc::clone(&runner);
    let unconfigured = options.unconfigured;
    let unbuildable = options.unbuildable;
    let jobs = options
        .background
        .then(|| BackgroundJobs::new(Arc::new(SystemClock)));

    let hub = SessionHub::new(SessionHubOptions {
        bounds: options.bounds,
        store: Arc::clone(&store),
        approvals: Arc::clone(&approvals),
        loop_for: Arc::new(move |agent_id| {
            if unconfigured {
                return Ok(None);
            }
            if unbuildable.is_some() && agent_id == unbuildable {
                return Err(WireError::new(ErrorKind::Config, "no such provider"));
            }
            Ok(Some(Arc::clone(&loop_runner) as Arc<dyn TurnRunner>))
        }),
        // The real rule, read off the agents this harness was given, so a test
        // that deletes an agent sees exactly what a deployment would.
        resolve_agent_id: Arc::new(move |agent_id| {
            let id = agent_id.filter(|id| !id.is_empty()).unwrap_or("default");
            if id == "default" {
                return AgentResolution {
                    agent_id: id.to_owned(),
                    miss: None,
                };
            }
            match agents.iter().find(|(name, _)| *name == id) {
                Some((_, true)) => AgentResolution {
                    agent_id: id.to_owned(),
                    miss: None,
                },
                Some((_, false)) => AgentResolution {
                    agent_id: "default".to_owned(),
                    miss: Some(AgentMissReason::Disabled),
                },
                None => AgentResolution {
                    agent_id: "default".to_owned(),
                    miss: Some(AgentMissReason::Unknown),
                },
            }
        }),
        clock: options.clock.clone(),
        new_id: Some({
            let ids = Arc::clone(&ids);
            Arc::new(move || format!("id-{}", ids.fetch_add(1, Ordering::SeqCst) + 1))
        }),
        max_queue_depth: options.max_queue_depth,
        steering: Arc::clone(&steering),
        jobs: jobs.clone(),
    });

    Harness {
        jobs,
        hub,
        runner,
        steering,
        store,
        approvals,
        ids,
    }
}

impl Harness {
    pub(crate) fn connect(&self, options: ConnectOptions) -> TestClient {
        let (client, mut stream) = self.hub.connect(ConnectOptions {
            session_key: options.session_key.or_else(|| Some(SESSION.to_owned())),
            ..options
        });
        let frames = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&frames);
        let close_sink = Arc::clone(&closed);
        tokio::spawn(async move {
            while let Some(outbound) = stream.next().await {
                match outbound {
                    // The invariant this whole file exists to protect: every
                    // frame the hub emits is a `ServerMessage`. A field the loop
                    // renamed, or a `seq` the hub forgot to stamp, fails here
                    // rather than in a browser.
                    Outbound::Text(text) => {
                        let message: ServerMessage = serde_json::from_str(&text)
                            .unwrap_or_else(|error| panic!("not a ServerMessage: {error}: {text}"));
                        sink.lock().push(message);
                    }
                    Outbound::Close(code) => *close_sink.lock() = Some(code),
                }
            }
        });
        TestClient {
            client,
            frames,
            closed,
        }
    }

    pub(crate) fn plain(&self) -> TestClient {
        self.connect(ConnectOptions::default())
    }
}

/// A login that lapses at `expires_at_ms`.
fn login(id: &str, expires_at_ms: i64) -> Login {
    Login {
        id: id.to_owned(),
        expires_at_ms,
    }
}

/// Far enough out that no test reaches it.
const NEVER: i64 = i64::MAX;

pub(crate) fn user(session_key: &str, content: &str) -> serde_json::Value {
    json!({ "type": "user.message", "sessionKey": session_key, "content": content })
}

/// The `seq` of one frame, which every sequenced assertion reaches for.
fn seq(message: &ServerMessage) -> u64 {
    message
        .seq()
        .unwrap_or_else(|| panic!("{message:?} carries no seq"))
}

// Connections

#[tokio::test]
async fn greets_a_new_connection_with_the_protocol_version_and_where_the_session_is() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    let ServerMessage::Connected(connected) = &client.frames()[0] else {
        panic!("the first frame is the handshake");
    };
    assert_eq!(connected.session_key, SESSION);
    assert_eq!(connected.last_seq, 0);
    // No row and no workspace asked for: it is in none yet, and the client
    // keeps its own choice rather than being told `default`.
    assert_eq!(connected.workspace_id, None);
    // The version is a type, so a client built against another fails on the
    // handshake rather than three frames later.
    assert_eq!(
        serde_json::to_value(connected).unwrap()["protocolVersion"],
        json!(PROTOCOL_VERSION)
    );
}

#[tokio::test]
async fn greets_a_connection_to_a_running_turn_with_its_status() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    client.until_seen("turn.start").await;

    // A tab opened now never sees this turn start. Without the status it
    // shows no Stop and drops every frame for a turn storage says is over.
    let late = h.plain();
    late.until_seen("connected").await;
    late.until_seen("session.status").await;
    let frames = late.frames();
    let ServerMessage::Connected(connected) = &frames[0] else {
        panic!("the first frame is the handshake");
    };
    let ServerMessage::SessionStatus(status) = &frames[1] else {
        panic!("the status follows the handshake: {frames:?}");
    };
    assert!(status.event.busy);
    assert_eq!(status.event.turn_id, Some(turn.turn_id()));
    // Not a new event: the seq every other tab is already at.
    assert_eq!(seq(&frames[1]), connected.last_seq);
    turn.end();
}

#[tokio::test]
async fn greets_an_idle_session_with_the_handshake_alone() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    tokio::time::sleep(Duration::from_millis(5)).await;

    assert_eq!(client.types(), ["connected"]);
}

#[tokio::test]
async fn mints_a_session_key_when_the_client_does_not_name_one() {
    let h = harness(&HarnessOptions::default());
    let (client, _stream) = h.hub.connect(ConnectOptions::default());
    assert_eq!(client.session_key(), "id-2");
    assert_eq!(h.ids.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn answers_a_ping_on_the_connection_that_sent_it() {
    let h = harness(&HarnessOptions::default());
    let one = h.plain();
    let two = h.plain();
    one.until_seen("connected").await;
    two.until_seen("connected").await;
    one.reset();
    two.reset();

    one.send(json!({ "type": "ping" }));
    one.until_seen("pong").await;
    // Connection-level, so it carries no `seq` and reaches nobody else.
    assert_eq!(one.types(), ["pong"]);
    assert!(two.frames().is_empty());
}

#[tokio::test]
async fn reports_a_malformed_frame_instead_of_failing() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.client.receive(Frame::Text("not json".to_owned()));
    client.until_seen("error").await;
    let ServerMessage::Error(error) = &client.frames()[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(error.code, ErrorCode::BadRequest);

    client.reset();
    client.send(json!({ "type": "nonsense" }));
    client.until_seen("error").await;

    client.reset();
    // Parses as JSON and as the right variant, and still names no session.
    client.send(json!({ "type": "user.message", "sessionKey": "", "content": "hi" }));
    client.until_seen("error").await;
}

#[tokio::test]
async fn accepts_a_frame_that_arrives_as_bytes() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client
        .client
        .receive(Frame::Binary(br#"{"type":"ping"}"#.to_vec()));
    client.until_seen("pong").await;
}

#[tokio::test]
async fn detaches_a_connection_that_fell_too_far_behind_and_keeps_the_others() {
    // 1013 — "try again later" — because the session is fine and the connection
    // is not.
    let h = harness(&HarnessOptions::default());
    let slow = h.connect(ConnectOptions {
        max_buffered_bytes: Some(64),
        ..ConnectOptions::default()
    });
    let healthy = h.plain();
    healthy.until_seen("connected").await;

    h.hub.broadcast(&HubEvent::Agent(AgentEvent::from(
        darkwire_protocol::ws::Notice {
            tag: NoticeTag,
            kind: NoticeKind::Degraded,
            message: "x".repeat(256),
            turn_id: None,
            call_id: None,
        },
    )));

    for _ in 0..500 {
        if slow.closed().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(slow.closed(), Some(1013));
    // The healthy one still gets everything.
    healthy.until_seen("notice").await;
    assert_eq!(h.hub.watchers(SESSION), 1);
}

// Turns with nothing configured

#[tokio::test]
async fn answers_not_configured_and_never_opens_a_turn() {
    // A client that saw a turn close would render an empty assistant message
    // for a request nothing ran.
    let h = harness(&HarnessOptions {
        unconfigured: true,
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(user(SESSION, "hello"));
    client.until_seen("error").await;

    let ServerMessage::Error(error) = &client.of("error")[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(error.code, ErrorCode::NotConfigured);
    assert!(!error.retryable);
    assert!(!client.types().contains(&"turn.start"));
    assert!(!client.types().contains(&"turn.end"));
    assert_eq!(h.runner.count(), 0);
}

#[tokio::test]
async fn still_answers_a_ping_with_nothing_configured() {
    let h = harness(&HarnessOptions {
        unconfigured: true,
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();
    client.send(json!({ "type": "ping" }));
    client.until_seen("pong").await;
}

// Turns

#[tokio::test]
async fn acks_a_message_starts_a_turn_and_forwards_its_events_in_sequence() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(user(SESSION, "hello"));
    client.until_seen("message.ack").await;

    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    assert_eq!(turn.input.session_key, SESSION);
    assert_eq!(turn.input.channel.as_deref(), Some("web"));

    turn.start();
    turn.delta("hi ");
    turn.delta("there");
    turn.end();
    client.until_seen("turn.end").await;

    let types = client.types();
    assert_eq!(
        types
            .iter()
            .filter(|tag| **tag != "session.status")
            .copied()
            .collect::<Vec<_>>(),
        [
            "message.ack",
            "turn.start",
            "assistant.delta",
            "assistant.delta",
            "turn.end"
        ]
    );

    // One `seq` stream per session, strictly increasing, starting at 1.
    let seqs: Vec<u64> = client.frames().iter().map(seq).collect();
    assert_eq!(seqs[0], 1);
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1));
}

#[tokio::test]
async fn the_hub_only_stamps_and_never_transforms_a_turns_event() {
    // The claim `AgentEvent` + `seq` *is* `ServerMessage`. Forwarding a turn is
    // a counter and a broadcast, not a mapping table, so the frame the hub
    // broadcasts must equal the one the agent crate produces from the same
    // event and the same number.
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    // The status follows a store read that starts after the runner has the
    // turn, so a count of one does not mean it has arrived.
    client.until_seen("session.status").await;

    let representative: Vec<AgentEvent> = vec![
        AgentEvent::from(TurnStart {
            clipped: Vec::new(),
            tag: TurnStartTag,
            session_key: SESSION.to_owned(),
            turn_id: turn.turn_id(),
            first_seq: Some(7),
            agent_id: "default".to_owned(),
            model: "m".to_owned(),
            provider: "p".to_owned(),
            posted: None,
        }),
        AgentEvent::from(AssistantDelta {
            tag: AssistantDeltaTag,
            turn_id: turn.turn_id(),
            text: "chunk".to_owned(),
        }),
        AgentEvent::from(ToolApprovalRequest {
            clipped: Vec::new(),
            tag: ToolApprovalRequestTag,
            turn_id: turn.turn_id(),
            call_id: "call-1".to_owned(),
            name: "exec".to_owned(),
            args: json!({ "argv": ["ls"] }),
            risk: ToolRisk::Exec,
            expires_at_ms: 1_700_000_060_000,
            command: None,
        }),
        AgentEvent::from(darkwire_protocol::ws::Notice {
            tag: NoticeTag,
            kind: NoticeKind::Degraded,
            message: "note".to_owned(),
            turn_id: Some(turn.turn_id()),
            call_id: None,
        }),
    ];
    // From here on, every frame this connection sees is one of the four below:
    // the ack and status the submit produced have arrived and are cleared.
    client.reset();
    for event in &representative {
        turn.emit(event.clone());
    }
    client.until_count("assistant.delta", 1).await;
    client.until_seen("notice").await;

    let seen = client.frames();
    assert_eq!(seen.len(), representative.len());
    for (event, frame) in representative.iter().zip(seen) {
        let stamped = event.clone().sequenced(seq(&frame));
        assert_eq!(frame, stamped, "the hub added something of its own");
    }
    turn.end();
}

#[tokio::test]
async fn turns_every_attachment_into_a_file_part_whatever_its_type() {
    // A path does the job for a screenshot and a 200 MB archive alike; deciding
    // what a model can be shown of it needs bytes off the disk.
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(json!({
        "type": "user.message",
        "sessionKey": SESSION,
        "content": "look",
        "attachments": [
            { "mimeType": "image/png", "path": "shot.png", "name": "shot", "sizeBytes": 12 },
            { "mimeType": "application/zip", "path": "big.zip" },
        ],
    }));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let turn = h.runner.turn(0);
    let Content::Parts(parts) = &turn.input.content else {
        panic!("an attachment forces the parts form");
    };
    let parts = serde_json::to_value(parts).unwrap();
    let parts = parts.as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(parts[1]["type"], "file");
    assert_eq!(parts[1]["path"], "shot.png");
    assert_eq!(parts[2]["type"], "file");
    assert_eq!(parts[2]["mimeType"], "application/zip");
}

#[tokio::test]
async fn accepts_an_attachment_only_message_and_refuses_one_with_neither() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(json!({
        "type": "user.message",
        "sessionKey": SESSION,
        "content": "",
        "attachments": [{ "mimeType": "image/png", "path": "shot.png" }],
    }));
    client.until_seen("message.ack").await;

    client.reset();
    client.send(user(SESSION, ""));
    client.until_seen("error").await;
    let ServerMessage::Error(error) = &client.of("error")[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(error.message, "Message is empty");
}

#[tokio::test]
async fn queues_a_second_message_rather_than_running_two_turns_at_once() {
    // Two provider requests interleaving their writes into one history produces
    // a transcript no model can read and no user can explain.
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "first"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    h.runner.turn(0).start();
    client.until_seen("turn.start").await;
    client.reset();

    client.send(user(SESSION, "second"));
    client.until_seen("message.queued").await;
    assert_eq!(h.runner.count(), 1, "the second turn has not started");

    let ServerMessage::MessageQueued(queued) = &client.of("message.queued")[0] else {
        panic!("expected a queued frame");
    };
    assert_eq!(queued.event.queue_depth, 1);

    h.runner.turn(0).end();
    for _ in 0..500 {
        if h.runner.count() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(h.runner.count(), 2, "the queue drained when the turn ended");
}

#[tokio::test]
async fn queues_a_message_that_arrives_before_the_first_turn_has_started() {
    // Back to back, with nothing awaited between them: the first turn has been
    // popped off the queue but its loop has not started yet.
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "first"));
    client.send(user(SESSION, "second"));
    client.until_count("message.ack", 2).await;
    client.until_seen("message.queued").await;
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(h.runner.count(), 1, "one turn at a time");

    h.runner.turn(0).start();
    h.runner.turn(0).end();
    for _ in 0..500 {
        if h.runner.count() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(h.runner.count(), 2, "the second ran once the first ended");
    h.runner.turn(1).start();
    h.runner.turn(1).end();
}

#[tokio::test]
async fn an_unattended_stop_leaves_a_turn_it_did_not_submit_alone() {
    // A scheduled run's time limit on a shared session. It must not cancel the
    // operator's turn, and it withdraws its own message from the queue.
    let h = harness(&HarnessOptions::default());
    let operator = h.plain();
    operator.until_seen("connected").await;
    let run = h.connect(ConnectOptions {
        unattended: true,
        ..ConnectOptions::default()
    });
    run.until_seen("connected").await;

    operator.send(user(SESSION, "mine"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    h.runner.turn(0).start();
    operator.until_seen("turn.start").await;

    run.send(user(SESSION, "scheduled"));
    run.until_seen("message.queued").await;
    operator.reset();
    run.send(json!({ "type": "turn.stop", "sessionKey": SESSION }));
    // The withdrawn message is announced as a status with nothing queued.
    operator
        .until("an empty queue", |frames| {
            frames.iter().any(|frame| {
                matches!(frame, ServerMessage::SessionStatus(status)
                    if status.event.busy && status.event.queue_depth == 0)
            })
        })
        .await;
    assert!(
        !h.runner.turn(0).token.is_cancelled(),
        "the operator's turn is still running"
    );

    h.runner.turn(0).end();
    operator.until_seen("turn.end").await;
    operator
        .until("an idle status", |frames| {
            frames.iter().any(
                |frame| matches!(frame, ServerMessage::SessionStatus(status) if !status.event.busy),
            )
        })
        .await;
    assert_eq!(h.runner.count(), 1, "the withdrawn message never ran");
}

#[tokio::test]
async fn a_stop_sent_just_before_a_close_still_runs_as_the_connection_that_sent_it() {
    // What the scheduler does at its time limit: a stop, then a close. Were the
    // stop to run as nobody in particular, it would cancel the operator's turn
    // and leave the run's own message queued.
    let h = harness(&HarnessOptions::default());
    let operator = h.plain();
    operator.until_seen("connected").await;
    let run = h.connect(ConnectOptions {
        unattended: true,
        ..ConnectOptions::default()
    });
    run.until_seen("connected").await;

    operator.send(user(SESSION, "mine"));
    until_turns(&h, 1).await;
    h.runner.turn(0).start();
    operator.until_seen("turn.start").await;
    run.send(user(SESSION, "scheduled"));
    run.until_seen("message.queued").await;
    operator.reset();

    run.send(json!({ "type": "turn.stop", "sessionKey": SESSION }));
    run.client.close();
    assert_eq!(h.hub.watchers(SESSION), 1, "gone from the count at once");

    operator
        .until("an empty queue", |frames| {
            frames.iter().any(|frame| {
                matches!(frame, ServerMessage::SessionStatus(status)
                    if status.event.busy && status.event.queue_depth == 0)
            })
        })
        .await;
    assert!(!h.runner.turn(0).token.is_cancelled());
    h.runner.turn(0).end();
    operator.until_seen("turn.end").await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(h.runner.count(), 1, "the withdrawn message never ran");
}

#[tokio::test]
async fn a_message_queued_behind_a_failed_rewind_still_runs() {
    // Another tab's message lands while a regenerate holds the session, and
    // the regenerate then finds nothing to re-run.
    let h = harness(&HarnessOptions::default());
    let rewinding = h.plain();
    let asking = h.plain();
    rewinding.until_seen("connected").await;
    asking.until_seen("connected").await;

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let store = Arc::clone(&h.store);
        std::thread::spawn(move || {
            let guard = store.database().lock();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            drop(guard);
        })
    };
    locked_rx.recv().unwrap();

    rewinding.reset();
    rewinding.send(json!({ "type": "turn.regenerate", "sessionKey": SESSION, "seq": 99 }));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    asking.send(user(SESSION, "mine"));
    asking.until_seen("message.ack").await;
    assert_eq!(h.runner.count(), 0, "held behind the rewind");

    release_tx.send(()).unwrap();
    holder.join().unwrap();
    rewinding.until_seen("error").await;
    let ServerMessage::Error(error) = &rewinding.of("error")[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(
        error.message,
        "There is nothing to regenerate on this session."
    );
    until_turns(&h, 1).await;
    h.runner.turn(0).end();
}

#[tokio::test]
async fn a_regenerate_runs_before_a_message_sent_during_its_rewind() {
    let h = harness(&HarnessOptions::default());
    let rewinding = h.plain();
    let asking = h.plain();
    rewinding.until_seen("connected").await;
    asking.until_seen("connected").await;

    h.store
        .ensure_session(
            SESSION,
            darkwire_core::session_store::CreateSession::default(),
        )
        .unwrap();
    for message in [
        ChatMessage::User(user_message("the question")),
        ChatMessage::Assistant(assistant_message("an answer", AssistantOptions::default())),
    ] {
        h.store
            .append(SESSION, message, &AppendOptions::default())
            .unwrap();
    }

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let store = Arc::clone(&h.store);
        std::thread::spawn(move || {
            let guard = store.database().lock();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            drop(guard);
        })
    };
    locked_rx.recv().unwrap();

    rewinding.send(json!({ "type": "turn.regenerate", "sessionKey": SESSION }));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    asking.send(user(SESSION, "from another tab"));
    asking.until_seen("message.ack").await;

    release_tx.send(()).unwrap();
    holder.join().unwrap();
    until_turns(&h, 1).await;
    let text = |index: usize| {
        darkwire_core::text_of(&ChatMessage::User(darkwire_core::user_message(
            h.runner.turn(index).input.content.clone(),
        )))
    };
    assert_eq!(text(0), "the question");
    h.runner.turn(0).end();
    until_turns(&h, 2).await;
    assert_eq!(text(1), "from another tab");
    h.runner.turn(1).end();
}

#[tokio::test]
async fn regenerating_an_answer_mid_turn_continues_from_before_it() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    let turn = |id: &str| AppendOptions {
        turn_id: Some(id.to_owned()),
    };
    h.store
        .ensure_session(
            SESSION,
            darkwire_core::session_store::CreateSession::default(),
        )
        .unwrap();
    let question = h
        .store
        .append(
            SESSION,
            ChatMessage::User(user_message("read it")),
            &turn("t1"),
        )
        .unwrap();
    h.store
        .append(
            SESSION,
            ChatMessage::Assistant(assistant_message("step one", AssistantOptions::default())),
            &turn("t1"),
        )
        .unwrap();
    let second = h
        .store
        .append(
            SESSION,
            ChatMessage::Assistant(assistant_message("step two", AssistantOptions::default())),
            &turn("t1"),
        )
        .unwrap();

    client.reset();
    client.send(json!({ "type": "turn.regenerate", "sessionKey": SESSION, "seq": second.seq }));
    until_turns(&h, 1).await;

    // The answer and what follows it are gone, the question and the first
    // step stay, and the turn asks nothing new: it carries on from there.
    let left: Vec<String> = h
        .store
        .messages(
            SESSION,
            &darkwire_core::session_store::ReadMessages::default(),
        )
        .unwrap()
        .into_iter()
        .map(|row| darkwire_core::text_of(&row.message))
        .collect();
    assert_eq!(left, vec!["read it".to_owned(), "step one".to_owned()]);
    assert_eq!(h.runner.turn(0).input.continue_from, Some(question.seq));
    client.until_seen("session.truncated").await;

    // Everything the cut left is final, so a branch there works at once.
    let kept = u64::try_from(second.seq - 1).unwrap();
    assert!(h.hub.can_branch_at(SESSION, kept));
    assert!(!h.hub.can_branch_at(SESSION, kept + 1));
    // Its start names no question, and that must not move the boundary.
    let started = h.runner.turn(0);
    started.emit(TurnStart {
        clipped: Vec::new(),
        tag: TurnStartTag,
        session_key: SESSION.to_owned(),
        turn_id: started.turn_id(),
        first_seq: None,
        agent_id: "default".to_owned(),
        model: "test-model".to_owned(),
        provider: "test".to_owned(),
        posted: None,
    });
    client.until_seen("turn.start").await;
    assert!(h.hub.can_branch_at(SESSION, kept));
    started.end();
}

#[tokio::test]
async fn a_switch_queued_before_a_close_does_not_attach_it_again() {
    let h = harness(&HarnessOptions::default());
    let leaving = h.plain();
    let watching = h.connect(ConnectOptions {
        session_key: Some("web:2".to_owned()),
        ..ConnectOptions::default()
    });
    leaving.until_seen("connected").await;
    watching.until_seen("connected").await;

    leaving.send(json!({ "type": "session.switch", "sessionKey": "web:2" }));
    leaving.client.close();
    // The switch still announces where it would have landed.
    watching.until_seen("session.status").await;
    assert_eq!(h.hub.watchers("web:2"), 1);
    assert_eq!(h.hub.watchers(SESSION), 0);
}

#[tokio::test]
async fn a_slow_store_does_not_stall_another_sessions_stream() {
    // One session's frame waits on the database while another's turn keeps
    // streaming, because the store is read off the runtime and outside the
    // hub's lock.
    let h = harness(&HarnessOptions::default());
    let streaming = h.plain();
    let switching = h.connect(ConnectOptions {
        session_key: Some("web:2".to_owned()),
        ..ConnectOptions::default()
    });
    streaming.until_seen("connected").await;
    switching.until_seen("connected").await;
    streaming.send(user(SESSION, "go"));
    until_turns(&h, 1).await;
    h.runner.turn(0).start();
    streaming.until_seen("turn.start").await;

    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let store = Arc::clone(&h.store);
        let released = Arc::clone(&released);
        std::thread::spawn(move || {
            let guard = store.database().lock();
            locked_tx.send(()).unwrap();
            // Bounded, so a regression fails the assertion below rather than
            // hanging the suite.
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            released.store(true, Ordering::SeqCst);
            drop(guard);
        })
    };
    locked_rx.recv().unwrap();

    switching.reset();
    switching.send(json!({ "type": "session.switch", "sessionKey": "web:3" }));
    streaming.reset();
    h.runner.turn(0).delta("still flowing");
    streaming.until_seen("assistant.delta").await;
    assert!(
        !released.load(Ordering::SeqCst),
        "the delta arrived while the store was held"
    );
    assert!(
        switching.of("session.status").is_empty(),
        "the switch waits"
    );

    release_tx.send(()).unwrap();
    holder.join().unwrap();
    switching.until_seen("session.status").await;
    h.runner.turn(0).end();
}

#[tokio::test]
async fn an_unattended_connection_can_stop_the_turn_it_submitted() {
    // A scheduled run's time limit, which is the whole reason it sends a stop.
    let h = harness(&HarnessOptions::default());
    let run = h.connect(ConnectOptions {
        unattended: true,
        ..ConnectOptions::default()
    });
    run.until_seen("connected").await;

    run.send(user(SESSION, "scheduled"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    h.runner.turn(0).start();
    run.until_seen("turn.start").await;

    run.send(json!({ "type": "turn.stop", "sessionKey": SESSION }));
    // Frames run in order, so the pong says the stop has been handled.
    run.send(json!({ "type": "ping" }));
    run.until_seen("pong").await;
    assert!(h.runner.turn(0).token.is_cancelled());
    h.runner.turn(0).end_with(StopReason::Aborted);
}

#[tokio::test]
async fn refuses_a_message_past_the_queue_bound_with_session_busy() {
    let h = harness(&HarnessOptions {
        max_queue_depth: Some(2),
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "first"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    h.runner.turn(0).start();
    client.until_seen("turn.start").await;

    client.send(user(SESSION, "second"));
    client.until_count("message.queued", 1).await;
    client.send(user(SESSION, "third"));
    client.until_count("message.queued", 2).await;
    client.reset();

    client.send(user(SESSION, "fourth"));
    client.until_seen("error").await;
    let ServerMessage::Error(error) = &client.of("error")[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(error.code, ErrorCode::SessionBusy);
    assert!(error.retryable, "the client may try again later");
}

#[tokio::test]
async fn acks_a_retried_client_message_id_without_queueing_it_twice() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    let frame = json!({
        "type": "user.message",
        "sessionKey": SESSION,
        "content": "hello",
        "clientMessageId": "c1",
    });
    client.send(frame.clone());
    client.until_count("message.ack", 1).await;
    client.send(frame);
    client.until_count("message.ack", 2).await;

    let acks = client.of("message.ack");
    let ServerMessage::MessageAck(first) = &acks[0] else {
        panic!("expected an ack");
    };
    let ServerMessage::MessageAck(second) = &acks[1] else {
        panic!("expected an ack");
    };
    // Re-acked with the id the first attempt got, so a reconnecting tab learns
    // its message did land.
    assert_eq!(first.event.message_id, second.event.message_id);
    assert_eq!(second.event.client_message_id.as_deref(), Some("c1"));
    assert_eq!(h.runner.count(), 1, "no second turn was queued");
}

#[tokio::test]
async fn forwards_a_mid_turn_error_without_sequencing_it_and_still_closes_the_turn() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.emit(ErrorEvent {
        tag: ErrorTag,
        code: ErrorCode::ProviderError,
        message: "upstream said no".to_owned(),
        retryable: true,
        turn_id: Some(turn.turn_id()),
        call_id: None,
        client_message_id: None,
    });
    turn.end();
    client.until_seen("turn.end").await;

    let ServerMessage::Error(error) = &client.of("error")[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(error.message, "upstream said no");
    // Unsequenced: it is scoped to a turn, not to the session's replayable
    // history, so it never entered the ring.
    assert!(error.turn_id.is_some());
    assert!(client.types().contains(&"turn.end"));
}

#[tokio::test]
async fn aborts_the_running_turn_on_turn_stop_and_ignores_a_stop_with_nothing_running() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    // A stop with nothing running is the user clicking as the turn ends.
    client.reset();
    client.send(json!({ "type": "turn.stop", "sessionKey": SESSION }));
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(client.frames().is_empty());

    client.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    client.until_seen("turn.start").await;

    client.send(json!({ "type": "turn.stop", "sessionKey": SESSION }));
    for _ in 0..500 {
        if turn.token.is_cancelled() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        turn.token.is_cancelled(),
        "the turn's own token is what fires"
    );

    // The loop normally answers a stop by ending the turn itself.
    turn.end_with(StopReason::Aborted);
    client.until_seen("turn.end").await;
    assert!(!h.hub.busy(SESSION), "the session is usable again");
}

#[tokio::test]
async fn a_branch_may_copy_what_a_running_turn_has_finished_and_nothing_after() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    assert!(
        h.hub.can_branch_at(SESSION, 99),
        "an idle session branches anywhere"
    );

    client.send(user(SESSION, "go"));
    until_turns(&h, 1).await;
    let turn = h.runner.turn(0);
    assert!(
        !h.hub.can_branch_at(SESSION, 1),
        "nothing is known before turn.start"
    );

    turn.emit(TurnStart {
        clipped: Vec::new(),
        tag: TurnStartTag,
        session_key: SESSION.to_owned(),
        turn_id: turn.turn_id(),
        first_seq: Some(5),
        agent_id: "default".to_owned(),
        model: "test-model".to_owned(),
        provider: "test".to_owned(),
        posted: None,
    });
    client.until_seen("turn.start").await;
    assert!(
        h.hub.can_branch_at(SESSION, 4),
        "the turns before this one are final"
    );
    assert!(
        !h.hub.can_branch_at(SESSION, 5),
        "its question has no answer yet"
    );

    turn.emit(StepEnd {
        tag: StepEndTag,
        turn_id: turn.turn_id(),
        first_seq: 6,
        last_seq: 7,
        stats: darkwire_protocol::StepStats::default(),
        created_at_ms: 0,
        turn_elapsed_ms: 10,
    });
    client.until_seen("step.end").await;
    assert!(h.hub.can_branch_at(SESSION, 7), "a finished step is final");
    assert!(!h.hub.can_branch_at(SESSION, 8), "the step after it is not");

    turn.end();
    client.until_seen("session.status").await;
    for _ in 0..500 {
        if !h.hub.busy(SESSION) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(h.hub.can_branch_at(SESSION, 99), "idle again");
}

/// Waits until the runner has been asked for `count` turns.
pub(crate) async fn until_turns(h: &Harness, count: usize) {
    for _ in 0..2_000 {
        if h.runner.count() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the runner never reached {count} turns");
}

/// The id the hub acked the `index`th message with.
fn acked_id(client: &TestClient, index: usize) -> String {
    let ServerMessage::MessageAck(ack) = &client.of("message.ack")[index] else {
        panic!("expected an ack");
    };
    ack.event.message_id.clone()
}

#[tokio::test]
async fn a_stop_naming_a_finished_turn_leaves_the_next_one_running() {
    // The user clicks Stop as the first turn ends and the queued one starts.
    // The frame names the turn they were looking at, and that one is gone.
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "first"));
    until_turns(&h, 1).await;
    h.runner.turn(0).start();
    client.send(user(SESSION, "second"));
    client.until_seen("message.queued").await;

    let first = h.runner.turn(0).turn_id();
    h.runner.turn(0).end();
    until_turns(&h, 2).await;
    h.runner.turn(1).start();
    client.until_count("turn.start", 2).await;

    client.send(json!({ "type": "turn.stop", "sessionKey": SESSION, "turnId": first }));
    client.send(json!({ "type": "ping" }));
    client.until_seen("pong").await;
    assert!(
        !h.runner.turn(1).token.is_cancelled(),
        "a stop for the first turn does not reach the second"
    );

    let second = h.runner.turn(1).turn_id();
    client.reset();
    client.send(json!({ "type": "turn.stop", "sessionKey": SESSION, "turnId": second }));
    client.send(json!({ "type": "ping" }));
    client.until_seen("pong").await;
    assert!(h.runner.turn(1).token.is_cancelled());
    h.runner.turn(1).end_with(StopReason::Aborted);
}

#[tokio::test]
async fn a_stop_naming_a_queued_turn_withdraws_it_and_leaves_the_running_one() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "first"));
    until_turns(&h, 1).await;
    h.runner.turn(0).start();
    client.until_seen("turn.start").await;
    client.send(user(SESSION, "second"));
    client.until_seen("message.queued").await;
    let queued = acked_id(&client, 1);
    client.reset();

    client.send(json!({ "type": "turn.stop", "sessionKey": SESSION, "turnId": queued }));
    client
        .until("an empty queue", |frames| {
            frames.iter().any(|frame| {
                matches!(frame, ServerMessage::SessionStatus(status)
                    if status.event.busy && status.event.queue_depth == 0)
            })
        })
        .await;
    assert!(!h.runner.turn(0).token.is_cancelled());

    h.runner.turn(0).end();
    client
        .until("an idle status", |frames| {
            frames.iter().any(
                |frame| matches!(frame, ServerMessage::SessionStatus(status) if !status.event.busy),
            )
        })
        .await;
    assert_eq!(h.runner.count(), 1, "the withdrawn message never ran");
}

// Revoked logins

#[tokio::test]
async fn closes_only_the_connections_a_revoked_login_opened() {
    let h = harness(&HarnessOptions::default());
    let revoked = h.connect(ConnectOptions {
        auth_session: Some(login("login-a", NEVER)),
        ..ConnectOptions::default()
    });
    let other = h.connect(ConnectOptions {
        auth_session: Some(login("login-b", NEVER)),
        ..ConnectOptions::default()
    });
    // Authentication off, or the scheduler's own connection.
    let anonymous = h.plain();
    for client in [&revoked, &other, &anonymous] {
        client.until_seen("connected").await;
    }

    h.hub
        .revoke(&Revocation::Sessions(vec!["login-a".to_owned()]));
    revoked
        .until("the close", |_| revoked.closed().is_some())
        .await;
    assert_eq!(revoked.closed(), Some(CLOSE_SIGNED_OUT));
    assert_eq!(other.closed(), None);
    assert_eq!(anonymous.closed(), None);
    assert_eq!(h.hub.watchers(SESSION), 2, "the revoked one detached");
}

#[tokio::test]
async fn a_password_change_keeps_the_callers_connections_under_its_new_login() {
    let h = harness(&HarnessOptions::default());
    let caller = h.connect(ConnectOptions {
        auth_session: Some(login("old", NEVER)),
        ..ConnectOptions::default()
    });
    let elsewhere = h.connect(ConnectOptions {
        auth_session: Some(login("stolen", NEVER)),
        ..ConnectOptions::default()
    });
    let anonymous = h.plain();
    for client in [&caller, &elsewhere, &anonymous] {
        client.until_seen("connected").await;
    }

    h.hub.revoke(&Revocation::All {
        carried: Some(Carried {
            from: "old".to_owned(),
            to: "new".to_owned(),
            expires_at_ms: NEVER,
        }),
    });
    elsewhere
        .until("the close", |_| elsewhere.closed().is_some())
        .await;
    assert_eq!(elsewhere.closed(), Some(CLOSE_SIGNED_OUT));
    assert_eq!(caller.closed(), None);
    assert_eq!(anonymous.closed(), None);

    // Carried, not exempted: revoking the new login reaches it.
    h.hub.revoke(&Revocation::Sessions(vec!["new".to_owned()]));
    caller
        .until("the close", |_| caller.closed().is_some())
        .await;
    assert_eq!(caller.closed(), Some(CLOSE_SIGNED_OUT));
}

#[tokio::test]
async fn a_revoked_connection_runs_nothing_it_had_queued() {
    let h = harness(&HarnessOptions::default());
    let client = h.connect(ConnectOptions {
        auth_session: Some(login("login-a", NEVER)),
        ..ConnectOptions::default()
    });
    // Queued and revoked before the connection's task has had a turn to run.
    client.send(user(SESSION, "hello"));
    h.hub
        .revoke(&Revocation::Sessions(vec!["login-a".to_owned()]));

    client
        .until("the close", |_| client.closed().is_some())
        .await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(h.runner.count(), 0);
    assert!(client.of("message.ack").is_empty());
}

// Expired logins

/// A harness on a clock the test moves, with tokio's timer paused so the
/// expiry sleep moves only when the test advances it.
fn expiring() -> (Harness, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::at(1_000_000));
    let h = harness(&HarnessOptions {
        clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
        ..HarnessOptions::default()
    });
    (h, clock)
}

/// Moves both clocks, then lets the timer's task run.
async fn advance(clock: &ManualClock, by: Duration) {
    clock.advance(by);
    tokio::time::advance(by).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn closes_a_socket_when_its_login_expires_and_leaves_the_rest() {
    let (h, clock) = expiring();
    let now = clock.now_ms();
    // The later one first, so the timer has to be re-armed for the earlier.
    let later = h.connect(ConnectOptions {
        auth_session: Some(login("later", now + 60_000)),
        ..ConnectOptions::default()
    });
    later.until_seen("connected").await;
    let sooner = h.connect(ConnectOptions {
        auth_session: Some(login("sooner", now + 10_000)),
        ..ConnectOptions::default()
    });
    let anonymous = h.plain();
    for client in [&sooner, &anonymous] {
        client.until_seen("connected").await;
    }

    advance(&clock, Duration::from_millis(9_999)).await;
    assert_eq!(sooner.closed(), None, "not yet");

    advance(&clock, Duration::from_millis(1)).await;
    assert_eq!(sooner.closed(), Some(CLOSE_SIGNED_OUT));
    assert_eq!(later.closed(), None);
    assert_eq!(anonymous.closed(), None);
    assert_eq!(h.hub.watchers(SESSION), 2);

    advance(&clock, Duration::from_secs(50)).await;
    assert_eq!(later.closed(), Some(CLOSE_SIGNED_OUT));
    // Authentication off, so there is nothing for it to outlive.
    advance(&clock, Duration::from_hours(24)).await;
    assert_eq!(anonymous.closed(), None);
    assert_eq!(h.hub.watchers(SESSION), 1);
}

#[tokio::test(start_paused = true)]
async fn a_carried_socket_lapses_with_its_new_login_not_its_old_one() {
    let (h, clock) = expiring();
    let now = clock.now_ms();
    let caller = h.connect(ConnectOptions {
        auth_session: Some(login("old", now + 10_000)),
        ..ConnectOptions::default()
    });
    caller.until_seen("connected").await;

    h.hub.revoke(&Revocation::All {
        carried: Some(Carried {
            from: "old".to_owned(),
            to: "new".to_owned(),
            expires_at_ms: now + 60_000,
        }),
    });
    advance(&clock, Duration::from_secs(10)).await;
    assert_eq!(caller.closed(), None, "the old expiry no longer applies");

    advance(&clock, Duration::from_secs(50)).await;
    assert_eq!(caller.closed(), Some(CLOSE_SIGNED_OUT));
}

#[tokio::test(start_paused = true)]
async fn a_login_that_had_already_lapsed_is_closed_at_once() {
    let (h, clock) = expiring();
    let client = h.connect(ConnectOptions {
        auth_session: Some(login("stale", clock.now_ms())),
        ..ConnectOptions::default()
    });
    client
        .until("the close", |_| client.closed().is_some())
        .await;
    assert_eq!(client.closed(), Some(CLOSE_SIGNED_OUT));
}

#[tokio::test]
async fn closes_a_turn_the_loop_failed_out_of_and_says_why() {
    // A turn this hub started is a turn this hub closes: otherwise the client
    // renders a spinner forever.
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.fail(WireError::new(ErrorKind::Provider, "the model refused"));
    client.until_seen("turn.end").await;

    let ServerMessage::Error(error) = &client.of("error")[0] else {
        panic!("expected an error frame");
    };
    // The same mapping the REST handler uses, so one failure cannot be a
    // `provider_error` on a socket and something else on a route.
    assert_eq!(error.code, ErrorCode::ProviderError);
    assert_eq!(error.message, "the model refused");
    let ServerMessage::TurnEnd(end) = &client.of("turn.end")[0] else {
        panic!("expected a turn.end");
    };
    assert_eq!(end.event.stop_reason, StopReason::Error);
}

#[tokio::test]
async fn closes_a_turn_abandoned_by_a_cancellation_without_reporting_an_error() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.fail(WireError::aborted("Turn"));
    client.until_seen("turn.end").await;

    assert!(client.of("error").is_empty(), "a stop is not a failure");
    let ServerMessage::TurnEnd(end) = &client.of("turn.end")[0] else {
        panic!("expected a turn.end");
    };
    assert_eq!(end.event.stop_reason, StopReason::Aborted);
}

#[tokio::test]
async fn reports_a_loop_that_cannot_be_built_and_moves_on_to_the_next_message() {
    let h = harness(&HarnessOptions {
        agents: vec![("broken", true)],
        unbuildable: Some("broken"),
        ..HarnessOptions::default()
    });
    let client = h.connect(ConnectOptions {
        agent_id: Some("broken".to_owned()),
        ..ConnectOptions::default()
    });
    client.until_seen("connected").await;
    client.reset();

    client.send(user(SESSION, "hello"));
    client.until_seen("turn.end").await;

    let ServerMessage::Error(error) = &client.of("error")[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(error.code, ErrorCode::ConfigInvalid);
    assert_eq!(h.runner.count(), 0);
}

#[tokio::test]
async fn stops_every_running_turn_on_close() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    client.until_seen("turn.start").await;

    h.hub.close();
    assert!(turn.token.is_cancelled());
    assert_eq!(h.hub.session_count(), 0);
}

// Fanout

#[tokio::test]
async fn gives_three_connections_on_one_session_the_same_stream() {
    // `MessageBus` is competing-consumer by design: handing one session's events
    // to it would deliver each event to exactly one of three open tabs.
    let h = harness(&HarnessOptions::default());
    let clients = [h.plain(), h.plain(), h.plain()];
    for client in &clients {
        client.until_seen("connected").await;
        client.reset();
    }

    clients[0].send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta("hi");
    turn.end();

    for client in &clients {
        client.until_seen("turn.end").await;
    }
    let first: Vec<u64> = clients[0].frames().iter().map(seq).collect();
    for client in &clients[1..] {
        assert_eq!(client.frames().iter().map(seq).collect::<Vec<_>>(), first);
    }
}

#[tokio::test]
async fn counts_who_is_looking_at_a_session_and_skips_a_connection_with_nobody_on_it() {
    let h = harness(&HarnessOptions::default());
    assert_eq!(h.hub.watchers(SESSION), 0);

    let one = h.plain();
    one.until_seen("connected").await;
    assert_eq!(h.hub.watchers(SESSION), 1);

    let two = h.plain();
    two.until_seen("connected").await;
    assert_eq!(h.hub.watchers(SESSION), 2);

    // The scheduler's own connection is attached for the whole of a run, and
    // counting it made every unattended turn look watched.
    let scheduled = h.connect(ConnectOptions {
        unattended: true,
        ..ConnectOptions::default()
    });
    scheduled.until_seen("connected").await;
    assert_eq!(h.hub.watchers(SESSION), 2);

    one.client.close();
    two.client.close();
    assert_eq!(h.hub.watchers(SESSION), 0);
    assert_eq!(h.hub.watchers("never-seen"), 0);
}

#[tokio::test]
async fn stops_sending_to_a_connection_that_closed() {
    let h = harness(&HarnessOptions::default());
    let staying = h.plain();
    let leaving = h.plain();
    staying.until_seen("connected").await;
    leaving.until_seen("connected").await;
    leaving.client.close();
    leaving.reset();
    staying.reset();

    staying.send(user(SESSION, "hello"));
    staying.until_seen("message.ack").await;
    assert!(leaving.frames().is_empty());
}

#[tokio::test]
async fn stops_delivering_a_session_it_has_switched_away_from() {
    let h = harness(&HarnessOptions::default());
    let mover = h.plain();
    let stayer = h.plain();
    mover.until_seen("connected").await;
    stayer.until_seen("connected").await;

    mover.send(json!({ "type": "session.switch", "sessionKey": "web:2" }));
    mover.until_seen("session.status").await;
    assert_eq!(mover.client.session_key(), "web:2");
    mover.reset();
    stayer.reset();

    stayer.send(user(SESSION, "hello"));
    stayer.until_seen("message.ack").await;
    assert!(mover.frames().is_empty());
}

#[tokio::test]
async fn broadcasts_one_frame_to_every_attached_client_across_sessions() {
    // A nightly job's result is addressed to whoever is looking, not to a
    // conversation.
    let h = harness(&HarnessOptions::default());
    let one = h.plain();
    let two = h.connect(ConnectOptions {
        session_key: Some("web:2".to_owned()),
        ..ConnectOptions::default()
    });
    one.until_seen("connected").await;
    two.until_seen("connected").await;
    one.reset();
    two.reset();

    h.hub.broadcast(&HubEvent::Notification(
        darkwire_protocol::ws::NotificationBody {
            clipped: Vec::new(),
            tag: NotificationTag,
            id: "n1".to_owned(),
            title: "done".to_owned(),
            body: String::new(),
            level: darkwire_protocol::ws::NotificationLevel::Info,
            created_at_ms: 0,
            session_key: None,
            job_id: None,
        },
    ));

    one.until_seen("notification").await;
    two.until_seen("notification").await;
    // Each session stamps its own counter rather than inventing a second
    // sequence space the replay ring would not understand.
    assert_eq!(seq(&one.of("notification")[0]), 1);
    assert_eq!(seq(&two.of("notification")[0]), 1);
}

#[tokio::test]
async fn skips_a_session_nobody_is_watching_so_its_seq_stays_honest() {
    // Bumping a counter nobody is reading would leave a session that reconnects
    // later resuming at a `last_seq` accounting for an event it was never sent.
    let h = harness(&HarnessOptions::default());
    let watched = h.plain();
    watched.until_seen("connected").await;

    // A second session with state but no client.
    let idle = h.connect(ConnectOptions {
        session_key: Some("web:2".to_owned()),
        ..ConnectOptions::default()
    });
    idle.until_seen("connected").await;
    idle.client.close();

    h.hub.broadcast(&HubEvent::Notification(
        darkwire_protocol::ws::NotificationBody {
            clipped: Vec::new(),
            tag: NotificationTag,
            id: "n1".to_owned(),
            title: "done".to_owned(),
            body: String::new(),
            level: darkwire_protocol::ws::NotificationLevel::Info,
            created_at_ms: 0,
            session_key: None,
            job_id: None,
        },
    ));
    watched.until_seen("notification").await;

    // Reconnecting to the idle session finds the counter where it was left.
    let back = h.connect(ConnectOptions {
        session_key: Some("web:2".to_owned()),
        ..ConnectOptions::default()
    });
    back.until_seen("connected").await;
    let ServerMessage::Connected(connected) = &back.frames()[0] else {
        panic!("expected the handshake");
    };
    assert_eq!(connected.last_seq, 0);
}

// Replay

#[tokio::test]
async fn replays_exactly_what_a_reconnecting_client_missed() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta("one");
    turn.delta("two");
    client.until_count("assistant.delta", 2).await;

    let last_seen = seq(&client.frames()[1]);
    let reconnect = h.plain();
    reconnect.until_seen("connected").await;
    reconnect.reset();
    reconnect.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": last_seen,
    }));
    reconnect.until_seen("session.replay").await;

    let ServerMessage::SessionReplay(replay) = &reconnect.of("session.replay")[0] else {
        panic!("expected a replay");
    };
    assert!(replay.event.complete);
    // A client told the replay was whole has nothing to rebuild from a second
    // source.
    assert_eq!(replay.event.resuming_turn_id, None);

    reconnect.until_count("assistant.delta", 2).await;
    let replayed: Vec<u64> = reconnect
        .frames()
        .iter()
        .filter(|f| f.tag() != "session.replay" && f.tag() != "session.status")
        .map(seq)
        .collect();
    assert!(replayed.iter().all(|s| *s > last_seen));
    turn.end();
}

#[tokio::test]
async fn sends_a_replay_only_to_the_connection_that_asked_for_it() {
    // Another tab watching the live turn would read an incomplete replay as an
    // order to rebuild the turn it is showing.
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            replay_frames: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let watching = h.plain();
    watching.until_seen("connected").await;
    watching.send(user(SESSION, "go"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta("one ");
    turn.delta("two");
    watching.until_count("assistant.delta", 2).await;

    let reconnect = h.plain();
    reconnect.until_seen("connected").await;
    reconnect.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": 1,
    }));
    reconnect.until_seen("session.replay").await;

    turn.delta(" three");
    watching.until_count("assistant.delta", 3).await;
    assert!(
        watching.of("session.replay").is_empty(),
        "the watching tab was sent someone else's replay"
    );

    // And the counter has no gap in it, so the watching tab's own resume from
    // where it is now is still whole.
    let last = watching
        .frames()
        .iter()
        .filter_map(ServerMessage::seq)
        .max()
        .unwrap();
    watching.reset();
    watching.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": last,
    }));
    watching.until_seen("session.replay").await;
    let ServerMessage::SessionReplay(replay) = &watching.of("session.replay")[0] else {
        panic!("expected a replay");
    };
    assert!(replay.event.complete);
    turn.end();
}

#[tokio::test]
async fn rebuilds_from_storage_when_the_resume_falls_outside_the_ring() {
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            replay_frames: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    h.store
        .append(
            SESSION,
            ChatMessage::User(user_message("hello")),
            &AppendOptions::default(),
        )
        .unwrap();
    h.store
        .append(
            SESSION,
            ChatMessage::Assistant(assistant_message("hi", AssistantOptions::default())),
            &AppendOptions::default(),
        )
        .unwrap();

    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "again"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta("a");
    turn.delta("b");
    turn.end();
    client.until_seen("turn.end").await;

    let reconnect = h.plain();
    reconnect.until_seen("connected").await;
    reconnect.reset();
    reconnect.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": 1,
    }));
    reconnect.until_seen("session.replay").await;

    let ServerMessage::SessionReplay(replay) = &reconnect.of("session.replay")[0] else {
        panic!("expected a replay");
    };
    assert!(!replay.event.complete);
    // Nothing is running, so there is no open turn to name.
    assert_eq!(replay.event.resuming_turn_id, None);
}

#[tokio::test]
async fn replays_the_open_turn_in_full_when_the_resume_falls_outside_the_ring() {
    // The ordinary outcome of reloading during a delegation: a subagent spends a
    // frame per token and the ring is counted in frames.
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            replay_frames: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    h.store
        .append(
            SESSION,
            ChatMessage::User(user_message("hello")),
            &AppendOptions::default(),
        )
        .unwrap();

    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "go"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta("one ");
    turn.delta("two");
    client.until_count("assistant.delta", 2).await;

    let reconnect = h.plain();
    reconnect.until_seen("connected").await;
    reconnect.reset();
    reconnect.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": 1,
    }));
    reconnect.until_seen("session.replay").await;

    let ServerMessage::SessionReplay(replay) = &reconnect.of("session.replay")[0] else {
        panic!("expected a replay");
    };
    assert!(!replay.event.complete);
    // `resuming_turn_id` only ever alongside `complete: false`: it tells the
    // client to drop that turn from the tail and rebuild it from the frames.
    assert_eq!(
        replay.event.resuming_turn_id.as_deref(),
        Some(&*turn.turn_id())
    );

    reconnect.until_seen("turn.start").await;
    reconnect.until_count("assistant.delta", 1).await;
    // Merged into one entry by the turn log, carrying the later seq.
    let deltas = reconnect.of("assistant.delta");
    assert_eq!(deltas.len(), 1);
    let ServerMessage::AssistantDelta(delta) = &deltas[0] else {
        panic!("expected a delta");
    };
    assert_eq!(delta.event.text, "one two");
    turn.end();
}

#[tokio::test]
async fn a_replay_larger_than_the_socket_budget_is_still_delivered() {
    // Counting the replay against the live budget closed the socket with 1013,
    // and the client's resume then asked for the same replay again.
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            replay_frames: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "go"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    for _ in 0..4 {
        turn.delta(&"x".repeat(512));
    }
    client.until_count("assistant.delta", 4).await;

    let reconnect = h.connect(ConnectOptions {
        max_buffered_bytes: Some(1_024),
        ..ConnectOptions::default()
    });
    reconnect.until_seen("connected").await;
    reconnect.reset();
    reconnect.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": 1,
    }));
    reconnect.until_seen("assistant.delta").await;

    assert_eq!(reconnect.closed(), None);
    let ServerMessage::AssistantDelta(delta) = &reconnect.of("assistant.delta")[0] else {
        panic!("expected a delta");
    };
    assert_eq!(delta.event.text.len(), 2_048);
    turn.end();
}

#[tokio::test]
async fn a_connection_that_resumes_without_reading_is_still_hung_up_on() {
    // Replay has its own budget rather than none: a client asking for the same
    // replay over and over, and reading none of it, is the stalled tab the
    // live budget exists for.
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            replay_frames: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "go"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta(&"x".repeat(2_048));
    client.until_count("assistant.delta", 1).await;

    // Held, never read.
    let (stalled, mut stream) = h.hub.connect(ConnectOptions {
        session_key: Some(SESSION.to_owned()),
        max_replayed_bytes: Some(8_192),
        ..ConnectOptions::default()
    });
    for _ in 0..500 {
        if h.hub.watchers(SESSION) == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    for _ in 0..10 {
        stalled.receive(Frame::Value(json!({
            "type": "session.resume", "sessionKey": SESSION, "lastSeq": 1,
        })));
    }
    for _ in 0..500 {
        if h.hub.watchers(SESSION) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(h.hub.watchers(SESSION), 1, "the stalled connection stayed");

    let mut last = None;
    while let Some(outbound) = stream.next().await {
        last = Some(outbound);
    }
    assert_eq!(last, Some(Outbound::Close(1013)));
    turn.end();
}

#[tokio::test]
async fn names_no_turn_once_the_log_has_overrun_its_budget() {
    // A log that overran holds a *middle*, and replaying a middle over a stored
    // tail would render a turn that began halfway through.
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            replay_frames: 1,
            turn_log_bytes: 80,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "go"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta(&"x".repeat(512));
    client.until_count("assistant.delta", 1).await;

    let reconnect = h.plain();
    reconnect.until_seen("connected").await;
    reconnect.reset();
    reconnect.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": 1,
    }));
    reconnect.until_seen("session.replay").await;

    let ServerMessage::SessionReplay(replay) = &reconnect.of("session.replay")[0] else {
        panic!("expected a replay");
    };
    assert!(!replay.event.complete);
    assert_eq!(replay.event.resuming_turn_id, None);
    assert!(reconnect.of("assistant.delta").is_empty());
    turn.end();
}

#[tokio::test]
async fn a_resuming_tab_gets_the_frames_it_missed_once_and_in_order() {
    // A tab that names its session is attached by its resume, so a frame sent
    // between the connect and the resume reaches it once, as replay, and
    // never live ahead of the frames before it.
    let h = harness(&HarnessOptions::default());
    let first = h.plain();
    first.until_seen("connected").await;
    first.send(user(SESSION, "hello"));
    until_turns(&h, 1).await;
    let turn = h.runner.turn(0);
    turn.start();
    turn.delta("one ");
    first.until_count("assistant.delta", 1).await;
    let last_seen = seq(first.frames().last().unwrap());

    let tab = h.connect(ConnectOptions {
        awaits_resume: true,
        ..ConnectOptions::default()
    });
    tab.until_seen("connected").await;
    turn.delta("two ");
    first.until_count("assistant.delta", 2).await;
    tab.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": last_seen,
    }));
    tab.until_seen("session.replay").await;
    turn.delta("three");
    tab.until_count("assistant.delta", 2).await;
    fence(&tab).await;

    let text: String = tab
        .of("assistant.delta")
        .iter()
        .filter_map(|frame| match frame {
            ServerMessage::AssistantDelta(delta) => Some(delta.event.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "two three");
    turn.end();
}

#[tokio::test]
async fn a_fresh_attach_replays_only_the_running_turn() {
    // `lastSeq: 0` is a tab with nothing on screen. Storage has the finished
    // turns, so only the one still running comes as frames.
    let h = harness(&HarnessOptions::default());
    let first = h.plain();
    first.until_seen("connected").await;
    first.send(user(SESSION, "hello"));
    until_turns(&h, 1).await;
    let done = h.runner.turn(0);
    done.start();
    done.delta("finished");
    done.end();
    first.until_seen("turn.end").await;
    first.send(user(SESSION, "again"));
    until_turns(&h, 2).await;
    let running = h.runner.turn(1);
    running.start();
    running.delta("in progress");
    first.until_count("assistant.delta", 2).await;

    let tab = h.connect(ConnectOptions {
        awaits_resume: true,
        ..ConnectOptions::default()
    });
    tab.until_seen("connected").await;
    tab.send(json!({ "type": "session.resume", "sessionKey": SESSION, "lastSeq": 0 }));
    tab.until_seen("session.replay").await;
    tab.until_count("assistant.delta", 1).await;
    fence(&tab).await;

    let ServerMessage::SessionReplay(replay) = &tab.of("session.replay")[0] else {
        panic!("expected a replay");
    };
    assert!(!replay.event.complete);
    assert_eq!(
        replay.event.resuming_turn_id.as_deref(),
        Some(&*running.turn_id())
    );
    let ServerMessage::AssistantDelta(delta) = &tab.of("assistant.delta")[0] else {
        panic!("expected a delta");
    };
    assert_eq!(delta.event.text, "in progress");
    assert_eq!(tab.of("assistant.delta").len(), 1);
    running.end();
}

#[tokio::test]
async fn tells_a_client_that_has_seen_everything_that_it_missed_nothing() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    client.until_seen("message.ack").await;
    let last = seq(client.frames().last().unwrap());
    client.reset();

    client.send(json!({
        "type": "session.resume", "sessionKey": SESSION, "lastSeq": last,
    }));
    client.until_seen("session.replay").await;
    let ServerMessage::SessionReplay(replay) = &client.of("session.replay")[0] else {
        panic!("expected a replay");
    };
    assert!(replay.event.complete);
}

#[tokio::test]
async fn keeps_a_live_session_rather_than_evicting_to_satisfy_the_cap() {
    // The cap yields to anything live rather than dropping work to satisfy a
    // number.
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            max_sessions: 1,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    let live = h.plain();
    live.until_seen("connected").await;
    live.send(user(SESSION, "hello"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    h.runner.turn(0).start();
    live.until_seen("turn.start").await;

    // Opening more sessions cannot displace the busy one.
    for index in 0..4 {
        let other = h.connect(ConnectOptions {
            session_key: Some(format!("web:{}", index + 10)),
            ..ConnectOptions::default()
        });
        other.until_seen("connected").await;
        other.client.close();
    }

    assert!(h.hub.busy(SESSION), "the turn survived the eviction passes");
    live.reset();
    h.runner.turn(0).delta("still here");
    live.until_seen("assistant.delta").await;
    h.runner.turn(0).end();
}

#[tokio::test]
async fn evicts_an_idle_session_once_the_cap_is_exceeded() {
    let h = harness(&HarnessOptions {
        bounds: HubBounds {
            max_sessions: 2,
            ..HubBounds::default()
        },
        ..HarnessOptions::default()
    });
    for index in 0..4u32 {
        let client = h.connect(ConnectOptions {
            session_key: Some(format!("web:{index}")),
            ..ConnectOptions::default()
        });
        client.until_seen("connected").await;
        client.client.close();
    }
    assert!(
        h.hub.session_count() <= 2,
        "idle sessions were reclaimed: {}",
        h.hub.session_count()
    );
}

// Steering and approvals

/// Waits for the first turn, and opens it.
pub(crate) async fn started(h: &Harness, client: &TestClient) -> Arc<TurnControl> {
    until_turns(h, 1).await;
    let turn = h.runner.turn(0);
    turn.start();
    client.until_seen("turn.start").await;
    turn
}

/// Waits until the session's steering queue holds `count`.
pub(crate) async fn until_queued(h: &Harness, count: usize) {
    for _ in 0..500 {
        if h.steering.pending(SESSION) >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("{count} steers never queued");
}

fn steer(content: &str, id: &str) -> serde_json::Value {
    json!({
        "type": "turn.steer",
        "sessionKey": SESSION,
        "content": content,
        "clientMessageId": id,
    })
}

#[tokio::test]
async fn steers_the_loop_the_turn_is_running_on_and_leaves_the_echo_to_it() {
    let h = harness(&HarnessOptions::default());
    let one = h.plain();
    let two = h.plain();
    one.until_seen("connected").await;
    two.until_seen("connected").await;

    one.send(user(SESSION, "hello"));
    let turn = started(&h, &one).await;
    one.reset();
    two.reset();

    one.send(steer("be brief", "s1"));
    until_queued(&h, 1).await;
    let queued = h.steering.peek(SESSION).unwrap();
    assert_eq!(
        (queued.id.as_str(), queued.content.as_str()),
        ("s1", "be brief")
    );
    // Not echoed on receipt: the loop says so once it has written it, which
    // is where it belongs in the transcript.
    assert!(one.of("steer").is_empty());

    turn.emit(Steer {
        clipped: Vec::new(),
        tag: SteerEventTag,
        session_key: SESSION.to_owned(),
        turn_id: turn.turn_id(),
        content: "be brief".to_owned(),
        client_message_id: Some("s1".to_owned()),
        from: None,
    });
    // The loop pops what it wrote.
    h.steering.pop(SESSION);
    one.until_seen("steer").await;
    two.until_seen("steer").await;
    turn.end();

    // Read, so it is not run again.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(h.runner.count(), 1);
}

#[tokio::test]
async fn a_steer_with_no_turn_to_read_it_runs_as_the_next_turn() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(steer("hi", "s1"));
    client.until_seen("message.ack").await;
    let ServerMessage::MessageAck(ack) = &client.of("message.ack")[0] else {
        panic!("expected an ack");
    };
    // The sender's bubble is claimed by the ack, as any message's is.
    assert_eq!(ack.event.client_message_id.as_deref(), Some("s1"));
    until_turns(&h, 1).await;
    assert!(client.of("error").is_empty());
    assert_eq!(h.steering.pending(SESSION), 0);
}

#[tokio::test]
async fn a_steer_its_queue_refuses_runs_as_the_next_turn() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;
    // As if the turn's queue had already closed.
    let _ = h.steering.close(SESSION);
    client.reset();
    client.send(steer("and then this", "s1"));
    client.until_seen("message.queued").await;
    turn.end();

    until_turns(&h, 2).await;
    assert_eq!(
        darkwire_core::text_of(&darkwire_protocol::ChatMessage::User(
            darkwire_core::user_message(h.runner.turn(1).input.content.clone())
        )),
        "and then this"
    );
}

#[tokio::test]
async fn a_steer_the_turn_never_read_runs_after_it() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;
    client.send(steer("one more thing", "s1"));
    until_queued(&h, 1).await;
    client.reset();
    // The turn ends without the loop ever writing it.
    turn.end();

    until_turns(&h, 2).await;
    client.until_seen("message.ack").await;
    let ServerMessage::MessageAck(ack) = &client.of("message.ack")[0] else {
        panic!("expected an ack");
    };
    assert_eq!(ack.event.client_message_id.as_deref(), Some("s1"));
    assert_eq!(
        darkwire_core::text_of(&darkwire_protocol::ChatMessage::User(
            darkwire_core::user_message(h.runner.turn(1).input.content.clone())
        )),
        "one more thing"
    );
}

#[tokio::test]
async fn a_steer_sent_as_the_turn_is_handed_to_its_loop_still_arrives() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    // Sent the moment the turn exists: its queue opened when the turn did.
    client.send(user(SESSION, "hello"));
    until_turns(&h, 1).await;
    client.send(steer("early", "s1"));
    until_queued(&h, 1).await;
    assert_eq!(h.steering.peek(SESSION).unwrap().content, "early");
    h.runner.turn(0).end();
}

#[tokio::test]
async fn a_steer_sent_again_after_a_dropped_socket_is_queued_once() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;

    client.send(steer("be brief", "s1"));
    until_queued(&h, 1).await;
    client.send(steer("be brief", "s1"));
    fence(&client).await;
    assert_eq!(h.steering.pending(SESSION), 1);
    turn.end();
}

#[tokio::test]
async fn a_steer_sent_again_after_it_ran_as_a_turn_is_acked_not_run_twice() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(steer("hi", "s1"));
    until_turns(&h, 1).await;
    client.until_seen("message.ack").await;
    client.send(steer("hi", "s1"));
    client.until_count("message.ack", 2).await;
    fence(&client).await;
    assert_eq!(acked_ids(&client), ["s1", "s1"]);
    assert_eq!(h.runner.count(), 1);
}

/// The client message ids of every ack a client was sent, in order.
fn acked_ids(client: &TestClient) -> Vec<String> {
    client
        .of("message.ack")
        .iter()
        .filter_map(|frame| match frame {
            ServerMessage::MessageAck(ack) => ack.event.client_message_id.clone(),
            _ => None,
        })
        .collect()
}

/// The code of every error a client was sent, in order.
fn error_codes(client: &TestClient) -> Vec<ErrorCode> {
    client
        .of("error")
        .iter()
        .filter_map(|frame| match frame {
            ServerMessage::Error(error) => Some(error.code),
            _ => None,
        })
        .collect()
}

/// The `clientMessageId` every refusal named, in order.
fn refused_ids(client: &TestClient) -> Vec<String> {
    client
        .of("error")
        .iter()
        .filter_map(|frame| match frame {
            ServerMessage::Error(error) => error.client_message_id.clone(),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn steers_past_the_queue_bound_are_refused_as_a_queued_message_is() {
    // A steer the turn never reads runs as a turn of its own, so it is a
    // queued message in waiting and counts against the same bound.
    let h = harness(&HarnessOptions {
        max_queue_depth: Some(2),
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;
    client.reset();

    for index in 0..5 {
        client.send(steer("and another thing", &format!("s{index}")));
    }
    fence(&client).await;
    assert_eq!(error_codes(&client), [ErrorCode::SessionBusy; 3]);
    // Each refusal names the steer it refuses, so its bubble can stop waiting.
    assert_eq!(refused_ids(&client), ["s2", "s3", "s4"]);
    assert_eq!(h.steering.pending(SESSION), 2);

    // The turn ends without reading them. Both run, and nothing past the bound.
    client.reset();
    turn.end();
    until_turns(&h, 2).await;
    client.until_count("message.ack", 2).await;
    fence(&client).await;
    assert_eq!(acked_ids(&client), ["s0", "s1"]);
    assert!(error_codes(&client).is_empty());
}

#[tokio::test]
async fn steers_sent_as_the_turn_starts_count_against_the_bound_too() {
    let h = harness(&HarnessOptions {
        max_queue_depth: Some(1),
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    until_turns(&h, 1).await;
    client.reset();

    client.send(steer("early", "s0"));
    client.send(steer("too many", "s1"));
    fence(&client).await;
    assert_eq!(error_codes(&client), [ErrorCode::SessionBusy]);
    h.runner.turn(0).end();
}

#[tokio::test]
async fn a_message_is_refused_while_held_steers_fill_the_queue() {
    let h = harness(&HarnessOptions {
        max_queue_depth: Some(1),
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;
    client.reset();

    client.send(steer("be brief", "s0"));
    client.send(user(SESSION, "and then this"));
    fence(&client).await;
    assert_eq!(error_codes(&client), [ErrorCode::SessionBusy]);
    turn.end();
}

// Inbound backpressure

#[tokio::test]
async fn a_peer_that_sends_faster_than_the_hub_runs_frames_waits_for_room() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();
    let user_with_id = |id: &str| {
        Frame::Value(json!({
            "type": "user.message", "sessionKey": SESSION, "content": id, "clientMessageId": id,
        }))
    };
    let ping = || Frame::Value(json!({ "type": "ping" }));

    // Nothing here yields, so the hub has run none of these yet.
    assert!(
        client
            .client
            .receive_paced(user_with_id("m0"))
            .now_or_never()
            .is_some()
    );
    for _ in 1..MAX_INBOUND_FRAMES {
        assert!(client.client.receive_paced(ping()).now_or_never().is_some());
    }
    let mut last = std::pin::pin!(client.client.receive_paced(user_with_id("m1")));
    assert!(futures::poll!(&mut last).is_pending());

    // Room again once the hub catches up, and nothing lost or reordered.
    last.await;
    client.until_count("message.ack", 2).await;
    assert_eq!(acked_ids(&client), ["m0", "m1"]);
    assert_eq!(client.of("pong").len(), MAX_INBOUND_FRAMES - 1);
}

#[tokio::test]
async fn resolves_a_pending_approval_from_an_inbound_tool_approve() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    let request = darkwire_agent::ApprovalRequest {
        session_key: SESSION.to_owned(),
        root_session_key: SESSION.to_owned(),
        agent_id: "default".to_owned(),
        turn_id: "turn-1".to_owned(),
        call_id: "call-1".to_owned(),
        name: "exec".to_owned(),
        args: json!({ "argv": ["ls"] }),
        risk: ToolRisk::Exec,
        memory_key: "exec".to_owned(),
        command: None,
        expires_at_ms: 4_000_000_000_000,
        token: CancellationToken::new(),
    };
    let gate = Arc::clone(&h.approvals);
    let pending = tokio::spawn(async move {
        use darkwire_agent::ApprovalGate as _;
        gate.ask(&request).await.unwrap()
    });
    for _ in 0..500 {
        if h.approvals.pending_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    client.send(json!({
        "type": "tool.approve", "callId": "call-1", "approved": true, "scope": "session",
    }));
    let decision = pending.await.unwrap();
    assert!(decision.approved);
    assert_eq!(decision.scope, Some(ApprovalScope::Session));
}

/// A request parked on `session_key`, filed under the conversation `root`.
fn park_on(
    h: &Harness,
    session_key: &str,
    root: &str,
) -> tokio::task::JoinHandle<darkwire_agent::ApprovalDecision> {
    let request = darkwire_agent::ApprovalRequest {
        session_key: session_key.to_owned(),
        root_session_key: root.to_owned(),
        agent_id: "default".to_owned(),
        turn_id: "turn-1".to_owned(),
        call_id: "call-1".to_owned(),
        name: "exec".to_owned(),
        args: json!({ "argv": ["ls"] }),
        risk: ToolRisk::Exec,
        memory_key: "exec".to_owned(),
        command: Some(cargo_test()),
        expires_at_ms: 4_000_000_000_000,
        token: CancellationToken::new(),
    };
    let gate = Arc::clone(&h.approvals);
    tokio::spawn(async move {
        use darkwire_agent::ApprovalGate as _;
        gate.ask(&request).await.unwrap()
    })
}

/// Waits for a pong, so every frame sent before the ping has run.
async fn fence(client: &TestClient) {
    let before = client.of("pong").len();
    client.send(json!({ "type": "ping" }));
    client.until_count("pong", before + 1).await;
}

#[tokio::test]
async fn a_client_cannot_answer_a_call_parked_in_another_session() {
    let h = harness(&HarnessOptions::default());
    let saved = recording_rules(&h, None);
    let owner = h.plain();
    let other = h.connect(ConnectOptions {
        session_key: Some("web:2".to_owned()),
        ..ConnectOptions::default()
    });
    owner.until_seen("connected").await;
    other.until_seen("connected").await;
    let pending = park_on(&h, SESSION, SESSION);
    until_parked(&h).await;

    other.reset();
    other.send(approve_with_rule(true));
    fence(&other).await;
    // Silent, as an answer to a call that is not parked is today.
    assert_eq!(other.types(), ["pong"]);
    assert_eq!(h.approvals.pending_count(), 1);
    assert!(saved.lock().is_empty());

    owner.send(json!({
        "type": "tool.approve", "callId": "call-1", "approved": true, "scope": "once",
    }));
    assert!(pending.await.unwrap().approved);
}

#[tokio::test]
async fn answers_a_subagent_call_from_the_conversation_watching_it() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    let pending = park_on(&h, "web:1:sub:1", SESSION);
    until_parked(&h).await;

    client.send(json!({
        "type": "tool.approve", "callId": "call-1", "approved": true, "scope": "once",
    }));
    assert!(pending.await.unwrap().approved);
}

#[tokio::test]
async fn says_nothing_when_an_approval_arrives_too_late_to_matter() {
    // The normal two-tab race, or an answer to a call whose turn was stopped.
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(json!({
        "type": "tool.approve", "callId": "gone", "approved": true, "scope": "once",
    }));
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(client.frames().is_empty());
}

// Saving a rule with an approval

type Saved = Arc<Mutex<Vec<(String, Vec<String>, Vec<String>)>>>;

fn recording_rules(h: &Harness, refuse: Option<&'static str>) -> Saved {
    let saved: Saved = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&saved);
    h.hub.fill_rules(Arc::new(move |agent_id, command, rule| {
        if let Some(message) = refuse {
            return Err(WireError::new(ErrorKind::InvalidInput, message));
        }
        sink.lock()
            .push((agent_id.to_owned(), command.argv.clone(), rule.argv.clone()));
        Ok(())
    }));
    saved
}

fn park_command(
    h: &Harness,
    command: Option<CommandPolicy>,
) -> tokio::task::JoinHandle<darkwire_agent::ApprovalDecision> {
    let request = darkwire_agent::ApprovalRequest {
        session_key: SESSION.to_owned(),
        root_session_key: SESSION.to_owned(),
        agent_id: "coder".to_owned(),
        turn_id: "turn-1".to_owned(),
        call_id: "call-1".to_owned(),
        name: "exec".to_owned(),
        args: json!({ "argv": ["cargo", "test"] }),
        risk: ToolRisk::Exec,
        memory_key: "exec:digest".to_owned(),
        command,
        expires_at_ms: 4_000_000_000_000,
        token: CancellationToken::new(),
    };
    let gate = Arc::clone(&h.approvals);
    tokio::spawn(async move {
        use darkwire_agent::ApprovalGate as _;
        gate.ask(&request).await.unwrap()
    })
}

async fn until_parked(h: &Harness) {
    for _ in 0..500 {
        if h.approvals.pending_count() == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the request never parked");
}

fn cargo_test() -> CommandPolicy {
    CommandPolicy {
        argv: vec!["cargo".to_owned(), "test".to_owned()],
        shell: false,
        rule: None,
    }
}

fn approve_with_rule(approved: bool) -> serde_json::Value {
    json!({
        "type": "tool.approve", "callId": "call-1", "approved": approved, "scope": "session",
        "rule": {"action": "allow", "argv": ["cargo", "test", "*"]},
    })
}

#[tokio::test]
async fn saves_the_rule_an_approval_carries_before_releasing_the_call() {
    let h = harness(&HarnessOptions::default());
    let saved = recording_rules(&h, None);
    let client = h.plain();
    client.until_seen("connected").await;
    let pending = park_command(&h, Some(cargo_test()));
    until_parked(&h).await;

    client.send(approve_with_rule(true));
    let decision = pending.await.unwrap();

    assert!(decision.approved);
    assert_eq!(
        saved.lock().clone(),
        [(
            "coder".to_owned(),
            vec!["cargo".to_owned(), "test".to_owned()],
            vec!["cargo".to_owned(), "test".to_owned(), "*".to_owned()],
        )]
    );
}

async fn refused_rule(h: &Harness, client: &TestClient) -> ErrorEvent {
    client.until_seen("error").await;
    let ServerMessage::Error(error) = client.of("error")[0].clone() else {
        panic!("expected an error frame");
    };
    // Still parked, so the prompt can be answered another way.
    assert_eq!(h.approvals.pending_count(), 1);
    error
}

#[tokio::test]
async fn keeps_the_call_parked_when_the_rule_is_refused() {
    let h = harness(&HarnessOptions::default());
    recording_rules(&h, Some("does not cover this command"));
    let client = h.plain();
    client.until_seen("connected").await;
    let pending = park_command(&h, Some(cargo_test()));
    until_parked(&h).await;
    client.reset();

    client.send(approve_with_rule(true));
    let error = refused_rule(&h, &client).await;
    assert_eq!(error.code, ErrorCode::BadRequest);
    assert_eq!(error.call_id.as_deref(), Some("call-1"));
    assert!(error.message.contains("does not cover"));
    pending.abort();
}

#[tokio::test]
async fn refuses_a_rule_for_a_call_with_no_command_or_with_a_refusal() {
    let h = harness(&HarnessOptions::default());
    let saved = recording_rules(&h, None);
    let client = h.plain();
    client.until_seen("connected").await;
    let pending = park_command(&h, None);
    until_parked(&h).await;

    client.reset();
    client.send(approve_with_rule(true));
    assert!(
        refused_rule(&h, &client)
            .await
            .message
            .contains("takes no command rules")
    );

    client.reset();
    client.send(approve_with_rule(false));
    assert!(
        refused_rule(&h, &client)
            .await
            .message
            .contains("with an approval")
    );
    assert!(saved.lock().is_empty());
    pending.abort();
}

#[tokio::test]
async fn refuses_a_rule_when_nothing_can_save_one() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    let pending = park_command(&h, Some(cargo_test()));
    until_parked(&h).await;
    client.reset();

    client.send(approve_with_rule(true));
    assert_eq!(refused_rule(&h, &client).await.code, ErrorCode::Internal);
    pending.abort();
}

#[tokio::test]
async fn saves_nothing_for_a_rule_that_arrives_too_late() {
    let h = harness(&HarnessOptions::default());
    let saved = recording_rules(&h, None);
    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();

    client.send(approve_with_rule(true));
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(client.frames().is_empty());
    assert!(saved.lock().is_empty());
}

// Agent routing

#[tokio::test]
async fn lets_the_stored_session_win_over_a_frame_that_names_another_agent() {
    // A history built under one agent's prompt, tools and permissions must not
    // silently continue under another's.
    let h = harness(&HarnessOptions {
        agents: vec![("writer", true), ("reviewer", true)],
        ..HarnessOptions::default()
    });
    h.store
        .update_session(
            SESSION,
            darkwire_core::session_store::UpdateSession {
                agent_id: Some(Some("writer".to_owned())),
                ..Default::default()
            },
        )
        .unwrap();

    let client = h.plain();
    client.until_seen("connected").await;
    client.send(json!({
        "type": "user.message", "sessionKey": SESSION, "content": "hi", "agentId": "reviewer",
    }));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(h.runner.turn(0).input.agent_id.as_deref(), Some("writer"));
}

#[tokio::test]
async fn runs_on_the_default_agent_when_the_one_a_session_names_is_gone() {
    let h = harness(&HarnessOptions::default());
    h.store
        .update_session(
            SESSION,
            darkwire_core::session_store::UpdateSession {
                agent_id: Some(Some("deleted".to_owned())),
                ..Default::default()
            },
        )
        .unwrap();

    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();
    client.send(user(SESSION, "hi"));
    client.until_seen("notice").await;

    let ServerMessage::Notice(notice) = &client.of("notice")[0] else {
        panic!("expected a notice");
    };
    assert_eq!(notice.event.kind, NoticeKind::AgentFallback);
    assert!(notice.event.message.contains("no longer exists"));
    // Deliberately carries no turn id: it is about the conversation's binding,
    // and a notice addressed to a turn the transcript has no item for is one the
    // client silently drops.
    assert_eq!(notice.event.turn_id, None);
}

#[tokio::test]
async fn says_so_differently_when_the_agent_is_merely_switched_off() {
    let h = harness(&HarnessOptions {
        agents: vec![("paused", false)],
        ..HarnessOptions::default()
    });
    h.store
        .update_session(
            SESSION,
            darkwire_core::session_store::UpdateSession {
                agent_id: Some(Some("paused".to_owned())),
                ..Default::default()
            },
        )
        .unwrap();

    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();
    client.send(user(SESSION, "hi"));
    client.until_seen("notice").await;

    let ServerMessage::Notice(notice) = &client.of("notice")[0] else {
        panic!("expected a notice");
    };
    assert!(notice.event.message.contains("switched off"));
}

#[tokio::test]
async fn does_not_raise_the_notice_when_the_binding_resolves() {
    let h = harness(&HarnessOptions {
        agents: vec![("writer", true)],
        ..HarnessOptions::default()
    });
    h.store
        .update_session(
            SESSION,
            darkwire_core::session_store::UpdateSession {
                agent_id: Some(Some("writer".to_owned())),
                ..Default::default()
            },
        )
        .unwrap();

    let client = h.plain();
    client.until_seen("connected").await;
    client.reset();
    client.send(user(SESSION, "hi"));
    client.until_seen("message.ack").await;
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(client.of("notice").is_empty());
}

#[tokio::test]
async fn takes_the_agent_a_session_new_names_as_the_connection_default() {
    // The web UI resends the agent on every message, which is what hid this; a
    // channel does not.
    let h = harness(&HarnessOptions {
        agents: vec![("writer", true)],
        ..HarnessOptions::default()
    });
    let client = h.plain();
    client.until_seen("connected").await;

    client.send(json!({
        "type": "session.new", "sessionKey": "web:new", "agentId": "writer",
    }));
    client.until_seen("session.status").await;
    client.send(user("web:new", "hi"));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(h.runner.turn(0).input.agent_id.as_deref(), Some("writer"));
}

// Announcing a move and a clear

#[tokio::test]
async fn re_emits_the_status_with_the_workspace_the_store_now_holds() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hi"));
    client.until_seen("message.ack").await;

    h.store
        .update_session(
            SESSION,
            darkwire_core::session_store::UpdateSession {
                workspace_id: Some("research".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    client.reset();
    h.hub.session_moved(SESSION).await;
    client.until_seen("session.status").await;

    let ServerMessage::SessionStatus(status) = &client.of("session.status")[0] else {
        panic!("expected a status");
    };
    assert_eq!(status.event.workspace_id.as_deref(), Some("research"));
}

#[tokio::test]
async fn creates_a_session_in_the_workspace_its_first_message_names() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    // A tab that never sent `session.new`: its key came from the server, and
    // the composer's choice rides on the message instead.
    client.send(json!({
        "type": "user.message",
        "sessionKey": SESSION,
        "content": "hi",
        "workspaceId": "research",
    }));
    for _ in 0..500 {
        if h.runner.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        h.runner.turn(0).input.workspace_id.as_deref(),
        Some("research")
    );
    h.runner.turn(0).end();
}

#[tokio::test]
async fn says_nothing_for_a_session_nobody_has_open() {
    let h = harness(&HarnessOptions::default());
    // A PATCH for a conversation nobody has open must not bring hub state into
    // existence for it.
    h.hub.session_moved("never-opened").await;
    assert_eq!(h.hub.session_count(), 0);
}

#[tokio::test]
async fn announces_a_cleared_conversation_to_every_attached_tab() {
    let h = harness(&HarnessOptions::default());
    let one = h.plain();
    let two = h.plain();
    one.until_seen("connected").await;
    two.until_seen("connected").await;
    one.reset();
    two.reset();

    h.hub.session_cleared(SESSION);
    one.until_seen("session.reset").await;
    two.until_seen("session.reset").await;
    assert_eq!(seq(&one.of("session.reset")[0]), 1);

    // And nothing at all for a session nobody has open.
    h.hub.session_cleared("never-opened");
    assert_eq!(h.hub.session_count(), 1);
}

// Compaction

fn compact(session_key: &str) -> serde_json::Value {
    json!({ "type": "session.compact", "sessionKey": session_key })
}

fn continued(client: &TestClient) -> String {
    let ServerMessage::SessionCompacted(event) = &client.of("session.compacted")[0] else {
        panic!("expected a session.compacted frame");
    };
    event.event.continued_key.clone()
}

async fn until_watchers(h: &Harness, session_key: &str, count: usize) {
    for _ in 0..2_000 {
        if h.hub.watchers(session_key) == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("{session_key} never reached {count} watchers");
}

#[tokio::test]
async fn compacting_moves_every_tab_to_the_new_session() {
    let h = harness(&HarnessOptions::default());
    let asking = h.plain();
    let watching = h.plain();
    asking.until_seen("connected").await;
    watching.until_seen("connected").await;

    asking.send(compact(SESSION));
    watching.until_seen("session.compacted").await;

    let new_key = continued(&watching);
    assert!(new_key.starts_with("web:1:"), "{new_key}");
    until_watchers(&h, &new_key, 2).await;
    assert_eq!(h.hub.watchers(SESSION), 0);
    assert_eq!(h.runner.compactions.lock()[0].session_key, SESSION);
}

#[tokio::test]
async fn compacting_is_refused_while_a_turn_runs() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;
    client.reset();

    client.send(compact(SESSION));
    client.until_seen("error").await;

    let ServerMessage::Error(error) = &client.of("error")[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(error.code, ErrorCode::SessionBusy);
    assert!(h.runner.compactions.lock().is_empty());
    turn.end();
}

#[tokio::test]
async fn a_failed_compaction_leaves_everyone_where_they_were() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    *h.runner.refuse_compaction.lock() =
        Some(WireError::new(ErrorKind::Provider, "the model is down"));

    client.send(compact(SESSION));
    client.until_seen("error").await;

    let ServerMessage::Error(error) = &client.of("error")[0] else {
        panic!("expected an error frame");
    };
    assert_eq!(error.message, "the model is down");
    assert_eq!(h.hub.watchers(SESSION), 1);
    // The claim is let go, so the conversation carries on where it was.
    client.send(user(SESSION, "next"));
    until_turns(&h, 1).await;
    assert_eq!(h.runner.turn(0).input.session_key, SESSION);
    h.runner.turn(0).end();
}

#[tokio::test]
async fn a_message_sent_while_compacting_runs_in_the_new_session() {
    let h = harness(&HarnessOptions::default());
    let asking = h.plain();
    let other = h.plain();
    asking.until_seen("connected").await;
    other.until_seen("connected").await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *h.runner.hold_compaction.lock() = Some(Arc::clone(&hold));

    asking.send(compact(SESSION));
    for _ in 0..2_000 {
        if !h.runner.compactions.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    other.send(user(SESSION, "while it summarised"));
    other.until_seen("message.ack").await;
    assert_eq!(h.runner.count(), 0, "held behind the compaction");

    hold.notify_one();
    until_turns(&h, 1).await;

    let new_key = h.runner.compactions.lock()[0].new_key.clone();
    assert_eq!(h.runner.turn(0).input.session_key, new_key);
    h.runner.turn(0).end();
}

/// Runs one turn that reports `used` of a 1,000-token window.
async fn fill(h: &Harness, client: &TestClient, used: u64) {
    h.store
        .ensure_session(SESSION, CreateSession::default())
        .unwrap();
    client.send(user(SESSION, "first"));
    let turn = started(h, client).await;
    turn.emit(ContextUsage {
        tag: ContextUsageTag,
        session_key: SESSION.to_owned(),
        estimated_tokens: used,
        context_window_tokens: 1_000,
        breakdown: IndexMap::new(),
        measured: false,
    });
    turn.end();
    client.until_seen("turn.end").await;
    client.reset();
}

#[tokio::test]
async fn a_nearly_full_conversation_is_compacted_before_the_next_message() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    h.runner.auto.store(true, Ordering::SeqCst);
    fill(&h, &client, 900).await;

    client.send(user(SESSION, "second"));
    until_turns(&h, 2).await;

    let new_key = h.runner.compactions.lock()[0].new_key.clone();
    assert_eq!(h.runner.turn(1).input.session_key, new_key);
    client
        .until("a compacted notice", |frames| {
            frames.iter().any(|frame| {
                matches!(frame, ServerMessage::Notice(notice)
                    if notice.event.kind == NoticeKind::Compacted)
            })
        })
        .await;
    h.runner.turn(1).end();
    client.until_seen("turn.end").await;

    // The next message goes on in the new session, which has no usage yet.
    client.send(user(&new_key, "third"));
    until_turns(&h, 3).await;
    assert_eq!(h.runner.turn(2).input.session_key, new_key);
    assert_eq!(h.runner.compactions.lock().len(), 1);
    h.runner.turn(2).end();
}

/// Holds every compaction until the returned handle is notified.
fn hold(h: &Harness) -> Arc<tokio::sync::Notify> {
    let hold = Arc::new(tokio::sync::Notify::new());
    *h.runner.hold_compaction.lock() = Some(Arc::clone(&hold));
    hold
}

async fn until_compacting(h: &Harness) {
    for _ in 0..2_000 {
        if !h.runner.compactions.lock().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("no compaction started");
}

#[tokio::test]
async fn the_asking_tab_is_answered_while_the_summary_runs() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    let _hold = hold(&h);

    client.send(compact(SESSION));
    until_compacting(&h).await;
    client.send(json!({ "type": "ping" }));

    client.until_seen("pong").await;
}

#[tokio::test]
async fn the_asking_tab_can_stop_the_summary() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    let _hold = hold(&h);

    client.send(compact(SESSION));
    until_compacting(&h).await;
    client.send(json!({ "type": "turn.stop", "sessionKey": SESSION }));
    client.until_seen("error").await;

    // Let go, so the conversation carries on where it was.
    *h.runner.hold_compaction.lock() = None;
    client.send(user(SESSION, "next"));
    until_turns(&h, 1).await;
    assert_eq!(h.runner.turn(0).input.session_key, SESSION);
    h.runner.turn(0).end();
}

#[tokio::test]
async fn a_summary_outlives_the_tab_that_asked_for_it() {
    let h = harness(&HarnessOptions::default());
    let asking = h.plain();
    let other = h.plain();
    asking.until_seen("connected").await;
    other.until_seen("connected").await;
    let held = hold(&h);

    asking.send(compact(SESSION));
    until_compacting(&h).await;
    asking.client.close();
    held.notify_one();
    other.until_seen("session.compacted").await;

    let new_key = continued(&other);
    other.send(user(&new_key, "carry on"));
    until_turns(&h, 1).await;
    assert_eq!(h.runner.turn(0).input.session_key, new_key);
    h.runner.turn(0).end();
}

#[tokio::test]
async fn a_message_resent_during_an_automatic_summary_runs_once() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    h.runner.auto.store(true, Ordering::SeqCst);
    fill(&h, &client, 950).await;
    let held = hold(&h);

    let second = json!({
        "type": "user.message", "sessionKey": SESSION, "content": "second",
        "clientMessageId": "c-2",
    });
    client.send(second.clone());
    until_compacting(&h).await;
    client.send(second);
    held.notify_one();
    until_turns(&h, 2).await;
    h.runner.turn(1).end();
    client.until_seen("turn.end").await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }

    assert_eq!(h.runner.count(), 2, "the resend did not run again");
    let new_key = h.runner.compactions.lock()[0].new_key.clone();
    assert_eq!(h.runner.turn(1).input.session_key, new_key);
}

#[tokio::test]
async fn a_conversation_below_the_line_or_with_it_switched_off_is_left_alone() {
    for (used, auto) in [(899, true), (950, false)] {
        let h = harness(&HarnessOptions::default());
        let client = h.plain();
        client.until_seen("connected").await;
        h.runner.auto.store(auto, Ordering::SeqCst);
        fill(&h, &client, used).await;

        client.send(user(SESSION, "second"));
        until_turns(&h, 2).await;

        assert!(h.runner.compactions.lock().is_empty(), "{used} {auto}");
        assert_eq!(h.runner.turn(1).input.session_key, SESSION);
        h.runner.turn(1).end();
    }
}

// Posted results

fn posted(text: &str) -> Post {
    Post {
        session_key: SESSION.to_owned(),
        agent_id: Some("helper".to_owned()),
        workspace_id: None,
        text: text.to_owned(),
        from: Delivered {
            kind: DeliveredKind::Exec,
            id: "1".to_owned(),
            label: "make".to_owned(),
            status: DeliveredStatus::Ok,
        },
    }
}

fn with_row(h: &Harness, key: &str, create: CreateSession) {
    h.store.ensure_session(key, create).unwrap();
}

fn helper_agent() -> HarnessOptions {
    HarnessOptions {
        agents: vec![("helper", true)],
        ..HarnessOptions::default()
    }
}

#[tokio::test]
async fn a_post_to_an_idle_session_wakes_it_with_a_turn_on_the_posting_agent() {
    let h = harness(&helper_agent());
    with_row(&h, SESSION, CreateSession::default());

    // Nobody is connected: the result still runs.
    h.hub
        .post(posted("[Background job 1 finished: make]"))
        .await;

    until_turns(&h, 1).await;
    let turn = h.runner.turn(0);
    assert_eq!(turn.input.agent_id.as_deref(), Some("helper"));
    let message = darkwire_core::user_message(turn.input.content.clone());
    assert_eq!(
        message.from.map(|from| from.kind),
        Some(DeliveredKind::Exec)
    );
}

#[tokio::test]
async fn a_post_to_a_running_turn_is_read_as_a_steer_that_names_its_source() {
    let h = harness(&HarnessOptions::default());
    with_row(&h, SESSION, CreateSession::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;

    h.hub
        .post(posted("[Background job 1 finished: make]"))
        .await;

    until_queued(&h, 1).await;
    let queued = h.steering.peek(SESSION).unwrap();
    assert_eq!(queued.content, "[Background job 1 finished: make]");
    assert_eq!(queued.from.map(|from| from.id), Some("1".to_owned()));
    assert_eq!(queued.route.agent_id.as_deref(), Some("helper"));
    turn.end();
}

#[tokio::test]
async fn a_post_the_turn_never_read_runs_after_it_and_keeps_its_source() {
    let h = harness(&helper_agent());
    with_row(&h, SESSION, CreateSession::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;
    h.hub.post(posted("done")).await;
    until_queued(&h, 1).await;

    turn.end();

    until_turns(&h, 2).await;
    let next = h.runner.turn(1);
    assert_eq!(next.input.agent_id.as_deref(), Some("helper"));
    assert!(matches!(next.input.content, Content::Delivered(ref text, _) if text == "done"));
}

#[tokio::test]
async fn a_post_is_not_refused_by_a_full_queue() {
    let h = harness(&HarnessOptions {
        max_queue_depth: Some(1),
        ..HarnessOptions::default()
    });
    with_row(&h, SESSION, CreateSession::default());
    let client = h.plain();
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;
    // The steering queue is closed, so posts queue as turns.
    let _ = h.steering.close(SESSION);
    client.send(user(SESSION, "fills the queue"));
    client.until_seen("message.queued").await;

    h.hub.post(posted("still lands")).await;
    turn.end();

    until_turns(&h, 2).await;
    h.runner.turn(1).end();
    until_turns(&h, 3).await;
    assert!(matches!(
        h.runner.turn(2).input.content,
        Content::Delivered(ref text, _) if text == "still lands"
    ));
}

#[tokio::test]
async fn a_post_to_a_session_that_is_gone_is_dropped() {
    let h = harness(&HarnessOptions::default());

    h.hub.post(posted("nobody reads this")).await;

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(h.runner.count(), 0);
    assert!(h.store.get_session(SESSION).unwrap().is_none());
}

#[tokio::test]
async fn a_post_to_a_subagent_session_goes_to_the_conversation_above_it() {
    let h = harness(&HarnessOptions::default());
    with_row(&h, SESSION, CreateSession::default());
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        SUBAGENT_METADATA_KEY.to_owned(),
        serde_json::to_value(SubagentLineage {
            parent_session_key: SESSION.to_owned(),
            parent_turn_id: "turn-1".to_owned(),
            parent_call_id: "call-1".to_owned(),
            agent_id: "researcher".to_owned(),
            depth: 1,
        })
        .unwrap(),
    );
    with_row(
        &h,
        "child",
        CreateSession {
            origin: Some(SUBAGENT_ORIGIN.to_owned()),
            metadata: Some(metadata),
            ..CreateSession::default()
        },
    );

    h.hub
        .post(Post {
            session_key: "child".to_owned(),
            ..posted("for the parent")
        })
        .await;

    until_turns(&h, 1).await;
    assert_eq!(h.runner.turn(0).input.session_key, SESSION);
}

#[tokio::test]
async fn a_post_to_a_scheduled_run_is_dropped() {
    let h = harness(&HarnessOptions::default());
    with_row(
        &h,
        SESSION,
        CreateSession {
            origin: Some(AUTOMATION_ORIGIN.to_owned()),
            ..CreateSession::default()
        },
    );

    h.hub.post(posted("nobody owns this turn")).await;

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(h.runner.count(), 0);
}

#[tokio::test]
async fn an_unread_steer_runs_as_its_sender_after_the_sender_has_gone() {
    let h = harness(&helper_agent());
    let client = h.connect(ConnectOptions {
        agent_id: Some("helper".to_owned()),
        ..ConnectOptions::default()
    });
    client.until_seen("connected").await;
    client.send(user(SESSION, "hello"));
    let turn = started(&h, &client).await;
    client.send(steer("one more thing", "s1"));
    until_queued(&h, 1).await;

    client.client.close();
    turn.end();

    until_turns(&h, 2).await;
    assert_eq!(h.runner.turn(1).input.agent_id.as_deref(), Some("helper"));
}

// The list of waiting approvals

/// The approvals named in the newest `approvals.pending` a client holds.
fn waiting(client: &TestClient) -> Option<Vec<(String, String)>> {
    client
        .of("approvals.pending")
        .last()
        .map(|frame| match frame {
            ServerMessage::ApprovalsPending(event) => event
                .event
                .approvals
                .iter()
                .map(|entry| (entry.session_key.clone(), entry.call_id.clone()))
                .collect(),
            _ => unreachable!("filtered by type"),
        })
}

async fn until_waiting(client: &TestClient, expected: &[(&str, &str)]) {
    let expected: Vec<(String, String)> = expected
        .iter()
        .map(|(session, call)| ((*session).to_owned(), (*call).to_owned()))
        .collect();
    client
        .until("the expected approvals.pending", |_| {
            waiting(client).as_ref() == Some(&expected)
        })
        .await;
}

#[tokio::test]
async fn tells_a_tab_on_another_session_what_is_waiting() {
    let h = harness(&HarnessOptions::default());
    let owner = h.plain();
    let other = h.connect(ConnectOptions {
        session_key: Some("web:2".to_owned()),
        ..ConnectOptions::default()
    });
    owner.until_seen("connected").await;
    other.until_seen("connected").await;

    let pending = park_on(&h, SESSION, SESSION);
    until_waiting(&other, &[(SESSION, "call-1")]).await;
    until_waiting(&owner, &[(SESSION, "call-1")]).await;

    owner.send(json!({
        "type": "tool.approve", "callId": "call-1", "approved": true, "scope": "once",
    }));
    assert!(pending.await.unwrap().approved);
    until_waiting(&other, &[]).await;
    until_waiting(&owner, &[]).await;
}

#[tokio::test]
async fn names_the_conversation_for_a_subagent_prompt() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;

    let _pending = park_on(&h, "web:1:sub:1", SESSION);
    until_waiting(&client, &[(SESSION, "call-1")]).await;
}

#[tokio::test]
async fn greets_a_tab_that_arrives_after_the_prompt_with_the_list() {
    // A broadcast skips a session nobody is in, so the late tab hears it on
    // attach or not at all.
    let h = harness(&HarnessOptions::default());
    let owner = h.plain();
    owner.until_seen("connected").await;
    let _pending = park_on(&h, SESSION, SESSION);
    until_parked(&h).await;

    let late = h.connect(ConnectOptions {
        session_key: Some("web:2".to_owned()),
        ..ConnectOptions::default()
    });
    until_waiting(&late, &[(SESSION, "call-1")]).await;
}

#[tokio::test]
async fn greets_a_tab_that_switches_session_with_the_list() {
    let h = harness(&HarnessOptions::default());
    let client = h.plain();
    client.until_seen("connected").await;
    let _pending = park_on(&h, SESSION, SESSION);
    until_waiting(&client, &[(SESSION, "call-1")]).await;

    client.reset();
    client.send(json!({ "type": "session.switch", "sessionKey": "web:2" }));
    until_waiting(&client, &[(SESSION, "call-1")]).await;
}

#[tokio::test]
async fn greets_a_resuming_tab_with_the_list_after_its_replay() {
    let h = harness(&HarnessOptions::default());
    let owner = h.plain();
    owner.until_seen("connected").await;
    let _pending = park_on(&h, SESSION, SESSION);
    until_parked(&h).await;

    let tab = h.connect(ConnectOptions {
        awaits_resume: true,
        ..ConnectOptions::default()
    });
    tab.until_seen("connected").await;
    fence(&tab).await;
    // Not before it says where it is: the greeting waits for the resume.
    assert!(tab.of("approvals.pending").is_empty());

    tab.send(json!({ "type": "session.resume", "sessionKey": SESSION, "lastSeq": 0 }));
    until_waiting(&tab, &[(SESSION, "call-1")]).await;
    let types = tab.types();
    let replay = types.iter().position(|t| *t == "session.replay").unwrap();
    let listed = types
        .iter()
        .rposition(|t| *t == "approvals.pending")
        .unwrap();
    assert!(replay < listed);
}
