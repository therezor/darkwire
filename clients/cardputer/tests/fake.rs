//! A server a test scripts: HTTP answers by route, and one socket the test
//! writes frames into and reads the app's frames from.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use darkwire_cardputer::net::ws::accept;

/// What a route answers.
pub enum Reply {
    /// A status and a JSON body.
    Http(u16, String),
    /// The upgrade, and the socket stays open.
    Socket,
    /// A 200 that sets this session token, as a sign-in does.
    Session(&'static str),
    /// A status and a body of bytes.
    Bytes(u16, Vec<u8>),
    /// A 200 whose head promises more bytes than follow before the close.
    Short(Vec<u8>, usize),
    /// A 200 and a JSON body past what the app reads. Answered once the app
    /// stops taking bytes: a socket it shut down takes none on Linux, and
    /// is closed only at its next request.
    Unread(String),
}

type Route = dyn Fn(&str, &str, &[u8]) -> Reply + Send + Sync;

#[derive(Default)]
struct Shared {
    /// Bytes waiting for the open socket.
    out: Vec<Vec<u8>>,
    /// Text frames the app sent.
    heard: Vec<String>,
    /// Request lines, as `GET /path`.
    requests: Vec<String>,
    /// Request lines whose whole answer has been written.
    answered: Vec<String>,
    /// Their bodies, in the same order.
    bodies: Vec<String>,
    /// The same bodies, as bytes.
    raw: Vec<Vec<u8>>,
    /// Each request's head.
    heads: Vec<String>,
    /// Request lines that were not this fake's: another socket's bytes.
    foreign: Vec<String>,
    /// `Host` headers besides its own that are this fake's: a front's.
    hosts: Vec<String>,
}

/// The server.
pub struct Fake {
    /// Where it listens, on 127.0.0.1.
    pub port: u16,
    shared: Arc<Mutex<Shared>>,
}

impl Fake {
    /// Answers each request with `route(method, path)`.
    pub fn start(route: impl Fn(&str, &str) -> Reply + Send + Sync + 'static) -> Self {
        Self::start_with_body(move |method, path, _| route(method, path))
    }

    /// Answers each request with `route(method, path, body)`.
    pub fn start_with_body(
        route: impl Fn(&str, &str, &[u8]) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let route: Arc<Route> = Arc::new(route);
        let inner = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (route, shared) = (route.clone(), inner.clone());
                thread::spawn(move || serve(stream, port, &*route, &shared));
            }
        });
        Self { port, shared }
    }

    /// Takes requests whose `Host` is `host`, as a front before it names.
    pub fn reached_as(&self, host: String) {
        self.shared.lock().unwrap().hosts.push(host);
    }

    /// Sends a text frame on the open socket.
    pub fn send(&self, text: &str) {
        self.shared
            .lock()
            .unwrap()
            .out
            .push(frame(0x1, text.as_bytes()));
    }

    /// Closes the open socket with `code`.
    pub fn close(&self, code: u16) {
        self.shared
            .lock()
            .unwrap()
            .out
            .push(frame(0x8, &code.to_be_bytes()));
    }

    /// The text frames the app sent, in order.
    pub fn heard(&self) -> Vec<String> {
        self.shared.lock().unwrap().heard.clone()
    }

    /// The requests made, as `GET /path`.
    pub fn requests(&self) -> Vec<String> {
        self.shared.lock().unwrap().requests.clone()
    }

    /// How many requests `line` have had their whole answer written.
    pub fn answered(&self, line: &str) -> usize {
        self.shared
            .lock()
            .unwrap()
            .answered
            .iter()
            .filter(|r| *r == line)
            .count()
    }

    /// How many requests, the socket's aside, still wait for their answer.
    pub fn pending(&self) -> usize {
        let shared = self.shared.lock().unwrap();
        let asked = shared
            .requests
            .iter()
            .filter(|r| !r.starts_with("GET /ws"))
            .count();
        asked - shared.answered.len()
    }

    /// Every body sent with exactly the request `line`, oldest first.
    pub fn bodies(&self, line: &str) -> Vec<serde_json::Value> {
        let shared = self.shared.lock().unwrap();
        shared
            .requests
            .iter()
            .zip(&shared.bodies)
            .filter(|(r, _)| *r == line)
            .filter_map(|(_, b)| serde_json::from_str(b).ok())
            .collect()
    }

    /// The bytes sent with the first request whose line starts `line`.
    pub fn raw(&self, line: &str) -> Option<Vec<u8>> {
        let shared = self.shared.lock().unwrap();
        let i = shared.requests.iter().position(|r| r.starts_with(line))?;
        Some(shared.raw[i].clone())
    }

    /// The head of the first request whose line starts `line`.
    pub fn head(&self, line: &str) -> Option<String> {
        let shared = self.shared.lock().unwrap();
        let i = shared.requests.iter().position(|r| r.starts_with(line))?;
        Some(shared.heads[i].clone())
    }

    /// The body sent with the first request whose line starts `line`.
    pub fn body(&self, line: &str) -> Option<serde_json::Value> {
        let shared = self.shared.lock().unwrap();
        let i = shared.requests.iter().position(|r| r.starts_with(line))?;
        serde_json::from_str(&shared.bodies[i]).ok()
    }

    /// The body sent with the last request whose line starts `line`.
    pub fn last_body(&self, line: &str) -> Option<serde_json::Value> {
        let shared = self.shared.lock().unwrap();
        let i = shared.requests.iter().rposition(|r| r.starts_with(line))?;
        serde_json::from_str(&shared.bodies[i]).ok()
    }
}

