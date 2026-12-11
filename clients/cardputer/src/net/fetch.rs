//! One REST request, owned by the page that asked, so the answer comes to it
//! and closing the page drops the request.

use std::io;
use std::time::Instant;

use gh0st_app::{Cx, Timer, Watch};

use super::http::{HttpError, Reader, Response};
use super::sock::{Addr, ReadEnd, Sock};
use super::tls::TlsFailure;

/// How long a connect may take.
pub const CONNECT_MS: u64 = 10_000;

/// How long an answer may go quiet once the request is out. Bytes coming in
/// start the wait again, so a large answer on a slow link is not cut off.
pub const ANSWER_MS: u64 = 30_000;

/// The slowest a request body is expected to go out. The SDK says nothing
/// as a body leaves, so the first wait grows by the time this rate takes to
/// send it.
pub const SLOWEST_SEND_BYTES_PER_S: u64 = 16 * 1024;

/// The most a response body may be.
pub const MAX_BODY: usize = 2 * 1024 * 1024;

/// The most a request may be: what the SDK queues for one socket, 1 MiB,
/// less room for TLS. It drops the rest without a word, and sealed in TLS
/// a request grows by up to 29 bytes a 16 KiB record, with the handshake's
/// last flight ahead of it.
pub const SEND_MAX: usize = 1024 * 1024 - 4096;

/// Why a request got no answer.
#[derive(Debug)]
pub enum NetError {
    /// The socket would not open or connect, or failed.
    Io(io::Error),
    /// No answer in time.
    Timeout,
    /// An answer that is not HTTP, or too large.
    Http(HttpError),
    /// A request past [`SEND_MAX`], not sent.
    TooLarge,
    /// The secure connection failed.
    Tls(TlsFailure),
}

/// The first wait before checking a connect again. It doubles to 250 ms.
const FIRST_CHECK_MS: u64 = 5;

/// Waits on a connect without the SDK's write queue: a write mid-connect
/// fails on macOS and would be dropped.
pub struct Connecting {
    sock: Sock,
    watch: Watch,
    timer: Option<Timer>,
    started: Instant,
    wait: u64,
}

/// What a connect did on a wake.
pub enum Connect {
    /// Through: the socket and its watch.
    Done(Sock, Watch),
    /// Still going.
    Pending,
    /// It failed.
    Failed(NetError),
}

impl Connecting {
    /// Opens a socket to `addr` and watches it.
    pub fn start(cx: &mut Cx, addr: &Addr) -> Result<Self, NetError> {
        let sock = Sock::open(addr).map_err(NetError::Io)?;
        let watch = cx.watch(sock.fd());
        Ok(Self {
            sock,
            watch,
            timer: None,
            started: Instant::now(),
            wait: FIRST_CHECK_MS,
        })
    }

    /// The watch, for routing.
    pub fn watch(&self) -> Watch {
        self.watch
    }

    /// The timer, for routing.
    pub fn timer(&self) -> Option<Timer> {
        self.timer
    }

    /// Checks the connect, on a wake from the watch or the timer. Arms the
    /// next check while it is still going.
    pub fn check(mut self, cx: &mut Cx) -> (Option<Self>, Connect) {
        if let Some(timer) = self.timer.take() {
            cx.cancel(timer);
        }
        match self.sock.connected() {
            Ok(true) => (None, Connect::Done(self.sock, self.watch)),
            Ok(false) if self.started.elapsed().as_millis() >= u128::from(CONNECT_MS) => {
                cx.unwatch(self.watch);
                (None, Connect::Failed(NetError::Timeout))
            }
            Ok(false) => {
                self.timer = Some(cx.after(self.wait));
                self.wait = (self.wait * 2).min(250);
                (Some(self), Connect::Pending)
            }
            Err(e) => {
                cx.unwatch(self.watch);
                (None, Connect::Failed(NetError::Io(e)))
            }
        }
    }

