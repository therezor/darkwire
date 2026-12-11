//! The first page: the newest chats and every section, and the whole list
//! of chats behind "All chats". It owns the connection.
//!
//! A watch reports to the page that made it, so every dial and every read
//! that a frame starts is made here. Pages above send through the link and
//! read their own REST.

mod save;

use std::net::SocketAddr;

use darkwire_i18n::device_keys as k;
use darkwire_protocol::DEFAULT_WORKSPACE_ID;
use darkwire_protocol::rest::{
    ContextResponse, NotificationListResponse, SessionListResponse, SessionMessagesResponse,
    SessionSummary, TasksResponse, WorkspaceListResponse,
};
use darkwire_protocol::ws::ServerMessage;
use gh0st_app::prelude::*;

use crate::app::{self, App, Failure, Load, PAGE_ROWS, Shared, Status, encode, keys, tail_path};
use crate::net::conn::Action as ConnAction;
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::net::link::{Event, Link, Masks};
use crate::net::sock::{Addr, Target};
use crate::pages::account::Account;
use crate::pages::approval::Approval;
use crate::pages::automation::Automation;
use crate::pages::chat::Chat;
use crate::pages::connect::Connect;
use crate::pages::files::Files;
use crate::pages::login::Login;
use crate::pages::notifications::{self, Notifications};
use crate::pages::settings::Settings;
use crate::pages::setup::Setup;
use crate::pages::workspaces::Workspaces;
use crate::pages::{KEPT_NOTICE, kept_told, status_word, tell_kept};
use crate::store::Effect;

const NEW: u32 = 1;
const RENAME: u32 = 2;
const DELETE: u32 = 3;
const REFRESH: u32 = 4;
const SERVER: u32 = 5;
const SIGN_OUT: u32 = 6;
const MORE: u32 = 7;
const SIGNED_OUT: u32 = 8;
const FIND: u32 = 9;
const WORKSPACES: u32 = 10;
const NOTIFICATIONS: u32 = 11;
const AUTOMATION: u32 = 12;
const ACCOUNT: u32 = 13;
const FILES: u32 = 14;
const SETTINGS: u32 = 15;

/// The newest chats the first page lists.
const RECENT: usize = 3;

/// The sections the first page lists under the chats, in the menu's order.
const SECTIONS: [u32; 7] = [
    NOTIFICATIONS,
    AUTOMATION,
    FILES,
    WORKSPACES,
    SETTINGS,
    ACCOUNT,
    SERVER,
];

/// What the first page shows when no search is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Home,
    Chats,
}

/// A row of the first page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Home {
    New,
    /// The chat at this place in the list.
    Recent(usize),
    All,
    /// A section, by the command that opens it.
    Section(u32),
}

fn home_icon(row: Home) -> &'static str {
    match row {
        Home::New => "plus",
        Home::Recent(_) => "sparkles",
        Home::All => "list",
        Home::Section(NOTIFICATIONS) => "bell",
        Home::Section(AUTOMATION) => "clock",
        Home::Section(FILES) => "folder",
        Home::Section(WORKSPACES) => "layout-grid",
        Home::Section(SETTINGS) => "settings",
        Home::Section(ACCOUNT) => "user",
        Home::Section(_) => "server",
    }
}

/// A read this page started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    List,
    More,
    Tail(String),
    Delete(String),
    Rename(String, String),
    Logout,
    /// The open conversation's plan.
    Tasks(String),
    /// How full the open conversation's window is: the totals only.
    Context(String),
    /// A page of the chats whose title holds this, after this cursor.
    Find(String, Option<String>),
    /// Whether the workspace new chats start in is still there.
    Workspaces,
    /// How many notifications are unread.
    Unread,
    /// Whether the server has a provider and a model.
    Status,
    /// A copy edited in another app, sent back.
    Save(std::path::PathBuf),
}

/// The first page.
pub struct Sessions {
    app: Shared,
    title: String,
    list: List,
    fetches: Fetches<Req>,
    lookup: Option<Job>,
    /// The connection's next deadline.
    clock: Option<Timer>,
    /// A name lookup's first address.
    found: Option<SocketAddr>,
    /// The conversation whose turn was asked for again after a frame too
    /// big to read. A conversation opened since, by any page, has not been.
    rewound: Option<String>,
    /// The chat a dialog was opened for.
    target: Option<SessionSummary>,
    view: View,
    /// The first page's rows.
    home: List,
    /// A search, while one is up. The app's own list stays whole: other
    /// pages read titles from it.
    search: Option<Search>,
    /// The unread count, as the top bar says it.
    bell: String,
    /// The server what is out was asked of.
    asked_of: Option<String>,
}

/// A search of the chat titles.
struct Search {
    query: String,
    /// None until the first page is read.
    rows: Option<Result<Vec<SessionSummary>, String>>,
    more: Option<String>,
}

impl Search {
    fn rows(&self) -> &[SessionSummary] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }
}

