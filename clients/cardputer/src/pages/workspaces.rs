//! Workspaces: the folders the agent works in, each cut off from the others.
//!
//! From the chat list the page manages them, and Enter makes one where new
//! chats start. From a chat it chooses that chat's workspace: a chat with a
//! stored row moves (a frame can only ever create), and one not sent yet
//! takes the choice with its first message.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::DEFAULT_WORKSPACE_ID;
use darkwire_protocol::rest::{SessionSummary, WorkspaceListResponse, WorkspaceSummary};
use gh0st_app::prelude::*;
use serde_json::json;

use crate::app::{App, Failure, Shared, encode, keys};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::pick::{Choice, Pick, Picked};
use crate::pages::{failed, status_word, unwinding};

const NEW: u32 = 1;
const RENAME: u32 = 2;
const FOLDER: u32 = 3;
const MOVE_CHATS: u32 = 4;
const DELETE: u32 = 5;
const REFRESH: u32 = 6;
const USE: u32 = 7;

/// A read this page started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    List,
    /// A change, and the note to show once it is made.
    Change(String),
    /// A folder moved, its id with it: the note, the old id and the new.
    Folder(String, String, String),
    /// Every chat in one workspace moved to another: the note, from, to.
    Chats(String, String, String),
    /// A workspace's chats moved away so it can go.
    Emptied(String),
    /// The open chat moved to this workspace: its name and id.
    Moved(String, String),
    /// The open chat's stored row, for the workspace it is in.
    Row,
}

/// What the page is for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Manage,
    /// The open chat's, by its key.
    Choose(String),
}

/// Where the open chat is stored, as its row says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Bound {
    Unknown,
    /// No row yet: it takes the new-chat choice with its first message.
    Unsent,
    In(String),
}

/// The page.
pub struct Workspaces {
    app: Shared,
    title: String,
    mode: Mode,
    rows: Option<Result<Vec<WorkspaceSummary>, String>>,
    list: List,
    fetches: Fetches<Req>,
    /// The workspace a dialog or a pick was opened for.
    target: Option<WorkspaceSummary>,
    /// Where its chats go, by position among the others.
    picked: Picked,
    others: Vec<WorkspaceSummary>,
    bound: Bound,
    /// A key moved the selection, so a late answer leaves it be.
    touched: bool,
}

impl Workspaces {
    /// The list, to manage.
    pub fn manage(app: Shared) -> Self {
        let title = app.borrow().tr(k::workspaces::TITLE);
        Self::with(app, title, Mode::Manage)
    }

    /// The open chat's workspace, to choose.
    pub fn choose(app: Shared) -> Self {
        let (title, key) = {
            let a = app.borrow();
            let key = a.store.transcript.as_ref().map(|t| t.key.clone());
            (a.tr(k::workspaces::CHOOSE), key.unwrap_or_default())
        };
        Self::with(app, title, Mode::Choose(key))
    }

    fn with(app: Shared, title: String, mode: Mode) -> Self {
        Self {
            app,
            title,
            mode,
            rows: None,
            list: List::new(),
            fetches: Fetches::default(),
            target: None,
            picked: Picked::default(),
            others: Vec::new(),
            bound: Bound::Unknown,
            touched: false,
        }
    }

    /// Selects the marked workspace, until the user moves.
    fn select_current(&mut self) {
        let current = self.current(&self.app.borrow());
        if !self.touched
            && let Some(i) = self.workspaces().iter().position(|w| w.id == current)
        {
            self.list.select(i);
        }
    }

