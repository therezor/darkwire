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

use darkwire_cardputer::app::{App, CopyDir, Load, Memory, Shared, Status, encode};
use darkwire_cardputer::net::fetch::SEND_MAX;
use darkwire_cardputer::pages::approval::ARM_MS;
use darkwire_cardputer::pages::sessions::Sessions;
use darkwire_cardputer::store::Item;
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

const PASSWORD: &str = "cardputer-password";
const ANSWER: &str = "Hello from the fake model.";
const AFTER_TOOL: &str = "Ran it.";
/// What the fake model reasons when asked to think.
const THOUGHT: &str = "Weighing it up.";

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
    let thinks = last["role"] == "user" && last["content"].to_string().contains("think");
    let plans = last["role"] == "user" && last["content"].to_string().contains("plan");
    let (text, call) = if last["role"] == "tool" {
        (AFTER_TOOL, None)
    } else if plans {
        let tasks = json!({"tasks": [{"text": "Read", "status": "done"}, {"text": "Write", "status": "doing"}]});
        (
            "",
            Some(
                json!({"id": "call_1", "type": "function", "function": {"name": "todo", "arguments": tasks.to_string()}}),
            ),
        )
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
    if thinks {
        events.push_str(&chunk(json!({"reasoning_content": THOUGHT}), None));
    }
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
    /// The first run's one-time code, on an unclaimed server.
    code: Option<String>,
    /// Where the fake model answers.
    model: String,
}

impl Server {
    fn start(bin: &Path) -> Self {
        Self::launch(bin, true)
    }

    /// A first run: no password and no provider.
    fn first_run(bin: &Path) -> Self {
        Self::launch(bin, false)
    }

    fn launch(bin: &Path, claimed: bool) -> Self {
        Self::launch_with(bin, claimed, json!({}))
    }

    /// As [`Self::launch`], with `server` added to the config's `server`.
    fn launch_with(bin: &Path, claimed: bool, server: Value) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let home = env::temp_dir().join(format!(
            "darkwire-cardputer-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let workspaces = home.join("workspaces");
        fs::create_dir_all(&workspaces).unwrap();
        let model = fake_model();
        let tools = json!({"read": "allow", "exec": "ask", "todo": "allow"});
        let mut settings = json!({"host": "127.0.0.1"});
        if let (Some(all), Some(more)) = (settings.as_object_mut(), server.as_object()) {
            all.extend(more.clone());
        }
        let config = if claimed {
            json!({
                "workspaces": workspaces,
                "providers": {"fake": {"type": "ollama", "label": "Fake", "apiBase": model, "models": ["qwen3"]}},
                "agents": {"list": {"default": {"provider": "auto", "model": "qwen3", "tools": tools}}},
                "server": settings,
                "ui": {"locale": "en"},
            })
        } else {
            json!({
                "workspaces": workspaces,
                "agents": {"list": {"default": {"tools": tools}}},
                "server": settings,
                "ui": {"locale": "en"},
            })
        };
        fs::write(home.join("config.yaml"), config.to_string()).unwrap();
        let ready = home.join("ready.json");
        let child = Command::new(bin)
            .args(["serve", "--home"])
            .arg(&home)
            .arg("--workspaces")
            .arg(&workspaces)
            .args(["--host", "127.0.0.1", "--port", "0"])
            .args(if claimed {
                vec!["--password", PASSWORD]
            } else {
                Vec::new()
            })
            .arg("--ready-file")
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
        let (port, code) = loop {
            let record = fs::read(&ready)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            if let Some(record) = record
                && let Some(port) = record["port"].as_u64()
            {
                let code = record["setupCode"].as_str().map(str::to_owned);
                break (u16::try_from(port).unwrap(), code);
            }
            assert!(
                Instant::now() < deadline,
                "darkwire serve never wrote its ready file"
            );
            thread::sleep(Duration::from_millis(50));
        };
        Self {
            child,
            port,
            home,
            code,
            model,
        }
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
    let user = app.borrow().tr("login.username");
    asked_on(&mut d, "enter", &user);
    d.keys("type darkwire\nenter");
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
        // The question's row read back: a seq of its own.
        let stored = a.store.transcript.as_ref().is_some_and(|t| {
            t.entries()
                .any(|e| e.seq > 0 && e.item == Item::User("hello".into()))
        });
        !a.store.busy && stored && answers(a).iter().any(|t| t.trim() == ANSWER)
    });
    {
        let a = app.borrow();
        let t = a.store.transcript.as_ref().unwrap();
        assert!(t.pending.is_empty(), "the stored row replaced the sent one");
        assert!(t.entries().any(|e| e.item == Item::User("hello".into())));
    }

