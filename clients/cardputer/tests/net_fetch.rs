//! A request through the SDK's real loop, against real sockets.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::net::UnixListener;
use std::rc::Rc;
use std::thread;

use darkwire_cardputer::net::fetch::{ANSWER_MS, Fetches, SLOWEST_SEND_BYTES_PER_S};
use darkwire_cardputer::net::http::request;
use darkwire_cardputer::net::sock::Addr;
use gh0st_app::prelude::*;
use gh0st_app::testing::Driver;

pub(crate) type Outcome = Result<(u16, Vec<u8>), String>;
type Answer = Rc<RefCell<Option<Outcome>>>;

struct Probe {
    addr: Addr,
    /// A body to send, when the request has one.
    body: Option<Vec<u8>>,
    fetches: Fetches<u8>,
    answer: Answer,
    wakes: Rc<RefCell<u32>>,
}

impl Probe {
    fn done(
        &self,
        result: Result<
            darkwire_cardputer::net::http::Response,
            darkwire_cardputer::net::fetch::NetError,
        >,
    ) {
        *self.answer.borrow_mut() = Some(
            result
                .map(|r| (r.head.status, r.body))
                .map_err(|e| format!("{e:?}")),
        );
    }
}

impl Page for Probe {
    fn title(&self) -> &'static str {
        "Probe"
    }

    fn draw(&self, _: &mut Ui) {}

    fn start(&mut self, cx: &mut Cx) {
        let method = if self.body.is_some() { "POST" } else { "GET" };
        let req = request(method, "probe", "/api/x", Some("tok"), self.body.as_deref());
        if let Err(e) = self.fetches.start(cx, 0, &self.addr, req) {
            *self.answer.borrow_mut() = Some(Err(format!("{e:?}")));
        }
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        *self.wakes.borrow_mut() += 1;
        if let Some((_, result)) = self.fetches.ready(watch, cx) {
            self.done(result);
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if let Some((_, result)) = self.fetches.timer(timer, cx) {
            self.done(result);
        }
    }
}

/// Runs a probe against `addr` until it has an answer.
pub(crate) fn probe(addr: Addr) -> (Outcome, Driver, Rc<RefCell<u32>>) {
    probe_with(addr, None)
}

/// A probe started against `addr`, and where its answer lands.
fn started(addr: Addr, body: Option<Vec<u8>>) -> (Driver, Answer, Rc<RefCell<u32>>) {
    let answer: Answer = Rc::default();
    let wakes = Rc::new(RefCell::new(0));
    let d = Driver::new(Probe {
        addr,
        body,
        fetches: Fetches::default(),
        answer: answer.clone(),
        wakes: wakes.clone(),
    });
    (d, answer, wakes)
}

pub(crate) fn probe_with(addr: Addr, body: Option<Vec<u8>>) -> (Outcome, Driver, Rc<RefCell<u32>>) {
    let (mut d, answer, wakes) = started(addr, body);
    for _ in 0..200 {
        if answer.borrow().is_some() {
            break;
        }
        d.pump(25);
    }
    let result = answer.borrow_mut().take().expect("an answer within 5 s");
    (result, d, wakes)
}

/// Answers one request with `reply`, and says what it was asked.
fn serve_once(mut stream: impl Read + Write, reply: &'static [u8]) -> String {
    let mut seen = Vec::new();
    let mut buf = [0; 1024];
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        seen.extend_from_slice(&buf[..n]);
    }
    stream.write_all(reply).unwrap();
    String::from_utf8(seen).unwrap()
}

#[test]
fn a_request_over_tcp_is_answered_through_the_loop() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        serve_once(stream, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
    });
    let (result, _, _) = probe(Addr::Tcp(addr));
    assert_eq!(result, Ok((200, b"ok".to_vec())));
    let asked = server.join().unwrap();
    assert!(asked.starts_with("GET /api/x HTTP/1.1\r\n"), "{asked}");
    assert!(asked.contains("Authorization: Bearer tok\r\n"));
}

