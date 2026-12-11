//! The state every page shares: the server, the sign-in, the live connection
//! and the store. One `Rc<RefCell<App>>`, since the SDK runs one thread.
//!
//! Only the first page opens sockets. A watch belongs to the page that made
//! it and goes when that page closes, so the connection must be the root's.
//! Other pages send through it, which any page may.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use darkwire_i18n::{
    Args, DEFAULT_LOCALE, DurationUnit, Translator, duration_parts, format_token_count,
    format_window_share,
};
use gh0st_app::secret::{Keyring, Lookup};
use gh0st_app::{Cx, Tone};

use darkwire_i18n::device_keys as k;
use darkwire_protocol::DEFAULT_WORKSPACE_ID;
use darkwire_protocol::rest::SessionSummary;

use crate::net::conn::{Action, Conn};
use crate::net::fetch::NetError;
use crate::net::http::{self, Response};
use crate::net::link::Link;
use crate::net::sock::{Addr, Target};
use crate::net::tls::{self, Roots, Tls, TlsFailure};
use crate::store::Store;

/// The app's state, shared.
pub type Shared = Rc<RefCell<App>>;

/// The settings keys, under the app's own prefix.
pub mod keys {
    /// The server the user picked.
    pub const SERVER: &str = "darkwire.server";
    /// The last username signed in with.
    pub const USER: &str = "darkwire.user";
    /// Whether the model's reasoning is shown.
    pub const REASONING: &str = "darkwire.reasoning";
    /// The workspace new chats start in.
    pub const WORKSPACE: &str = "darkwire.workspace";
}

/// The longest message the app sends, in bytes of JSON. The SDK queues at
/// most 1 MB per fd and drops the rest, which would break the stream.
pub const MAX_FRAME_OUT: usize = 512 * 1024;

/// Where a sign-in token is kept between runs.
pub trait Vault {
    /// The token for `server`, if one is kept.
    fn load(&mut self, server: &str) -> Option<String>;
    /// Keeps `token` for `server`.
    fn store(&mut self, server: &str, token: &str);
    /// Forgets the token for `server`.
    fn forget(&mut self, server: &str);
}

/// Tokens for this run only: tests, `--sim`, and a device with no keyring.
#[derive(Debug, Default)]
pub struct Memory(HashMap<String, String>);

impl Vault for Memory {
    fn load(&mut self, server: &str) -> Option<String> {
        self.0.get(server).cloned()
    }

    fn store(&mut self, server: &str, token: &str) {
        self.0.insert(server.to_owned(), token.to_owned());
    }

    fn forget(&mut self, server: &str) {
        self.0.remove(server);
    }
}

/// The Gh0st keyring, with this run's memory when it does not answer.
pub struct Keys {
    ring: Keyring,
    memory: Memory,
}

impl Keys {
    /// Connects to the keyring.
    pub fn connect() -> Self {
        Self {
            ring: Keyring::connect(),
            memory: Memory::default(),
        }
    }
}

impl Vault for Keys {
    fn load(&mut self, server: &str) -> Option<String> {
        if let Some(token) = self.memory.load(server) {
            return Some(token);
        }
        match self.ring.lookup(&[("darkwire-server", server)]) {
            Lookup::Found(secret) => secret.as_str().filter(|t| !t.is_empty()).map(str::to_owned),
            // Locked, or another app's: signing in again stores a fresh one.
            _ => None,
        }
    }

    fn store(&mut self, server: &str, token: &str) {
        self.memory.store(server, token);
        let label = format!("DarkWire on {server}");
        let _ = self.ring.store(
            &label,
            &[("darkwire-server", server)],
            token.as_bytes(),
            true,
        );
    }

    fn forget(&mut self, server: &str) {
        self.memory.forget(server);
        // An empty secret in its place: deleting asks the user first.
        let _ = self
            .ring
            .store("DarkWire", &[("darkwire-server", server)], b"", true);
    }
}

/// The view this client asks for on the socket: clipped strings, deltas
/// merged, a subagent as one line. Reasoning is added as chosen.
const VIEW: &str = "clipChars=2048&coalesceMs=150&subagents=summary";

/// The clip on rows read over REST, in characters, as the socket's.
pub const CLIP: u32 = 2048;

/// Rows in a page of history.
pub const PAGE_ROWS: u32 = 30;

