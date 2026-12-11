//! What the live connection does above its bytes: which session it is on,
//! where its cursor stands, when to dial again, and what to send once it is
//! up. Frames and instants in, frames and actions out.
//!
//! Over the network it pings on a steady beat, since a proxy in the way
//! (nginx, Cloudflare) closes a WebSocket quiet for a minute or two and TCP
//! keepalive is not traffic to it. TCP keepalive finds a dead peer. A Unix
//! socket's peer is this device, so it is never pinged and an idle app
//! never wakes.

use std::collections::VecDeque;

use darkwire_protocol::ws::{ConnectedEvent, ServerMessage};
use serde_json::json;

/// The waits between attempts, in milliseconds; the last repeats. The web's.
pub const DELAYS_MS: [u64; 6] = [400, 1_000, 2_500, 5_000, 10_000, 20_000];

/// How long a dial may take to be answered with `connected`.
pub const HANDSHAKE_MS: u64 = 10_000;

/// Frames held while the connection is down.
pub const MAX_OUTBOX: usize = 32;

/// How many connections an unacked message is written to before it is
/// given up, as the web's socket does.
pub const MAX_SENDS: u8 = 3;

/// How often an open link over the network is pinged: under the 60 s an
/// nginx proxy waits by default, and Cloudflare's 100 s.
pub const PING_MS: u64 = 45_000;

/// The close code the server signs a socket out with.
pub const CLOSE_SIGNED_OUT: u16 = 4401;

/// Where the connection stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// No connection, and none wanted: no server, signed out, or behind.
    Idle,
    /// Waiting to dial again, at this instant.
    Waiting(u64),
    /// Dialed at this instant, not yet greeted.
    Dialing(u64),
    /// Greeted and open.
    Open,
}

/// What the glue does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Write this text frame.
    Send(String),
    /// Open a new socket.
    Dial,
    /// Close the socket; [`Conn::lost`] follows.
    Hangup,
    /// The server signed this client out. Ask for a login.
    SignedOut,
}

/// Where the transcript's frames are counted from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cursor {
    /// The last `seq` applied.
    pub last_seq: u64,
    /// What `last_seq` is counted in.
    pub epoch: Option<String>,
}

/// A `user.message` sent and not yet acked.
#[derive(Debug, Clone)]
struct Unacked {
    id: String,
    frame: String,
    sends: u8,
}

/// The live connection's state.
#[derive(Debug)]
pub struct Conn {
    phase: Phase,
    attempts: usize,
    greeted: bool,
    session: Option<String>,
    cursor: Cursor,
    unacked: Vec<Unacked>,
    outbox: VecDeque<String>,
    /// Whether this link is pinged.
    pings: bool,
    /// When the next ping is due, while open.
    ping_at: u64,
}

impl Default for Conn {
    fn default() -> Self {
        Self::new()
    }
}

impl Conn {
    /// Idle, on no session.
    pub fn new() -> Self {
        Self {
            phase: Phase::Idle,
            attempts: 0,
            greeted: false,
            session: None,
            cursor: Cursor::default(),
            unacked: Vec::new(),
            outbox: VecDeque::new(),
            pings: false,
            ping_at: 0,
        }
    }

    /// Where it stands.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The session it is on.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// The cursor.
    pub fn cursor(&self) -> &Cursor {
        &self.cursor
    }

    /// Asks for a connection now.
    pub fn start(&mut self, now: u64) -> Vec<Action> {
        match self.phase {
            Phase::Idle | Phase::Waiting(_) => {
                self.phase = Phase::Dialing(now);
                vec![Action::Dial]
            }
            Phase::Dialing(_) | Phase::Open => Vec::new(),
        }
    }

    /// Wants no connection. The glue closes the socket itself.
    pub fn stop(&mut self) {
        self.phase = Phase::Idle;
        self.attempts = 0;
    }

    /// When [`Conn::tick`] wants to run next.
    pub fn deadline(&self) -> Option<u64> {
        match self.phase {
            Phase::Waiting(at) => Some(at),
            Phase::Dialing(since) => Some(since + HANDSHAKE_MS),
            Phase::Open if self.pings => Some(self.ping_at),
            Phase::Idle | Phase::Open => None,
        }
    }

    /// Runs what is due at `now`.
    pub fn tick(&mut self, now: u64) -> Vec<Action> {
        match self.phase {
            Phase::Waiting(at) if now >= at => {
                self.phase = Phase::Dialing(now);
                vec![Action::Dial]
            }
            Phase::Dialing(since) if now >= since + HANDSHAKE_MS => vec![Action::Hangup],
            Phase::Open if self.pings && now >= self.ping_at => {
                self.ping_at = now.saturating_add(PING_MS);
                vec![Action::Send(json!({"type": "ping"}).to_string())]
            }
            _ => Vec::new(),
        }
    }

    /// The socket closed or failed, with the server's close code if it sent
    /// one. Schedules the next dial.
    pub fn lost(&mut self, code: Option<u16>, now: u64) -> Vec<Action> {
        if self.phase == Phase::Idle {
            return Vec::new();
        }
        if code == Some(CLOSE_SIGNED_OUT) {
            self.phase = Phase::Idle;
            self.attempts = 0;
            return vec![Action::SignedOut];
        }
        let delay = DELAYS_MS[self.attempts.min(DELAYS_MS.len() - 1)];
        self.attempts += 1;
        self.phase = Phase::Waiting(now + delay);
        Vec::new()
    }