    assert_eq!(d.lint(), Vec::<String>::new());
    assert!(
        d.idle_wakes(60_000) <= 2,
        "a quiet chat over TCP wakes for the clock's minute and its ping only"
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
    d.keys("down\nenter");
    assert_eq!(d.depth(), 2);
    until(&mut d, &app, "the stored chat", |a| answers(a).len() == 1);
    d.keys("enter\ntype again\nenter");
    until(&mut d, &app, "the second answer", |a| {
        let stored = a.store.transcript.as_ref().is_some_and(|t| {
            t.entries()
                .any(|e| e.seq > 0 && e.item == Item::User("again".into()))
        });
        !a.store.busy && stored && answers(a).len() == 2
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

    // The approval waits while the composer takes text.
    d.keys("enter\nenter\ntype run it\nenter\nesc");
    until(&mut d, &app, "the approval", |a| a.approval_open);
    assert_eq!(d.depth(), 3, "the approval opens over the chat");
    assert_eq!(d.lint(), Vec::<String>::new());
    d.wait(ARM_MS);
    d.keys("5");
    assert_eq!(d.depth(), 2);
    until(&mut d, &app, "the answer after the tool", |a| {
        !a.store.busy && answers(a).iter().any(|t| t.trim() == AFTER_TOOL)
    });
    assert!(app.borrow().store.prompt.is_none());
}

/// A GET with the app's token: the status and the body.
fn get(port: u16, token: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    let status = answer[9..12].parse().unwrap();
    let body = answer
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

/// A request with the app's token and a JSON body: the status and the body.
fn send(port: u16, token: &str, method: &str, path: &str, body: &Value) -> (u16, String) {
    let body = body.to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    let status = answer[9..12].parse().unwrap();
    let body = answer
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

/// Presses `keys`, which open a page that reads its rows, and pumps until
/// the answer is drawn. Keys alone never poll, so the first frame is the
/// one before the answer.
fn shown(d: &mut Driver, keys: &str) {
    d.keys(keys);
    let before = d.frame().pixels().to_vec();
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.frame().pixels() == before.as_slice() {
        assert!(Instant::now() < deadline, "{keys:?} was never answered");
        d.pump(10);
    }
}

/// Presses `key` and draws, as the loop does between keys a person types.
fn press(d: &mut Driver, key: &str) {
    d.keys(key);
    d.frame();
}

/// The open chat's key, and the stored entries' newest seq.
fn open_chat(app: &App) -> (String, u64) {
    let t = app.store.transcript.as_ref().unwrap();
    (t.key.clone(), t.newest)
}

#[test]
fn always_saves_the_rule_and_the_call_reads_back_whole() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);

    d.keys("enter\nenter\ntype run it\nenter\nesc");
    until(&mut d, &app, "the approval", |a| a.approval_open);
    d.wait(ARM_MS);
    // The narrowest wildcard comes first.
    press(&mut d, "a");
    assert_eq!(d.title(), app.borrow().tr("approval.always"));
    press(&mut d, "enter");
    until(&mut d, &app, "the answer after the tool", |a| {
        !a.store.busy && answers(a).iter().any(|t| t.trim() == AFTER_TOOL)
    });
    let token = app.borrow().token.clone().unwrap();
    let (status, settings) = get(server.port, &token, "/api/settings");
    assert_eq!(status, 200);
    assert!(
        settings.contains(r#""argv":["echo","hi","*"]"#),
        "{settings}"
    );

    // The call, opened from the transcript, names what the server finds.
    until(&mut d, &app, "the stored turn", |a| {
        open_chat(a).1 > 0 && !a.store.busy
    });
    press(&mut d, "up");
    press(&mut d, "up");
    press(&mut d, "enter");
    assert_eq!(d.title(), "exec");
    assert_eq!(d.lint(), Vec::<String>::new());
    let (key, turn) = {
        let a = app.borrow();
        let t = a.store.transcript.as_ref().unwrap();
        let turn = t
            .entries()
            .find_map(|e| match &e.item {
                Item::Tool(_) => e.turn.clone(),
                _ => None,
            })
            .unwrap();
        (t.key.clone(), turn)
    };
    let (status, result) = get(
        server.port,
        &token,
        &format!("/api/sessions/{key}/calls/call_1?turnId={turn}&part=result&clip=2048"),
    );
    assert_eq!(status, 200, "{result}");
    assert!(result.contains("hi"), "{result}");
}

#[test]
fn a_branch_regenerates_and_an_edit_asks_again() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 240);

    d.keys("enter\nenter\ntype hello\nenter");
    until(&mut d, &app, "the answer", |a| {
        !a.store.busy && open_chat(a).1 >= 2 && answers(a).len() == 1
    });
    let (first, _) = open_chat(&app.borrow());

    // Branch after the answer: the chat moves to the fork, which holds both.
    press(&mut d, "esc");
    press(&mut d, "up");
    press(&mut d, "enter");
    assert_eq!(d.title(), app.borrow().tr("actions.title"));
    // Copy, Regenerate, Branch, Info.
    press(&mut d, "down");
    press(&mut d, "down");
    press(&mut d, "enter");
    until(&mut d, &app, "the branch", |a| {
        let (key, newest) = open_chat(a);
        key != first && newest >= 2 && answers(a).len() == 1
    });
    assert_eq!(d.depth(), 2, "the same chat page, on the fork");

    // Regenerate the answer: a new row replaces it.
    let (_, before) = open_chat(&app.borrow());
    press(&mut d, "up");
    press(&mut d, "enter");
    press(&mut d, "down");
    press(&mut d, "enter");
    until(&mut d, &app, "the answer again", |a| {
        !a.store.busy && open_chat(a).1 > before && answers(a).len() == 1
    });

    // Edit the question: it is asked again in its new words.
    press(&mut d, "up");
    press(&mut d, "up");
    press(&mut d, "enter");
    // Copy, Edit.
    press(&mut d, "down");
    press(&mut d, "enter");
    for _ in 0.."hello".len() {
        d.keys("backspace");
    }
    d.keys("type hi there\nenter");
    until(&mut d, &app, "the answer to the edit", |a| {
        let shown: Vec<_> = a
            .store
            .transcript
            .as_ref()
            .unwrap()
            .entries()
            .map(|e| e.item.clone())
            .collect();
        !a.store.busy
            && shown.contains(&Item::User("hi there".into()))
            && !shown.contains(&Item::User("hello".into()))
            && answers(a).len() == 1
    });
}

/// Types `command` into the open chat and waits for its page to close.
fn command(d: &mut Driver, command: &str) -> String {
    d.keys(&format!("enter\ntype {command}\nenter"));
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.depth() > 2 {
        assert!(Instant::now() < deadline, "{command} never finished");
        d.pump(20);
    }
    d.toast().unwrap_or_default().to_owned()
}

#[test]
fn commands_change_the_agent_and_keep_the_rest_of_it() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    d.keys("enter\nenter\ntype hello\nenter");
    until(&mut d, &app, "the answer", |a| {
        !a.store.busy && open_chat(a).1 >= 2 && answers(a).len() == 1
    });
    d.keys("esc");
    let token = app.borrow().token.clone().unwrap();
    let agent = || {
        let (_, body) = get(server.port, &token, "/api/settings");
        let settings: Value = serde_json::from_str(&body).unwrap();
        settings["config"]["agents"]["list"]["default"].clone()
    };

    let note = command(&mut d, "/model qwen3");
    assert!(note.contains("qwen3"), "{note}");
    let entry = agent();
    assert_eq!(
        (&entry["model"], &entry["provider"]),
        (&json!("qwen3"), &json!("fake"))
    );
    assert_eq!(
        entry["tools"],
        json!({"read": "allow", "exec": "ask", "todo": "allow"}),
        "the rest survives"
    );

    command(&mut d, "/effort high");
    assert_eq!(agent()["reasoningEffort"], "high");
    command(&mut d, "/effort default");
    assert!(
        agent().get("reasoningEffort").is_none(),
        "default leaves it out"
    );
    command(&mut d, "/temperature 0.5");
    assert_eq!(agent()["temperature"], 0.5);

    // From the menu: /effort is the ninth, and high the sixth level.
    d.keys("enter\ntype /");
    for _ in 0..8 {
        press(&mut d, "down");
    }
    press(&mut d, "enter");
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.title() != "/effort" {
        assert!(Instant::now() < deadline, "the levels never came");
        d.pump(20);
    }
    assert_eq!(d.lint(), Vec::<String>::new());
    for _ in 0..5 {
        press(&mut d, "down");
    }
    press(&mut d, "enter");
    while d.depth() > 2 {
        assert!(Instant::now() < deadline, "the level was never saved");
        d.pump(20);
    }
    assert_eq!(agent()["reasoningEffort"], "high");

    let note = command(&mut d, "/rename Plans");
    assert!(note.contains("Plans"), "{note}");
    assert_eq!(d.title(), "Plans");
    let note = command(&mut d, "/agent default");
    assert!(note.contains("default"), "{note}");
    let note = command(&mut d, "/agent nobody");
    assert!(note.contains("nobody"), "{note}");
}

/// The open chat's thought: how long, its words, and where to read it whole.
fn thought(app: &App) -> Option<(Option<u64>, String, Option<String>, u64)> {
    app.store
        .transcript
        .as_ref()?
        .entries()
        .find_map(|e| match &e.item {
            Item::Thought(ms, words) => Some((*ms, words.clone(), e.clipped.clone(), e.seq)),
            _ => None,
        })
}

#[test]
fn reasoning_is_left_out_until_shown_and_reads_back_whole() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    d.keys("enter\nenter\ntype think it over\nenter");
    until(&mut d, &app, "the stored thought", |a| {
        !a.store.busy && answers(a).len() == 1 && thought(a).is_some_and(|t| t.3 > 0)
    });
    let (ms, words, clipped, seq) = thought(&app.borrow()).unwrap();
    assert!(ms.is_some(), "the time survives the words being left out");
    assert_eq!(words, "");
    assert_eq!(clipped.as_deref(), Some("/message/reasoning"));