/// Words the SDK keeps for the life of the run: chips, hints and the top
/// bar take `&'static str`. Made once per run.
#[derive(Debug)]
pub struct Words {
    /// Top bar: a dial is out.
    pub connecting: &'static str,
    /// Top bar: no connection.
    pub offline: &'static str,
    /// Top bar: no server chosen.
    pub no_server: &'static str,
    /// Top bar: no sign-in.
    pub signed_out: &'static str,
    /// Chip: a new conversation.
    pub new: &'static str,
    /// Chip: stop the turn.
    pub stop: &'static str,
    /// Chip: run an automation job now.
    pub run: &'static str,
    /// Chip: start writing.
    pub write: &'static str,
    /// Chip: approve once.
    pub once: &'static str,
    /// Chip: approve for the session.
    pub session: &'static str,
    /// Chip: deny.
    pub deny: &'static str,
    /// Hint: send.
    pub send: &'static str,
    /// Hint: stop writing.
    pub close: &'static str,
    /// Chip: save a file.
    pub save: &'static str,
    /// Top bar: how full the context is, by whole percent from 0 to 100.
    pub percent: Vec<&'static str>,
    /// Top bar: a window holding something, but under one percent of it.
    pub under_one: &'static str,
    /// Top bar: past the window.
    pub over: &'static str,
    /// Detail: the context's label.
    pub context: &'static str,
}

impl Words {
    fn new(t: &Translator<'static>) -> &'static Self {
        let word = |key: &str| -> &'static str { Box::leak(t.t(key, &[]).into_boxed_str()) };
        Box::leak(Box::new(Self {
            connecting: word(k::status::CONNECTING),
            offline: word(k::status::OFFLINE),
            no_server: word(k::status::NO_SERVER),
            signed_out: word(k::status::SIGNED_OUT),
            new: word(k::sessions::NEW),
            stop: word(k::chat::STOP),
            run: word(k::automation::RUN),
            write: word(k::chat::WRITE),
            once: word(k::approval::ONCE),
            session: word(k::approval::SESSION),
            deny: word(k::approval::DENY),
            send: word(k::chat::SEND),
            close: word(k::chat::CLOSE),
            save: word(k::files::SAVE),
            percent: (0..=100_i64)
                .map(|n| -> &'static str {
                    Box::leak(
                        t.t(k::status::PERCENT, darkwire_i18n::args!["percent" => n])
                            .into_boxed_str(),
                    )
                })
                .collect(),
            under_one: Box::leak(
                t.t(k::status::PERCENT, darkwire_i18n::args!["percent" => "<1"])
                    .into_boxed_str(),
            ),
            over: word(k::status::OVER),
            context: word(k::status::CONTEXT),
        }))
    }

    /// How full the window is, as the web words it, in its tone: warning
    /// from 80%, critical from 95% or past the window.
    pub fn share(&self, used: u64, window: u64) -> Option<(&'static str, Tone)> {
        if window == 0 {
            return None;
        }
        let shown = format_window_share(used, window);
        let word = match shown.trim_end_matches('%').parse::<usize>() {
            Ok(n) => self.percent.get(n).copied().unwrap_or(self.over),
            Err(_) => self.under_one,
        };
        let percent = used.saturating_mul(100) / window;
        let tone = if used > window || percent >= 95 {
            Tone::Critical
        } else if percent >= 80 {
            Tone::Warning
        } else {
            Tone::Info
        };
        Some((word, tone))
    }
}

/// A duration as the web shows it: 850ms, 4.2s, 2m 05s, 1h 03m.
pub fn duration(ms: u64) -> String {
    #[allow(clippy::cast_precision_loss, reason = "no job runs 2^52 ms")]
    let Some(parts) = duration_parts(ms as f64) else {
        return String::new();
    };
    match parts.unit {
        DurationUnit::Ms => format!("{}ms", parts.value),
        DurationUnit::Second if parts.fractional => format!("{:.1}s", parts.value),
        DurationUnit::Second => format!("{}s", parts.value),
        DurationUnit::Minute => format!("{}m {:02}s", parts.value, parts.remainder),
        DurationUnit::Hour => format!("{}h {:02}m", parts.value, parts.remainder),
    }
}

/// The newest page of a conversation's rows, newest first, clipped as the
/// socket clips, with reasoning only when it is shown.
pub fn tail_path(key: &str, reasoning: bool) -> String {
    format!(
        "/api/sessions/{}/messages?order=desc&limit={PAGE_ROWS}&clip={CLIP}&reasoning={reasoning}",
        encode(key)
    )
}

/// Where a read stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Load {
    /// Not asked for, or done.
    #[default]
    Idle,
    /// Out.
    Loading,
    /// Failed, and why.
    Failed(String),
}

