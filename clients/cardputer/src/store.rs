//! What the app knows: the open conversation, approvals, and where the
//! server's turn stands. Frames and REST answers go in; pages read it.
//!
//! The conversation is two parts. Stored rows come over REST, newest first,
//! a page at a time. The running turn comes from frames, and when it ends
//! its rows are read again, so nothing is built twice.

use std::collections::VecDeque;

use darkwire_protocol::messages::{ChatMessage, Clip, ContentPart, StopReason, StoredMessage};
use darkwire_protocol::rest::SessionMessagesResponse;
use darkwire_protocol::subagent::SubagentRunRef;
use darkwire_protocol::tasks::TaskItem;
use darkwire_protocol::tools::ToolRisk;
use darkwire_protocol::ws::{
    NestedAgentEvent, PendingApproval, Posted, RunningJob, ServerMessage, ToolApprovalRequest,
};
use serde_json::Value;

/// The most entries a conversation keeps on the device.
pub const MAX_ENTRIES: usize = 64;

/// The most text a conversation keeps on the device, in bytes.
pub const MAX_TEXT: usize = 256 * 1024;

/// The tool that writes a conversation's plan.
const TODO: &str = "todo";

/// The longest one line of a tool's arguments, as a card shows it.
const SUMMARY_CHARS: usize = 120;

/// One thing in a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// What the person wrote.
    User(String),
    /// What the model answered.
    Answer(String),
    /// A tool call and, once in, its result.
    Tool(Tool),
    /// A line about the turn: a notice, an error, a stop.
    Note(Tone, String),
    /// The model's reasoning: how long it took, once known, and its words
    /// when they are shown.
    Thought(Option<u64>, String),
}

/// How a note reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Plain.
    Info,
    /// Worth a look.
    Warning,
    /// Something failed.
    Critical,
}

/// A tool call as a card shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    /// The call's id.
    pub call: String,
    /// The tool.
    pub name: String,
    /// One line of its arguments.
    pub summary: String,
    /// Whether it failed, and what it answered. `None` while it runs.
    pub result: Option<(bool, String)>,
    /// A subagent's session, when the call is a subagent's.
    pub scope: Option<String>,
    /// The subagent's turn, when the call is a subagent's: it ran there.
    pub turn: Option<String>,
    /// The conversation a call that delegated had its subagent run in.
    pub child: Option<String>,
}

/// An entry: an item, and the row it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The row's seq. 0 for what came from frames.
    pub seq: u64,
    /// The turn that wrote it.
    pub turn: Option<String>,
    /// What it shows.
    pub item: Item,
    /// Where in its row the text was clipped, when it was: a JSON Pointer.
    pub clipped: Option<String>,
    /// The row has an image or a file, which an edit from here would drop.
    pub attached: bool,
}

impl Entry {
    fn bytes(&self) -> usize {
        match &self.item {
            Item::User(t) | Item::Answer(t) | Item::Note(_, t) | Item::Thought(_, t) => t.len(),
            Item::Tool(t) => t.summary.len() + t.result.as_ref().map_or(0, |(_, r)| r.len()),
        }
    }
}

/// A message sent and not yet in the stored rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// Its `clientMessageId`.
    pub id: String,
    /// What it says.
    pub text: String,
    /// The server took it.
    pub acked: bool,
    /// The server refused it, and why.
    pub refused: Option<String>,
}

/// The open conversation.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    /// Its key.
    pub key: String,
    /// Stored rows, oldest first.
    pub stored: VecDeque<Entry>,
    /// Where the next older page starts, when there is one.
    pub older: Option<String>,
    /// Newer rows were dropped to keep the window; read the tail again.
    pub trimmed: bool,
    /// The tail has been read at least once.
    pub loaded: bool,
    /// The running turn, from frames.
    pub live: Vec<Entry>,
    /// The running turn's id.
    pub turn: Option<String>,
    /// The message this app sent that the running turn answers.
    pub question: Option<String>,
    /// Sent messages not stored yet.
    pub pending: Vec<Pending>,
    /// The newest stored row read: where a branch after the last entry ends.
    pub newest: u64,
}

