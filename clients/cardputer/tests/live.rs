//! The app against a real server: `darkwire serve` from `DARKWIRE_BIN` (or
//! the repo's release build), with a fake model on loopback. Driven through
//! the pages by keys, as a person would.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use darkwire_cardputer::app::{App, Memory, Shared, Status};
use darkwire_cardputer::pages::sessions::Sessions;
use darkwire_cardputer::store::Item;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

const PASSWORD: &str = "cardputer-password";
const ANSWER: &str = "Hello from the fake model.";
const AFTER_TOOL: &str = "Ran it.";

/// The server binary, built with `--features test-hooks`. `None` when it
/// is not named and the repo has no release build; named and missing fails.
fn bin() -> Option<PathBuf> {
    if let Some(named) = env::var_os("DARKWIRE_BIN") {
        let path = PathBuf::from(named);
        assert!(
            path.is_file(),
            "DARKWIRE_BIN is not a file: {}",
            path.display()
        );
        return Some(path);
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/darkwire");
    path.is_file().then_some(path)
}

/// Signs `token` out from outside the app, as another tab would.
fn revoke(port: u16, token: &str) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let request = format!(
        "POST /api/auth/logout HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    assert!(answer.starts_with("HTTP/1.1 2"), "logout: {answer}");
}

/// A model that greets, or asks to run `echo` when told to run something.
fn fake_model() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || answer(stream));
        }
    });
    url
}

fn answer(mut stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    if head.lines().next().unwrap_or("").contains("/models") {
        let models = json!({"object": "list", "data": [{"id": "qwen3", "object": "model"}]});
        reply(&mut stream, "application/json", &models.to_string());
        return;
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    // The newest user or tool message. The server adds a reminder of its
    // own as a user message after it.
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let reminder = |m: &Value| {
        m["content"]
            .as_str()
            .is_some_and(|c| c.starts_with("<system-reminder>"))
    };
    let last = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "tool" || (m["role"] == "user" && !reminder(m)))
        .cloned()
        .unwrap_or(Value::Null);
    let asks_to_run = last["role"] == "user" && last["content"].to_string().contains("run");
    let (text, call) = if last["role"] == "tool" {
        (AFTER_TOOL, None)
    } else if asks_to_run {
        (
            "",
            Some(
                json!({"id": "call_1", "type": "function", "function": {"name": "exec", "arguments": "{\"argv\":[\"echo\",\"hi\"]}"}}),
            ),
        )
    } else {
        (ANSWER, None)
    };
    let finish = if call.is_some() { "tool_calls" } else { "stop" };
    if request["stream"] != true {
        let mut message = json!({"role": "assistant", "content": text});
        if let Some(call) = &call {
            message["tool_calls"] = json!([call]);
        }
        let body = json!({"id": "x", "object": "chat.completion", "created": 0, "model": "qwen3",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}});
        reply(&mut stream, "application/json", &body.to_string());
        return;
    }
    let chunk = |delta: Value, finish: Option<&str>| {
        let c = json!({"id": "x", "object": "chat.completion.chunk", "created": 0, "model": "qwen3",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
        format!("data: {c}\n\n")
    };
    let mut events = String::new();
    for word in text.split_inclusive(' ') {
        events.push_str(&chunk(json!({"content": word}), None));
    }
    if let Some(mut call) = call {
        call["index"] = json!(0);
        events.push_str(&chunk(json!({"tool_calls": [call]}), None));
    }
    events.push_str(&chunk(json!({}), Some(finish)));
    let usage = json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}});
    events.push_str("data: ");
    events.push_str(&usage.to_string());
    events.push_str("\n\ndata: [DONE]\n\n");
    reply(&mut stream, "text/event-stream", &events);
}