/// How the connection reads in the top bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No server chosen.
    NoServer,
    /// Looking up the server's name.
    LookingUp,
    /// A dial is out.
    Connecting,
    /// Open.
    Online,
    /// Down; the next dial is at this instant.
    Offline(Option<u64>),
    /// The name did not resolve.
    LookupFailed,
    /// No token, or the server refused it.
    SignedOut,
    /// Kept closed while the app is behind, with nothing running.
    Resting,
}

/// Where copies of server files are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyDir {
    /// Nowhere: a test that does not open files in other apps.
    Off,
    /// The app's data folder.
    Data,
    /// This folder.
    At(std::path::PathBuf),
}

/// The app's state.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts the pages share, not one state in parts"
)]
pub struct App {
    /// The strings.
    pub t: Translator<'static>,
    /// Where tokens are kept.
    pub vault: Box<dyn Vault>,
    /// The server chosen.
    pub server: Option<Target>,
    /// Its address, once looked up.
    pub addr: Option<Addr>,
    /// The certificates an `https` server's must end in.
    pub roots: Roots,
    /// The TLS settings for [`App::roots`], made at the first `https`
    /// server and kept, since reading the device's list takes a while.
    tls: Option<Arc<rustls::ClientConfig>>,
    /// The sign-in token.
    pub token: Option<String>,
    /// The server lets this app in with no token: it is on this device, and
    /// `server.localTrust` names the app.
    pub trusted: bool,
    /// The connection's state.
    pub conn: Conn,
    /// The live socket.
    pub link: Option<Link>,
    /// What the app knows.
    pub store: Store,
    /// How the connection reads.
    pub status: Status,
    /// Conversations, newest first: one page of them.
    pub sessions: Vec<SessionSummary>,
    /// Where the next page of conversations starts.
    pub sessions_more: Option<String>,
    /// The conversation list's read.
    pub sessions_load: Load,
    /// The open conversation's tail read.
    pub tail_load: Load,
    /// The socket carries state frames only, while the app is behind.
    pub background: bool,
    /// The approval page is open.
    pub approval_open: bool,
    /// Chat or Document takes text now (never both: neither opens over the
    /// other). An approval waits rather than take the letters as answers.
    pub typing: bool,
    /// Pages open over the list. Each counts itself in and out.
    pub depth: usize,
    /// A page above the list was refused: each page closes as it comes
    /// back to the front, and the list opens Login.
    pub reauth: bool,
    /// The model's reasoning is shown: streamed, and read with the rows.
    pub reasoning: bool,
    /// The workspace a new chat starts in.
    pub workspace: String,
    /// Unread notifications, as the server last counted them. `None` when a
    /// frame may have been missed since.
    pub unread: Option<u64>,
    /// A chat a page above the list asked for: each page closes as it comes
    /// back to the front, and the list opens it.
    pub opening: Option<SessionSummary>,
    /// Account asked to sign out: the list does it, since a request a page
    /// makes closes with the page.
    pub signing_out: bool,
    /// Where copies of server files go to open in other apps.
    pub copies: CopyDir,
    /// The writable copies this run kept: the only ones it sends back.
    pub tracked: Vec<crate::copies::Tracked>,
    /// Edits moved where they are kept, to tell of: a title and a line.
    pub kept: Vec<(String, String)>,
    /// Whether this run has asked the server if it is configured.
    pub setup_read: bool,
    /// The words chips and bars hold.
    pub words: &'static Words,
    started: Instant,
    random: [u8; 32],
    drawn: usize,
}

impl App {
    /// A new app keeping tokens in `vault`.
    pub fn new(vault: Box<dyn Vault>) -> Self {
        let t = Translator::device(DEFAULT_LOCALE);
        let words = Words::new(&t);
        Self {
            t,
            vault,
            server: None,
            addr: None,
            roots: Roots::System,
            tls: None,
            token: None,
            trusted: false,
            conn: Conn::new(),
            link: None,
            store: Store::default(),
            status: Status::NoServer,
            sessions: Vec::new(),
            sessions_more: None,
            sessions_load: Load::Idle,
            tail_load: Load::Idle,
            background: false,
            approval_open: false,
            typing: false,
            depth: 0,
            reauth: false,
            reasoning: false,
            workspace: DEFAULT_WORKSPACE_ID.to_owned(),
            unread: None,
            opening: None,
            signing_out: false,
            copies: CopyDir::Off,
            tracked: Vec::new(),
            kept: Vec::new(),
            setup_read: false,
            words,
            started: Instant::now(),
            random: [0; 32],
            drawn: 32,
        }
    }

