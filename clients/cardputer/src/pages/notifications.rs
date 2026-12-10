//! Notifications: what automation runs and expired approvals reported.
//! Enter reads one and marks it read; a chat it names opens from here.
//!
//! The rows are the server's, a page at a time. A `notification` frame
//! only says the count may have moved: the list reads again on Refresh.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::{Notification, NotificationListResponse};
use darkwire_protocol::ws::NotificationLevel;
use gh0st_app::prelude::*;

use crate::app::{App, Failure, KEPT, PAGE_ROWS, Shared, cut, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::detail::Detail;
use crate::pages::{ask_open, failed, opened, status_word, unwinding};

const READ: u32 = 1;
const READ_ALL: u32 = 2;
const OPEN_CHAT: u32 = 3;
const DELETE: u32 = 4;
const CLEAR: u32 = 5;
const REFRESH: u32 = 6;

/// A read this page started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    List,
    /// The page after this cursor.
    More(String),
    Read(String),
    ReadAll,
    Delete(String),
    Clear,
    Open,
}

/// The page.
pub struct Notifications {
    app: Shared,
    title: String,
    rows: Option<Result<Vec<Notification>, String>>,
    more: Option<String>,
    /// Every notification the server holds, read or not: what Clear all
    /// deletes.
    total: u64,
    list: List,
    fetches: Fetches<Req>,
}