impl Transcript {
    /// An empty one for `key`.
    pub fn new(key: &str) -> Self {
        Self {
            key: key.to_owned(),
            ..Self::default()
        }
    }

    /// Everything to show, oldest first.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.stored.iter().chain(&self.live)
    }

    /// Takes the newest page of rows, newest first as the server sends them.
    pub fn set_tail(&mut self, rows: &[StoredMessage], older: Option<String>) {
        self.stored.clear();
        self.trimmed = false;
        self.loaded = true;
        self.newest = rows.iter().map(|r| r.seq).max().unwrap_or(0);
        self.older = older;
        for row in rows.iter().rev() {
            self.push_row(row);
        }
        self.drop_running();
        if self.turn.is_none() {
            self.live.clear();
        }
        let stored: Vec<&str> = self
            .stored
            .iter()
            .filter_map(|e| match &e.item {
                Item::User(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        self.pending
            .retain(|p| !p.acked || !stored.contains(&p.text.as_str()));
    }

    /// Takes the newest page, with what it says about its rows.
    pub fn read_tail(&mut self, page: &SessionMessagesResponse) {
        self.set_tail(&page.messages, page.next_cursor.clone());
        self.link_runs(&page.subagent_runs);
        self.mark_failures(&page.failures, 0);
    }

    /// Puts an older page before what is held. Returns how many entries
    /// went in front.
    pub fn read_older(&mut self, page: &SessionMessagesResponse) -> usize {
        let added = self.add_older(&page.messages, page.next_cursor.clone());
        self.link_runs(&page.subagent_runs);
        let added = added + self.mark_failures(&page.failures, added);
        self.fit();
        added
    }

    /// Names the conversation each call that delegated had its subagent run
    /// in, as a page of rows lists them.
    pub fn link_runs<'a>(
        &mut self,
        runs: impl IntoIterator<Item = (&'a String, &'a SubagentRunRef)>,
    ) {
        for (call, run) in runs {
            for e in &mut self.stored {
                if let Item::Tool(t) = &mut e.item
                    && t.call == *call
                {
                    t.child = Some(run.session_key.clone());
                }
            }
        }
    }

    /// Puts an older page, newest first, before what is held. Returns how
    /// many entries went in front, which moves every place after them.
    pub fn add_older(&mut self, rows: &[StoredMessage], older: Option<String>) -> usize {
        let mut page = VecDeque::new();
        std::mem::swap(&mut page, &mut self.stored);
        for row in rows.iter().rev() {
            self.push_row(row);
        }
        let added = self.stored.len();
        self.stored.extend(page);
        self.older = older;
        self.drop_running();
        self.fit();
        added
    }

    /// Puts why a failed turn failed after its last row held: the turn
    /// stored nothing else to say so. Every page lists every failure, so a
    /// turn already marked is left. Returns how many went in before
    /// `front`.
    fn mark_failures<'a>(
        &mut self,
        failures: impl IntoIterator<Item = (&'a String, &'a String)>,
        front: usize,
    ) -> usize {
        let mut before = 0;
        for (turn, why) in failures {
            let Some(last) = self
                .stored
                .iter()
                .rposition(|e| e.turn.as_ref() == Some(turn))
            else {
                continue;
            };
            let note = Item::Note(Tone::Critical, why.clone());
            if self.stored[last].item == note {
                continue;
            }
            let entry = Entry {
                seq: self.stored[last].seq,
                turn: Some(turn.clone()),
                item: note,
                clipped: None,
                attached: false,
            };
            self.stored.insert(last + 1, entry);
            if last < front + before {
                before += 1;
            }
        }
        before
    }

    /// Keeps the window after reading older rows: the newest go, and the
    /// tail is read again on the way back down. The tail page itself is
    /// never cut, since server cursors cannot point inside it; its limit
    /// and the clip keep it small.
    fn fit(&mut self) {
        let mut bytes: usize = self.stored.iter().map(Entry::bytes).sum();
        while self.stored.len() > MAX_ENTRIES || (bytes > MAX_TEXT && self.stored.len() > 1) {
            self.trimmed = true;
            bytes -= self.stored.pop_back().as_ref().map_or(0, Entry::bytes);
        }
    }

    /// Rows of the running turn are its frames' to show.
    fn drop_running(&mut self) {
        if let Some(turn) = &self.turn {
            self.stored.retain(|e| e.turn.as_ref() != Some(turn));
        }
    }

    fn push_row(&mut self, row: &StoredMessage) {
        let turn = row.turn_id.clone();
        // The first text the row clipped: what Read whole opens.
        let clipped = row
            .clipped
            .iter()
            .find(|c| c.path.starts_with("/message/content/") && c.path.ends_with("/text"))
            .map(|c| c.path.clone());
        let entry = |item| Entry {
            seq: row.seq,
            turn: turn.clone(),
            item,
            clipped: None,
            attached: false,
        };
        match &row.message {
            ChatMessage::User(user) => {
                let text = text_of(&user.content);
                let text = text.strip_prefix(STEER_PREFIX).unwrap_or(&text).to_owned();
                self.stored.push_back(Entry {
                    clipped,
                    attached: user
                        .content
                        .iter()
                        .any(|p| !matches!(p, ContentPart::Text(_))),
                    ..entry(Item::User(text))
                });
            }
            ChatMessage::Assistant(answer) => {
                let words = answer.reasoning.clone().unwrap_or_default();
                if !words.is_empty() || answer.reasoning_ms.is_some() {
                    // Left out of the read, or clipped in it: either way the
                    // row holds it whole.
                    let path = "/message/reasoning";
                    let whole = row.clipped.iter().any(|c| c.path == path);
                    self.stored.push_back(Entry {
                        clipped: whole.then(|| path.to_owned()),
                        ..entry(Item::Thought(answer.reasoning_ms, words))
                    });
                }
                let text = text_of(&answer.content);
                if !text.trim().is_empty() {
                    self.stored.push_back(Entry {
                        clipped,
                        ..entry(Item::Answer(text))
                    });
                }
                for call in &answer.tool_calls {
                    let args = serde_json::from_str(&call.arguments_json)
                        .unwrap_or_else(|_| Value::String(call.arguments_json.clone()));
                    self.stored.push_back(entry(Item::Tool(Tool {
                        call: call.id.clone(),
                        name: call.name.clone(),
                        summary: summary(&args),
                        result: None,
                        scope: None,
                        turn: None,
                        child: None,
                    })));
                }
            }
            ChatMessage::Tool(result) => {
                let content = unwrap_tool_output(&result.content);
                let found = self
                    .stored
                    .iter_mut()
                    .rev()
                    .find_map(|e| match &mut e.item {
                        Item::Tool(t) if t.call == result.tool_call_id => Some(t),
                        _ => None,
                    });
                match found {
                    Some(tool) => tool.result = Some((!result.is_error, content)),
                    None => self.stored.push_back(entry(Item::Tool(Tool {
                        call: result.tool_call_id.clone(),
                        name: result.name.clone(),
                        summary: String::new(),
                        result: Some((!result.is_error, content)),
                        scope: None,
                        turn: None,
                        child: None,
                    }))),
                }
            }
            ChatMessage::System(_) => {}
        }
    }

    fn live_tool(&mut self, call: &str) -> Option<&mut Tool> {
        self.live.iter_mut().rev().find_map(|e| match &mut e.item {
            Item::Tool(t) if t.call == call => Some(t),
            _ => None,
        })
    }

    /// A turn started, or a resume replayed its start.
    fn start_turn(&mut self, turn: &str, posted: Option<&Posted>) {
        // A replayed start keeps the question it already took.
        if self.turn.as_deref() != Some(turn) {
            self.question = if posted.is_some() {
                None
            } else {
                self.take_question()
            };
        }
        self.turn = Some(turn.to_owned());
        self.live.clear();
        if let Some(question) = self.question.clone() {
            self.push_live(Item::User(question));
        }
        if let Some(posted) = posted {
            self.push_live(Item::Note(Tone::Info, posted.text.clone()));
        }
    }

    /// The oldest message the server took and has not answered: the server
    /// runs a conversation's messages in the order it took them. A turn
    /// another client started while this one's message waited takes it
    /// early, until the tail is read again.
    fn take_question(&mut self) -> Option<String> {
        let at = self
            .pending
            .iter()
            .position(|p| p.acked && p.refused.is_none())?;
        Some(self.pending.remove(at).text)
    }

    fn push_live(&mut self, item: Item) {
        self.live.push(Entry {
            seq: 0,
            turn: self.turn.clone(),
            item,
            clipped: None,
            attached: false,
        });
    }
}

