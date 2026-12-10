//! A WebSocket client's side of RFC 6455: the upgrade request, the accept
//! check, and frames both ways. Bytes in, frames out, no fds.

use std::fmt::Write as _;

/// The GUID RFC 6455 appends to the key before hashing it.
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// A frame's kind, as its opcode says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opcode {
    /// The rest of a fragmented message.
    Continuation,
    /// UTF-8 text.
    Text,
    /// Bytes.
    Binary,
    /// The end of the connection.
    Close,
    /// Asks for a pong.
    Ping,
    /// Answers a ping.
    Pong,
}

impl Opcode {
    fn bits(self) -> u8 {
        match self {
            Self::Continuation => 0x0,
            Self::Text => 0x1,
            Self::Binary => 0x2,
            Self::Close => 0x8,
            Self::Ping => 0x9,
            Self::Pong => 0xA,
        }
    }

    fn from_bits(bits: u8) -> Option<Self> {
        Some(match bits {
            0x0 => Self::Continuation,
            0x1 => Self::Text,
            0x2 => Self::Binary,
            0x8 => Self::Close,
            0x9 => Self::Ping,
            0xA => Self::Pong,
            _ => return None,
        })
    }

    fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

/// What the decoder hands back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A whole text message.
    Text(String),
    /// A whole binary message. The server sends none; it is read and dropped.
    Binary(usize),
    /// A ping, to answer with its payload.
    Ping(Vec<u8>),
    /// A pong.
    Pong,
    /// The server is closing, with its code when it gave one.
    Close(Option<u16>),
    /// A message past the cap, read through without being kept. Its length.
    Skipped(u64),
}

/// A stream that breaks the protocol. The connection is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsError {
    /// A frame the RFC forbids a server to send.
    Protocol(&'static str),
    /// A text message that is not UTF-8.
    Utf8,
}

/// The `Sec-WebSocket-Key` for 16 random bytes.
pub fn key(nonce: &[u8; 16]) -> String {
    base64(nonce)
}

/// The `Sec-WebSocket-Accept` a server must answer `key` with.
pub fn accept(key: &str) -> String {
    let mut hash = sha1_smol::Sha1::new();
    hash.update(key.as_bytes());
    hash.update(GUID.as_bytes());
    base64(&hash.digest().bytes())
}

/// The upgrade request for `path` on `host`.
pub fn upgrade(host: &str, path: &str, key: &str, token: Option<&str>) -> Vec<u8> {
    let mut out = String::with_capacity(256);
    let _ = write!(
        out,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
    );
    if let Some(token) = token {
        let _ = write!(out, "Authorization: Bearer {token}\r\n");
    }
    out.push_str("\r\n");
    out.into_bytes()
}