    fn workspaces(&self) -> &[WorkspaceSummary] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }

    fn selected(&self) -> Option<WorkspaceSummary> {
        self.workspaces().get(self.list.selected()).cloned()
    }

    /// The workspace marked: the chat's own, or where new chats start.
    fn current(&self, a: &App) -> String {
        let Mode::Choose(key) = &self.mode else {
            return a.workspace.clone();
        };
        match &self.bound {
            Bound::In(id) => id.clone(),
            Bound::Unsent => a.workspace.clone(),
            Bound::Unknown => a
                .sessions
                .iter()
                .find(|s| s.key == *key)
                .map_or_else(|| a.workspace.clone(), |s| s.workspace_id.clone()),
        }
    }

    /// Where new chats start, kept for the next run.
    fn prefer(&self, cx: &mut Cx, id: &str) {
        id.clone_into(&mut self.app.borrow_mut().workspace);
        cx.settings().set_str(keys::WORKSPACE, id);
    }

    fn send(&mut self, cx: &mut Cx, req: Req, method: &str, path: &str, body: Option<&str>) {
        let request = self
            .app
            .borrow()
            .request(method, path, body.map(str::as_bytes));
        let Some((addr, request)) = request else {
            return;
        };
        let change = !matches!(req, Req::List | Req::Row);
        match self.fetches.start(cx, req.clone(), &addr, request) {
            Ok(()) if change => self.saving(cx),
            Ok(()) => {}
            Err(e) => self.done(cx, req, Err(e)),
        }
    }

    /// A change is out. Another would race it, and its answer has to land:
    /// a moved folder takes its chats and the choice with it.
    fn changing(&self) -> bool {
        self.fetches
            .any_where(|r| !matches!(r, Req::List | Req::Row))
    }

    fn saving(&self, cx: &mut Cx) {
        cx.busy(&self.app.borrow().tr(k::workspaces::SAVING));
    }

    fn load(&mut self, cx: &mut Cx) {
        if !self.fetches.pending(&Req::List) {
            self.send(cx, Req::List, "GET", "/api/workspaces", None);
        }
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        let missing = matches!(&result, Ok(r) if r.head.status == 404);
        if missing && req == Req::Row {
            self.bound = Bound::Unsent;
            cx.redraw();
            return;
        }
        // No row was read, and none is there: the choice waits for the
        // chat's first message. A row read and now gone is a failure.
        if missing
            && !matches!(self.bound, Bound::In(_))
            && let Req::Moved(_, id) = &req
        {
            self.prefer(cx, id);
            cx.back();
            return;
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            // The mark stays the list's guess.
            Err(Failure::Why(_)) if req == Req::Row => return,
            Err(Failure::Why(why)) => {
                if req == Req::List {
                    self.rows = Some(Err(why));
                } else {
                    cx.toast_tone(Tone::Critical, &why);
                    self.load(cx);
                }
                cx.redraw();
                return;
            }
            Err(failure) => return failed(&self.app, cx, failure),
        };
        match req {
            Req::List => {
                self.rows = Some(
                    serde_json::from_slice::<WorkspaceListResponse>(&response.body)
                        .map(|list| list.workspaces)
                        .map_err(|_| self.app.borrow().tr(k::error::UNREADABLE)),
                );
                self.list.set_len(self.workspaces().len());
                // A choice gone in another client falls back, as the web's does.
                let gone = !self.workspaces().is_empty()
                    && !self
                        .workspaces()
                        .iter()
                        .any(|w| w.id == self.app.borrow().workspace);
                if gone {
                    self.prefer(cx, DEFAULT_WORKSPACE_ID);
                }
                self.select_current();
            }
            Req::Change(note) => {
                cx.toast(&note);
                self.load(cx);
            }
            Req::Folder(note, from, to) => {
                rehome(&self.app, &from, &to);
                if self.app.borrow().workspace == from {
                    self.prefer(cx, &to);
                }
                cx.toast(&note);
                self.load(cx);
            }
            Req::Chats(note, from, to) => {
                rehome(&self.app, &from, &to);
                cx.toast(&note);
                self.load(cx);
            }
            Req::Emptied(id) => {
                rehome(&self.app, &id, DEFAULT_WORKSPACE_ID);
                let path = format!("/api/workspaces/{}", encode(&id));
                let note = self.app.borrow().tr(k::workspaces::DELETED);
                self.send(cx, Req::Change(note), "DELETE", &path, None);
            }
            Req::Row => {
                if let Ok(row) = serde_json::from_slice::<SessionSummary>(&response.body) {
                    self.bound = Bound::In(row.workspace_id);
                    self.select_current();
                }
            }
            Req::Moved(name, _) => {
                if let Ok(summary) = serde_json::from_slice::<SessionSummary>(&response.body) {
                    let mut a = self.app.borrow_mut();
                    match a.sessions.iter_mut().find(|s| s.key == summary.key) {
                        Some(s) => *s = summary,
                        None => a.sessions.insert(0, summary),
                    }
                }
                let note = self.app.borrow().tr_with(
                    k::workspaces::MOVED,
                    darkwire_i18n::args!["name" => name.as_str()],
                );
                cx.toast(&note);
                cx.back();
            }
        }
        cx.redraw();
    }

    /// Enter: where new chats start, or this chat's workspace.
    fn pick(&mut self, cx: &mut Cx) {
        if self.changing() {
            return;
        }
        let Some(w) = self.selected() else { return };
        let same = w.id == self.current(&self.app.borrow());
        match self.mode.clone() {
            Mode::Manage => {
                if !same {
                    self.prefer(cx, &w.id);
                    cx.redraw();
                }
            }
            Mode::Choose(_) if same => cx.back(),
            Mode::Choose(_) if self.bound == Bound::Unsent => {
                self.prefer(cx, &w.id);
                cx.back();
            }
            // A row read late, or not yet: the server says which on PATCH.
            Mode::Choose(key) => {
                let path = format!("/api/sessions/{}", encode(&key));
                let body = json!({"workspaceId": w.id}).to_string();
                let req = Req::Moved(w.name.clone(), w.id.clone());
                self.send(cx, req, "PATCH", &path, Some(&body));
            }
        }
    }

    fn ask(&mut self, cx: &mut Cx, id: u32) {
        if self.changing() {
            return;
        }
        let target = if id == NEW { None } else { self.selected() };
        if id != NEW && target.is_none() {
            return;
        }
        let a = self.app.borrow();
        let dialog = match (id, &target) {
            (NEW, _) => Dialog::text(&a.tr(k::workspaces::NEW_TITLE), &a.tr(k::workspaces::NAME))
                .yes(&a.tr(k::workspaces::CREATE)),
            (RENAME, Some(w)) => Dialog::text(&a.tr(k::workspaces::RENAME_TITLE), "")
                .value(&w.name)
                .yes(&a.tr(k::sessions::SAVE)),
            (FOLDER, Some(w)) => Dialog::text(&a.tr(k::workspaces::FOLDER_TITLE), "")
                .value(&w.id)
                .line(&a.tr(k::workspaces::FOLDER_LINE))
                .yes(&a.tr(k::sessions::SAVE)),
            (DELETE, Some(w)) => {
                let line = if w.session_count > 0 {
                    a.tr_with(
                        k::workspaces::DELETE_MOVING,
                        darkwire_i18n::args!["count" => i64::try_from(w.session_count).unwrap_or(i64::MAX)],
                    )
                } else {
                    a.tr(k::workspaces::DELETE_LINE)
                };
                Dialog::confirm(&a.tr(k::workspaces::DELETE_TITLE), &line)
                    .yes(&a.tr(k::sessions::DELETE_YES))
                    .hold()
            }
            _ => return,
        };
        drop(a);
        self.target = target;
        cx.ask(id, dialog);
    }

    /// Move chats: a pick of the other workspaces.
    fn ask_where(&mut self, cx: &mut Cx) {
        if self.changing() {
            return;
        }
        let Some(from) = self.selected() else { return };
        self.others = self
            .workspaces()
            .iter()
            .filter(|w| w.id != from.id)
            .cloned()
            .collect();
        let choices = self.others.iter().map(|w| Choice::new(&w.name)).collect();
        let title = self.app.borrow().tr_with(
            k::workspaces::MOVE_TITLE,
            darkwire_i18n::args!["name" => from.name.as_str()],
        );
        self.target = Some(from);
        cx.push(Pick::new(
            self.app.clone(),
            &title,
            choices,
            self.picked.clone(),
        ));
    }

    fn move_chats(&mut self, cx: &mut Cx, to: usize) {
        let (Some(from), Some(to)) = (self.target.take(), self.others.get(to).cloned()) else {
            return;
        };
        let note = self.app.borrow().tr_with(
            k::workspaces::MOVED,
            darkwire_i18n::args!["name" => to.name.as_str()],
        );
        let path = format!("/api/workspaces/{}/sessions/move", encode(&from.id));
        let body = json!({"to": to.id}).to_string();
        self.send(
            cx,
            Req::Chats(note, from.id, to.id),
            "POST",
            &path,
            Some(&body),
        );
    }
}