/// An approval the open conversation waits on.
#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    /// The call.
    pub call: String,
    /// Its turn.
    pub turn: String,
    /// A subagent's session, when the call is a subagent's.
    pub scope: Option<String>,
    /// The tool.
    pub name: String,
    /// What the tool may do.
    pub risk: ToolRisk,
    /// The arguments as the frame carried them, maybe clipped.
    pub args: Value,
    /// The strings in them that were clipped, with paths into the
    /// arguments.
    pub clipped: Vec<Clip>,
    /// The command line, for a tool with command rules.
    pub argv: Option<Vec<String>>,
    /// Whether `argv` runs through a shell: a rule for one would cover every
    /// program.
    pub shell: bool,
    /// When it times out, on the server's clock.
    pub expires_at_ms: u64,
}

impl Prompt {
    fn from(request: &ToolApprovalRequest, scope: Option<String>) -> Self {
        Self {
            call: request.call_id.clone(),
            turn: request.turn_id.clone(),
            scope,
            name: request.name.clone(),
            risk: request.risk,
            args: request.args.clone(),
            clipped: request
                .clipped
                .iter()
                .filter_map(|c| {
                    Some(Clip {
                        path: c.path.strip_prefix("/args")?.to_owned(),
                        chars: c.chars,
                    })
                })
                .collect(),
            argv: request.command.as_ref().map(|c| c.argv.clone()),
            shell: request.command.as_ref().is_some_and(|c| c.shell),
            expires_at_ms: request.expires_at_ms,
        }
    }
}