    let token = app.borrow().token.clone().unwrap();
    let key = open_chat(&app.borrow()).0;
    let (status, body) = get(
        server.port,
        &token,
        &format!("/api/sessions/{key}/messages/{seq}?path=/message/reasoning&clip=0"),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(THOUGHT), "{body}");

    press(&mut d, "esc");
    press(&mut d, "r");
    until(&mut d, &app, "the thought read with its words", |a| {
        a.tail_load == Load::Idle && thought(a).is_some_and(|t| t.1 == THOUGHT && t.2.is_none())
    });
    assert_eq!(
        app.borrow().status,
        Status::Online,
        "the socket took the change"
    );
    assert_eq!(d.lint(), Vec::<String>::new());
}

#[test]
fn the_plan_shows_once_written_and_clear_empties_it_and_the_window_measures() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    d.keys("enter\nenter\ntype plan it\nenter");
    until(&mut d, &app, "the plan", |a| {
        !a.store.busy
            && answers(a).iter().any(|t| t.trim() == AFTER_TOOL)
            && a.store.tasks.len() == 2
    });
    d.keys("esc");
    press(&mut d, "t");
    assert_eq!(d.title(), app.borrow().tr("tasks.title"));
    assert_eq!(d.lint(), Vec::<String>::new());
    press(&mut d, "d");
    until(&mut d, &app, "the plan cleared", |a| {
        a.store.tasks.is_empty()
    });
    let token = app.borrow().token.clone().unwrap();
    let key = open_chat(&app.borrow()).0;
    let (status, body) = get(server.port, &token, &format!("/api/sessions/{key}/tasks"));
    assert_eq!((status, body.contains("Read")), (200, false), "{body}");

    press(&mut d, "esc");
    app.borrow_mut().store.context = None;
    press(&mut d, "u");
    assert_eq!(d.title(), app.borrow().tr("context.title"));
    until(&mut d, &app, "the window measured", |a| {
        a.store
            .context
            .is_some_and(|(used, window)| used > 0 && window > 0)
    });
    d.frame();
    assert_eq!(d.lint(), Vec::<String>::new());
}

/// The workspace `key`'s stored row is in.
fn workspace_of(server: &Server, app: &Shared, key: &str) -> String {
    let token = app.borrow().token.clone().unwrap();
    let (status, body) = get(server.port, &token, &format!("/api/sessions/{key}"));
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body).unwrap()["workspaceId"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn a_new_chat_starts_in_the_chosen_workspace_and_a_stored_one_moves_only_when_asked() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);

    // Made on the device, and chosen for new chats with Enter once the list
    // shows it.
    press(&mut d, "w");
    press(&mut d, "n");
    d.keys("type Acme\nenter");
    let token = app.borrow().token.clone().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.borrow().workspace != "acme" {
        assert!(Instant::now() < deadline, "Acme was never chosen");
        d.pump(50);
        if get(server.port, &token, "/api/workspaces")
            .1
            .contains("\"acme\"")
        {
            d.keys("down\nenter");
        }
    }
    press(&mut d, "esc");

    d.keys("n\nenter\ntype hello\nenter");
    until(&mut d, &app, "the answer", |a| {
        !a.store.busy && answers(a).iter().any(|t| t.trim() == ANSWER)
    });
    let key = open_chat(&app.borrow()).0;
    assert_eq!(workspace_of(&server, &app, &key), "acme");

    // New chats go back to Default; this one keeps Acme.
    app.borrow_mut().workspace = "default".to_owned();
    d.keys("enter\ntype again\nenter");
    until(&mut d, &app, "the second answer", |a| {
        !a.store.busy && answers(a).len() == 2
    });
    assert_eq!(workspace_of(&server, &app, &key), "acme");

    // Chosen from the chat, it moves. Back through the list first, so its
    // row marks Acme before the page reads the chat's own.
    d.keys("esc\nesc");
    until(&mut d, &app, "the listed chat", |a| {
        a.sessions
            .iter()
            .any(|s| s.key == key && s.workspace_id == "acme")
    });
    d.keys("down\nenter");
    press(&mut d, "w");
    let reading = d.frame().pixels().to_vec();
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.frame().pixels() == reading.as_slice() {
        assert!(Instant::now() < deadline, "the workspaces never came");
        d.pump(10);
    }
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("up\nenter");
    until(&mut d, &app, "the move", |a| {
        a.sessions
            .iter()
            .any(|s| s.key == key && s.workspace_id == "default")
    });
    assert_eq!(workspace_of(&server, &app, &key), "default");
}

