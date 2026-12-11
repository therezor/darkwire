//! The live WebSocket: connect, upgrade, then frames both ways.

use gh0st_app::{Cx, Timer, Watch};

use super::conn::CLOSE_SIGNED_OUT;
use super::fetch::{Connect, Connecting, NetError};
use super::http::parse_head;
use super::sock::{Addr, ReadEnd, Sock};
use super::ws::{self, Decoder, Frame, Opcode};

/// The largest frame the app reads. A larger one is skipped unread, and the
/// transcript is read again over REST.
pub const MAX_FRAME: usize = 1024 * 1024;

/// What the link heard.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// A text frame.
    Text(String),
    /// A frame past [`MAX_FRAME`] went by unread.
    Skipped,
    /// The link is gone, with the server's close code when it sent one.
    Closed(Option<u16>),
}

enum Stage {
    /// The connect, the upgrade request to send, and the accept to expect.
    Connecting(Connecting, Vec<u8>, String),
    Upgrading {
        sock: Sock,
        watch: Watch,
        accept: String,
        head: Vec<u8>,
    },
    Open {
        sock: Sock,
        watch: Watch,
        decoder: Decoder,
    },
}

/// A masking key source. Masks only defeat proxy cache poisoning, so a
/// seeded generator is enough.
#[derive(Debug, Clone)]
pub struct Masks(u64);

impl Masks {
    /// From a seed, which must not be zero.
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    /// The next four bytes.
    pub fn next_mask(&mut self) -> [u8; 4] {
        // xorshift64
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let [a, b, c, d, ..] = self.0.to_le_bytes();
        [a, b, c, d]
    }
}

/// The connection the app keeps open.
pub struct Link {
    stage: Option<Stage>,
    masks: Masks,
}

impl Link {
    /// Dials `addr` and asks for `path` with `token`. `nonce` makes the key.
    pub fn open(
        cx: &mut Cx,
        addr: &Addr,
        host: &str,
        path: &str,
        token: Option<&str>,
        nonce: &[u8; 16],
        masks: Masks,
    ) -> Result<Self, NetError> {
        let key = ws::key(nonce);
        let request = ws::upgrade(host, path, &key, token);
        let connecting = Connecting::start(cx, addr)?;
        let mut link = Self {
            stage: Some(Stage::Connecting(connecting, request, ws::accept(&key))),
            masks,
        };
        match link.advance(cx).pop() {
            Some(Event::Closed(_)) => Err(NetError::Timeout),
            _ => Ok(link),
        }
    }

    /// Whether the upgrade is through.
    pub fn is_open(&self) -> bool {
        matches!(self.stage, Some(Stage::Open { .. }))
    }

    /// Whether `watch` is this link's.
    pub fn owns_watch(&self, watch: Watch) -> bool {
        match &self.stage {
            Some(Stage::Connecting(c, ..)) => c.watch() == watch,
            Some(Stage::Upgrading { watch: w, .. } | Stage::Open { watch: w, .. }) => *w == watch,
            None => false,
        }
    }

    /// Whether `timer` is this link's.
    pub fn owns_timer(&self, timer: Timer) -> bool {
        matches!(&self.stage, Some(Stage::Connecting(c, ..)) if c.timer() == Some(timer))
    }

    /// Writes a text frame. Only once open; the connection holds frames
    /// until then.
    pub fn send(&mut self, cx: &mut Cx, text: &str) {
        if let Some(Stage::Open { sock, watch, .. }) = &mut self.stage {
            let frame = ws::encode(Opcode::Text, text.as_bytes(), self.masks.next_mask());
            sock.send(cx, *watch, &frame);
        }
    }

    /// Closes it: a close frame if open, and out of the loop.
    pub fn close(mut self, cx: &mut Cx) {
        match self.stage.take() {
            Some(Stage::Open {
                mut sock, watch, ..
            }) => {
                // Not through the SDK's queue: that writes after this returns,
                // when the fd is closed and its number may be a new socket's.
                sock.write_now(&ws::close(1000, self.masks.next_mask()));
                cx.unwatch(watch);
            }
            Some(Stage::Upgrading { watch, .. }) => cx.unwatch(watch),
            Some(Stage::Connecting(c, ..)) => c.cancel(cx),
            None => {}
        }
    }