/// What a frame asks the app to do beyond the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Read the open conversation's newest rows.
    FetchTail,
    /// Read the open conversation's task list: the agent wrote it.
    FetchTasks,
    /// An approval arrived for the open conversation.
    Approval,
    /// A turn ended, or failed.
    TurnEnded {
        /// It stopped on an error.
        failed: bool,
    },
    /// The conversation carries on under another key.
    Follow(String),
    /// Something to tell the person that has no place in the transcript.
    Toast(String),
    /// A notification from the server: its title and body.
    Notify(String, String),
}

/// The app's state.
#[derive(Debug, Default)]
pub struct Store {
    /// The open conversation.
    pub transcript: Option<Transcript>,
    /// The approval it waits on.
    pub prompt: Option<Prompt>,
    /// Every approval waiting, in every session.
    pub waiting: Vec<PendingApproval>,
    /// A turn runs in the open conversation.
    pub busy: bool,
    /// Messages queued behind it.
    pub queued: u64,
    /// Context use: tokens, and the window.
    pub context: Option<(u64, u64)>,
    /// The open conversation's background jobs, as the server last listed
    /// them.
    pub jobs: Vec<RunningJob>,
    /// The open conversation's plan, as last read.
    pub tasks: Vec<TaskItem>,
    /// The server's clock minus this one's, in milliseconds.
    pub clock_skew: i64,
}

impl Store {
    /// Opens `key`, empty until its tail is read.
    pub fn open(&mut self, key: &str) {
        if self.transcript.as_ref().is_some_and(|t| t.key == key) {
            return;
        }
        self.transcript = Some(Transcript::new(key));
        self.prompt = None;
        self.busy = false;
        self.queued = 0;
        self.context = None;
        self.jobs.clear();
        self.tasks.clear();
    }