impl Page for Workspaces {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "layout-grid"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.load(cx);
        if let Mode::Choose(key) = &self.mode {
            let path = format!("/api/sessions/{}", encode(key));
            self.send(cx, Req::Row, "GET", &path, None);
        }
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if unwinding(&self.app, cx) {
            return;
        }
        if let Some(i) = self.picked.take() {
            self.move_chats(cx, i);
        }
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let picked = self.selected();
        let label = if self.mode == Mode::Manage {
            k::workspaces::USE
        } else {
            k::workspaces::PICK
        };
        c.add(
            Command::action(USE, a.tr(label))
                .keys("enter")
                .enabled(picked.is_some()),
        );
        c.add(Command::action(REFRESH, a.tr(k::sessions::REFRESH)).keys("g"));
        if self.mode != Mode::Manage {
            return;
        }
        let named = picked.as_ref().is_some_and(|w| !w.is_default);
        c.add(
            Command::action(NEW, a.tr(k::workspaces::NEW))
                .keys("n")
                .chip(6, "plus", a.words.new)
                .opens(),
        );
        c.add(
            Command::action(RENAME, a.tr(k::workspaces::RENAME))
                .keys("r")
                .opens()
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(FOLDER, a.tr(k::workspaces::FOLDER))
                .keys("m")
                .opens()
                .enabled(named),
        );
        c.add(
            Command::action(MOVE_CHATS, a.tr(k::workspaces::MOVE_CHATS))
                .keys("o")
                .opens()
                .enabled(
                    picked.as_ref().is_some_and(|w| w.session_count > 0)
                        && self.workspaces().len() > 1,
                ),
        );
        c.add(
            Command::action(DELETE, a.tr(k::sessions::DELETE))
                .keys("d")
                .opens()
                .enabled(named),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            USE => self.pick(cx),
            REFRESH => self.load(cx),
            MOVE_CHATS => self.ask_where(cx),
            NEW | RENAME | FOLDER | DELETE => self.ask(cx, id),
            _ => {}
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let Answer::Yes(text) = answer else { return };
        let text = text.trim().to_owned();
        let target = self.target.take();
        let a = self.app.borrow();
        let note = |key: &str, name: &str| a.tr_with(key, darkwire_i18n::args!["name" => name]);
        let (req, method, path, body) = match (id, target) {
            (NEW, _) if !text.is_empty() => (
                Req::Change(note(k::workspaces::CREATED, &text)),
                "POST",
                "/api/workspaces".to_owned(),
                Some(json!({"name": text})),
            ),
            (RENAME, Some(w)) if !text.is_empty() && text != w.name => (
                Req::Change(note(k::workspaces::RENAMED, &text)),
                "PATCH",
                format!("/api/workspaces/{}", encode(&w.id)),
                Some(json!({"name": text})),
            ),
            (FOLDER, Some(w)) if !text.is_empty() && text != w.id => (
                Req::Folder(
                    note(k::workspaces::RENAMED, &w.name),
                    w.id.clone(),
                    text.clone(),
                ),
                "PATCH",
                format!("/api/workspaces/{}", encode(&w.id)),
                Some(json!({"id": text})),
            ),
            (DELETE, Some(w)) if w.session_count > 0 => (
                Req::Emptied(w.id.clone()),
                "POST",
                format!("/api/workspaces/{}/sessions/move", encode(&w.id)),
                Some(json!({"to": DEFAULT_WORKSPACE_ID})),
            ),
            (DELETE, Some(w)) => (
                Req::Change(a.tr(k::workspaces::DELETED)),
                "DELETE",
                format!("/api/workspaces/{}", encode(&w.id)),
                None,
            ),
            _ => return,
        };
        drop(a);
        self.send(
            cx,
            req,
            method,
            &path,
            body.map(|b| b.to_string()).as_deref(),
        );
    }