#[test]
fn a_request_over_a_unix_socket_is_answered_through_the_loop() {
    let dir = std::env::temp_dir().join(format!("dw-cardputer-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("fetch.sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        serve_once(stream, b"HTTP/1.1 204 No Content\r\n\r\n")
    });
    let (result, _, _) = probe(Addr::Unix(path.clone()));
    assert_eq!(result, Ok((204, Vec::new())));
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_refused_connect_fails_at_once_and_leaves_nothing_watched() {
    // A port freed for the purpose can be taken by a fake starting in
    // parallel; port 1 needs root to listen on.
    let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let (result, mut d, wakes) = probe(Addr::Tcp(addr));
    let error = result.unwrap_err();
    assert!(error.contains("ConnectionRefused"), "{error}");
    let before = *wakes.borrow();
    d.pump(200);
    assert_eq!(*wakes.borrow(), before, "a dead fd kept waking the page");
}

#[test]
fn a_server_that_hangs_up_is_a_truncated_answer_and_the_fd_goes_quiet() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        serve_once(stream, b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhalf")
    });
    let (result, mut d, wakes) = probe(Addr::Tcp(addr));
    server.join().unwrap();
    assert_eq!(result, Err("Http(Truncated)".to_owned()));
    let before = *wakes.borrow();
    d.pump(200);
    assert_eq!(*wakes.borrow(), before, "a closed fd kept waking the page");
}

#[test]
fn a_request_past_what_the_sdk_queues_is_refused_before_it_connects() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let body = vec![b'x'; darkwire_cardputer::net::fetch::SEND_MAX];
    let (result, _d, _) = probe_with(Addr::Tcp(addr), Some(body));
    assert_eq!(result.unwrap_err(), "TooLarge");
    assert!(listener.accept().is_err(), "nothing connected");
}

/// Reads one request's head, and its body when it names one.
fn read_request(stream: &mut impl Read) -> usize {
    let mut seen = Vec::new();
    let mut buf = [0; 16 * 1024];
    let head = loop {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "the request ended early");
        seen.extend_from_slice(&buf[..n]);
        if let Some(i) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let text = String::from_utf8_lossy(&seen[..head]).to_lowercase();
    let length: usize = text
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse().unwrap());
    while seen.len() < head + length {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "the body ended early");
        seen.extend_from_slice(&buf[..n]);
    }
    length
}

#[test]
fn an_answer_still_coming_after_the_wait_is_not_cut_off() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (more, next) = std::sync::mpsc::channel::<&'static [u8]>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nab")
            .unwrap();
        for part in next {
            stream.write_all(part).unwrap();
        }
    });
    let (mut d, answer, _) = started(Addr::Tcp(addr), None);
    d.pump(300);
    // Each part comes within the wait, and together they take longer.
    d.wait(ANSWER_MS - 5_000);
    more.send(b"cd").unwrap();
    d.pump(300);
    d.wait(ANSWER_MS - 5_000);
    assert!(answer.borrow().is_none(), "{:?}", answer.borrow());
    more.send(b"ef").unwrap();
    drop(more);
    for _ in 0..40 {
        if answer.borrow().is_some() {
            break;
        }
        d.pump(25);
    }
    assert_eq!(
        answer.borrow_mut().take(),
        Some(Ok((200, b"abcdef".to_vec())))
    );
    server.join().unwrap();
}

#[test]
fn an_answer_that_goes_quiet_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nab")
            .unwrap();
        let _ = stopped.recv();
    });
    let (mut d, answer, _) = started(Addr::Tcp(addr), None);
    d.pump(300);
    d.wait(ANSWER_MS - 1_000);
    assert!(answer.borrow().is_none());
    d.wait(2_000);
    assert_eq!(answer.borrow_mut().take(), Some(Err("Timeout".to_owned())));
    stop.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn a_large_body_gets_longer_for_its_answer() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let length = read_request(&mut stream);
        let _ = stopped.recv();
        length
    });
    let body = vec![b'x'; 512 * 1024];
    let (mut d, answer, _) = started(Addr::Tcp(addr), Some(body));
    d.pump(300);
    // 512 KiB at the slowest rate is 32 s more than an empty request gets.
    let more = 512 * 1024 * 1000 / SLOWEST_SEND_BYTES_PER_S;
    d.wait(ANSWER_MS + more - 1_000);
    assert!(answer.borrow().is_none(), "{:?}", answer.borrow());
    d.wait(2_000);
    assert_eq!(answer.borrow_mut().take(), Some(Err("Timeout".to_owned())));
    stop.send(()).unwrap();
    assert_eq!(server.join().unwrap(), 512 * 1024);
}