    /// A message the person sent, shown until its row is read.
    pub fn sent(&mut self, id: &str, text: &str) {
        if let Some(t) = &mut self.transcript {
            t.pending.push(Pending {
                id: id.to_owned(),
                text: text.to_owned(),
                acked: false,
                refused: None,
            });
        }
    }

    /// Applies a frame. `now` is this clock's, in milliseconds since 1970.
    pub fn apply(&mut self, message: &ServerMessage, now: u64) -> Vec<Effect> {
        let mut out = Vec::new();
        match message {
            ServerMessage::Connected(c) => {
                self.clock_skew =
                    i64::try_from(c.server_time_ms).unwrap_or(0) - i64::try_from(now).unwrap_or(0);
            }
            ServerMessage::Error(e) => self.error(
                e.turn_id.as_deref(),
                e.client_message_id.as_deref(),
                &e.message,
                &mut out,
            ),
            ServerMessage::Notification(n) => {
                out.push(Effect::Notify(n.event.title.clone(), n.event.body.clone()));
            }
            ServerMessage::ApprovalsPending(p) => {
                self.waiting.clone_from(&p.event.approvals);
                if self
                    .prompt
                    .as_ref()
                    .is_some_and(|prompt| !self.waiting.iter().any(|w| w.call_id == prompt.call))
                {
                    self.prompt = None;
                }
            }
            ServerMessage::Subagent(sub) => self.subagent(sub, &mut out),
            _ => {
                if !self.turn_frame(message, &mut out) {
                    self.session_frame(message, &mut out);
                }
            }
        }
        out
    }

    /// A frame of the running turn. False when it is not one.
    fn turn_frame(&mut self, message: &ServerMessage, out: &mut Vec<Effect>) -> bool {
        match message {
            ServerMessage::TurnStart(start) => {
                if let Some(t) = self.open_on(&start.event.session_key) {
                    t.start_turn(&start.event.turn_id, start.event.posted.as_ref());
                    self.busy = true;
                    self.queued = self.queued.saturating_sub(1);
                }
            }
            ServerMessage::ReasoningDelta(d) => {
                if let Some(t) = self.on_turn(&d.event.turn_id) {
                    match t.live.last_mut() {
                        Some(Entry {
                            item: Item::Thought(_, text),
                            ..
                        }) => text.push_str(&d.event.text),
                        _ => t.push_live(Item::Thought(None, d.event.text.clone())),
                    }
                }
            }
            ServerMessage::AssistantDelta(d) => {
                if let Some(t) = self.on_turn(&d.event.turn_id) {
                    match t.live.last_mut() {
                        Some(Entry {
                            item: Item::Answer(text),
                            ..
                        }) => text.push_str(&d.event.text),
                        _ => t.push_live(Item::Answer(d.event.text.clone())),
                    }
                }
            }
            ServerMessage::ToolCall(call) => {
                if let Some(t) = self.on_turn(&call.event.turn_id) {
                    t.push_live(Item::Tool(Tool {
                        call: call.event.call_id.clone(),
                        name: call.event.name.clone(),
                        summary: summary(&call.event.args),
                        result: None,
                        scope: None,
                        turn: None,
                        child: None,
                    }));
                }
            }
            ServerMessage::ToolResult(r) => {
                if let Some(tool) = self
                    .on_turn(&r.event.turn_id)
                    .and_then(|t| t.live_tool(&r.event.call_id))
                {
                    tool.result = Some((r.event.ok, unwrap_tool_output(&r.event.content)));
                    // A subagent keeps a plan of its own, in its own session.
                    if r.event.ok && tool.name == TODO && tool.scope.is_none() {
                        out.push(Effect::FetchTasks);
                    }
                }
                if self
                    .prompt
                    .as_ref()
                    .is_some_and(|p| p.call == r.event.call_id)
                {
                    self.prompt = None;
                }
            }
            ServerMessage::ToolApprovalRequest(request) => {
                if self.on_turn(&request.event.turn_id).is_some() {
                    self.prompt = Some(Prompt::from(&request.event, None));
                    out.push(Effect::Approval);
                }
            }
            ServerMessage::Notice(n) => {
                if let Some(t) = n
                    .event
                    .turn_id
                    .as_deref()
                    .and_then(|turn| self.on_turn(turn))
                {
                    t.push_live(Item::Note(Tone::Warning, n.event.message.clone()));
                }
            }
            ServerMessage::Steer(s) => {
                if let Some(t) = self.on_turn(&s.event.turn_id) {
                    if let Some(id) = &s.event.client_message_id {
                        t.pending.retain(|p| &p.id != id);
                    }
                    t.push_live(Item::User(s.event.content.clone()));
                }
            }
            ServerMessage::TurnEnd(end) => {
                if let Some(t) = self.on_turn(&end.event.turn_id) {
                    t.turn = None;
                    self.busy = false;
                    out.push(Effect::FetchTail);
                    out.push(Effect::TurnEnded {
                        failed: end.event.stop_reason == StopReason::Error,
                    });
                }
            }
            _ => return false,
        }
        true
    }