#[test]
fn a_notification_and_a_run_open_their_chats_and_run_now_runs_the_job() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    let token = app.borrow().token.clone().unwrap();
    d.keys("n\nenter\ntype hello\nenter");
    until(&mut d, &app, "the answer", |a| {
        !a.store.busy && answers(a).iter().any(|t| t.trim() == ANSWER)
    });
    let key = open_chat(&app.borrow()).0;
    // Out of the composer, then out of the chat.
    d.keys("esc\nesc");
    assert_eq!(d.depth(), 1);
    app.borrow_mut().store.transcript = None;

    // Raised on the server, and opened from its page.
    let seed = json!({"title": "Look", "body": "At this.", "level": "success", "sessionKey": key});
    let (status, _) = send(
        server.port,
        &token,
        "POST",
        "/api/_test/notifications",
        &seed,
    );
    assert_eq!(status, 201);
    // The seed raises no frame, so the page's own read counts it.
    shown(&mut d, "b");
    until(&mut d, &app, "the count", |a| a.unread == Some(1));
    d.keys("o");
    until(&mut d, &app, "the notification's chat", |a| {
        a.opening.is_none() && a.store.transcript.as_ref().is_some_and(|t| t.key == key)
    });
    assert_eq!(d.depth(), 2, "the list and the chat");
    d.keys("esc");
    assert_eq!(d.depth(), 1);

    // Made over REST, run from the device, and its run read back.
    let job = json!({
        "name": "Nightly", "enabled": true, "deleteAfterRun": false,
        "schedule": {"kind": "every", "everyMs": 3_600_000},
        "payload": {"kind": "scheduled", "message": "hello"},
    });
    let (status, body) = send(server.port, &token, "POST", "/api/automation/jobs", &job);
    assert!(status == 200 || status == 201, "{status} {body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    shown(&mut d, "a");
    d.keys("r");
    let runs = format!("/api/automation/jobs/{id}/runs");
    let deadline = Instant::now() + Duration::from_secs(15);
    let run = loop {
        let (_, body) = get(server.port, &token, &runs);
        let list = serde_json::from_str::<Value>(&body).unwrap_or_default();
        if let Some(run) = list["runs"].as_array().and_then(|r| r.first())
            && run["status"] != "pending"
        {
            break run.clone();
        }
        assert!(Instant::now() < deadline, "the run never ended: {body}");
        d.pump(50);
    };
    assert_eq!(run["status"], "ok", "{run}");
    let ran_in = run["sessionKey"].as_str().unwrap().to_owned();
    shown(&mut d, "enter");
    assert_eq!(d.title(), "Nightly");
    d.keys("enter");
    assert_eq!(d.title(), app.borrow().tr("runs.status.ok"));
    assert_eq!(d.lint(), Vec::<String>::new());
    d.keys("o");
    until(&mut d, &app, "the run's chat", |a| {
        a.opening.is_none() && a.store.transcript.as_ref().is_some_and(|t| t.key == ran_in)
    });
    assert_eq!(
        d.depth(),
        2,
        "Detail, Runs and Automation closed on the way"
    );
    until(&mut d, &app, "the run's answer", |a| {
        answers(a).iter().any(|t| t.trim() == ANSWER)
    });
}

#[test]
fn a_new_password_moves_the_device_to_a_new_session_and_the_old_one_is_refused() {
    const NEW: &str = "a-new-cardputer-password";
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    let old = app.borrow().token.clone().unwrap();
    shown(&mut d, "u");
    let name = app.borrow().tr("password.nameTitle");

    // One wrong attempt only: the login throttle counts it.
    asked_on(&mut d, "p", &name);
    d.keys(&format!(
        "enter\ntype not-the-password\nenter\ntype {NEW}\nenter\ntype {NEW}\nenter"
    ));
    let wrong = app.borrow().tr("account.wrong");
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.toast() != Some(wrong.as_str()) {
        assert!(Instant::now() < deadline, "{:?}", d.toast());
        d.pump(20);
    }
    assert_eq!(app.borrow().token.as_deref(), Some(old.as_str()));

    asked_on(&mut d, "p", &name);
    d.keys(&format!(
        "enter\ntype {PASSWORD}\nenter\ntype {NEW}\nenter\ntype {NEW}\nenter"
    ));
    until(&mut d, &app, "the new token", |a| {
        a.token.as_deref().is_some_and(|t| t != old)
    });
    let fresh = app.borrow().token.clone().unwrap();
    assert_eq!(get(server.port, &old, "/api/auth/me").0, 401);
    assert_eq!(get(server.port, &fresh, "/api/auth/me").0, 200);

    // The socket moved to the new session: a message still gets its answer.
    d.keys("esc");
    assert_eq!(d.depth(), 1);
    d.keys("enter\nenter\ntype hello\nenter");
    until(&mut d, &app, "the answer", |a| {
        !a.store.busy && answers(a).iter().any(|t| t.trim() == ANSWER)
    });
    let (status, _) = send(
        server.port,
        &fresh,
        "POST",
        "/api/auth/login",
        &json!({"username": "darkwire", "password": NEW}),
    );
    assert_eq!(status, 200, "the new password signs in");
}