impl Notifications {
    /// The newest page.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::notifications::TITLE);
        Self {
            app,
            title,
            rows: None,
            more: None,
            total: 0,
            list: List::new(),
            fetches: Fetches::default(),
        }
    }

    fn notifications(&self) -> &[Notification] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }

    fn selected(&self) -> Option<Notification> {
        self.notifications().get(self.list.selected()).cloned()
    }

    fn unread(&self) -> u64 {
        self.app.borrow().unread.unwrap_or(0)
    }

    fn send(&mut self, cx: &mut Cx, req: Req, method: &str, path: &str) {
        let request = self.app.borrow().request(method, path, None);
        let Some((addr, request)) = request else {
            return;
        };
        if let Err(e) = self.fetches.start(cx, req.clone(), &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    fn load(&mut self, cx: &mut Cx) {
        self.fetches.cancel_where(cx, |r| matches!(r, Req::More(_)));
        let path = format!("/api/notifications?limit={PAGE_ROWS}");
        self.send(cx, Req::List, "GET", &path);
    }

    fn load_more(&mut self, cx: &mut Cx) {
        let Some(cursor) = self.more.clone() else {
            return;
        };
        let req = Req::More(cursor.clone());
        if self.fetches.pending(&Req::List) || self.fetches.pending(&req) {
            return;
        }
        let path = format!(
            "/api/notifications?limit={PAGE_ROWS}&cursor={}",
            encode(&cursor)
        );
        self.send(cx, req, "GET", &path);
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        if req == Req::Open {
            return opened(&self.app, cx, result);
        }
        // Read or deleted elsewhere: the list says how things stand.
        if matches!(req, Req::Read(_) | Req::Delete(_))
            && matches!(&result, Ok(r) if r.head.status == 404)
        {
            return self.load(cx);
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(Failure::Why(why)) if req == Req::List => {
                self.rows = Some(Err(why));
                self.list.set_len(0);
                return cx.redraw();
            }
            Err(failure) => return failed(&self.app, cx, failure),
        };
        match req {
            Req::List | Req::More(_) => self.page(&req, &response.body),
            Req::Read(id) => {
                let read = serde_json::from_slice::<Notification>(&response.body).ok();
                if let Some(row) = self.row(&id)
                    && row.read_at_ms.is_none()
                {
                    row.read_at_ms = read.and_then(|n| n.read_at_ms).or(Some(1));
                    let mut a = self.app.borrow_mut();
                    a.unread = a.unread.map(|n| n.saturating_sub(1));
                }
            }
            Req::ReadAll => {
                if let Some(Ok(rows)) = &mut self.rows {
                    for row in rows.iter_mut().filter(|r| r.read_at_ms.is_none()) {
                        row.read_at_ms = Some(1);
                    }
                }
                self.app.borrow_mut().unread = Some(0);
            }
            Req::Delete(id) => {
                if let Some(Ok(rows)) = &mut self.rows
                    && let Some(i) = rows.iter().position(|r| r.id == id)
                {
                    let gone = rows.remove(i);
                    self.total = self.total.saturating_sub(1);
                    if gone.read_at_ms.is_none() {
                        let mut a = self.app.borrow_mut();
                        a.unread = a.unread.map(|n| n.saturating_sub(1));
                    }
                }
                self.list.set_len(self.notifications().len());
                // The last loaded row went, and the server has more.
                if self.notifications().is_empty() {
                    self.load_more(cx);
                }
                let note = self.app.borrow().tr(k::notifications::DELETED);
                cx.toast(&note);
            }
            Req::Clear => {
                self.rows = Some(Ok(Vec::new()));
                self.more = None;
                self.total = 0;
                self.list.set_len(0);
                self.app.borrow_mut().unread = Some(0);
                let note = self.app.borrow().tr(k::notifications::CLEARED);
                cx.toast(&note);
            }
            Req::Open => {}
        }
        cx.redraw();
    }

    /// A page of rows: the first replaces the list, a later one extends it.
    fn page(&mut self, req: &Req, body: &[u8]) {
        let Ok(page) = serde_json::from_slice::<NotificationListResponse>(body) else {
            if *req == Req::List {
                self.rows = Some(Err(self.app.borrow().tr(k::error::UNREADABLE)));
            }
            return;
        };
        // A page asked for before the list was read again is stale.
        if let Req::More(cursor) = req
            && self.more.as_ref() != Some(cursor)
        {
            return;
        }
        let mut rows = page.notifications;
        for row in &mut rows {
            cut(&mut row.body, KEPT);
        }
        match (&mut self.rows, req) {
            (Some(Ok(held)), Req::More(_)) => held.extend(rows),
            _ => self.rows = Some(Ok(rows)),
        }
        self.more = page.next_cursor;
        self.total = page.total;
        self.app.borrow_mut().unread = Some(page.unread_count);
        self.list.set_len(self.notifications().len());
    }

    fn row(&mut self, id: &str) -> Option<&mut Notification> {
        match &mut self.rows {
            Some(Ok(rows)) => rows.iter_mut().find(|r| r.id == id),
            _ => None,
        }
    }

    /// Enter: the whole notification, marked read.
    fn read(&mut self, cx: &mut Cx) {
        let Some(n) = self.selected() else { return };
        if n.read_at_ms.is_none() {
            let path = format!("/api/notifications/{}/read", encode(&n.id));
            self.send(cx, Req::Read(n.id.clone()), "POST", &path);
        }
        let meta = {
            let a = self.app.borrow();
            a.ago(a.server_ms(), n.created_at_ms)
        };
        cx.push(Detail::new(
            self.app.clone(),
            &n.title,
            meta,
            n.body,
            n.session_key,
        ));
    }

    fn ask_clear(&self, cx: &mut Cx) {
        let a = self.app.borrow();
        let count = i64::try_from(self.total).unwrap_or(i64::MAX);
        let line = a.tr_with(
            k::notifications::CLEAR_LINE,
            darkwire_i18n::args!["count" => count],
        );
        let dialog = Dialog::confirm(&a.tr(k::notifications::CLEAR_TITLE), &line)
            .yes(&a.tr(k::notifications::CLEAR))
            .hold();
        drop(a);
        cx.ask(CLEAR, dialog);
    }
}

/// A level's icon, as the web's bell draws it.
fn level_icon(level: NotificationLevel) -> &'static str {
    match level {
        NotificationLevel::Info => "info",
        NotificationLevel::Success => "circle-check",
        NotificationLevel::Warning => "triangle-alert",
        NotificationLevel::Error => "circle-x",
    }
}