    /// A frame about the conversation as a whole.
    fn session_frame(&mut self, message: &ServerMessage, out: &mut Vec<Effect>) {
        match message {
            ServerMessage::MessageAck(ack) => {
                if let (Some(t), Some(id)) = (
                    self.open_on(&ack.event.session_key),
                    &ack.event.client_message_id,
                ) {
                    t.pending
                        .iter_mut()
                        .filter(|p| &p.id == id)
                        .for_each(|p| p.acked = true);
                }
            }
            ServerMessage::MessageQueued(q) => {
                if self.is_open(&q.event.session_key) {
                    self.queued = q.event.queue_depth;
                }
            }
            ServerMessage::ContextUsage(c) => {
                if self.is_open(&c.event.session_key) {
                    self.context = Some((c.event.estimated_tokens, c.event.context_window_tokens));
                }
            }
            ServerMessage::SessionStatus(s) => {
                if self.is_open(&s.event.session_key) {
                    self.busy = s.event.busy;
                    self.queued = s.event.queue_depth;
                    self.jobs.clone_from(&s.event.jobs);
                }
            }
            ServerMessage::SessionReset(r) => {
                if let Some(t) = self.open_on(&r.event.session_key) {
                    let key = t.key.clone();
                    *t = Transcript::new(&key);
                    out.push(Effect::FetchTail);
                    out.push(Effect::FetchTasks);
                }
            }
            ServerMessage::SessionReplay(r) => {
                if let Some(t) = self.open_on(&r.event.session_key) {
                    t.live.clear();
                    t.turn.clone_from(&r.event.resuming_turn_id);
                    t.drop_running();
                    if !r.event.complete || !t.loaded {
                        out.push(Effect::FetchTail);
                    }
                    self.busy = r.event.resuming_turn_id.is_some();
                }
            }
            ServerMessage::SessionTruncated(cut) => {
                if let Some(t) = self.open_on(&cut.event.session_key) {
                    t.stored.retain(|e| e.seq <= cut.event.up_to_seq);
                    for row in &cut.event.messages {
                        t.push_row(row);
                    }
                }
            }
            ServerMessage::SessionCompacted(c) if self.is_open(&c.event.session_key) => {
                out.push(Effect::Follow(c.event.continued_key.clone()));
            }
            _ => {}
        }
    }

    fn error(
        &mut self,
        turn: Option<&str>,
        id: Option<&str>,
        message: &str,
        out: &mut Vec<Effect>,
    ) {
        if let Some(id) = id
            && let Some(t) = &mut self.transcript
            && let Some(p) = t.pending.iter_mut().find(|p| p.id == id)
        {
            p.refused = Some(message.to_owned());
            return;
        }
        if let Some(t) = turn.and_then(|turn| self.on_turn(turn)) {
            t.push_live(Item::Note(Tone::Critical, message.to_owned()));
            return;
        }
        out.push(Effect::Toast(message.to_owned()));
    }