    /// Shared, as pages hold it.
    pub fn shared(self) -> Shared {
        Rc::new(RefCell::new(self))
    }

    /// A string.
    pub fn tr(&self, key: &str) -> String {
        self.t.t(key, &[])
    }

    /// A string with arguments.
    pub fn tr_with(&self, key: &str, args: &Args<'_>) -> String {
        self.t.t(key, args)
    }

    /// A token count as the web and the CLI show it: 950, 1.23k, 41.2k.
    pub fn tokens(&self, n: u64) -> String {
        format_token_count(n, self.t.locale().as_str())
    }

    /// Where to connect to the server once its host is `ip`: through TLS
    /// when it was named with `https`.
    pub fn tcp_addr(&mut self, ip: SocketAddr) -> Addr {
        let Some(Target::Tcp {
            tls: Some(name), ..
        }) = &self.server
        else {
            return Addr::Tcp(ip);
        };
        let name = name.clone();
        let config = self
            .tls
            .get_or_insert_with(|| tls::config(&self.roots))
            .clone();
        Addr::Tls(ip, Tls { name, config })
    }

    /// Milliseconds since the app started.
    pub fn now(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Milliseconds since 1970, for ids and the server's clock.
    pub fn wall_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    /// Keeps the session `response` issued, for this server. False when it
    /// carries none. A password change revokes every other session, so its
    /// answer holds the only token that still works.
    pub fn adopt(&mut self, response: &Response) -> bool {
        let Some(token) = response.head.cookie(COOKIE).map(str::to_owned) else {
            return false;
        };
        if let Some(server) = self.server.as_ref().map(ToString::to_string) {
            self.vault.store(&server, &token);
        }
        self.token = Some(token);
        true
    }

    /// Whether requests go out as someone: with a token, or as the app the
    /// server trusts.
    pub fn signed_in(&self) -> bool {
        self.token.is_some() || self.trusted
    }

    /// Now on the server's clock, which stamps every row.
    pub fn server_ms(&self) -> u64 {
        let now = i64::try_from(Self::wall_ms()).unwrap_or(i64::MAX);
        u64::try_from(now.saturating_add(self.store.clock_skew)).unwrap_or(0)
    }

    /// How long ago `then` was, in the largest unit that fits.
    pub fn ago(&self, now: u64, then: u64) -> String {
        self.span(now.saturating_sub(then))
            .unwrap_or_else(|| self.tr(k::time::NOW))
    }

    /// How long until `at`: "in 5 min", or "due" once it has come.
    pub fn until(&self, now: u64, at: u64) -> String {
        match self.span(at.saturating_sub(now)) {
            Some(span) => self.tr_with(k::time::IN, darkwire_i18n::args!["span" => span]),
            None => self.tr(k::time::DUE),
        }
    }

    /// A span in the largest unit that fits, or `None` under a minute.
    fn span(&self, ms: u64) -> Option<String> {
        let (key, count) = match ms / 60_000 {
            0 => return None,
            m if m < 60 => (k::time::MINUTES, m),
            m if m < 60 * 24 => (k::time::HOURS, m / 60),
            m => (k::time::DAYS, m / (60 * 24)),
        };
        Some(self.tr_with(
            key,
            darkwire_i18n::args!["count" => i64::try_from(count).unwrap_or(i64::MAX)],
        ))
    }

    /// Random bytes from the kernel, read a block at a time.
    pub fn random<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        for byte in &mut out {
            if self.drawn == self.random.len() {
                // Seeded from the clock if there is no urandom, which only a
                // broken system lacks; ids then are still unique per run.
                let read =
                    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut self.random));
                if read.is_err() {
                    let nanos = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(0);
                    let mut masks = crate::net::link::Masks::new(Self::wall_ms() ^ nanos);
                    for chunk in self.random.chunks_mut(4) {
                        chunk.copy_from_slice(&masks.next_mask()[..chunk.len()]);
                    }
                }
                self.drawn = 0;
            }
            *byte = self.random[self.drawn];
            self.drawn += 1;
        }
        out
    }

    /// A new id, as the server mints them.
    pub fn new_id(&mut self) -> String {
        let random: [u8; 10] = self.random();
        darkwire_protocol::uuid::new_uuid(Self::wall_ms(), &random)
    }

    /// A request for `path`, with where to send it. `None` with no server.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Option<(Addr, Vec<u8>)> {
        self.request_as(self.token.as_deref(), method, path, body)
    }

    /// As [`request`](Self::request), with a body of the media type `kind`.
    pub fn request_typed(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        kind: &str,
    ) -> Option<(Addr, Vec<u8>)> {
        let addr = self.addr.clone()?;
        let host = self.server.as_ref()?.host_header();
        let mut out = http::head(
            method,
            &host,
            path,
            self.token.as_deref(),
            Some((body.len(), kind)),
        );
        out.extend_from_slice(body);
        Some((addr, out))
    }

    /// How long such a request's head is, for a body of `len` bytes.
    pub fn head_len(&self, method: &str, path: &str, len: usize, kind: &str) -> usize {
        let host = self
            .server
            .as_ref()
            .map(crate::net::sock::Target::host_header)
            .unwrap_or_default();
        http::head(
            method,
            &host,
            path,
            self.token.as_deref(),
            Some((len, kind)),
        )
        .len()
    }

    /// As [`request`](Self::request), with `token` in place of the app's.
    pub fn request_as(
        &self,
        token: Option<&str>,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Option<(Addr, Vec<u8>)> {
        let addr = self.addr.clone()?;
        let host = self.server.as_ref()?.host_header();
        Some((addr, http::request(method, &host, path, token, body)))
    }

    /// Where the keyring holds a claim's session until the first password
    /// is set: apart from the sign-in, so the list never uses it.
    pub fn claim_key(&self) -> Option<String> {
        self.server.as_ref().map(|s| format!("{s} claim"))
    }

    /// Sends a frame now, or once the connection is back.
    pub fn send(&mut self, cx: &mut Cx, frame: String) {
        let actions = self.conn.send(frame);
        self.deliver(cx, actions);
    }

    /// Stops the open chat's turn. The turn is named when known, so a
    /// second press that lands after it ends cannot stop the next.
    pub fn stop_turn(&mut self, cx: &mut Cx) {
        let Some(t) = self.store.transcript.as_ref() else {
            return;
        };
        let mut frame = serde_json::json!({"type": "turn.stop", "sessionKey": t.key});
        if let Some(turn) = &t.turn {
            frame["turnId"] = turn.as_str().into();
        }
        self.send(cx, frame.to_string());
    }

    /// Sends what the person wrote to the open conversation: a message, or
    /// words for the running turn. False when it is too long to send.
    pub fn send_message(&mut self, cx: &mut Cx, text: &str) -> bool {
        let Some(key) = self.store.transcript.as_ref().map(|t| t.key.clone()) else {
            return false;
        };
        let id = self.new_id();
        let kind = if self.store.busy {
            "turn.steer"
        } else {
            "user.message"
        };
        let mut frame = serde_json::json!({
            "type": kind,
            "sessionKey": key,
            "content": text,
            "clientMessageId": id,
        });
        // Read only for a chat not stored yet: one that is keeps its own.
        if kind == "user.message" {
            frame["workspaceId"] = self.workspace.clone().into();
        }
        let frame = frame.to_string();
        if frame.len() > MAX_FRAME_OUT {
            return false;
        }
        self.store.sent(&id, text);
        let actions = self.conn.send_message(&id, frame);
        self.deliver(cx, actions);
        true
    }

    /// The path the socket asks for.
    pub fn ws_path(&self) -> String {
        let mut path = format!("/ws?{VIEW}&reasoning={}", self.reasoning);
        if let Some(key) = self.conn.session() {
            path.push_str("&session=");
            path.push_str(&encode(key));
        }
        if self.background {
            path.push_str("&background=true");
        }
        path
    }

    /// Starts a conversation. Nothing is stored until its first message.
    pub fn new_session(&mut self, cx: &mut Cx) -> String {
        let key = self.new_id();
        self.store.open(&key);
        if let Some(t) = &mut self.store.transcript {
            t.loaded = true;
        }
        self.tail_load = Load::Idle;
        let actions = self.conn.attach_new(&key);
        self.deliver(cx, actions);
        key
    }

    /// Opens `key` and moves the connection to it.
    pub fn attach(&mut self, cx: &mut Cx, key: &str) {
        self.store.open(key);
        self.tail_load = Load::Loading;
        let actions = self.conn.attach(key);
        self.deliver(cx, actions);
    }

    /// Writes the frames among `actions`. The rest are the root's, which
    /// pages above it never cause.
    pub fn deliver(&mut self, cx: &mut Cx, actions: Vec<Action>) -> Vec<Action> {
        let mut rest = Vec::new();
        for action in actions {
            match action {
                Action::Send(text) => {
                    if let Some(link) = &mut self.link {
                        link.send(cx, &text);
                    }
                }
                other => rest.push(other),
            }
        }
        rest
    }

    /// Where copies are kept, if they are.
    pub fn copies_dir(&self, cx: &Cx) -> Option<std::path::PathBuf> {
        match &self.copies {
            CopyDir::Off => None,
            CopyDir::Data => Some(cx.data_dir().join("open")),
            CopyDir::At(dir) => Some(dir.clone()),
        }
    }

    /// The save that sends `text` as `t`'s new content, if the server it came
    /// from is this one.
    pub fn save_request(&self, t: &crate::copies::Tracked, text: &str) -> Option<(Addr, Vec<u8>)> {
        let here = self.server.as_ref().map(ToString::to_string);
        if here.as_deref() != Some(t.server.as_str()) {
            return None;
        }
        let body = serde_json::json!({
            "path": t.path,
            "content": text,
            "workspaceId": t.workspace,
            "expectedModifiedAtMs": t.base_ms,
        });
        self.request("PUT", "/api/files/text", Some(body.to_string().as_bytes()))
    }

    /// The text for a failed request.
    pub fn net_error(&self, error: &NetError) -> String {
        match error {
            NetError::Timeout => self.tr(k::error::TIMEOUT),
            NetError::Io(_) => self.tr(k::error::UNREACHABLE),
            NetError::Http(_) => self.tr(k::error::UNREADABLE),
            NetError::TooLarge => self.tr(k::error::TOO_LARGE),
            NetError::Tls(TlsFailure::Untrusted) => self.tr(k::error::UNTRUSTED),
            NetError::Tls(TlsFailure::WrongName) => self.tr(k::error::WRONG_NAME),
            NetError::Tls(TlsFailure::Expired) => self.tr(k::error::EXPIRED),
            NetError::Tls(TlsFailure::Other) => self.tr(k::error::INSECURE),
        }
    }

    /// The text for an answer that is not a success.
    pub fn status_error(&self, response: &Response) -> String {
        serde_json::from_slice::<serde_json::Value>(&response.body)
            .ok()
            .and_then(|v| v.get("error")?.get("message")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| {
                self.tr_with(
                    k::error::STATUS,
                    darkwire_i18n::args!["status" => i64::from(response.head.status)],
                )
            })
    }
}

