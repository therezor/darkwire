//! Files: the chosen workspace's tree, one folder at a time. Esc goes up a
//! level, and the page closes from the top. Enter opens a text file.
//!
//! The listing is not paged, so a folder keeps its first rows only and says
//! how many it left out.

use darkwire_i18n::device_keys as k;
use darkwire_i18n::format_bytes;
use std::cell::Cell;
use std::rc::Rc;

use darkwire_protocol::rest::{FileEntry, FileListResponse};
use gh0st_app::prelude::*;
use serde_json::{Value, json};

use crate::app::{Failure, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::document::{self, Document};
use crate::pages::pick::{Choice, Pick, Picked};
use crate::pages::{failed, status_word, unwinding};

const OPEN: u32 = 1;
const NEW_FOLDER: u32 = 2;
const RENAME: u32 = 3;
const MOVE: u32 = 4;
const DELETE: u32 = 5;
const REFRESH: u32 = 6;
/// The second ask, for a folder that is not empty.
const DELETE_ALL: u32 = 7;

/// The most rows one folder keeps.
const KEPT_ROWS: usize = 500;

/// A request this page started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    List,
    /// A change, and the note to show once it is made.
    Change(String),
    /// A delete that leaves a folder's contents be: the entry.
    Delete(FileEntry),
}

/// The page.
pub struct Files {
    app: Shared,
    workspace: String,
    /// The folder shown, empty at the root, as the server last named it.
    path: String,
    /// The folder's name, or the page's at the root.
    heading: String,
    rows: Option<Result<Vec<FileEntry>, String>>,
    /// Entries past [`KEPT_ROWS`], not kept.
    hidden: usize,
    list: List,
    fetches: Fetches<Req>,
    /// The entry a dialog or a pick was opened for.
    target: Option<FileEntry>,
    picked: Picked,
    /// Where a move can go, as folder paths: empty for the root.
    places: Vec<String>,
    /// The folder Esc came up from, selected once its parent is read.
    from: Option<String>,
    /// Set by a file opened from here once it is saved.
    saved: Rc<Cell<bool>>,
}

impl Files {
    /// The root of the workspace new chats start in.
    pub fn new(app: Shared) -> Self {
        let (workspace, heading) = {
            let a = app.borrow();
            (a.workspace.clone(), a.tr(k::files::TITLE))
        };
        Self {
            app,
            workspace,
            path: String::new(),
            heading,
            rows: None,
            hidden: 0,
            list: List::new(),
            fetches: Fetches::default(),
            target: None,
            picked: Picked::default(),
            places: Vec::new(),
            from: None,
            saved: Rc::default(),
        }
    }