    /// Gives up: the fd leaves the loop before it closes.
    pub fn cancel(self, cx: &mut Cx) {
        cx.unwatch(self.watch);
        if let Some(timer) = self.timer {
            cx.cancel(timer);
        }
    }
}

/// Where one request stands.
enum Stage {
    Connecting(Connecting, Vec<u8>),
    Waiting {
        sock: Sock,
        watch: Watch,
        timer: Timer,
        reader: Reader,
    },
}

/// One request.
pub struct Fetch {
    stage: Option<Stage>,
}

impl Fetch {
    /// Sends `request` to `addr`. The answer comes through [`Fetch::ready`]
    /// and [`Fetch::timer`].
    pub fn start(cx: &mut Cx, addr: &Addr, request: Vec<u8>) -> Result<Self, NetError> {
        if request.len() > SEND_MAX {
            return Err(NetError::TooLarge);
        }
        let connecting = Connecting::start(cx, addr)?;
        let mut fetch = Self {
            stage: Some(Stage::Connecting(connecting, request)),
        };
        if let Some(Err(e)) = fetch.advance(cx) {
            return Err(e);
        }
        Ok(fetch)
    }

    /// Whether `watch` is this request's.
    pub fn owns_watch(&self, watch: Watch) -> bool {
        match &self.stage {
            Some(Stage::Connecting(c, _)) => c.watch() == watch,
            Some(Stage::Waiting { watch: w, .. }) => *w == watch,
            None => false,
        }
    }

    /// Whether `timer` is this request's.
    pub fn owns_timer(&self, timer: Timer) -> bool {
        match &self.stage {
            Some(Stage::Connecting(c, _)) => c.timer() == Some(timer),
            Some(Stage::Waiting { timer: t, .. }) => *t == timer,
            None => false,
        }
    }

    /// Its fd woke. The answer once it is whole, or the failure.
    pub fn ready(&mut self, cx: &mut Cx) -> Option<Result<Response, NetError>> {
        if matches!(self.stage, Some(Stage::Connecting(..))) {
            return self.advance(cx);
        }
        let Some(Stage::Waiting {
            mut sock,
            watch,
            timer,
            mut reader,
        }) = self.stage.take()
        else {
            return None;
        };
        let mut bytes = Vec::new();
        let end = sock.read_into(cx, watch, &mut bytes, 64 * 1024);
        let answer = match (reader.push(&bytes), end) {
            (Err(e), _) => Some(Err(NetError::Http(e))),
            (Ok(Some(response)), _) => Some(Ok(response)),
            (Ok(None), ReadEnd::Open) => None,
            (Ok(None), ReadEnd::Eof) => Some(reader.eof().map_err(NetError::Http)),
            (Ok(None), ReadEnd::Failed(e)) => Some(Err(NetError::Io(e))),
            (Ok(None), ReadEnd::Tls(failure)) => Some(Err(NetError::Tls(failure))),
        };
        if answer.is_some() {
            cx.unwatch(watch);
            cx.cancel(timer);
        } else {
            let timer = if bytes.is_empty() {
                timer
            } else {
                cx.cancel(timer);
                cx.after(ANSWER_MS)
            };
            self.stage = Some(Stage::Waiting {
                sock,
                watch,
                timer,
                reader,
            });
        }
        answer
    }

    /// Its timer fired: a connect to check again, or an answer too late.
    pub fn timer(&mut self, cx: &mut Cx) -> Option<Result<Response, NetError>> {
        match self.stage.take() {
            Some(Stage::Waiting { watch, .. }) => {
                cx.unwatch(watch);
                Some(Err(NetError::Timeout))
            }
            stage => {
                self.stage = stage;
                self.advance(cx)
            }
        }
    }

