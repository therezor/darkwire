//! One workspace text file, opened from Files.
//!
//! It opens read only, as the web's editor does: the tree is what an agent
//! writes to, and the common reason to open a file is to see what a turn
//! did. Enter starts editing and Ctrl+S saves.
//!
//! A save says which version it read, so a file that changed on disk since
//! is refused rather than overwritten. The edits stay on screen.

use std::cell::Cell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use darkwire_i18n::device_keys as k;
use darkwire_i18n::format_bytes;
use darkwire_protocol::rest::{FileEntry, FileTextResponse};
use gh0st_app::codes;
use gh0st_app::gfx::Rect;
use gh0st_app::prelude::*;
use serde_json::{Value, json};

use crate::app::{Failure, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::{failed, status_word, unwinding};
use crate::widgets::editor::Editor;

/// The largest file Files opens here, by the size it lists.
pub const OPEN_LIMIT: u64 = 64 * 1024;

/// The most the editor holds: room for an open file to grow.
const EDIT_LIMIT: usize = 128 * 1024;

const WRITE: u32 = 1;
const SAVE: u32 = 2;
const RELOAD: u32 = 3;
const COPY: u32 = 4;
const PASTE: u32 = 5;
/// Asked before Esc closes the page over unsaved edits.
const DISCARD: u32 = 6;
/// Asked before Reload drops unsaved edits.
const DISCARD_RELOAD: u32 = 7;

/// A request this page started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Req {
    Read,
    /// A save, and the length and hash of the text it sent.
    Save((usize, u64)),
}

/// The page.
pub struct Document {
    app: Shared,
    workspace: String,
    entry: FileEntry,
    /// Set once a save lands, so Files reads its folder again.
    saved: Rc<Cell<bool>>,
    /// `None` while reading; `Err` holds why it is not shown.
    state: Option<Result<(), String>>,
    editor: Editor,
    /// Why the file cannot be saved, when it cannot: a key.
    locked: Option<&'static str>,
    /// The file's time when read or last saved: a save must match it.
    modified_at_ms: u64,
    /// The length and hash of the text as it is on disk.
    base: (usize, u64),
    /// The editor's revision when `dirty` was last worked out.
    checked: u64,
    dirty: bool,
    /// A save was refused because the file changed on disk.
    conflict: bool,
    typing: bool,
    /// How the file's lines end, so Enter and a paste end them the same.
    newline: &'static str,
    fetches: Fetches<Req>,
}

impl Document {
    /// Typing on or off, counted in the app, so an approval waits rather
    /// than take the letters.
    fn set_typing(&mut self, cx: &mut Cx, on: bool) {
        if self.typing != on {
            self.typing = on;
            crate::pages::typing(&self.app, cx, on);
        }
    }

    /// The file `entry` in `workspace`; `saved` is set once it is saved.
    pub fn new(app: Shared, workspace: &str, entry: FileEntry, saved: Rc<Cell<bool>>) -> Self {
        Self {
            app,
            workspace: workspace.to_owned(),
            entry,
            saved,
            state: None,
            editor: Editor::new(EDIT_LIMIT),
            locked: None,
            modified_at_ms: 0,
            base: (0, 0),
            checked: 0,
            dirty: false,
            conflict: false,
            typing: false,
            newline: "\n",
            fetches: Fetches::default(),
        }
    }

    fn shown(&self) -> bool {
        matches!(self.state, Some(Ok(())))
    }