/// Presses `key` until it opens the dialog `title`. A page ignores keys
/// while a request is out, so this waits for its answer.
fn asked_on(d: &mut Driver, key: &str, title: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.dialog().map(|(t, _)| t) != Some(title) {
        assert!(Instant::now() < deadline, "{:?}, not {title}", d.dialog());
        if d.dialog().is_none() {
            d.keys(key);
        }
        d.pump(50);
    }
}

#[test]
fn a_first_run_claims_the_server_adds_a_provider_and_gets_an_answer() {
    const NEW: &str = "a-first-cardputer-password";
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::first_run(&bin);
    let code = server.code.clone().expect("a first run prints a code");
    let app = App::new(Box::new(Memory::default())).shared();
    let mut d = Driver::sized(Sessions::new(app.clone()), 320, 170);
    d.keys("down\nenter");
    d.keys(&format!("type http://127.0.0.1:{}\nenter", server.port));
    assert_eq!(d.depth(), 2, "no token: Login");
    let code_title = app.borrow().tr("login.codeTitle");
    asked_on(&mut d, "enter", &code_title);

    // One wrong code only: the login throttle counts it.
    d.keys("type WRONG-CODE-0000\nenter");
    asked_on(&mut d, "enter", &code_title);
    assert!(app.borrow().token.is_none());
    d.keys(&"backspace\n".repeat(16));
    d.keys(&format!("type {code}\nenter"));
    let name = app.borrow().tr("password.nameTitle");
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.dialog().map(|(t, _)| t.to_owned()) != Some(name.clone()) {
        assert!(Instant::now() < deadline, "{:?}", d.dialog());
        d.pump(20);
    }
    let claim_key = app.borrow().claim_key().unwrap();
    let claim = app.borrow_mut().vault.load(&claim_key).unwrap();
    d.keys(&format!("enter\ntype {NEW}\nenter\ntype {NEW}\nenter"));
    until(&mut d, &app, "the socket", |a| a.status == Status::Online);
    let token = app.borrow().token.clone().unwrap();

    // No provider yet: the list opens Setup. Ollama's row among the types
    // the device lists.
    let setup = app.borrow().tr("setup.title");
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.title() != setup {
        assert!(Instant::now() < deadline, "{}", d.title());
        d.pump(20);
    }
    let (_, types) = get(server.port, &token, "/api/providers");
    let types: Value = serde_json::from_str(&types).unwrap();
    let row = types["types"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["isOAuth"] != true)
        .position(|t| t["id"] == "ollama")
        .unwrap();
    let address = app.borrow().tr("setup.address");
    asked_on(&mut d, "enter", &address);
    d.keys("esc");
    d.keys(&"down\n".repeat(row));
    d.keys(&format!("enter\ntype {}\nenter\nenter", server.model));
    // Setup ignores Enter while a request is out, so this picks the first
    // model once the rows are there.
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.borrow().depth > 0 {
        assert!(Instant::now() < deadline, "setup never finished");
        if d.dialog().is_none() {
            d.keys("enter");
        }
        d.pump(100);
    }
    let (_, status) = get(server.port, &token, "/api/status");
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["configured"], true, "{status}");
    assert_eq!(status["model"], "qwen3", "{status}");

    d.keys("enter\nenter\ntype hello\nenter");
    until(&mut d, &app, "the answer", |a| {
        !a.store.busy && answers(a).iter().any(|t| t.trim() == ANSWER)
    });
    assert_eq!(
        get(server.port, &claim, "/api/auth/me").0,
        401,
        "the claim is spent"
    );
    let (status, _) = send(
        server.port,
        &token,
        "POST",
        "/api/auth/login",
        &json!({"username": "darkwire", "password": NEW}),
    );
    assert_eq!(status, 200, "the first password signs in");
}

/// The names in one folder of the default workspace, as the server lists it.
fn names(server: &Server, token: &str, dir: &str) -> Vec<String> {
    let (status, body) = get(
        server.port,
        token,
        &format!(
            "/api/files?path={}&workspace=default",
            encode(if dir.is_empty() { "." } else { dir })
        ),
    );
    assert_eq!(status, 200, "{body}");
    let listing: Value = serde_json::from_str(&body).unwrap();
    listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_owned())
        .collect()
}

/// Pumps until the server's folder `dir` lists what `done` wants.
fn listed(
    d: &mut Driver,
    server: &Server,
    token: &str,
    dir: &str,
    done: impl Fn(&[String]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let now = names(server, token, dir);
        if done(&now) {
            return;
        }
        assert!(Instant::now() < deadline, "{dir}: {now:?}");
        d.pump(50);
    }
}

/// Holds a dialog's red chip on 7 long enough to say yes.
fn hold_yes(d: &mut Driver) {
    d.keys("down 7");
    d.wait(800);
    d.keys("up 7");
}

#[test]
fn files_go_into_an_odd_folder_change_it_and_delete_it_whole() {
    const ODD: &str = "a b&c#d+e%f ü";
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    let token = app.borrow().token.clone().unwrap();
    let made = send(
        server.port,
        &token,
        "POST",
        "/api/files/directory",
        &json!({"path": ODD}),
    );
    assert_eq!(made.0, 201, "{}", made.1);
    let written = send(
        server.port,
        &token,
        "PUT",
        "/api/files/text",
        &json!({"path": format!("{ODD}/x.txt"), "content": "hi"}),
    );
    assert_eq!(written.0, 200, "{}", written.1);
    let row = names(&server, &token, "")
        .iter()
        .position(|n| n == ODD)
        .unwrap();

    // Into the odd folder: its name goes out encoded and comes back whole.
    let title = app.borrow().tr("files.title");
    shown(&mut d, "o");
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.title() != ODD {
        assert!(Instant::now() < deadline, "{}", d.title());
        if d.title() == title {
            d.keys(&format!("{}enter", "down\n".repeat(row)));
        }
        d.pump(100);
    }

    let new_folder = app.borrow().tr("files.newFolder");
    asked_on(&mut d, "n", &new_folder);
    d.keys("type sub\nenter");
    listed(&mut d, &server, &token, ODD, |n| {
        n.iter().any(|n| n == "sub")
    });

    // Rename asks only once the folder is read again: `sub`, then x.txt.
    let rename = app.borrow().tr("files.rename");
    asked_on(&mut d, "r", &rename);
    d.keys("esc\ndown\nr");
    d.keys(&"backspace\n".repeat(5));
    d.keys("type y z.txt\nenter");
    listed(&mut d, &server, &token, ODD, |n| {
        n.iter().any(|n| n == "y z.txt") && !n.iter().any(|n| n == "x.txt")
    });

    // Up a level the odd folder is selected; it holds two things.
    let delete = app
        .borrow()
        .tr_with("files.deleteTitle", darkwire_i18n::args!["name" => ODD]);
    d.keys("esc");
    asked_on(&mut d, "d", &delete);
    hold_yes(&mut d);
    let full = app
        .borrow()
        .tr_with("files.fullTitle", darkwire_i18n::args!["name" => ODD]);
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.dialog().map(|(t, _)| t.to_owned()) != Some(full.clone()) {
        assert!(Instant::now() < deadline, "{:?}", d.dialog());
        d.pump(50);
    }
    hold_yes(&mut d);
    listed(&mut d, &server, &token, "", |n| !n.iter().any(|n| n == ODD));
    d.pump(300);
    d.keys("esc");
    assert_eq!(d.depth(), 1, "Esc at the root closes Files");
}