    /// Takes the request out of the loop. Call before dropping one that has
    /// not answered.
    pub fn cancel(&mut self, cx: &mut Cx) {
        match self.stage.take() {
            Some(Stage::Connecting(c, _)) => c.cancel(cx),
            Some(Stage::Waiting { watch, timer, .. }) => {
                cx.unwatch(watch);
                cx.cancel(timer);
            }
            None => {}
        }
    }

    fn advance(&mut self, cx: &mut Cx) -> Option<Result<Response, NetError>> {
        let Some(Stage::Connecting(connecting, request)) = self.stage.take() else {
            return None;
        };
        match connecting.check(cx) {
            (Some(c), Connect::Pending) => {
                self.stage = Some(Stage::Connecting(c, request));
                None
            }
            (_, Connect::Done(mut sock, watch)) => {
                sock.send(cx, watch, &request);
                let sending = u64::try_from(request.len()).unwrap_or(u64::MAX);
                self.stage = Some(Stage::Waiting {
                    sock,
                    watch,
                    timer: cx
                        .after(ANSWER_MS + sending.saturating_mul(1000) / SLOWEST_SEND_BYTES_PER_S),
                    reader: Reader::new(MAX_BODY),
                });
                None
            }
            (_, Connect::Failed(e)) => Some(Err(e)),
            (None, Connect::Pending) => None,
        }
    }
}

/// Requests a page has out, each with what it was for.
pub struct Fetches<K> {
    out: Vec<(K, Fetch)>,
}

impl<K> Default for Fetches<K> {
    fn default() -> Self {
        Self { out: Vec::new() }
    }
}

impl<K: PartialEq> Fetches<K> {
    /// Starts a request for `key`, dropping one already out for it.
    pub fn start(
        &mut self,
        cx: &mut Cx,
        key: K,
        addr: &Addr,
        request: Vec<u8>,
    ) -> Result<(), NetError> {
        self.cancel(cx, &key);
        let fetch = Fetch::start(cx, addr, request)?;
        self.out.push((key, fetch));
        Ok(())
    }

    /// Whether a request for `key` is out.
    pub fn pending(&self, key: &K) -> bool {
        self.out.iter().any(|(k, _)| k == key)
    }

    /// Whether any request is out.
    pub fn any(&self) -> bool {
        !self.out.is_empty()
    }

    /// Whether a request is out whose key `which` picks.
    pub fn any_where(&self, which: impl Fn(&K) -> bool) -> bool {
        self.out.iter().any(|(k, _)| which(k))
    }

    /// Drops the request for `key`.
    pub fn cancel(&mut self, cx: &mut Cx, key: &K) {
        if let Some(i) = self.out.iter().position(|(k, _)| k == key) {
            let (_, mut fetch) = self.out.remove(i);
            fetch.cancel(cx);
        }
    }

    /// Drops every read out whose key `drop` picks.
    pub fn cancel_where(&mut self, cx: &mut Cx, drop: impl Fn(&K) -> bool) {
        let mut kept = Vec::with_capacity(self.out.len());
        for (key, mut fetch) in self.out.drain(..) {
            if drop(&key) {
                fetch.cancel(cx);
            } else {
                kept.push((key, fetch));
            }
        }
        self.out = kept;
    }

    /// A watch woke: the answer it finished, if it is one of these.
    pub fn ready(&mut self, watch: Watch, cx: &mut Cx) -> Option<(K, Result<Response, NetError>)> {
        let i = self.out.iter().position(|(_, f)| f.owns_watch(watch))?;
        let answer = self.out[i].1.ready(cx)?;
        let (key, _) = self.out.remove(i);
        Some((key, answer))
    }

    /// A timer fired: the answer it ended, if it is one of these.
    pub fn timer(&mut self, timer: Timer, cx: &mut Cx) -> Option<(K, Result<Response, NetError>)> {
        let i = self.out.iter().position(|(_, f)| f.owns_timer(timer))?;
        let answer = self.out[i].1.timer(cx)?;
        let (key, _) = self.out.remove(i);
        Some((key, answer))
    }
}