    /// Moves to `session`, from nothing on screen: the server replays its
    /// running turn and REST gives the rest.
    pub fn attach(&mut self, session: &str) -> Vec<Action> {
        if self.session.as_deref() == Some(session) {
            return Vec::new();
        }
        self.session = Some(session.to_owned());
        self.cursor = Cursor::default();
        if self.phase == Phase::Open {
            vec![Action::Send(resume(session, &self.cursor))]
        } else {
            Vec::new()
        }
    }

    /// Moves to a conversation made here, with nothing stored yet.
    pub fn attach_new(&mut self, session: &str) -> Vec<Action> {
        self.session = Some(session.to_owned());
        self.cursor = Cursor::default();
        let frame = serde_json::json!({"type": "session.new", "sessionKey": session}).to_string();
        self.send(frame)
    }

    /// Asks the server for the session again from 0, as after a stretch in
    /// the background, whose cursor skipped deltas.
    pub fn rewind(&mut self) -> Vec<Action> {
        self.cursor = Cursor::default();
        match (&self.session, self.phase) {
            (Some(session), Phase::Open) => vec![Action::Send(resume(session, &self.cursor))],
            _ => Vec::new(),
        }
    }

    /// Sends a frame now, or once the connection is up.
    pub fn send(&mut self, frame: String) -> Vec<Action> {
        if self.phase == Phase::Open {
            return vec![Action::Send(frame)];
        }
        if self.outbox.len() == MAX_OUTBOX {
            self.outbox.pop_front();
        }
        self.outbox.push_back(frame);
        Vec::new()
    }

    /// Sends a `user.message` that is written again on each new connection
    /// until the server acks `id`.
    pub fn send_message(&mut self, id: &str, frame: String) -> Vec<Action> {
        let open = self.phase == Phase::Open;
        self.unacked.push(Unacked {
            id: id.to_owned(),
            frame: frame.clone(),
            sends: u8::from(open),
        });
        if open {
            vec![Action::Send(frame)]
        } else {
            Vec::new()
        }
    }

    /// Whether a message is still waiting on its ack.
    pub fn unacked(&self, id: &str) -> bool {
        self.unacked.iter().any(|u| u.id == id)
    }

    /// A frame from the server. What it changes here, and what to send.
    pub fn frame(&mut self, message: &ServerMessage) -> Vec<Action> {
        let mut out = Vec::new();
        if !self.greeted {
            // The first frame, not the open, resets the waits: a server that
            // takes a socket and drops it at once is not dialed in a loop.
            self.greeted = true;
            self.attempts = 0;
        }
        match message {
            ServerMessage::Connected(connected) => out.extend(self.connected(connected)),
            ServerMessage::MessageAck(ack) => self.acked(ack.event.client_message_id.as_deref()),
            ServerMessage::Error(error) => self.acked(error.client_message_id.as_deref()),
            ServerMessage::Steer(steer) => {
                self.acked(steer.event.client_message_id.as_deref());
            }
            ServerMessage::SessionReplay(replay) => {
                self.cursor.epoch = Some(replay.event.epoch.clone());
            }
            ServerMessage::SocketSynced(synced) => {
                self.cursor = Cursor {
                    last_seq: synced.seq,
                    epoch: Some(synced.event.epoch.clone()),
                };
            }
            _ => {}
        }
        if counts(message)
            && let Some(seq) = message.seq()
        {
            self.cursor.last_seq = self.cursor.last_seq.max(seq);
        }
        out
    }

    fn acked(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            self.unacked.retain(|u| u.id != id);
        }
    }

    /// The greeting: resume, then what waited.
    fn connected(&mut self, connected: &ConnectedEvent) -> Vec<Action> {
        if let Phase::Dialing(since) = self.phase {
            self.ping_at = since.saturating_add(PING_MS);
        }
        self.phase = Phase::Open;
        let session = self
            .session
            .get_or_insert_with(|| connected.session_key.clone())
            .clone();
        if self.cursor.epoch.as_deref() != Some(connected.epoch.as_str())
            && self.cursor.last_seq > 0
        {
            // The state this cursor counted is gone. Start over.
            self.cursor = Cursor::default();
        }
        let mut out = vec![Action::Send(resume(&session, &self.cursor))];
        self.unacked.retain(|u| u.sends < MAX_SENDS);
        for message in &mut self.unacked {
            message.sends += 1;
            out.push(Action::Send(message.frame.clone()));
        }
        out.extend(self.outbox.drain(..).map(Action::Send));
        out
    }

    /// A new socket is being dialed; it has not been greeted yet. `pings`
    /// says whether it crosses the network.
    pub fn dialing(&mut self, pings: bool) {
        self.greeted = false;
        self.pings = pings;
    }
}

/// Whether a frame moves the cursor. Not the replay marker, whose seq is the
/// session's newest and comes before the frames it replays, and not a
/// status, which the greeting sends at that same newest seq.
fn counts(message: &ServerMessage) -> bool {
    !matches!(
        message,
        ServerMessage::SessionReplay(_)
            | ServerMessage::SessionStatus(_)
            | ServerMessage::SocketSynced(_)
    )
}

/// The `session.resume` frame.
fn resume(session: &str, cursor: &Cursor) -> String {
    let mut frame = json!({
        "type": "session.resume",
        "sessionKey": session,
        "lastSeq": cursor.last_seq,
    });
    if let Some(epoch) = &cursor.epoch {
        frame["epoch"] = json!(epoch);
    }
    frame.to_string()
}