impl Page for Notifications {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "bell"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.load(cx);
    }

    fn stop(&mut self, _: &mut Cx) {
        let cut_off = self.fetches.any();
        let mut a = self.app.borrow_mut();
        a.depth -= 1;
        // A change's answer is dropped, so the list counts again.
        if cut_off {
            a.unread = None;
        }
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let picked = self.selected();
        c.add(
            Command::action(READ, a.tr(k::notifications::READ))
                .keys("enter")
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(OPEN_CHAT, a.tr(k::notifications::OPEN_CHAT))
                .keys("o")
                .enabled(picked.as_ref().is_some_and(|n| n.session_key.is_some())),
        );
        c.add(
            Command::action(READ_ALL, a.tr(k::notifications::READ_ALL))
                .keys("a")
                .enabled(self.unread() > 0),
        );
        c.add(Command::action(REFRESH, a.tr(k::sessions::REFRESH)).keys("g"));
        c.add(
            Command::action(DELETE, a.tr(k::notifications::DELETE))
                .keys("d")
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(CLEAR, a.tr(k::notifications::CLEAR_ALL))
                .keys("e")
                .opens()
                .enabled(picked.is_some()),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            READ => self.read(cx),
            OPEN_CHAT => {
                if let Some(key) = self.selected().and_then(|n| n.session_key) {
                    ask_open(&self.app, &mut self.fetches, cx, Req::Open, &key);
                }
            }
            READ_ALL => self.send(cx, Req::ReadAll, "POST", "/api/notifications/read"),
            REFRESH => self.load(cx),
            DELETE => {
                if let Some(n) = self.selected() {
                    let path = format!("/api/notifications/{}", encode(&n.id));
                    self.send(cx, Req::Delete(n.id), "DELETE", &path);
                }
            }
            CLEAR => self.ask_clear(cx),
            _ => {}
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        if id == CLEAR && matches!(answer, Answer::Yes(_)) {
            self.send(cx, Req::Clear, "DELETE", "/api/notifications");
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        let len = self.notifications().len();
        self.list.set_len(len);
        self.list.key(key);
        if len > 0 && self.list.selected() + 1 == len {
            self.load_more(cx);
        }
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some((req, result)) = self.fetches.ready(watch, cx) {
            self.done(cx, req, result);
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if let Some((req, result)) = self.fetches.timer(timer, cx) {
            self.done(cx, req, result);
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let rows = match &self.rows {
            None => return ui.notice("bell", None, &a.tr(k::notifications::LOADING), "", &[]),
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::notifications::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                );
                return ui.notice("triangle-alert", None, &text, "", &[]);
            }
            Some(Ok(rows)) if rows.is_empty() => {
                return ui.notice("bell", None, &a.tr(k::notifications::EMPTY), "", &[]);
            }
            Some(Ok(rows)) => rows,
        };
        let now = a.server_ms();
        let ages: Vec<String> = rows.iter().map(|n| a.ago(now, n.created_at_ms)).collect();
        let rows: Vec<Row> = rows
            .iter()
            .zip(&ages)
            .map(|(n, age)| {
                let row = if n.read_at_ms.is_none() {
                    Row::tag(&n.title, age, Tone::Info)
                } else {
                    Row::info(&n.title, age)
                };
                row.icon(level_icon(n.level))
            })
            .collect();
        ui.list(&self.list, &rows);
    }
}

/// The bell's word in the list's top bar: the unread count, once known.
pub fn bell(a: &App) -> String {
    match a.unread {
        Some(n) if n > 0 => a.tr_with(
            k::notifications::UNREAD,
            darkwire_i18n::args!["count" => i64::try_from(n).unwrap_or(i64::MAX)],
        ),
        _ => String::new(),
    }
}