impl Drop for Fake {
    /// A request that reached the wrong fake is bytes the app wrote to a
    /// socket that was not theirs.
    fn drop(&mut self) {
        let foreign = std::mem::take(&mut self.shared.lock().unwrap().foreign);
        if !thread::panicking() {
            assert!(
                foreign.is_empty(),
                "requests not meant for this server: {foreign:?}"
            );
        }
    }
}

/// A frame as a server sends it: unmasked.
pub fn frame(op: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x80 | op];
    match payload.len() {
        n if n < 126 => out.push(u8::try_from(n).unwrap()),
        n if n <= 0xFFFF => {
            out.push(126);
            out.extend_from_slice(&u16::try_from(n).unwrap().to_be_bytes());
        }
        n => {
            out.push(127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
    out
}

fn serve(mut stream: TcpStream, port: u16, route: &Route, shared: &Mutex<Shared>) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut words = head.split_whitespace();
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let host = header(&head, "host").unwrap_or_default();
    let ours = host == format!("127.0.0.1:{port}") || shared.lock().unwrap().hosts.contains(&host);
    if !ours || !head.starts_with(|c: char| c.is_ascii_uppercase()) {
        let line = head.lines().next().unwrap_or("").to_owned();
        shared.lock().unwrap().foreign.push(line);
    }
    let length: usize = header(&head, "content-length").map_or(0, |v| v.parse().unwrap_or(0));
    let mut body = vec![0u8; length];
    let _ = stream.read_exact(&mut body);
    {
        let mut shared = shared.lock().unwrap();
        shared.requests.push(format!("{method} {path}"));
        shared
            .bodies
            .push(String::from_utf8_lossy(&body).into_owned());
        shared.raw.push(body.clone());
        shared.heads.push(head.clone());
    }
    let line = format!("{method} {path}");
    let written = |stream: &mut TcpStream, reply: &[u8]| {
        let _ = stream.write_all(reply);
        shared.lock().unwrap().answered.push(line.clone());
    };
    match route(method, path, &body) {
        Reply::Http(status, body) => {
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            written(&mut stream, reply.as_bytes());
        }
        Reply::Session(token) => {
            let reply = format!(
                "HTTP/1.1 200 OK\r\nSet-Cookie: darkwire_session={token}; Path=/; HttpOnly\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
            written(&mut stream, reply.as_bytes());
        }
        Reply::Bytes(status, body) => {
            let mut reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            reply.extend_from_slice(&body);
            written(&mut stream, &reply);
        }
        Reply::Short(body, promised) => {
            let mut reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {promised}\r\nConnection: close\r\n\r\n"
            )
            .into_bytes();
            reply.extend_from_slice(&body);
            let _ = stream.write_all(&reply);
            drop(stream);
            shared.lock().unwrap().answered.push(line);
        }
        Reply::Unread(body) => {
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(1)));
            written(&mut stream, reply.as_bytes());
        }
        Reply::Socket => {
            let key = header(&head, "sec-websocket-key").unwrap_or_default();
            let reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept(&key)
            );
            let _ = stream.write_all(reply.as_bytes());
            socket(stream, shared);
        }
    }
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

/// Writes what the test queued and reads what the app sends, until either
/// side closes.
fn socket(mut stream: TcpStream, shared: &Mutex<Shared>) {
    stream
        .set_read_timeout(Some(Duration::from_millis(5)))
        .unwrap();
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let out = std::mem::take(&mut shared.lock().unwrap().out);
        for bytes in out {
            let closing = bytes[0] == 0x88;
            if stream.write_all(&bytes).is_err() || closing {
                return;
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
        while let Some((op, payload, used)) = client_frame(&buf) {
            buf.drain(..used);
            match op {
                0x1 => shared
                    .lock()
                    .unwrap()
                    .heard
                    .push(String::from_utf8_lossy(&payload).into_owned()),
                0x8 => {
                    let code = payload
                        .get(..2)
                        .map_or(0, |c| u16::from_be_bytes([c[0], c[1]]));
                    shared.lock().unwrap().heard.push(format!("close {code}"));
                    return;
                }
                _ => {}
            }
        }
    }
}

/// One masked frame from the start of `buf`: its opcode, payload and size.
fn client_frame(buf: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
    let (&b0, &b1) = (buf.first()?, buf.get(1)?);
    let (len, mut at) = match b1 & 0x7F {
        126 => (
            usize::from(u16::from_be_bytes([*buf.get(2)?, *buf.get(3)?])),
            4,
        ),
        127 => {
            let bytes: [u8; 8] = buf.get(2..10)?.try_into().ok()?;
            (usize::try_from(u64::from_be_bytes(bytes)).ok()?, 10)
        }
        n => (usize::from(n), 2),
    };
    let mask: [u8; 4] = buf.get(at..at + 4)?.try_into().ok()?;
    at += 4;
    let payload = buf.get(at..at + len)?;
    let payload = payload
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[i % 4])
        .collect();
    Some((b0 & 0x0F, payload, at + len))
}