fn reply(stream: &mut TcpStream, kind: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

/// `darkwire serve` in a temp home, killed on drop.
struct Server {
    child: Child,
    port: u16,
    home: PathBuf,
}

impl Server {
    fn start(bin: &Path) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let home = env::temp_dir().join(format!(
            "darkwire-cardputer-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let workspaces = home.join("workspaces");
        fs::create_dir_all(&workspaces).unwrap();
        let config = json!({
            "workspaces": workspaces,
            "providers": {"fake": {"type": "ollama", "label": "Fake", "apiBase": fake_model(), "models": ["qwen3"]}},
            "agents": {"list": {"default": {"provider": "auto", "model": "qwen3", "tools": {"read": "allow", "exec": "ask"}}}},
            "server": {"host": "127.0.0.1"},
            "ui": {"locale": "en"},
        });
        fs::write(home.join("config.yaml"), config.to_string()).unwrap();
        let ready = home.join("ready.json");
        let child = Command::new(bin)
            .args(["serve", "--home"])
            .arg(&home)
            .arg("--workspaces")
            .arg(&workspaces)
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--password",
                PASSWORD,
                "--ready-file",
            ])
            .arg(&ready)
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("NO_COLOR", "1")
            // A comparison for argon2id, and the vault key from a file: without
            // it, macOS asks for the keychain and the server waits forever.
            .env("DARKWIRE_TEST_HOOKS", "1")
            .env("DARKWIRE_LOG_LEVEL", "warn")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let port = loop {
            if let Some(port) = fs::read(&ready)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v["port"].as_u64())
            {
                break u16::try_from(port).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "darkwire serve never wrote its ready file"
            );
            thread::sleep(Duration::from_millis(50));
        };
        Self { child, port, home }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// Pumps the loop until `done` holds, or fails after 15 s.
fn until(d: &mut Driver, app: &Shared, what: &str, done: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done(&app.borrow()) {
        if Instant::now() >= deadline {
            let a = app.borrow();
            let shown: Vec<_> = a
                .store
                .transcript
                .as_ref()
                .map(|t| t.entries().map(|e| format!("{:?}", e.item)).collect())
                .unwrap_or_default();
            let pending = a.store.transcript.as_ref().map(|t| t.pending.clone());
            panic!(
                "timed out waiting for {what}: busy {}, prompt {:?}, tail {:?}, list {:?} of {}, pending {pending:?}, shown {shown:#?}",
                a.store.busy,
                a.store.prompt.as_ref().map(|p| &p.name),
                a.tail_load,
                a.sessions_load,
                a.sessions.len(),
            );
        }
        d.pump(20);
    }
}

fn answers(app: &App) -> Vec<String> {
    app.store
        .transcript
        .as_ref()
        .map(|t| {
            t.entries()
                .filter_map(|e| match &e.item {
                    Item::Answer(text) => Some(text.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// From a first run to signed in, through the Connect and Login pages.
fn signed_in(server: &Server, w: i32, h: i32) -> (Driver, Shared) {
    let app = App::new(Box::new(Memory::default())).shared();
    let mut d = Driver::sized(Sessions::new(app.clone()), w, h);
    assert_eq!(d.depth(), 2, "a first run opens Connect");
    d.keys("down\nenter");
    d.keys(&format!("type http://127.0.0.1:{}\nenter", server.port));
    assert_eq!(d.depth(), 2, "no token: Login opens");
    d.pump(300);
    d.keys("enter\ntype darkwire\nenter");
    d.keys(&format!("type {PASSWORD}\nenter"));
    until(&mut d, &app, "the token", |a| a.token.is_some());
    until(&mut d, &app, "the socket", |a| a.status == Status::Online);
    assert_eq!(d.depth(), 1);
    (d, app)
}

#[test]
fn a_message_gets_an_answer() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);

    d.keys("enter");
    assert_eq!(d.depth(), 2, "Enter on an empty list starts a chat");
    d.keys("enter\ntype hello\nenter");
    until(&mut d, &app, "the answer", |a| {
        let sent = a
            .store
            .transcript
            .as_ref()
            .is_some_and(|t| t.pending.is_empty());
        !a.store.busy && sent && answers(a).iter().any(|t| t.trim() == ANSWER)
    });
    {
        let a = app.borrow();
        let t = a.store.transcript.as_ref().unwrap();
        assert!(t.pending.is_empty(), "the stored row replaced the sent one");
        assert!(t.entries().any(|e| e.item == Item::User("hello".into())));
    }

    assert_eq!(d.lint(), Vec::<String>::new());
    assert!(
        d.idle_wakes(60_000) <= 1,
        "a quiet chat wakes for the clock's minute only"
    );

    d.keys("esc");
    assert_eq!(d.depth(), 2, "the first Esc leaves the composer");
    d.keys("esc");
    until(&mut d, &app, "the list with the chat", |a| {
        a.sessions.len() == 1
    });
    assert_eq!(d.lint(), Vec::<String>::new());

    // Behind another app with nothing running, the socket closes; in front
    // again, it dials.
    d.pause();
    assert_eq!(app.borrow().status, Status::Resting);
    assert!(app.borrow().link.is_none());
    d.resume();
    until(&mut d, &app, "the socket again", |a| {
        a.status == Status::Online
    });

    // A listed chat opens on the open socket and takes another message.
    d.keys("enter");
    assert_eq!(d.depth(), 2);
    until(&mut d, &app, "the stored chat", |a| answers(a).len() == 1);
    d.keys("enter\ntype again\nenter");
    until(&mut d, &app, "the second answer", |a| {
        let sent = a
            .store
            .transcript
            .as_ref()
            .is_some_and(|t| t.pending.is_empty());
        !a.store.busy && sent && answers(a).len() == 2
    });

    // Signed out elsewhere: the chat closes and Login opens over the list.
    let token = app.borrow().token.clone().unwrap();
    revoke(server.port, &token);
    until(&mut d, &app, "the sign-out", |a| {
        a.status == Status::SignedOut
    });
    d.pump(100);
    assert_eq!(d.depth(), 2, "the list and Login, nothing between");
    assert_eq!(d.title(), app.borrow().tr("login.title"));
}

#[test]
fn an_approval_is_answered_on_its_page() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 240);

    d.keys("enter\nenter\ntype run it\nenter");
    until(&mut d, &app, "the approval", |a| a.approval_open);
    assert_eq!(d.depth(), 3, "the approval opens over the chat");
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("5");
    assert_eq!(d.depth(), 2);
    until(&mut d, &app, "the answer after the tool", |a| {
        !a.store.busy && answers(a).iter().any(|t| t.trim() == AFTER_TOOL)
    });
    assert!(app.borrow().store.prompt.is_none());
}