    /// A subagent's run, as one line per call: its calls and approvals.
    fn subagent(&mut self, sub: &darkwire_protocol::ws::SubagentEvent, out: &mut Vec<Effect>) {
        let body = &sub.event;
        let Some(t) = self.on_turn(&body.turn_id) else {
            return;
        };
        let scope = Some(body.session_key.clone());
        if body.parent_session_key == t.key
            && let Some(tool) = t.live_tool(&body.parent_call_id)
        {
            tool.child.get_or_insert_with(|| body.session_key.clone());
        }
        match &body.event {
            NestedAgentEvent::ToolCall(call) => t.push_live(Item::Tool(Tool {
                call: call.call_id.clone(),
                name: format!("{} › {}", label(&body.label, &body.agent_id), call.name),
                summary: summary(&call.args),
                result: None,
                scope,
                turn: Some(call.turn_id.clone()),
                child: None,
            })),
            NestedAgentEvent::ToolResult(r) => {
                if let Some(tool) = t.live_tool(&r.call_id) {
                    tool.result = Some((r.ok, unwrap_tool_output(&r.content)));
                }
            }
            NestedAgentEvent::ToolApprovalRequest(request) => {
                self.prompt = Some(Prompt::from(request, scope));
                out.push(Effect::Approval);
            }
            NestedAgentEvent::Error(e) => {
                t.push_live(Item::Note(Tone::Critical, e.message.clone()));
            }
            _ => {}
        }
    }

    fn is_open(&self, key: &str) -> bool {
        self.transcript.as_ref().is_some_and(|t| t.key == key)
    }

    fn open_on(&mut self, key: &str) -> Option<&mut Transcript> {
        self.transcript.as_mut().filter(|t| t.key == key)
    }

    /// The open transcript, when `turn` is its running turn.
    fn on_turn(&mut self, turn: &str) -> Option<&mut Transcript> {
        self.transcript
            .as_mut()
            .filter(|t| t.turn.as_deref() == Some(turn))
    }
}

/// A subagent's name, or its id when it has none.
fn label<'a>(label: &'a str, id: &'a str) -> &'a str {
    if label.is_empty() { id } else { label }
}

/// The text parts of a message, with a line for each attachment.
fn text_of(parts: &[ContentPart]) -> String {
    let mut out = String::new();
    for part in parts {
        let piece = match part {
            ContentPart::Text(t) => t.text.as_str(),
            ContentPart::Image(_) => "[image]",
            ContentPart::File(_) => "[file]",
        };
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(piece);
    }
    out
}

/// One line of a call's arguments: the field that says most, or the JSON.
pub fn summary(args: &Value) -> String {
    let field = ["command", "path", "query", "url", "pattern", "description"]
        .iter()
        .find_map(|k| args.get(k));
    let line = match (field, args) {
        (Some(Value::String(s)), _) | (None, Value::String(s)) => s.clone(),
        (Some(Value::Array(parts)), _) => parts
            .iter()
            .map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join(" "),
        (_, Value::Object(map)) if map.is_empty() => String::new(),
        _ => args.to_string(),
    };
    let line = line.replace('\n', " ");
    match line.char_indices().nth(SUMMARY_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

/// What the agent puts before a steer it stores. The web's, restated.
const STEER_PREFIX: &str = "[Steering: sent by the user while this task was running]\n\n";

/// A tool's own output, out of the nonce envelope the model read it in.
/// Content that is not an envelope comes back as it is.
pub fn unwrap_tool_output(content: &str) -> String {
    let unwrapped = (|| {
        let rest = content.strip_prefix("<tool_output_")?;
        let open_end = rest.find('>')?;
        let nonce: String = rest[..open_end]
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .collect();
        if nonce.len() < 8 {
            return None;
        }
        let body = rest[open_end + 1..].strip_prefix('\n')?;
        let close = format!("\n</tool_output_{nonce}>");
        body.strip_suffix(close.as_str())
    })();
    match unwrapped {
        Some(body) => body
            .replace("<\\/tool_output_", "</tool_output_")
            .replace("<\\tool_output_", "<tool_output_"),
        None => content.to_owned(),
    }
}