/// The server's copy of a file in the default workspace.
fn content_of(server: &Server, token: &str, path: &str) -> String {
    let (status, body) = get(
        server.port,
        token,
        &format!("/api/files/text?path={}&workspace=default", encode(path)),
    );
    assert_eq!(status, 200, "{body}");
    let file: Value = serde_json::from_str(&body).unwrap();
    file["content"].as_str().unwrap().to_owned()
}

#[test]
fn a_file_saves_byte_for_byte_and_a_change_on_disk_is_not_overwritten() {
    const CRLF: &str = "a\tb\r\nc \u{fc}\r\nd";
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    let token = app.borrow().token.clone().unwrap();
    let put = |content: &str| {
        let (status, body) = send(
            server.port,
            &token,
            "PUT",
            "/api/files/text",
            &json!({"path": "doc.txt", "content": content}),
        );
        assert_eq!(status, 200, "{body}");
    };
    put(CRLF);
    let row = names(&server, &token, "")
        .iter()
        .position(|n| n == "doc.txt")
        .unwrap();

    shown(&mut d, "o");
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.title() != "doc.txt" {
        assert!(Instant::now() < deadline, "{}", d.title());
        if d.depth() == 2 && d.title() == app.borrow().tr("files.title") {
            d.keys(&format!("{}enter", "down\n".repeat(row)));
        }
        d.pump(100);
    }
    // Read once Copy all gives the file.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        d.clear_clipboard();
        d.keys("y");
        if d.clipboard() == Some(CRLF.as_bytes()) {
            break;
        }
        assert!(Instant::now() < deadline, "{:?}", d.clipboard());
        d.pump(100);
    }

    d.keys("enter\ntype x\nctrl+s");
    let deadline = Instant::now() + Duration::from_secs(15);
    while content_of(&server, &token, "doc.txt") != format!("x{CRLF}") {
        assert!(Instant::now() < deadline);
        d.pump(50);
    }

    // Changed on disk: the next save is refused and the change stays.
    thread::sleep(Duration::from_millis(20));
    put("theirs");
    d.pump(300);
    d.keys("type y\nctrl+s");
    let conflict = app.borrow().tr("files.conflict");
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.toast() != Some(conflict.as_str()) {
        assert!(Instant::now() < deadline, "{:?}", d.toast());
        d.pump(50);
    }
    assert_eq!(content_of(&server, &token, "doc.txt"), "theirs");

    d.keys("esc\nesc");
    hold_yes(&mut d);
    assert_eq!(d.depth(), 2, "discarded, back on Files");
}

/// A folder of copies, removed when dropped, a failed test's included.
struct Kept(PathBuf);

impl Drop for Kept {
    fn drop(&mut self) {
        remove_kept(&self.0);
    }
}

/// Makes `dir` and what is under it writable again, then removes it.
fn remove_kept(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            remove_kept(&e.path());
        }
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_file_goes_up_whole_and_comes_back_to_open_in_its_app() {
    const KIND: &str = "application/octet-stream";
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    let token = app.borrow().token.clone().unwrap();
    let kept = Kept(env::temp_dir().join(format!("dw-cardputer-live-{}", std::process::id())));
    let local = kept.0.clone();
    remove_kept(&local);
    fs::create_dir_all(&local).unwrap();
    app.borrow_mut().copies = CopyDir::At(local.join("open"));

    // As large as one request carries.
    let route = "/api/files/upload?path=up.bin&workspace=default";
    let mut size = SEND_MAX;
    for _ in 0..3 {
        size = SEND_MAX - app.borrow().head_len("POST", route, size, KIND);
    }
    let bytes: Vec<u8> = (0..size).map(|i| (i * 7 % 256) as u8).collect();
    let file = local.join("up.bin");
    fs::write(&file, &bytes).unwrap();

    shown(&mut d, "o");
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.picks().is_empty() {
        assert!(Instant::now() < deadline, "no chooser");
        d.keys("u");
        d.pump(100);
    }
    d.answer_pick(Some(vec![file]));
    listed(&mut d, &server, &token, "", |n| {
        n.iter().any(|x| x == "up.bin")
    });
    let (status, body) = get(server.port, &token, "/api/files?path=.&workspace=default");
    assert_eq!(status, 200, "{body}");
    let listing: Value = serde_json::from_str(&body).unwrap();
    let entry = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "up.bin")
        .unwrap();
    assert_eq!(entry["sizeBytes"], size as u64);

    let sent = app
        .borrow()
        .tr_with("files.sent", darkwire_i18n::args!["name" => "up.bin"]);
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.toast() != Some(sent.as_str()) {
        assert!(Instant::now() < deadline, "{:?}", d.toast());
        d.pump(50);
    }
    let row = names(&server, &token, "")
        .iter()
        .position(|n| n == "up.bin")
        .unwrap();
    d.pump(500);
    d.keys(&"down\n".repeat(row));
    // "e" waits while the folder is read again after the upload.
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.opened_requests().is_empty() {
        assert!(Instant::now() < deadline, "{:?}", d.toast());
        d.keys("e");
        d.pump(200);
    }
    let copy = &d.opened_requests()[0].1;
    assert_eq!(copy.file_name().unwrap(), "up.bin");
    assert!(
        fs::read(copy).unwrap() == bytes,
        "the copy is the file sent"
    );
}