    fn key(&mut self, key: Key, _: &mut Cx) {
        self.list.set_len(self.workspaces().len());
        self.touched = true;
        self.list.key(key);
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some((req, result)) = self.fetches.ready(watch, cx) {
            self.done(cx, req, result);
            if !self.changing() {
                cx.idle();
            }
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if let Some((req, result)) = self.fetches.timer(timer, cx) {
            self.done(cx, req, result);
            if !self.changing() {
                cx.idle();
            }
        }
    }

    fn back(&mut self, cx: &mut Cx) -> bool {
        // Closed now, the change's answer would land nowhere.
        if self.changing() {
            self.saving(cx);
            return false;
        }
        true
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let rows = match &self.rows {
            None => return ui.notice("folder", None, &a.tr(k::call::LOADING), "", &[]),
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::workspaces::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                );
                return ui.notice("triangle-alert", None, &text, "", &[]);
            }
            Some(Ok(rows)) => rows,
        };
        let current = self.current(&a);
        let counts: Vec<String> = rows
            .iter()
            .map(|w| {
                a.tr_with(
                    k::workspaces::COUNT,
                    darkwire_i18n::args!["count" => i64::try_from(w.session_count).unwrap_or(i64::MAX)],
                )
            })
            .collect();
        let rows: Vec<Row> = rows
            .iter()
            .zip(&counts)
            .map(|(w, count)| match self.mode {
                Mode::Choose(..) => Row::pick(&w.name, w.id == current),
                Mode::Manage => {
                    let row = Row::info(&w.name, count);
                    if w.id == current {
                        row.icon("check")
                    } else {
                        row.blank()
                    }
                }
            })
            .collect();
        ui.list(&self.list, &rows);
    }
}

/// Points the listed chats in `from` at `to`, as the server just did.
fn rehome(app: &Shared, from: &str, to: &str) {
    let mut a = app.borrow_mut();
    for s in a.sessions.iter_mut().filter(|s| s.workspace_id == from) {
        to.clone_into(&mut s.workspace_id);
    }
}