    fn editable(&self) -> bool {
        self.shown() && self.locked.is_none()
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
        if let Err(e) = self.fetches.start(cx, req, &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    /// Reads the file, dropping any edits: Reload asks first.
    fn load(&mut self, cx: &mut Cx) {
        self.state = None;
        self.set_typing(cx, false);
        self.editor.clear();
        self.base = digest("");
        self.refresh();
        let path = format!(
            "/api/files/text?path={}&workspace={}",
            encode(&self.entry.path),
            encode(&self.workspace)
        );
        self.send(cx, Req::Read, "GET", &path, None);
        cx.redraw();
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        if let (Req::Save(_), Ok(r)) = (req, &result)
            && r.head.status == 409
        {
            // Either the file changed or it is gone. The edits stay, and so
            // does the time they were made against, so saving again cannot
            // overwrite what is on disk now.
            self.conflict = true;
            let why = self.app.borrow().tr(k::files::CONFLICT);
            cx.toast_tone(Tone::Warning, &why);
            cx.redraw();
            return;
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(Failure::Why(why)) => {
                if req == Req::Read {
                    self.state = Some(Err(why));
                } else {
                    cx.toast_tone(Tone::Critical, &why);
                }
                cx.redraw();
                return;
            }
            Err(failure) => return failed(&self.app, cx, failure),
        };
        match req {
            Req::Read => self.read(&response.body),
            Req::Save(sent) => self.landed(cx, &response.body, sent),
        }
        cx.redraw();
    }

    fn read(&mut self, body: &[u8]) {
        let a = self.app.borrow();
        let Ok(file) = serde_json::from_slice::<FileTextResponse>(body) else {
            self.state = Some(Err(a.tr(k::error::UNREADABLE)));
            return;
        };
        if file.truncated || file.content.len() > EDIT_LIMIT {
            let size = format_bytes(file.size_bytes);
            let why = a.tr_with(
                k::files::TOO_BIG,
                darkwire_i18n::args!["size" => size.as_str()],
            );
            self.state = Some(Err(why));
            return;
        }
        // The server decodes lossily, so bytes that are not UTF-8 come back
        // changed: saving them would rewrite parts nobody touched.
        let exact = u64::try_from(file.content.len()).ok() == Some(file.size_bytes)
            && !file.content.contains('\u{FFFD}');
        self.locked = (!exact).then_some(k::files::NOT_UTF8);
        self.newline = if file.content.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        self.base = digest(&file.content);
        self.modified_at_ms = file.modified_at_ms;
        self.conflict = false;
        self.editor.load(file.content);
        self.checked = self.editor.revision();
        self.dirty = false;
        self.state = Some(Ok(()));
    }

    fn landed(&mut self, cx: &mut Cx, body: &[u8], sent: (usize, u64)) {
        let Ok(entry) = serde_json::from_slice::<FileEntry>(body) else {
            let why = self.app.borrow().tr(k::error::UNREADABLE);
            cx.toast_tone(Tone::Critical, &why);
            return;
        };
        self.modified_at_ms = entry.modified_at_ms;
        self.base = sent;
        self.checked = self.editor.revision().wrapping_sub(1);
        self.refresh();
        self.saved.set(true);
        let size = format_bytes(entry.size_bytes);
        let note = self.app.borrow().tr_with(
            k::files::SAVED,
            darkwire_i18n::args!["name" => self.entry.name.as_str(), "size" => size.as_str()],
        );
        cx.toast(&note);
    }

    /// Works out whether the text differs from the file, once per edit.
    fn refresh(&mut self) {
        let revision = self.editor.revision();
        if revision != self.checked {
            self.dirty = digest(self.editor.text()) != self.base;
            self.checked = revision;
        }
    }

    /// Only while changed and not in conflict: the command's `enabled` says
    /// so. Text that cannot be saved is never edited.
    fn save(&mut self, cx: &mut Cx) {
        let text = self.editor.text();
        let sent = digest(text);
        // Always sent: a save without it is a create, which checks nothing.
        let body = json!({
            "path": self.entry.path,
            "content": text,
            "workspaceId": self.workspace,
            "expectedModifiedAtMs": self.modified_at_ms,
        });
        self.send(cx, Req::Save(sent), "PUT", "/api/files/text", Some(&body));
    }

    fn reload(&mut self, cx: &mut Cx) {
        if self.dirty {
            self.ask_discard(cx, DISCARD_RELOAD);
        } else {
            self.load(cx);
        }
    }

    fn ask_discard(&mut self, cx: &mut Cx, id: u32) {
        let dialog = {
            let a = self.app.borrow();
            Dialog::confirm(
                &a.tr(k::files::DISCARD_TITLE),
                &a.tr(k::files::DISCARD_LINE),
            )
            .yes(&a.tr(k::files::DISCARD))
            .hold()
        };
        cx.ask(id, dialog);
    }

    fn insert(&mut self, cx: &mut Cx, text: &str) {
        if !self.editor.insert(text) {
            let size = format_bytes(EDIT_LIMIT as u64);
            let why = self.app.borrow().tr_with(
                k::files::FULL,
                darkwire_i18n::args!["size" => size.as_str()],
            );
            cx.toast_tone(Tone::Warning, &why);
        }
    }

    fn paste(&mut self, cx: &mut Cx) {
        let Some(bytes) = cx.paste().filter(|b| !b.is_empty()) else {
            let why = self.app.borrow().tr(k::chat::PASTE_EMPTY);
            cx.toast(&why);
            return;
        };
        let text = String::from_utf8_lossy(&bytes);
        let text = text.replace("\r\n", "\n").replace('\n', self.newline);
        self.insert(cx, &text);
    }

    fn copy(&mut self, cx: &mut Cx) {
        cx.copy(self.editor.text().as_bytes());
        let note = self.app.borrow().tr_with(
            k::files::COPIED,
            darkwire_i18n::args!["name" => self.entry.name.as_str()],
        );
        cx.toast(&note);
    }
}

impl Page for Document {
    fn title(&self) -> &str {
        &self.entry.name
    }

    fn icon(&self) -> &'static str {
        "file"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.load(cx);
    }

    fn stop(&mut self, _: &mut Cx) {
        let mut a = self.app.borrow_mut();
        a.depth -= 1;
        if self.typing {
            a.typing = false;
        }
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn low_memory(&mut self, _: u8, _: &mut Cx) {
        self.editor.forget();
    }

    fn back(&mut self, cx: &mut Cx) -> bool {
        if self.typing {
            self.set_typing(cx, false);
            cx.redraw();
            return false;
        }
        if self.dirty {
            if !self.fetches.any() {
                self.ask_discard(cx, DISCARD);
            }
            return false;
        }
        true
    }

    fn can_back(&self) -> bool {
        self.typing || self.dirty
    }

    fn typing(&self) -> bool {
        self.typing
    }

    fn bars(&self) -> Bars {
        let a = self.app.borrow();
        if self.typing {
            let save = a.tr(k::sessions::SAVE);
            Bars::top().hints([("Esc", a.words.close), ("Ctrl+S", save.as_str())])
        } else {
            Bars::top()
        }
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let w = a.words;
        c.add(
            Command::action(SAVE, a.tr(k::files::SAVE))
                .keys("ctrl+s")
                .chip(5, "check", w.save)
                .enabled(self.dirty && !self.conflict),
        );
        c.add(
            Command::action(WRITE, a.tr(k::files::EDIT))
                .keys("i")
                .chip(7, "pencil", w.write)
                .enabled(self.editable() && !self.typing),
        );
        c.add(
            Command::action(RELOAD, a.tr(k::files::RELOAD))
                .keys("g")
                .enabled(!self.typing),
        );
        c.add(
            Command::action(COPY, a.tr(k::files::COPY))
                .keys("y")
                .enabled(self.shown() && !self.typing),
        );
        c.add(
            Command::action(PASTE, a.tr(k::chat::COMPOSE))
                .keys("ctrl+v")
                .keys_only()
                .enabled(self.typing),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        // Keys work for 300 ms before the busy card shows.
        if self.fetches.any() {
            return;
        }
        match id {
            WRITE => self.set_typing(cx, true),
            SAVE => self.save(cx),
            RELOAD => self.reload(cx),
            COPY => self.copy(cx),
            PASTE => {
                self.paste(cx);
                self.refresh();
            }
            _ => {}
        }
        cx.redraw();
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        if !matches!(answer, Answer::Yes(_)) {
            return;
        }
        match id {
            DISCARD => cx.back(),
            DISCARD_RELOAD => self.load(cx),
            _ => {}
        }
    }

    /// Typing goes on while a save is out: the save keeps the hash of what
    /// it sent, so what is typed meanwhile stays unsaved.
    fn key(&mut self, key: Key, cx: &mut Cx) {
        if !self.shown() {
            return;
        }
        if !self.typing {
            match key {
                Key::Enter if self.editable() => self.set_typing(cx, true),
                Key::Up
                | Key::Down
                | Key::Left
                | Key::Right
                | Key::Other(codes::PAGEUP | codes::PAGEDOWN) => {
                    self.editor.key(key);
                }
                _ => return,
            }
            cx.redraw();
            return;
        }
        match key {
            Key::Enter => self.insert(cx, self.newline),
            Key::Tab => self.insert(cx, "\t"),
            Key::Char(ch) => self.insert(cx, ch.encode_utf8(&mut [0u8; 4])),
            _ => {
                self.editor.key(key);
            }
        }
        self.refresh();
        cx.redraw();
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
        match &self.state {
            None => {
                let text = a.tr_with(
                    k::files::READING,
                    darkwire_i18n::args!["name" => self.entry.name.as_str()],
                );
                return ui.notice("file", None, &text, "", &[]);
            }
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::files::READ_FAILED,
                    darkwire_i18n::args!["name" => self.entry.name.as_str()],
                );
                return ui.notice("triangle-alert", None, &text, why, &[]);
            }
            Some(Ok(())) => {}
        }
        let theme = *ui.theme();
        let area = ui.rest();
        let pad = theme.m.margin;
        let line_h = theme.m.line_h;
        let banner = if self.conflict {
            Some((a.tr(k::files::CONFLICT), theme.c.warning))
        } else {
            self.locked.map(|key| (a.tr(key), theme.c.muted))
        };
        let mut top = area.y;
        let canvas = ui.canvas();
        if let Some((text, color)) = banner {
            let font = theme.f.small;
            let baseline = top + i32::midpoint(line_h, font.cap());
            font.draw(canvas, area.x + pad, baseline, &text, color);
            top += line_h;
        }
        let field = Rect::new(area.x + pad, top, area.w - pad * 2, area.y + area.h - top);
        self.editor
            .draw(canvas, &theme, theme.f.mono, field, self.typing);
    }
}

/// The length and hash of `text`: enough to tell an edit from the file
/// without keeping a second copy of it.
fn digest(text: &str) -> (usize, u64) {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    (text.len(), hasher.finish())
}