#[test]
fn a_copy_edited_elsewhere_saves_back_and_a_change_on_the_server_is_kept_apart() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    let token = app.borrow().token.clone().unwrap();
    let put = |content: &str| {
        let (status, body) = send(
            server.port,
            &token,
            "PUT",
            "/api/files/text",
            &json!({"path": "doc.txt", "content": content}),
        );
        assert_eq!(status, 200, "{body}");
    };
    put("first\n");
    let kept = Kept(env::temp_dir().join(format!("dw-cardputer-save-{}", std::process::id())));
    remove_kept(&kept.0);
    app.borrow_mut().copies = CopyDir::At(kept.0.join("open"));
    let row = names(&server, &token, "")
        .iter()
        .position(|n| n == "doc.txt")
        .unwrap();

    shown(&mut d, "o");
    d.pump(300);
    d.keys(&"down\n".repeat(row));
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.opened_requests().is_empty() {
        assert!(Instant::now() < deadline, "{:?}", d.toast());
        d.keys("e");
        d.pump(200);
    }
    let copy = d.opened_requests()[0].1.clone();
    assert_eq!(fs::read(&copy).unwrap(), b"first\n");

    fs::write(&copy, "mine\n").unwrap();
    d.pause();
    d.resume();
    let deadline = Instant::now() + Duration::from_secs(15);
    while content_of(&server, &token, "doc.txt") != "mine\n" {
        assert!(Instant::now() < deadline);
        d.pump(50);
    }

    // The next save goes against the time the server's answer gave.
    thread::sleep(Duration::from_millis(20));
    fs::write(&copy, "mine again\n").unwrap();
    d.pause();
    d.resume();
    let deadline = Instant::now() + Duration::from_secs(15);
    while content_of(&server, &token, "doc.txt") != "mine again\n" {
        assert!(Instant::now() < deadline, "{:?}", d.toast());
        d.pump(50);
    }

    // Changed on the server: the next edit is kept apart, not sent over it.
    thread::sleep(Duration::from_millis(20));
    put("theirs\n");
    fs::write(&copy, "again\n").unwrap();
    d.pause();
    d.resume();
    let aside = kept.0.join("kept").join("doc.txt");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !aside.exists() {
        assert!(Instant::now() < deadline, "{:?}", d.toast());
        d.pump(50);
    }
    assert_eq!(fs::read(&aside).unwrap(), b"again\n");
    assert_eq!(content_of(&server, &token, "doc.txt"), "theirs\n");
}

/// The fields of the object at `pointer`, in the order the server's schema
/// lists them: the rows a form shows.
fn fields_at(port: u16, token: &str, pointer: &str) -> Vec<String> {
    let path = format!("/api/settings/schema?path={}", encode(pointer));
    let (status, body) = get(port, token, &path);
    assert_eq!(status, 200, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    darkwire_cardputer::schema::fields(&body["schema"])
        .into_iter()
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// Pumps until the toast says `text`.
fn toast_is(d: &mut Driver, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.toast() != Some(text) {
        assert!(Instant::now() < deadline, "{:?}, not {text:?}", d.toast());
        d.pump(20);
    }
}

/// Pumps until the settings the server keeps pass `check`, and returns them.
fn settled(
    d: &mut Driver,
    port: u16,
    token: &str,
    what: &str,
    check: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (_, body) = get(port, token, "/api/settings");
        let config = serde_json::from_str::<Value>(&body).unwrap()["config"].clone();
        if check(&config) {
            return config;
        }
        assert!(Instant::now() < deadline, "{what}: {config}");
        d.pump(50);
    }
}

#[test]
fn settings_save_an_agent_whole_and_rename_one_and_say_why_one_is_refused() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    let token = app.borrow().token.clone().unwrap();
    let helper = json!({"agents": {"list": {"helper": {"model": "qwen3", "label": "Helper"}}}});
    let (status, body) = send(server.port, &token, "PATCH", "/api/settings", &helper);
    assert_eq!(status, 200, "{body}");
    let rows = fields_at(server.port, &token, "/agents/list/default");
    let temperature = rows.iter().position(|r| r == "temperature").unwrap();

    shown(&mut d, "p\nenter");
    // The agent's page draws from what the section read.
    press(&mut d, "enter");
    for _ in 0..temperature {
        press(&mut d, "down");
    }
    d.keys("enter\ntype 0.5\nenter\nctrl+s");
    let config = settled(&mut d, server.port, &token, "the temperature", |c| {
        c["agents"]["list"]["default"]["temperature"] == 0.5
    });
    // The server has it; the device must have taken the answer too, or Esc
    // still waits on the save.
    let saved = app.borrow().tr("settings.saved");
    toast_is(&mut d, &saved);
    let entry = &config["agents"]["list"]["default"];
    assert_eq!(
        entry["tools"],
        json!({"read": "allow", "exec": "ask", "todo": "allow"}),
        "the rest of the entry survives"
    );
    assert_eq!(
        (&entry["model"], &entry["provider"]),
        (&json!("qwen3"), &json!("auto"))
    );

    // The server keeps the default agent's name, and says so.
    d.keys("esc\nr");
    d.keys(&format!(
        "{}type main\nenter\nctrl+s",
        "backspace\n".repeat(7)
    ));
    let (_, why) = send(
        server.port,
        &token,
        "PATCH",
        "/api/settings",
        &json!({"renameAgents": [{"from": "default", "to": "main"}]}),
    );
    let why: Value = serde_json::from_str(&why).unwrap();
    let note = app.borrow().tr_with(
        "settings.refused",
        darkwire_i18n::args!["reason" => why["error"]["message"].as_str().unwrap()],
    );
    toast_is(&mut d, &note);

    // Back as it was; then the helper takes a new name and keeps its entry.
    d.keys("r");
    d.keys(&format!(
        "{}type default\nenter\ndown\nr",
        "backspace\n".repeat(4)
    ));
    d.keys(&format!(
        "{}type aide\nenter\nctrl+s",
        "backspace\n".repeat(6)
    ));
    let config = settled(&mut d, server.port, &token, "the rename", |c| {
        c["agents"]["list"].get("aide").is_some()
    });
    let list = &config["agents"]["list"];
    assert!(list.get("helper").is_none(), "{list}");
    assert_eq!(list["aide"]["label"], "Helper");
    assert_eq!(
        list["default"]["temperature"], 0.5,
        "the default kept its name"
    );
}