/// Why a request gave nothing to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The server refused the token.
    SignedOut,
    /// Anything else, in words.
    Why(String),
}

impl App {
    /// A request's answer, when it is a success.
    pub fn answer(&self, result: Result<Response, NetError>) -> Result<Response, Failure> {
        match result {
            Ok(r) if r.head.status == 401 => Err(Failure::SignedOut),
            Ok(r) if (200..300).contains(&r.head.status) => Ok(r),
            Ok(r) => Err(Failure::Why(self.status_error(&r))),
            Err(e) => Err(Failure::Why(self.net_error(&e))),
        }
    }

    /// A request's answer, read as `T`.
    pub fn json<T: serde::de::DeserializeOwned>(
        &self,
        result: Result<Response, NetError>,
    ) -> Result<T, Failure> {
        let response = self.answer(result)?;
        serde_json::from_slice(&response.body)
            .map_err(|_| Failure::Why(self.tr(k::error::UNREADABLE)))
    }

    /// Forgets the token and closes the socket. The pages are the caller's.
    pub fn forget_sign_in(&mut self, cx: &mut Cx) {
        self.conn = Conn::new();
        self.token = None;
        self.trusted = false;
        self.status = Status::SignedOut;
        self.background = false;
        self.unread = None;
        self.opening = None;
        self.signing_out = false;
        self.setup_read = false;
        if let Some(server) = self.server.as_ref().map(ToString::to_string) {
            self.vault.forget(&server);
        }
        if let Some(link) = self.link.take() {
            link.close(cx);
        }
    }
}

/// The cookie a sign-in, a claim or a password change sets.
const COOKIE: &str = "darkwire_session";

/// The longest text a list keeps of one row, in bytes. A page of whole
/// rows is read and parsed once; only this much of each stays.
pub const KEPT: usize = 4096;

/// Cuts `text` to at most `max` bytes, on a character. True when it cut.
pub fn cut(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.shrink_to_fit();
    true
}

/// Percent-encodes a query or path piece.
pub fn encode(piece: &str) -> String {
    let mut out = String::with_capacity(piece.len());
    for byte in piece.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}