impl Sessions {
    /// The first page over `app`.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::home::TITLE);
        Self {
            app,
            title,
            view: View::Home,
            home: List::stopping(),
            list: List::stopping(),
            fetches: Fetches::default(),
            lookup: None,
            asked_of: None,
            clock: None,
            found: None,
            rewound: None,
            target: None,
            search: None,
            bell: String::new(),
        }
    }

    /// Reads the unread count when it is not known. `again` asks anew even
    /// with a read out, as a frame may have come after the server counted.
    fn count_unread(&mut self, cx: &mut Cx, again: bool) {
        let wanted = {
            let a = self.app.borrow();
            a.signed_in() && a.unread.is_none()
        };
        if wanted && (again || !self.fetches.pending(&Req::Unread)) {
            self.start_fetch(cx, Req::Unread, "GET", "/api/notifications?limit=1", None);
        }
    }

    fn ring(&mut self) {
        self.bell = notifications::bell(&self.app.borrow());
    }

    /// The chats on screen: the search's, while one is up.
    fn shown<'a>(&'a self, a: &'a App) -> &'a [SessionSummary] {
        self.search.as_ref().map_or(&a.sessions, Search::rows)
    }

    fn find(&mut self, cx: &mut Cx, query: String) {
        self.title = self.app.borrow().tr_with(
            k::sessions::SEARCHING,
            darkwire_i18n::args!["query" => query.as_str()],
        );
        self.search = Some(Search {
            query: query.clone(),
            rows: None,
            more: None,
        });
        self.list.select(0);
        self.find_page(cx, query, None);
        cx.redraw();
    }

    fn find_page(&mut self, cx: &mut Cx, query: String, cursor: Option<String>) {
        let mut path = format!(
            "/api/sessions?limit={PAGE_ROWS}&excludeOrigin=subagent&q={}",
            encode(&query)
        );
        if let Some(cursor) = &cursor {
            path.push_str("&cursor=");
            path.push_str(&encode(cursor));
        }
        let req = Req::Find(query, cursor);
        if self.fetches.pending(&req) {
            return;
        }
        if !self.start_fetch(cx, req, "GET", &path, None) {
            self.stop_finding(cx);
        }
    }

    fn find_more(&mut self, cx: &mut Cx) {
        if let Some(s) = &self.search
            && let Some(cursor) = s.more.clone()
        {
            self.find_page(cx, s.query.clone(), Some(cursor));
        }
    }

    fn stop_finding(&mut self, cx: &mut Cx) {
        if self.search.take().is_some() {
            self.show(self.view, cx);
        }
    }

    /// Shows the first page's rows, or the whole list.
    fn show(&mut self, view: View, cx: &mut Cx) {
        self.view = view;
        self.title = self.app.borrow().tr(match view {
            View::Home => k::home::TITLE,
            View::Chats => k::sessions::TITLE,
        });
        self.list.select(0);
        cx.redraw();
    }

    /// The first page's rows are up: no search, and signed in. Before that
    /// it says what is missing, as the list does.
    fn on_home(&self, a: &App) -> bool {
        self.search.is_none() && self.view == View::Home && a.signed_in()
    }

    fn home_rows(a: &App) -> Vec<Home> {
        let mut rows = vec![Home::New];
        rows.extend((0..a.sessions.len().min(RECENT)).map(Home::Recent));
        rows.push(Home::All);
        rows.extend(SECTIONS.map(Home::Section));
        rows
    }

    fn home_key(&mut self, key: Key, cx: &mut Cx) {
        let rows = Self::home_rows(&self.app.borrow());
        self.home.set_len(rows.len());
        let Some(Action::Open(i)) = self.home.key(key) else {
            return;
        };
        match rows.get(i) {
            Some(Home::New) => self.new_chat(cx),
            Some(Home::Recent(at)) => {
                let session = self.app.borrow().sessions.get(*at).cloned();
                if let Some(s) = session {
                    self.open_listed(cx, s);
                }
            }
            Some(Home::All) => self.show(View::Chats, cx),
            Some(Home::Section(id)) => self.command(*id, Step::Run, cx),
            None => {}
        }
    }

    fn draw_home(&self, ui: &mut Ui, a: &App) {
        let rows = Self::home_rows(a);
        let now = a.server_ms();
        let waiting = a.tr(k::sessions::WAITING);
        let new = a.tr(k::home::NEW_CHAT);
        let untitled = a.tr(k::sessions::UNTITLED);
        let all = a.tr(k::home::ALL_CHATS);
        let count = match &a.sessions_load {
            Load::Loading if a.sessions.is_empty() => a.tr(k::sessions::LOADING),
            Load::Failed(_) => a.tr(k::home::NOT_LOADED),
            _ if a.sessions_more.is_some() => format!("{}+", a.sessions.len()),
            _ => a.sessions.len().to_string(),
        };
        let server = match &a.server {
            Some(Target::Unix(_)) => a.tr(k::connect::THIS_DEVICE),
            Some(target) => target.host_header(),
            None => String::new(),
        };
        let labels: Vec<(String, String)> = rows
            .iter()
            .map(|row| match *row {
                Home::Recent(at) => {
                    let s = &a.sessions[at];
                    let title = if s.title.is_empty() {
                        untitled.clone()
                    } else {
                        s.title.clone()
                    };
                    (title, a.ago(now, s.updated_at_ms))
                }
                Home::Section(id) => {
                    let (name, value) = match id {
                        NOTIFICATIONS => (k::sessions::NOTIFICATIONS, self.bell.clone()),
                        AUTOMATION => (k::sessions::AUTOMATION, String::new()),
                        FILES => (k::sessions::FILES, String::new()),
                        WORKSPACES => (k::workspaces::TITLE, String::new()),
                        SETTINGS => (k::settings::TITLE, String::new()),
                        ACCOUNT => (k::sessions::ACCOUNT, String::new()),
                        _ => (k::sessions::SERVER, server.clone()),
                    };
                    (a.tr(name), value)
                }
                Home::New | Home::All => (String::new(), String::new()),
            })
            .collect();
        let list: Vec<Row> = rows
            .iter()
            .zip(&labels)
            .map(|(row, (label, value))| {
                let shown = match *row {
                    Home::New => Row::text(&new),
                    Home::All => Row::link(&all).value(&count),
                    Home::Recent(at)
                        if a.store
                            .waiting
                            .iter()
                            .any(|w| w.session_key == a.sessions[at].key) =>
                    {
                        Row::tag(label, &waiting, Tone::Warning)
                    }
                    Home::Recent(_) => Row::info(label, value),
                    Home::Section(_) => Row::link(label).value(value),
                };
                shown.icon(home_icon(*row))
            })
            .collect();
        ui.list(&self.home, &list);
    }

    /// Works out what is missing and goes for it. `first` opens the page
    /// that fills it in; after one closes, the list says what is missing.
    fn settle(&mut self, cx: &mut Cx, first: bool) {
        let (server, addr, signed_in) = {
            let a = self.app.borrow();
            (a.server.clone(), a.addr.clone(), a.signed_in())
        };
        let Some(server) = server else {
            self.app.borrow_mut().status = Status::NoServer;
            if first {
                cx.push(Connect::new(self.app.clone()));
            }
            return;
        };
        if addr.is_none() {
            self.resolve(cx, &server);
            return;
        }
        if !signed_in {
            self.app.borrow_mut().status = Status::SignedOut;
            if first {
                cx.push(Login::new(self.app.clone()));
            }
            return;
        }
        if !cx.in_front() {
            return;
        }
        let now = self.app.borrow().now();
        let actions = self.app.borrow_mut().conn.start(now);
        self.act(cx, actions);
        if self.app.borrow().sessions_load == Load::Idle && self.app.borrow().sessions.is_empty() {
            self.load_list(cx);
        }
    }

    /// Finds the server's address: at once for a path or an IP, through
    /// `getent` for a name, since std's lookup blocks.
    fn resolve(&mut self, cx: &mut Cx, server: &Target) {
        let addr = match server {
            Target::Unix(path) => Some(Addr::Unix(path.clone())),
            Target::Tcp { .. } => server
                .literal()
                .map(|ip| self.app.borrow_mut().tcp_addr(ip)),
        };
        if let Some(addr) = addr {
            self.got_addr(cx, addr);
            return;
        }
        if self.lookup.is_some() {
            return;
        }
        if let Target::Tcp { host, .. } = server {
            self.found = None;
            self.app.borrow_mut().status = Status::LookingUp;
            self.lookup = Some(cx.spawn(&["getent", "ahosts", host]));
        }
    }

    fn got_addr(&mut self, cx: &mut Cx, addr: Addr) {
        let server = {
            let mut a = self.app.borrow_mut();
            a.addr = Some(addr);
            a.server.as_ref().map(ToString::to_string)
        };
        if let Some(server) = server {
            let token = self.app.borrow_mut().vault.load(&server);
            self.app.borrow_mut().token = token;
        }
        self.settle(cx, true);
    }

    /// Runs what the connection asked for.
    fn act(&mut self, cx: &mut Cx, actions: Vec<ConnAction>) {
        let rest = self.app.borrow_mut().deliver(cx, actions);
        for action in rest {
            match action {
                ConnAction::Dial => self.dial(cx),
                ConnAction::Hangup => {
                    let link = self.app.borrow_mut().link.take();
                    if let Some(link) = link {
                        link.close(cx);
                    }
                    self.lost(cx, None);
                }
                ConnAction::SignedOut => self.signed_out(cx),
                ConnAction::Send(_) => {}
            }
        }
        self.arm(cx);
        cx.redraw();
    }

    fn dial(&mut self, cx: &mut Cx) {
        let opened = {
            let mut a = self.app.borrow_mut();
            if let Some(old) = a.link.take() {
                old.close(cx);
            }
            a.status = Status::Connecting;
            let (Some(addr), Some(server)) = (a.addr.clone(), a.server.clone()) else {
                a.conn.dialing(false);
                return;
            };
            a.conn.dialing(addr.crosses_network());
            let nonce: [u8; 16] = a.random();
            let seed: [u8; 8] = a.random();
            let path = a.ws_path();
            let token = a.token.clone();
            Link::open(
                cx,
                &addr,
                &server.host_header(),
                &path,
                token.as_deref(),
                &nonce,
                Masks::new(u64::from_le_bytes(seed)),
            )
        };
        match opened {
            Ok(link) => self.app.borrow_mut().link = Some(link),
            Err(_) => self.lost(cx, None),
        }
    }

    fn lost(&mut self, cx: &mut Cx, code: Option<u16>) {
        let actions = {
            let mut a = self.app.borrow_mut();
            a.link = None;
            let now = a.now();
            let actions = a.conn.lost(code, now);
            if a.status != Status::Resting {
                a.status = Status::Offline(a.conn.deadline());
            }
            actions
        };
        self.act(cx, actions);
    }

    /// The server refused the token: forget it and ask again.
    fn signed_out(&mut self, cx: &mut Cx) {
        self.stop_finding(cx);
        let above = {
            let mut a = self.app.borrow_mut();
            a.forget_sign_in(cx);
            a.depth
        };
        self.ring();
        // Login opens over the list, so closing it lands where the dial is.
        for _ in 0..above {
            cx.back();
        }
        if above == 0 && cx.asking() {
            // The list's own question would stay up over Login; this one
            // takes its place, and its answer opens Login.
            self.drop_requests(cx);
            self.target = None;
            let a = self.app.borrow();
            let dialog = Dialog::confirm(&a.tr(k::status::SIGNED_OUT), &a.tr(k::login::AGAIN))
                .yes(&a.tr(k::login::SIGN_IN));
            drop(a);
            cx.ask(SIGNED_OUT, dialog);
            return;
        }
        self.ask_again(cx);
    }

    /// Signed out, with nothing above the list.
    fn ask_again(&mut self, cx: &mut Cx) {
        self.stop_finding(cx);
        self.drop_requests(cx);
        self.rewound = None;
        self.target = None;
        self.arm(cx);
        cx.push(Login::new(self.app.clone()));
    }

    /// Every request but a sign-out's.
    fn drop_requests(&mut self, cx: &mut Cx) {
        self.fetches.cancel_where(cx, |req| *req != Req::Logout);
        // Left at Loading, the list would not be read after the next
        // sign-in.
        let mut a = self.app.borrow_mut();
        if a.sessions_load == Load::Loading {
            a.sessions_load = Load::Idle;
        }
    }

    /// One timer, for the connection's next deadline: a redial, a greeting
    /// late, or a ping over the network. None while idle or open on this
    /// device's socket, so a quiet app there never wakes.
    fn arm(&mut self, cx: &mut Cx) {
        if let Some(t) = self.clock.take() {
            cx.cancel(t);
        }
        let (deadline, now) = {
            let a = self.app.borrow();
            (a.conn.deadline(), a.now())
        };
        if let Some(at) = deadline {
            self.clock = Some(cx.after(at.saturating_sub(now).max(1)));
        }
    }

    fn events(&mut self, cx: &mut Cx, events: Vec<Event>) {
        for event in events {
            match event {
                Event::Text(text) => self.frame(cx, &text),
                Event::Skipped => {
                    // Too big to read: ask for the turn again, once, and read
                    // the rest over REST. A frame in the turn's own log comes
                    // back on every replay, so a second rewind would loop.
                    let open = self
                        .app
                        .borrow()
                        .store
                        .transcript
                        .as_ref()
                        .map(|t| t.key.clone());
                    if open.is_some() && self.rewound != open {
                        self.rewound = open;
                        let actions = self.app.borrow_mut().conn.rewind();
                        self.act(cx, actions);
                    }
                    self.fetch_tail(cx);
                }
                Event::Closed(code) => self.lost(cx, code),
            }
        }
        cx.redraw();
    }

    fn frame(&mut self, cx: &mut Cx, text: &str) {
        // A frame this build does not know is skipped, as the web does.
        let Ok(message) = serde_json::from_str::<ServerMessage>(text) else {
            return;
        };
        let (actions, effects) = {
            let mut a = self.app.borrow_mut();
            if a.status != Status::Online && matches!(message, ServerMessage::Connected(_)) {
                a.status = Status::Online;
            }
            let actions = a.conn.frame(&message);
            let effects = a.store.apply(&message, App::wall_ms());
            (actions, effects)
        };
        self.act(cx, actions);
        for effect in effects {
            self.effect(cx, effect);
        }
    }

    fn effect(&mut self, cx: &mut Cx, effect: Effect) {
        match effect {
            Effect::FetchTail => self.fetch_tail(cx),
            Effect::FetchTasks => self.fetch_tasks(cx),
            Effect::Approval => {
                let (open, name) = {
                    let a = self.app.borrow();
                    (
                        // Behind a page taking text, it waits: Chat says so.
                        a.approval_open || a.typing,
                        a.store.prompt.as_ref().map(|p| p.name.clone()),
                    )
                };
                let Some(name) = name else { return };
                if !cx.in_front() {
                    let a = self.app.borrow();
                    let title = a.tr(k::approval::NOTICE_TITLE);
                    let body = a.tr_with(
                        k::approval::NOTICE_BODY,
                        darkwire_i18n::args!["tool" => name],
                    );
                    drop(a);
                    cx.post("approval", &title, &body);
                } else if !open {
                    cx.push(Approval::new(self.app.clone()));
                }
            }
            Effect::TurnEnded { failed } => {
                self.rewound = None;
                if !cx.in_front() {
                    let a = self.app.borrow();
                    let title = a.tr(if failed {
                        k::notice::FAILED
                    } else {
                        k::notice::ANSWERED
                    });
                    let key = a.store.transcript.as_ref().map(|t| t.key.clone());
                    let name = key
                        .and_then(|key| {
                            a.sessions
                                .iter()
                                .find(|s| s.key == key)
                                .map(|s| s.title.clone())
                        })
                        .unwrap_or_default();
                    drop(a);
                    cx.post("answer", &title, &name);
                }
            }
            Effect::Follow(key) => {
                self.rewound = None;
                self.app.borrow_mut().attach(cx, &key);
                self.fetch_tail(cx);
            }
            Effect::Toast(text) => cx.toast_tone(Tone::Critical, &text),
            Effect::Notify(title, body) => {
                cx.post("notification", &title, &body);
                self.app.borrow_mut().unread = None;
                self.count_unread(cx, true);
            }
        }
    }

    fn start_fetch(
        &mut self,
        cx: &mut Cx,
        req: Req,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> bool {
        let request = self.app.borrow().request(method, path, body);
        let Some((addr, request)) = request else {
            return false;
        };
        self.fetches.cancel(cx, &req);
        if let Err(e) = self.fetches.start(cx, req.clone(), &addr, request) {
            self.done(cx, req, Err(e));
        }
        true
    }

    fn load_list(&mut self, cx: &mut Cx) {
        if !self.app.borrow().signed_in() {
            return;
        }
        let path = format!("/api/sessions?limit={PAGE_ROWS}&excludeOrigin=subagent");
        if self.start_fetch(cx, Req::List, "GET", &path, None) && self.fetches.pending(&Req::List) {
            self.app.borrow_mut().sessions_load = Load::Loading;
        }
    }

    fn load_more(&mut self, cx: &mut Cx) {
        let Some(cursor) = self.app.borrow().sessions_more.clone() else {
            return;
        };
        if self.fetches.pending(&Req::More) {
            return;
        }
        let path = format!(
            "/api/sessions?limit={PAGE_ROWS}&excludeOrigin=subagent&cursor={}",
            encode(&cursor)
        );
        self.start_fetch(cx, Req::More, "GET", &path, None);
    }

    /// Reads the open conversation's newest rows.
    fn fetch_tail(&mut self, cx: &mut Cx) {
        if !self.app.borrow().signed_in() {
            return;
        }
        let Some(key) = self
            .app
            .borrow()
            .store
            .transcript
            .as_ref()
            .map(|t| t.key.clone())
        else {
            return;
        };
        let path = tail_path(&key, self.app.borrow().reasoning);
        self.start_fetch(cx, Req::Tail(key.clone()), "GET", &path, None);
        self.fetch_tasks(cx);
        // Measuring rebuilds the system prompt. A turn's own figures come in
        // its frames, so measure only a chat that has none yet.
        let measured = {
            let a = self.app.borrow();
            a.store.context.is_some() || a.store.busy
        };
        if !measured {
            let path = format!("/api/sessions/{}/context?summary=true", encode(&key));
            self.start_fetch(cx, Req::Context(key), "GET", &path, None);
        }
    }

    /// Reads the open conversation's plan.
    fn fetch_tasks(&mut self, cx: &mut Cx) {
        let key = {
            let a = self.app.borrow();
            if !a.signed_in() {
                return;
            }
            let Some(t) = &a.store.transcript else { return };
            t.key.clone()
        };
        let path = format!("/api/sessions/{}/tasks", encode(&key));
        self.start_fetch(cx, Req::Tasks(key), "GET", &path, None);
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        let req = match req {
            Req::Save(copy) => return self.saved(cx, &copy, result),
            other => other,
        };
        // Signed out here already; whatever the server said changes nothing.
        if req == Req::Logout {
            return;
        }
        // A conversation not started yet has neither.
        if matches!(req, Req::Tasks(_) | Req::Context(_))
            && matches!(&result, Ok(r) if r.head.status == 404)
        {
            return;
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(r) => r,
            Err(Failure::SignedOut) => {
                self.signed_out(cx);
                return;
            }
            Err(Failure::Why(why)) => {
                self.failed(cx, &req, why);
                return;
            }
        };
        let mut a = self.app.borrow_mut();
        match req {
            Req::List | Req::More => {
                drop(a);
                return self.listed(cx, &req, &response.body);
            }
            Req::Tail(key) => {
                match serde_json::from_slice::<SessionMessagesResponse>(&response.body) {
                    Ok(page) => {
                        if let Some(t) = a.store.transcript.as_mut().filter(|t| t.key == key) {
                            t.read_tail(&page);
                        }
                        a.tail_load = Load::Idle;
                    }
                    Err(_) => a.tail_load = Load::Failed(a.tr(k::error::UNREADABLE)),
                }
            }
            Req::Tasks(key) => {
                if let Ok(list) = serde_json::from_slice::<TasksResponse>(&response.body)
                    && a.store.transcript.as_ref().is_some_and(|t| t.key == key)
                {
                    a.store.tasks = list.tasks;
                }
            }
            Req::Context(key) => {
                // A turn's own figures are newer than a measure made beside it.
                if let Ok(c) = serde_json::from_slice::<ContextResponse>(&response.body)
                    && a.store.transcript.as_ref().is_some_and(|t| t.key == key)
                    && !a.store.busy
                {
                    a.store.context = Some((c.estimated_tokens, c.context_window_tokens));
                }
            }
            Req::Find(query, cursor) => {
                drop(a);
                self.found(cx, &query, cursor.is_some(), &response.body);
                return;
            }
            Req::Unread => {
                a.unread = serde_json::from_slice::<NotificationListResponse>(&response.body)
                    .ok()
                    .map(|list| list.unread_count);
                self.bell = notifications::bell(&a);
            }
            Req::Status => {
                drop(a);
                return self.status_read(cx, &response.body);
            }
            Req::Workspaces => {
                if let Ok(list) = serde_json::from_slice::<WorkspaceListResponse>(&response.body)
                    && !list.workspaces.iter().any(|w| w.id == a.workspace)
                {
                    DEFAULT_WORKSPACE_ID.clone_into(&mut a.workspace);
                    cx.settings().set_str(keys::WORKSPACE, DEFAULT_WORKSPACE_ID);
                }
            }
            Req::Delete(_) | Req::Rename(..) => {
                drop(a);
                self.changed(req);
                a = self.app.borrow_mut();
            }
            // Each answered before the match.
            Req::Logout | Req::Save(_) => {}
        }
        drop(a);
        self.fit();
        cx.redraw();
    }

    /// The list's first page, or the next.
    fn listed(&mut self, cx: &mut Cx, req: &Req, body: &[u8]) {
        let mut a = self.app.borrow_mut();
        match serde_json::from_slice::<SessionListResponse>(body) {
            Ok(page) => {
                if *req == Req::List {
                    a.sessions = page.sessions;
                } else {
                    a.sessions.extend(page.sessions);
                }
                a.sessions_more = page.next_cursor;
                a.sessions_load = Load::Idle;
                // A choice can go in another client; the server would
                // then make its folder again, unlisted.
                if *req == Req::List && a.workspace != DEFAULT_WORKSPACE_ID {
                    drop(a);
                    self.start_fetch(cx, Req::Workspaces, "GET", "/api/workspaces", None);
                    a = self.app.borrow_mut();
                }
                drop(a);
                self.count_unread(cx, false);
                // Copies edited in other apps go back once the list is
                // read: on coming to the front, and after a sign-in.
                self.save_copies(cx);
                tell_kept(&self.app, cx);
                if !self.app.borrow().setup_read {
                    self.start_fetch(cx, Req::Status, "GET", "/api/status", None);
                }
                a = self.app.borrow_mut();
            }
            Err(_) => a.sessions_load = Load::Failed(a.tr(k::error::UNREADABLE)),
        }
        drop(a);
        self.fit();
        cx.redraw();
    }

    /// Opens Setup when the server has no provider or model yet.
    fn status_read(&mut self, cx: &mut Cx, body: &[u8]) {
        let mut a = self.app.borrow_mut();
        a.setup_read = true;
        // Two fields of many: the rest change with the server's features.
        let Some(status) = serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .filter(|s| s["configured"] == false)
        else {
            return;
        };
        // Only over the bare list. Otherwise the next load asks again.
        if a.depth > 0 || cx.asking() || !a.signed_in() {
            a.setup_read = false;
            return;
        }
        drop(a);
        let provider = status["provider"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(str::to_owned);
        cx.push(Setup::new(self.app.clone(), provider));
    }

    /// Keeps the selection on a row after the rows changed under it.
    fn fit(&mut self) {
        let len = self.shown(&self.app.borrow()).len();
        self.list.set_len(len);
    }

    /// A delete or a rename, made in both lists.
    fn changed(&mut self, req: Req) {
        let mut a = self.app.borrow_mut();
        match req {
            Req::Delete(key) => {
                a.sessions.retain(|s| s.key != key);
                if let Some(Ok(rows)) = self.search.as_mut().and_then(|s| s.rows.as_mut()) {
                    rows.retain(|s| s.key != key);
                }
            }
            Req::Rename(key, title) => {
                let found = self.search.as_mut().and_then(|s| s.rows.as_mut());
                let lists = a
                    .sessions
                    .iter_mut()
                    .chain(found.into_iter().flatten().flatten());
                for s in lists.filter(|s| s.key == key) {
                    s.title.clone_from(&title);
                }
            }
            _ => {}
        }
    }

    /// A search's page, if it is still the search on screen.
    fn found(&mut self, cx: &mut Cx, query: &str, more: bool, body: &[u8]) {
        let unreadable = self.app.borrow().tr(k::error::UNREADABLE);
        let Some(search) = self.search.as_mut().filter(|s| s.query == query) else {
            return;
        };
        match (
            serde_json::from_slice::<SessionListResponse>(body),
            &mut search.rows,
        ) {
            (Ok(page), Some(Ok(rows))) if more => {
                rows.extend(page.sessions);
                search.more = page.next_cursor;
            }
            (Ok(page), rows) => {
                *rows = Some(Ok(page.sessions));
                search.more = page.next_cursor;
            }
            (Err(_), Some(Ok(_))) if more => cx.toast_tone(Tone::Critical, &unreadable),
            (Err(_), rows) => *rows = Some(Err(unreadable)),
        }
        self.fit();
        cx.redraw();
    }

    fn failed(&mut self, cx: &mut Cx, req: &Req, why: String) {
        let mut a = self.app.borrow_mut();
        match req {
            Req::List | Req::More => a.sessions_load = Load::Failed(why),
            Req::Tail(_) => a.tail_load = Load::Failed(why),
            // Neither is worth a word: the strip and the chip stay as they were.
            Req::Tasks(_)
            | Req::Context(_)
            | Req::Workspaces
            | Req::Unread
            | Req::Status
            | Req::Save(_) => {}
            Req::Find(query, cursor) => {
                drop(a);
                match self.search.as_mut().filter(|s| s.query == *query) {
                    // A later page: the rows read so far stay.
                    Some(_) if cursor.is_some() => cx.toast_tone(Tone::Critical, &why),
                    Some(search) => search.rows = Some(Err(why)),
                    None => {}
                }
            }
            Req::Delete(_) | Req::Rename(..) | Req::Logout => {
                drop(a);
                cx.toast_tone(Tone::Critical, &why);
            }
        }
        cx.redraw();
    }

    fn selected(&self) -> Option<SessionSummary> {
        let a = self.app.borrow();
        if self.on_home(&a) {
            return match Self::home_rows(&a).get(self.home.selected()) {
                Some(Home::Recent(at)) => a.sessions.get(*at).cloned(),
                _ => None,
            };
        }
        self.shown(&a).get(self.list.selected()).cloned()
    }

    /// Opens a listed chat, unless it is being deleted: a message would
    /// make it again.
    fn open_listed(&mut self, cx: &mut Cx, s: SessionSummary) {
        if self.fetches.pending(&Req::Delete(s.key.clone())) {
            return;
        }
        let title = if s.title.is_empty() {
            self.app.borrow().tr(k::sessions::UNTITLED)
        } else {
            s.title
        };
        self.open(cx, &s.key, &title);
    }

    /// The selected chat, unless a rename or delete of it is out: another
    /// would race it, and only one answer is read.
    fn changeable(&self) -> Option<SessionSummary> {
        self.selected().filter(|s| {
            !self
                .fetches
                .any_where(|r| matches!(r, Req::Delete(k) | Req::Rename(k, _) if *k == s.key))
        })
    }

    fn open(&mut self, cx: &mut Cx, key: &str, title: &str) {
        self.rewound = None;
        // A chat found by search joins the list, so its title reads elsewhere.
        if let Some(found) = self
            .search
            .as_ref()
            .and_then(|s| s.rows().iter().find(|s| s.key == key))
        {
            let mut a = self.app.borrow_mut();
            if !a.sessions.iter().any(|s| s.key == key) {
                a.sessions.insert(0, found.clone());
            }
        }
        self.app.borrow_mut().attach(cx, key);
        self.fetch_tail(cx);
        cx.push(Chat::new(self.app.clone(), title));
    }

    fn new_chat(&mut self, cx: &mut Cx) {
        if !self.app.borrow().signed_in() {
            return;
        }
        self.rewound = None;
        self.app.borrow_mut().new_session(cx);
        let title = self.app.borrow().tr(k::sessions::UNTITLED);
        cx.push(Chat::new(self.app.clone(), &title));
    }

    /// Going behind: a running turn keeps a lean socket for its approvals
    /// and its end; with nothing running the socket closes, so the server
    /// can go idle.
    fn behind(&mut self, cx: &mut Cx) {
        let running = {
            let a = self.app.borrow();
            a.store.busy || a.store.prompt.is_some() || !a.store.waiting.is_empty()
        };
        if running {
            let mut a = self.app.borrow_mut();
            a.background = true;
            a.send(
                cx,
                serde_json::json!({"type": "socket.configure", "background": true}).to_string(),
            );
            return;
        }
        let link = {
            let mut a = self.app.borrow_mut();
            a.conn.stop();
            a.status = Status::Resting;
            a.link.take()
        };
        if let Some(link) = link {
            link.close(cx);
        }
        self.arm(cx);
    }

    /// Back in front: whole frames again, and the turn from its start, since
    /// the cursor skipped what the lean socket left out.
    fn ahead(&mut self, cx: &mut Cx) {
        // Behind, the socket may have been closed, and frames with it.
        self.app.borrow_mut().unread = None;
        let was_background = std::mem::take(&mut self.app.borrow_mut().background);
        if was_background {
            let actions = {
                let mut a = self.app.borrow_mut();
                a.send(
                    cx,
                    serde_json::json!({"type": "socket.configure", "background": false})
                        .to_string(),
                );
                a.conn.rewind()
            };
            self.act(cx, actions);
            self.fetch_tail(cx);
        } else if self.app.borrow().status == Status::Resting {
            self.app.borrow_mut().status = Status::Connecting;
            self.fetch_tail(cx);
        }
        self.settle(cx, false);
        self.load_list(cx);
    }
}

impl Page for Sessions {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "sparkles"
    }

    fn can_back(&self) -> bool {
        self.search.is_some() || self.view == View::Chats
    }

    fn back(&mut self, cx: &mut Cx) -> bool {
        if self.search.is_some() {
            self.stop_finding(cx);
            return false;
        }
        if self.view == View::Chats {
            self.show(View::Home, cx);
            return false;
        }
        true
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
            .or_else(|| (!self.bell.is_empty()).then_some((self.bell.as_str(), Tone::Info)))
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let signed_in = a.signed_in();
        let picked = self.selected().is_some();
        c.add(
            Command::action(NEW, a.tr(k::sessions::NEW))
                .keys("n")
                .chip(6, "plus", a.words.new)
                .enabled(signed_in),
        );
        c.add(
            Command::action(RENAME, a.tr(k::sessions::RENAME))
                .keys("r")
                .opens()
                .enabled(picked),
        );
        c.add(
            Command::action(DELETE, a.tr(k::sessions::DELETE))
                .keys("d")
                .opens()
                .enabled(picked),
        );
        c.add(
            Command::action(FIND, a.tr(k::sessions::FIND))
                .keys("/")
                .opens()
                .enabled(signed_in),
        );
        c.add(
            Command::action(REFRESH, a.tr(k::sessions::REFRESH))
                .keys("g")
                .enabled(signed_in),
        );
        c.add(
            Command::action(MORE, a.tr(k::sessions::MORE))
                .keys("m")
                .enabled(match &self.search {
                    Some(s) => s.more.is_some(),
                    None => a.sessions_more.is_some(),
                }),
        );
        c.add(
            Command::action(WORKSPACES, a.tr(k::workspaces::TITLE))
                .keys("w")
                .opens()
                .enabled(signed_in),
        );
        c.add(
            Command::action(NOTIFICATIONS, a.tr(k::sessions::NOTIFICATIONS))
                .keys("b")
                .opens()
                .enabled(signed_in),
        );
        c.add(
            Command::action(AUTOMATION, a.tr(k::sessions::AUTOMATION))
                .keys("a")
                .opens()
                .enabled(signed_in),
        );
        c.add(
            Command::action(FILES, a.tr(k::sessions::FILES))
                .keys("o")
                .opens()
                .enabled(signed_in),
        );
        c.add(
            Command::action(ACCOUNT, a.tr(k::sessions::ACCOUNT))
                .keys("u")
                .opens()
                .enabled(signed_in),
        );
        c.add(
            Command::action(SETTINGS, a.tr(k::settings::TITLE))
                .keys("p")
                .opens()
                .enabled(signed_in),
        );
        c.add(
            Command::action(SERVER, a.tr(k::sessions::SERVER))
                .keys("s")
                .opens(),
        );
        c.add(Command::action(SIGN_OUT, a.tr(k::sessions::SIGN_OUT)).enabled(signed_in));
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            NEW => self.new_chat(cx),
            RENAME => {
                self.target = self.changeable();
                if let Some(s) = &self.target {
                    let a = self.app.borrow();
                    let dialog = Dialog::text(&a.tr(k::sessions::RENAME_TITLE), "")
                        .value(&s.title)
                        .yes(&a.tr(k::sessions::SAVE));
                    drop(a);
                    cx.ask(RENAME, dialog);
                }
            }
            DELETE => {
                self.target = self.changeable();
                if self.target.is_some() {
                    let a = self.app.borrow();
                    let dialog = Dialog::confirm(
                        &a.tr(k::sessions::DELETE_TITLE),
                        &a.tr(k::sessions::DELETE_LINE),
                    )
                    .yes(&a.tr(k::sessions::DELETE_YES))
                    .hold();
                    drop(a);
                    cx.ask(DELETE, dialog);
                }
            }
            FIND => {
                let a = self.app.borrow();
                let dialog = Dialog::text(&a.tr(k::sessions::FIND_TITLE), "")
                    .value(self.search.as_ref().map_or("", |s| s.query.as_str()))
                    .yes(&a.tr(k::sessions::FIND_YES));
                drop(a);
                cx.ask(FIND, dialog);
            }
            REFRESH => match self.search.as_ref().map(|s| s.query.clone()) {
                Some(query) => self.find(cx, query),
                None => self.load_list(cx),
            },
            MORE if self.search.is_some() => self.find_more(cx),
            MORE => self.load_more(cx),
            SERVER => {
                // Its chats are the old server's.
                self.stop_finding(cx);
                cx.push(Connect::new(self.app.clone()));
            }
            WORKSPACES => cx.push(Workspaces::manage(self.app.clone())),
            NOTIFICATIONS => cx.push(Notifications::new(self.app.clone())),
            AUTOMATION => cx.push(Automation::new(self.app.clone())),
            ACCOUNT => cx.push(Account::new(self.app.clone())),
            SETTINGS => cx.push(Settings::new(self.app.clone())),
            FILES => cx.push(Files::new(self.app.clone())),
            SIGN_OUT => {
                self.start_fetch(cx, Req::Logout, "POST", "/api/auth/logout", None);
                self.signed_out(cx);
            }
            _ => {}
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        if id == KEPT_NOTICE {
            return kept_told(&self.app, cx);
        }
        if id == SIGNED_OUT {
            self.ask_again(cx);
            return;
        }
        if id == FIND {
            if let Answer::Yes(query) = answer {
                match query.trim() {
                    "" => self.stop_finding(cx),
                    query => self.find(cx, query.to_owned()),
                }
            }
            return;
        }
        // The list may have been read again while the dialog was up.
        let Some(s) = self.target.take() else { return };
        match (id, answer) {
            (RENAME, Answer::Yes(title)) if !title.trim().is_empty() => {
                let title = title.trim().to_owned();
                let body = serde_json::json!({ "title": title }).to_string();
                let path = format!("/api/sessions/{}", encode(&s.key));
                self.start_fetch(
                    cx,
                    Req::Rename(s.key, title),
                    "PATCH",
                    &path,
                    Some(body.as_bytes()),
                );
            }
            (DELETE, Answer::Yes(_)) => {
                let path = format!("/api/sessions/{}", encode(&s.key));
                self.start_fetch(cx, Req::Delete(s.key), "DELETE", &path, None);
            }
            _ => {}
        }
    }

    fn start(&mut self, cx: &mut Cx) {
        if let Some(server) = cx.settings().get_str(keys::SERVER).and_then(Target::parse) {
            self.app.borrow_mut().server = Some(server);
        }
        self.app.borrow_mut().reasoning = cx.settings().get_bool(keys::REASONING).unwrap_or(false);
        if let Some(workspace) = cx
            .settings()
            .get_str(keys::WORKSPACE)
            .filter(|w| !w.is_empty())
        {
            workspace.clone_into(&mut self.app.borrow_mut().workspace);
        }
        self.asked_of = self.app.borrow().server.as_ref().map(ToString::to_string);
        self.settle(cx, true);
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        // Another server was chosen: no late answer from the old one may
        // fill the list or sign the new one out.
        let server = self.app.borrow().server.as_ref().map(ToString::to_string);
        if server != self.asked_of {
            self.asked_of = server;
            self.drop_requests(cx);
            self.lookup = None;
            self.found = None;
        }
        if std::mem::take(&mut self.app.borrow_mut().reauth) {
            self.ring();
            self.ask_again(cx);
            return;
        }
        self.ring();
        if std::mem::take(&mut self.app.borrow_mut().signing_out) {
            return self.command(SIGN_OUT, Step::Run, cx);
        }
        // A chat a notification or a run named, as its row was just read.
        let opening = self.app.borrow_mut().opening.take();
        if let Some(chat) = opening {
            {
                let mut a = self.app.borrow_mut();
                match a.sessions.iter_mut().find(|s| s.key == chat.key) {
                    Some(s) => *s = chat.clone(),
                    None => a.sessions.insert(0, chat.clone()),
                }
            }
            let title = if chat.title.is_empty() {
                self.app.borrow().tr(k::sessions::UNTITLED)
            } else {
                chat.title
            };
            self.open(cx, &chat.key, &title);
            return;
        }
        self.settle(cx, false);
        if self.app.borrow().signed_in() && self.app.borrow().sessions_load != Load::Loading {
            self.load_list(cx);
        }
        // A chat opened from the results may have been renamed or deleted.
        if let Some(query) = self.search.as_ref().map(|s| s.query.clone())
            && self.app.borrow().signed_in()
        {
            self.find_page(cx, query, None);
        }
    }

    fn stop(&mut self, cx: &mut Cx) {
        let link = self.app.borrow_mut().link.take();
        if let Some(link) = link {
            link.close(cx);
        }
    }

    fn front(&mut self, front: bool, cx: &mut Cx) {
        if front {
            self.ahead(cx);
        } else {
            self.behind(cx);
        }
    }

    fn low_memory(&mut self, _: u8, _: &mut Cx) {
        let mut a = self.app.borrow_mut();
        a.sessions.truncate(PAGE_ROWS as usize);
        a.sessions.shrink_to_fit();
    }

    fn job(&mut self, job: Job, event: JobEvent, cx: &mut Cx) {
        if self.lookup != Some(job) {
            return;
        }
        match event {
            JobEvent::Line(line) => {
                if self.found.is_none() {
                    let Some(Target::Tcp { port, .. }) = self.app.borrow().server else {
                        return;
                    };
                    self.found = line
                        .split_whitespace()
                        .next()
                        .and_then(|ip| ip.parse().ok())
                        .map(|ip| SocketAddr::new(ip, port));
                }
            }
            JobEvent::Done(_) => {
                self.lookup = None;
                if let Some(ip) = self.found.take() {
                    let addr = self.app.borrow_mut().tcp_addr(ip);
                    self.got_addr(cx, addr);
                } else {
                    self.app.borrow_mut().status = Status::LookupFailed;
                    cx.redraw();
                }
            }
            _ => {}
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if self.clock == Some(timer) {
            self.clock = None;
            let actions = {
                let mut a = self.app.borrow_mut();
                let now = a.now();
                a.conn.tick(now)
            };
            self.act(cx, actions);
            return;
        }
        let events = {
            let mut a = self.app.borrow_mut();
            match a.link.as_mut() {
                Some(link) if link.owns_timer(timer) => Some(link.timer(cx)),
                _ => None,
            }
        };
        if let Some(events) = events {
            self.events(cx, events);
        } else if let Some((req, result)) = self.fetches.timer(timer, cx) {
            self.done(cx, req, result);
        }
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        let events = {
            let mut a = self.app.borrow_mut();
            match a.link.as_mut() {
                Some(link) if link.owns_watch(watch) => Some(link.ready(cx)),
                _ => None,
            }
        };
        if let Some(events) = events {
            self.events(cx, events);
        } else if let Some((req, result)) = self.fetches.ready(watch, cx) {
            self.done(cx, req, result);
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        if self.on_home(&self.app.borrow()) {
            return self.home_key(key, cx);
        }
        let len = self.shown(&self.app.borrow()).len();
        self.list.set_len(len);
        if len == 0 && self.search.is_some() {
            return;
        }
        if len == 0 {
            if key == Key::Enter {
                let (server, addr, signed_in) = {
                    let a = self.app.borrow();
                    (a.server.clone(), a.addr.is_some(), a.signed_in())
                };
                match server {
                    None => cx.push(Connect::new(self.app.clone())),
                    // The name did not resolve: look again.
                    Some(server) if !addr => self.resolve(cx, &server),
                    Some(_) if !signed_in => cx.push(Login::new(self.app.clone())),
                    Some(_) => self.new_chat(cx),
                }
            }
            return;
        }
        if let Some(Action::Open(i)) = self.list.key(key) {
            let session = self.shown(&self.app.borrow()).get(i).cloned();
            if let Some(s) = session {
                self.open_listed(cx, s);
            }
        }
        if self.list.selected() + 1 == len {
            match &self.search {
                Some(_) => self.find_more(cx),
                None if self.app.borrow().sessions_more.is_some() => self.load_more(cx),
                None => {}
            }
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        if self.on_home(&a) {
            return self.draw_home(ui, &a);
        }
        if let Some(search) = &self.search {
            let (icon, text) = match &search.rows {
                None => ("search", a.tr(k::sessions::LOADING)),
                Some(Err(why)) => (
                    "triangle-alert",
                    a.tr_with(
                        k::sessions::FAILED,
                        darkwire_i18n::args!["reason" => why.as_str()],
                    ),
                ),
                Some(Ok(rows)) if rows.is_empty() => (
                    "search",
                    a.tr_with(
                        k::sessions::NO_MATCH,
                        darkwire_i18n::args!["query" => search.query.as_str()],
                    ),
                ),
                Some(Ok(_)) => ("", String::new()),
            };
            if !text.is_empty() {
                ui.notice(icon, None, &text, "", &[]);
                return;
            }
        } else if a.sessions.is_empty() {
            let (icon, text, note) = match (&a.status, &a.sessions_load) {
                (Status::NoServer, _) => (
                    "server",
                    a.tr(k::status::NO_SERVER),
                    a.tr(k::connect::ADDRESS_NOTE),
                ),
                (Status::SignedOut, _) => ("lock", a.tr(k::status::SIGNED_OUT), String::new()),
                (Status::LookupFailed, _) => {
                    let host = a
                        .server
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default();
                    (
                        "wifi-off",
                        a.tr_with(
                            k::status::LOOKUP_FAILED,
                            darkwire_i18n::args!["host" => host],
                        ),
                        String::new(),
                    )
                }
                (_, Load::Loading) => ("refresh-cw", a.tr(k::sessions::LOADING), String::new()),
                (_, Load::Failed(why)) => (
                    "triangle-alert",
                    a.tr_with(
                        k::sessions::FAILED,
                        darkwire_i18n::args!["reason" => why.as_str()],
                    ),
                    String::new(),
                ),
                _ => (
                    "sparkles",
                    a.tr(k::sessions::EMPTY),
                    a.tr(k::sessions::EMPTY_NOTE),
                ),
            };
            ui.notice(icon, None, &text, &note, &[]);
            return;
        }
        let now = a.server_ms();
        let untitled = a.tr(k::sessions::UNTITLED);
        let waiting = a.tr(k::sessions::WAITING);
        let shown = self.shown(&a);
        let ages: Vec<String> = shown.iter().map(|s| a.ago(now, s.updated_at_ms)).collect();
        let rows: Vec<Row> = shown
            .iter()
            .zip(&ages)
            .map(|(s, when)| {
                let title = if s.title.is_empty() {
                    untitled.as_str()
                } else {
                    s.title.as_str()
                };
                if a.store.waiting.iter().any(|w| w.session_key == s.key) {
                    Row::tag(title, &waiting, Tone::Warning)
                } else {
                    Row::info(title, when)
                }
            })
            .collect();
        ui.list(&self.list, &rows);
    }
}

/// The app with its first page, as `main` runs it.
pub fn root(vault: Box<dyn app::Vault>) -> Sessions {
    let mut app = App::new(vault);
    app.copies = app::CopyDir::Data;
    Sessions::new(app.shared())
}