/// Pumps until the screen holds still for half a second.
fn steady(d: &mut Driver) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last = d.frame().pixels().to_vec();
    loop {
        d.pump(500);
        let now = d.frame().pixels().to_vec();
        if now == last {
            return;
        }
        assert!(Instant::now() < deadline, "the screen never settled");
        last = now;
    }
}

/// Pumps until the jobs the server keeps pass `check`, and returns them.
fn jobs_settled(
    d: &mut Driver,
    port: u16,
    token: &str,
    what: &str,
    check: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (_, body) = get(port, token, "/api/automation/jobs");
        let jobs = serde_json::from_str::<Value>(&body).unwrap()["jobs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if check(&jobs) {
            return jobs;
        }
        assert!(Instant::now() < deadline, "{what}: {jobs:?}");
        d.pump(50);
    }
}

#[test]
fn a_job_is_made_reshaped_and_duplicated_on_the_device() {
    let Some(bin) = bin() else {
        eprintln!("skipped: no darkwire binary; set DARKWIRE_BIN or build the release");
        return;
    };
    let server = Server::start(&bin);
    let (mut d, app) = signed_in(&server, 320, 170);
    let token = app.borrow().token.clone().unwrap();
    let (_, schema) = get(server.port, &token, "/api/settings/schema?of=automationJob");
    let schema: Value = serde_json::from_str(&schema).unwrap();
    let payload = darkwire_cardputer::schema::at(&schema["schema"], "/payload").unwrap();
    let mut names: Vec<&str> = darkwire_cardputer::schema::fields(
        darkwire_cardputer::schema::member(payload, "scheduled").unwrap(),
    )
    .into_iter()
    .map(|(name, _)| name)
    .collect();
    names.sort_by_key(|name| *name != "kind");
    let message = names.iter().position(|n| *n == "message").unwrap();

    shown(&mut d, "a");
    shown(&mut d, "n");
    steady(&mut d);
    d.keys("enter\ntype Daily\nenter\ndown\ndown\nenter");
    steady(&mut d);
    for _ in 0..message {
        press(&mut d, "down");
    }
    d.keys("enter\ntype hello\nesc\nesc\nesc\nctrl+s");
    let jobs = jobs_settled(&mut d, server.port, &token, "the new job", |j| j.len() == 1);
    let job = &jobs[0];
    assert_eq!(job["name"], "Daily");
    assert_eq!(
        job["schedule"],
        json!({"kind": "cron", "expr": "0 9 * * *"})
    );
    assert_eq!(job["payload"]["message"], "hello");
    assert!(job["state"]["nextRunAtMs"].as_u64().unwrap() > 0, "{job}");
    toast_is(&mut d, &app.borrow().tr("settings.saved"));

    // Made, a change edits it rather than making a second.
    d.keys("up\nenter\nleft\nesc\nctrl+s");
    let jobs = jobs_settled(&mut d, server.port, &token, "the interval", |j| {
        j.iter().any(|job| job["schedule"]["kind"] == "every")
    });
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        jobs[0]["schedule"],
        json!({"kind": "every", "everyMs": 3_600_000})
    );
    assert_eq!(jobs[0]["payload"]["message"], "hello", "the task is kept");
    // The server has it; the device takes the answer before Esc, or Esc
    // waits on the save.
    steady(&mut d);

    d.keys("esc");
    steady(&mut d);
    assert_eq!(d.depth(), 2, "saved, it closes without asking");
    d.keys("y");
    let jobs = jobs_settled(&mut d, server.port, &token, "the copy", |j| j.len() == 2);
    let copy = jobs.iter().find(|j| j["name"] == "Daily copy").unwrap();
    assert_eq!(copy["enabled"], false);
    assert_eq!(copy["schedule"], jobs[0]["schedule"]);
    assert_eq!(copy["payload"]["message"], "hello");
}

/// The server trusts the process this test runs in, by its own cgroup, and
/// the app reaches it over the Unix socket with no sign-in at all.
#[cfg(target_os = "linux")]
#[test]
fn the_app_the_server_trusts_on_its_socket_needs_no_sign_in() {
    use std::os::unix::fs::MetadataExt as _;

    let Some(bin) = bin() else {
        return;
    };
    let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap();
    let path = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .unwrap_or_default();
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // The rule needs a parent and a child to name.
    let [.., under, own] = segments.as_slice() else {
        return;
    };
    let uid = fs::metadata("/proc/self").unwrap().uid();
    let socket = env::temp_dir().join(format!("darkwire-trust-{}.sock", std::process::id()));
    let server = Server::launch_with(
        &bin,
        true,
        json!({
            "listen": {"unix": socket},
            "localTrust": {"uid": uid, "cgroup": own, "under": [under]},
        }),
    );

    let app = App::new(Box::new(Memory::default())).shared();
    let mut d = Driver::sized(Sessions::new(app.clone()), 320, 170);
    d.keys("down\nenter");
    d.keys(&format!("type {}\nenter", socket.display()));
    until(&mut d, &app, "the socket", |a| a.status == Status::Online);
    assert_eq!(d.depth(), 1, "Login closed itself");
    assert!(app.borrow().trusted);
    assert_eq!(app.borrow().token, None);

    // Over TCP the same app is no one.
    assert_eq!(get(server.port, "", "/api/auth/me").0, 401);
    drop(server);
    let _ = fs::remove_file(&socket);
}