    fn entries(&self) -> &[FileEntry] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }

    fn selected(&self) -> Option<FileEntry> {
        self.entries().get(self.list.selected()).cloned()
    }

    fn send(&mut self, cx: &mut Cx, req: Req, method: &str, path: &str, body: Option<&Value>) {
        let body = body.map(Value::to_string);
        let request = self
            .app
            .borrow()
            .request(method, path, body.as_deref().map(str::as_bytes));
        let Some((addr, request)) = request else {
            return;
        };
        if let Err(e) = self.fetches.start(cx, req.clone(), &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    fn load(&mut self, cx: &mut Cx) {
        let dir = if self.path.is_empty() {
            "."
        } else {
            &self.path
        };
        let path = format!(
            "/api/files?path={}&workspace={}",
            encode(dir),
            encode(&self.workspace)
        );
        self.send(cx, Req::List, "GET", &path, None);
    }

    /// Shows the folder at `path`, read afresh.
    fn go(&mut self, cx: &mut Cx, path: String) {
        self.heading = match path.rsplit('/').next() {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => self.app.borrow().tr(k::files::TITLE),
        };
        self.path = path;
        self.rows = None;
        self.hidden = 0;
        self.list = List::new();
        self.load(cx);
        cx.redraw();
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        if let (Req::Delete(entry), Ok(r)) = (&req, &result)
            && r.head.status == 409
            && let Some(count) = entry_count(&r.body)
        {
            return self.ask_all(cx, entry.clone(), count);
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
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
            Req::List => self.listed(&response.body),
            Req::Change(note) => {
                cx.toast(&note);
                self.load(cx);
            }
            Req::Delete(entry) => {
                let note = self.note(k::files::DELETED, &entry.name);
                cx.toast(&note);
                self.load(cx);
            }
        }
        cx.redraw();
    }

    fn listed(&mut self, body: &[u8]) {
        let Ok(listing) = serde_json::from_slice::<FileListResponse>(body) else {
            self.rows = Some(Err(self.app.borrow().tr(k::error::UNREADABLE)));
            return;
        };
        self.path = normalise(&listing.path);
        let mut entries = listing.entries;
        self.hidden = entries.len().saturating_sub(KEPT_ROWS);
        entries.truncate(KEPT_ROWS);
        let came_from = self
            .from
            .take()
            .and_then(|from| entries.iter().position(|e| e.path == from));
        self.list.set_len(entries.len());
        if let Some(i) = came_from {
            self.list.select(i);
        }
        self.rows = Some(Ok(entries));
    }

    fn note(&self, key: &str, name: &str) -> String {
        self.app
            .borrow()
            .tr_with(key, darkwire_i18n::args!["name" => name])
    }

    /// Enter: into a folder, or a text file open.
    fn open(&mut self, cx: &mut Cx) {
        if self.fetches.any() {
            return;
        }
        let Some(entry) = self.selected() else { return };
        if entry.is_directory {
            self.go(cx, normalise(&entry.path));
        } else if entry.size_bytes > document::OPEN_LIMIT {
            let size = format_bytes(entry.size_bytes);
            let why = self.app.borrow().tr_with(
                k::files::TOO_BIG,
                darkwire_i18n::args!["size" => size.as_str()],
            );
            cx.toast(&why);
        } else {
            cx.push(Document::new(
                self.app.clone(),
                &self.workspace,
                entry,
                self.saved.clone(),
            ));
        }
    }

    fn ask(&mut self, cx: &mut Cx, id: u32) {
        // Keys work for 300 ms before the busy card shows.
        if self.fetches.any() {
            return;
        }
        let target = if id == NEW_FOLDER {
            None
        } else {
            self.selected()
        };
        if id != NEW_FOLDER && target.is_none() {
            return;
        }
        let dialog = {
            let a = self.app.borrow();
            match (id, &target) {
                (NEW_FOLDER, _) => Dialog::text(&a.tr(k::files::NEW_FOLDER), &a.tr(k::files::NAME))
                    .yes(&a.tr(k::files::CREATE)),
                (RENAME, Some(entry)) => Dialog::text(&a.tr(k::files::RENAME), "")
                    .value(&entry.name)
                    .yes(&a.tr(k::sessions::SAVE)),
                (DELETE, Some(entry)) => Dialog::confirm(
                    &self.note(k::files::DELETE_TITLE, &entry.name),
                    &a.tr(k::files::DELETE_LINE),
                )
                .yes(&a.tr(k::sessions::DELETE_YES))
                .hold(),
                _ => return,
            }
        };
        self.target = target;
        cx.ask(id, dialog);
    }

    /// The same name dialog again, saying why the last answer would not do.
    fn ask_again(&mut self, cx: &mut Cx, id: u32, text: &str) {
        let dialog = {
            let a = self.app.borrow();
            let (title, placeholder, yes) = if id == NEW_FOLDER {
                (k::files::NEW_FOLDER, a.tr(k::files::NAME), k::files::CREATE)
            } else {
                (k::files::RENAME, String::new(), k::sessions::SAVE)
            };
            Dialog::text(&a.tr(title), &placeholder)
                .value(text)
                .yes(&a.tr(yes))
                .error(&a.tr(k::files::BAD_NAME))
        };
        cx.ask(id, dialog);
    }

    /// A folder that is not empty: whether its contents go too.
    fn ask_all(&mut self, cx: &mut Cx, entry: FileEntry, count: u64) {
        let dialog = {
            let a = self.app.borrow();
            let line = a.tr_with(
                k::files::FULL_LINE,
                darkwire_i18n::args!["count" => i64::try_from(count).unwrap_or(i64::MAX)],
            );
            Dialog::confirm(&self.note(k::files::FULL_TITLE, &entry.name), &line)
                .yes(&a.tr(k::sessions::DELETE_YES))
                .hold()
        };
        self.target = Some(entry);
        cx.ask(DELETE_ALL, dialog);
    }

    /// Move: a pick of the folder above and the folders beside it.
    fn ask_where(&mut self, cx: &mut Cx) {
        if self.fetches.any() {
            return;
        }
        let Some(entry) = self.selected() else { return };
        let mut places = Vec::new();
        let mut choices = Vec::new();
        if !self.path.is_empty() {
            places.push(parent(&self.path));
            choices.push(Choice::new(self.app.borrow().tr(k::files::UP)));
        }
        for folder in self
            .entries()
            .iter()
            .filter(|e| e.is_directory && e.path != entry.path)
        {
            places.push(normalise(&folder.path));
            choices.push(Choice::new(&folder.name));
        }
        if places.is_empty() {
            return;
        }
        let title = self.note(k::files::MOVE_TITLE, &entry.name);
        self.places = places;
        self.target = Some(entry);
        cx.push(Pick::new(
            self.app.clone(),
            &title,
            choices,
            self.picked.clone(),
        ));
    }

    fn move_to(&mut self, cx: &mut Cx, place: usize) {
        let (Some(entry), Some(place)) = (self.target.take(), self.places.get(place).cloned())
        else {
            return;
        };
        let body = json!({
            "from": entry.path,
            "to": join(&place, &entry.name),
            "workspaceId": self.workspace,
        });
        let note = self.note(k::files::MOVED, &entry.name);
        self.send(
            cx,
            Req::Change(note),
            "POST",
            "/api/files/move",
            Some(&body),
        );
    }

    fn delete(&mut self, cx: &mut Cx, entry: FileEntry, all: bool) {
        let mut path = format!(
            "/api/files?path={}&workspace={}",
            encode(&entry.path),
            encode(&self.workspace)
        );
        if all {
            path.push_str("&recursive=true");
            let note = self.note(k::files::DELETED, &entry.name);
            self.send(cx, Req::Change(note), "DELETE", &path, None);
        } else {
            self.send(cx, Req::Delete(entry), "DELETE", &path, None);
        }
    }
}

impl Page for Files {
    fn title(&self) -> &str {
        &self.heading
    }

    fn icon(&self) -> &'static str {
        "folder"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.load(cx);
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if unwinding(&self.app, cx) {
            return;
        }
        if let Some(i) = self.picked.take() {
            self.move_to(cx, i);
        }
        if self.saved.take() {
            self.load(cx);
        }
    }

    fn back(&mut self, cx: &mut Cx) -> bool {
        if self.path.is_empty() {
            return true;
        }
        self.from = Some(self.path.clone());
        let up = parent(&self.path);
        self.go(cx, up);
        false
    }

    fn can_back(&self) -> bool {
        !self.path.is_empty()
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let picked = self.selected();
        c.add(
            Command::action(OPEN, a.tr(k::chat::OPEN))
                .keys("enter")
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(NEW_FOLDER, a.tr(k::files::NEW_FOLDER))
                .keys("n")
                .chip(6, "plus", a.words.new)
                .opens()
                .enabled(self.rows.as_ref().is_some_and(Result::is_ok)),
        );
        c.add(
            Command::action(RENAME, a.tr(k::files::RENAME))
                .keys("r")
                .opens()
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(MOVE, a.tr(k::files::MOVE))
                .keys("m")
                .opens()
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(DELETE, a.tr(k::sessions::DELETE))
                .keys("d")
                .opens()
                .enabled(picked.is_some()),
        );
        c.add(Command::action(REFRESH, a.tr(k::sessions::REFRESH)).keys("g"));
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            OPEN => self.open(cx),
            REFRESH if !self.fetches.pending(&Req::List) => self.load(cx),
            MOVE => self.ask_where(cx),
            NEW_FOLDER | RENAME | DELETE => self.ask(cx, id),
            _ => {}
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let target = self.target.take();
        let Answer::Yes(text) = answer else { return };
        let name = text.trim();
        match (id, target) {
            (NEW_FOLDER | RENAME, target) if !fits(name) => {
                self.target = target;
                self.ask_again(cx, id, name);
            }
            (NEW_FOLDER, _) => {
                let body = json!({
                    "path": join(&self.path, name),
                    "workspaceId": self.workspace,
                });
                let note = self.note(k::files::CREATED, name);
                self.send(
                    cx,
                    Req::Change(note),
                    "POST",
                    "/api/files/directory",
                    Some(&body),
                );
            }
            (RENAME, Some(entry)) if name != entry.name => {
                let body = json!({
                    "from": entry.path,
                    "to": join(&parent(&entry.path), name),
                    "workspaceId": self.workspace,
                });
                let note = self.note(k::files::RENAMED, name);
                self.send(
                    cx,
                    Req::Change(note),
                    "POST",
                    "/api/files/move",
                    Some(&body),
                );
            }
            (DELETE, Some(entry)) => self.delete(cx, entry, false),
            (DELETE_ALL, Some(entry)) => self.delete(cx, entry, true),
            _ => {}
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        self.list.set_len(self.entries().len());
        if let Some(Action::Open(_)) = self.list.key(key) {
            self.open(cx);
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
        let entries = match &self.rows {
            None => return ui.notice("folder", None, &a.tr(k::files::LOADING), "", &[]),
            Some(Err(why)) => {
                return ui.notice("triangle-alert", None, &a.tr(k::files::FAILED), why, &[]);
            }
            Some(Ok(entries)) if entries.is_empty() => {
                return ui.notice("folder", None, &a.tr(k::files::EMPTY), "", &[]);
            }
            Some(Ok(entries)) => entries,
        };
        let sizes: Vec<String> = entries
            .iter()
            .map(|e| {
                if e.is_directory {
                    String::new()
                } else {
                    format_bytes(e.size_bytes)
                }
            })
            .collect();
        let more = a.tr_with(
            k::files::MORE,
            darkwire_i18n::args!["count" => i64::try_from(self.hidden).unwrap_or(i64::MAX)],
        );
        let mut rows: Vec<Row> = entries
            .iter()
            .zip(&sizes)
            .map(|(e, size)| {
                if e.is_directory {
                    Row::link(&e.name).icon("folder")
                } else {
                    Row::info(&e.name, size).icon("file")
                }
            })
            .collect();
        if self.hidden > 0 {
            rows.push(Row::text(&more).disabled(""));
        }
        ui.list(&self.list, &rows);
    }
}

/// One name the server can join to a folder: no slash, and not a step up
/// or in place.
fn fits(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && name != "." && name != ".."
}

/// The listing's spelling of a folder: no `./` before, no `/` after, and the
/// root as the empty string.
fn normalise(path: &str) -> String {
    let mut path = path.trim();
    if let Some(rest) = path.strip_prefix("./") {
        path = rest.trim_start_matches('/');
    }
    let path = path.trim_end_matches('/');
    if path == "." {
        String::new()
    } else {
        path.to_owned()
    }
}

fn join(dir: &str, name: &str) -> String {
    let dir = normalise(dir);
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn parent(path: &str) -> String {
    let path = normalise(path);
    path.rfind('/')
        .map_or_else(String::new, |cut| path[..cut].to_owned())
}

/// How many entries a folder the server would not delete holds.
fn entry_count(body: &[u8]) -> Option<u64> {
    serde_json::from_slice::<Value>(body).ok()?["error"]["details"]["entryCount"].as_u64()
}