/// One frame, final and masked, as a client must send it.
pub fn encode(op: Opcode, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | op.bits());
    let len = payload.len();
    match (u8::try_from(len), u16::try_from(len)) {
        (Ok(small), _) if small < 126 => out.push(0x80 | small),
        (_, Ok(short)) => {
            out.push(0x80 | 0x7E);
            out.extend_from_slice(&short.to_be_bytes());
        }
        _ => {
            out.push(0x80 | 0x7F);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

/// A close frame with `code`.
pub fn close(code: u16, mask: [u8; 4]) -> Vec<u8> {
    encode(Opcode::Close, &code.to_be_bytes(), mask)
}

/// A message being joined from its fragments.
struct Partial {
    text: bool,
    data: Vec<u8>,
}

/// Reads frames from the bytes a server sends.
pub struct Decoder {
    buf: Vec<u8>,
    max: usize,
    partial: Option<Partial>,
    /// Payload bytes still to pass over, of a message past the cap.
    skip: u64,
    /// A message past the cap is being passed over: its length so far, and
    /// whether its last fragment has been seen.
    skipping: Option<(u64, bool)>,
}

impl Decoder {
    /// A decoder that keeps messages up to `max` bytes and skips longer ones.
    pub fn new(max: usize) -> Self {
        Self {
            buf: Vec::new(),
            max,
            partial: None,
            skip: 0,
            skipping: None,
        }
    }

    /// Takes bytes from the socket. A message past the cap is passed over
    /// here, so its bytes are never held.
    pub fn push(&mut self, mut bytes: &[u8]) {
        if self.skip > 0 && self.buf.is_empty() {
            let n = usize::try_from(self.skip)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            bytes = &bytes[n..];
            self.skip -= n as u64;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes held that are not a whole frame yet.
    pub fn buffered(&self) -> usize {
        self.buf.len() + self.partial.as_ref().map_or(0, |p| p.data.len())
    }

    /// The next whole frame, if the bytes so far hold one.
    pub fn frame(&mut self) -> Result<Option<Frame>, WsError> {
        loop {
            if self.skip > 0 {
                let n = usize::try_from(self.skip)
                    .unwrap_or(usize::MAX)
                    .min(self.buf.len());
                self.buf.drain(..n);
                self.skip -= n as u64;
                if self.skip > 0 {
                    return Ok(None);
                }
            }
            if let Some((len, true)) = self.skipping {
                self.skipping = None;
                return Ok(Some(Frame::Skipped(len)));
            }
            let Some(head) = Header::parse(&self.buf)? else {
                return Ok(None);
            };
            if head.op.is_control() {
                let end = head.size + head.payload();
                if self.buf.len() < end {
                    return Ok(None);
                }
                let payload: Vec<u8> = self.buf.drain(..end).skip(head.size).collect();
                return Ok(Some(match head.op {
                    Opcode::Ping => Frame::Ping(payload),
                    Opcode::Pong => Frame::Pong,
                    _ => Frame::Close(payload.get(..2).map(|b| u16::from_be_bytes([b[0], b[1]]))),
                }));
            }
            match self.data(&head)? {
                Step::Frame(frame) => return Ok(Some(frame)),
                Step::More => return Ok(None),
                Step::Again => {}
            }
        }
    }

    /// A text, binary or continuation frame.
    fn data(&mut self, head: &Header) -> Result<Step, WsError> {
        let continuing = head.op == Opcode::Continuation;
        match (
            continuing,
            self.partial.is_some() || self.skipping.is_some(),
        ) {
            (true, false) => return Err(WsError::Protocol("continuation without a message")),
            (false, true) => return Err(WsError::Protocol("new message inside another")),
            _ => {}
        }
        if let Some((len, _)) = self.skipping {
            self.buf.drain(..head.size);
            self.skip = head.len;
            self.skipping = Some((len + head.len, head.fin));
            return Ok(Step::Again);
        }
        let kept = self.partial.as_ref().map_or(0, |p| p.data.len() as u64);
        if kept + head.len > self.max as u64 {
            self.buf.drain(..head.size);
            self.partial = None;
            self.skip = head.len;
            self.skipping = Some((kept + head.len, head.fin));
            return Ok(Step::Again);
        }
        let end = head.size + head.payload();
        if self.buf.len() < end {
            return Ok(Step::More);
        }
        let partial = self.partial.get_or_insert(Partial {
            text: head.op == Opcode::Text,
            data: Vec::new(),
        });
        partial.data.extend(self.buf.drain(..end).skip(head.size));
        if !head.fin {
            return Ok(Step::Again);
        }
        let Some(done) = self.partial.take() else {
            return Ok(Step::Again);
        };
        if !done.text {
            return Ok(Step::Frame(Frame::Binary(done.data.len())));
        }
        String::from_utf8(done.data)
            .map(|text| Step::Frame(Frame::Text(text)))
            .map_err(|_| WsError::Utf8)
    }
}

/// Where one data frame left the decoder.
enum Step {
    Frame(Frame),
    /// Its payload is not all in yet.
    More,
    /// It was taken; read on.
    Again,
}

/// A frame's header, once enough bytes are in.
struct Header {
    fin: bool,
    op: Opcode,
    len: u64,
    /// The header's own length.
    size: usize,
}

impl Header {
    /// The payload's length. Only called under the cap, so it fits.
    fn payload(&self) -> usize {
        usize::try_from(self.len).unwrap_or(usize::MAX)
    }

    fn parse(buf: &[u8]) -> Result<Option<Self>, WsError> {
        let [b0, b1, ..] = *buf else {
            return Ok(None);
        };
        if b0 & 0x70 != 0 {
            return Err(WsError::Protocol("reserved bits set"));
        }
        if b1 & 0x80 != 0 {
            return Err(WsError::Protocol("masked server frame"));
        }
        let op = Opcode::from_bits(b0 & 0x0F).ok_or(WsError::Protocol("unknown opcode"))?;
        let fin = b0 & 0x80 != 0;
        let (len, size) = match b1 & 0x7F {
            126 => match buf.get(2..4) {
                Some(b) => (u64::from(u16::from_be_bytes([b[0], b[1]])), 4),
                None => return Ok(None),
            },
            127 => match buf.get(2..10).and_then(|b| <[u8; 8]>::try_from(b).ok()) {
                Some(b) => (u64::from_be_bytes(b), 10),
                None => return Ok(None),
            },
            short => (u64::from(short), 2),
        };
        if op.is_control() && (!fin || len > 125) {
            return Err(WsError::Protocol("control frame fragmented or too long"));
        }
        if len >> 63 != 0 {
            return Err(WsError::Protocol("length out of range"));
        }
        Ok(Some(Self { fin, op, len, size }))
    }
}

/// Standard base64 with padding: the key and its accept are all that use it.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 0x3F) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}