    /// The connect timer fired.
    pub fn timer(&mut self, cx: &mut Cx) -> Vec<Event> {
        self.advance(cx)
    }

    /// Its fd woke.
    pub fn ready(&mut self, cx: &mut Cx) -> Vec<Event> {
        match self.stage.take() {
            Some(stage @ Stage::Connecting(..)) => {
                self.stage = Some(stage);
                self.advance(cx)
            }
            Some(Stage::Upgrading {
                mut sock,
                watch,
                accept,
                mut head,
            }) => {
                let end = sock.read_into(cx, watch, &mut head, 32 * 1024);
                match parse_head(&head) {
                    Ok(Some((response, used))) => {
                        let signed_out = response.status == 401;
                        let accepted = response.status == 101
                            && response.header("sec-websocket-accept") == Some(accept.as_str());
                        if !accepted {
                            cx.unwatch(watch);
                            return vec![Event::Closed(signed_out.then_some(CLOSE_SIGNED_OUT))];
                        }
                        let mut decoder = Decoder::new(MAX_FRAME);
                        decoder.push(&head[used..]);
                        self.stage = Some(Stage::Open {
                            sock,
                            watch,
                            decoder,
                        });
                        self.drain(cx, &end)
                    }
                    Ok(None) if matches!(end, ReadEnd::Open) => {
                        self.stage = Some(Stage::Upgrading {
                            sock,
                            watch,
                            accept,
                            head,
                        });
                        Vec::new()
                    }
                    _ => {
                        cx.unwatch(watch);
                        vec![Event::Closed(None)]
                    }
                }
            }
            Some(Stage::Open {
                mut sock,
                watch,
                mut decoder,
            }) => {
                let mut bytes = Vec::new();
                let end = sock.read_into(cx, watch, &mut bytes, 256 * 1024);
                decoder.push(&bytes);
                self.stage = Some(Stage::Open {
                    sock,
                    watch,
                    decoder,
                });
                self.drain(cx, &end)
            }
            None => Vec::new(),
        }
    }

    /// Frames out of the decoder, then the end if the read saw one.
    fn drain(&mut self, cx: &mut Cx, end: &ReadEnd) -> Vec<Event> {
        let mut events = Vec::new();
        let Some(Stage::Open {
            sock,
            watch,
            decoder,
        }) = &mut self.stage
        else {
            return events;
        };
        let watch = *watch;
        loop {
            match decoder.frame() {
                Ok(Some(Frame::Text(text))) => events.push(Event::Text(text)),
                Ok(Some(Frame::Skipped(_))) => events.push(Event::Skipped),
                Ok(Some(Frame::Ping(payload))) => {
                    let pong = ws::encode(Opcode::Pong, &payload, self.masks.next_mask());
                    sock.send(cx, watch, &pong);
                }
                Ok(Some(Frame::Pong | Frame::Binary(_))) => {}
                Ok(Some(Frame::Close(code))) => {
                    sock.write_now(&ws::close(1000, self.masks.next_mask()));
                    self.stage = None;
                    cx.unwatch(watch);
                    events.push(Event::Closed(code));
                    return events;
                }
                Ok(None) => break,
                Err(_) => {
                    self.stage = None;
                    cx.unwatch(watch);
                    events.push(Event::Closed(None));
                    return events;
                }
            }
        }
        if !matches!(end, ReadEnd::Open) {
            self.stage = None;
            cx.unwatch(watch);
            events.push(Event::Closed(None));
        }
        events
    }

    /// Moves a connect on, and sends the upgrade once it is through.
    fn advance(&mut self, cx: &mut Cx) -> Vec<Event> {
        let Some(Stage::Connecting(connecting, request, accept)) = self.stage.take() else {
            return Vec::new();
        };
        match connecting.check(cx) {
            (Some(c), Connect::Pending) => {
                self.stage = Some(Stage::Connecting(c, request, accept));
                Vec::new()
            }
            (_, Connect::Done(mut sock, watch)) => {
                sock.send(cx, watch, &request);
                self.stage = Some(Stage::Upgrading {
                    sock,
                    watch,
                    accept,
                    head: Vec::new(),
                });
                Vec::new()
            }
            (_, Connect::Failed(_)) | (None, Connect::Pending) => vec![Event::Closed(None)],
        }
    }
}
