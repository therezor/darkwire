//! One conversation: the transcript, newest at the bottom, and the composer.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use darkwire_i18n::device_keys as k;
use darkwire_protocol::messages::ContentPart;
use darkwire_protocol::rest::{MessagePartResponse, SessionMessagesResponse, SessionSummary};
use darkwire_protocol::tasks::TaskStatus;
use gh0st_app::gfx::{Canvas, Color, Font, Rect, Theme};
use gh0st_app::prelude::*;

use crate::app::{App, Failure, Load, MAX_FRAME_OUT, Shared, encode, keys, tail_path};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::approval::Approval;
use crate::pages::call::Call;
use crate::pages::commands::{self, Fill, Slash};
use crate::pages::context::Context;
use crate::pages::info::Info;
use crate::pages::jobs::Jobs;
use crate::pages::pick::{Choice, Pick, Picked};
use crate::pages::reader::Reader;
use crate::pages::tasks::Tasks;
use crate::pages::workspaces::Workspaces;
use crate::pages::{failed, status_word, unwinding};
use crate::render::markdown::{Style, paragraphs};
use crate::render::wrap::{self, wrap};
use crate::store::{self, Entry, Item, Pending, Transcript};
use crate::widgets::editor::{Edited, Editor};

const STOP: u32 = 1;
const WRITE: u32 = 2;
const NEW_LINE: u32 = 3;
const PASTE: u32 = 4;
const REVIEW: u32 = 5;
const LATEST: u32 = 6;
const SEND: u32 = 7;
const OPEN: u32 = 8;
const REASONING: u32 = 9;
const TASKS: u32 = 10;
const JOBS: u32 = 11;
const CONTEXT: u32 = 12;
const WORKSPACE: u32 = 13;

/// The composer's most lines on screen.
const COMPOSER_LINES: i32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Req {
    Older,
    Tail,
    Branch,
    /// A clipped message's whole text, for Copy or Edit.
    Whole,
}

/// What can be done to a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Puts its text on the clipboard.
    Copy,
    /// Opens a clipped text in the reader.
    ReadWhole,
    /// Rewrites a question and asks it again.
    Edit,
    /// Runs the answer's step again.
    Regenerate,
    /// Forks the conversation at it.
    Branch,
    /// Shows what its turn cost.
    Info,
}

/// Which way the choice moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    /// Up, to older text.
    Older,
    /// Down, to newer text.
    Newer,
}

/// Which face a line is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Face {
    Body,
    Bold,
    Mono,
}

/// Which colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ink {
    Fg,
    Muted,
    Accent,
    Tone(Tone),
}

/// One wrapped line, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    text: String,
    face: Face,
    ink: Ink,
}

type Lines = Rc<[Line]>;

/// An entry's lines, and its place among the entries: none for what is not
/// one, as a message still being sent.
type Block = (Option<usize>, Lines);

/// Wrapped entries from the last draw, so a frame re-wraps only what
/// changed. Holds only what was on screen.
#[derive(Default)]
struct Cache {
    width: i32,
    lines: HashMap<(u64, usize, usize), Lines>,
}

/// The chat page.
pub struct Chat {
    app: Shared,
    title: String,
    editor: Editor,
    typing: bool,
    /// Lines scrolled up from the newest; 0 follows new text.
    up: Cell<usize>,
    /// Lines that fit the transcript at the last draw.
    visible: Cell<usize>,
    /// The last draw reached the oldest entry held.
    at_top: Cell<bool>,
    fetches: Fetches<Req>,
    cache: RefCell<Cache>,
    /// The chosen entry, by place and seq: Up and Down move it.
    sel: Cell<Option<(usize, u64)>>,
    /// Which way the choice last moved, for the next draw to bring it on
    /// screen.
    moved: Cell<Option<Move>>,
    /// Where the chosen entry sits against the screen at the last draw:
    /// lines of it hidden above, and below.
    hidden: Cell<(bool, bool)>,
    /// What Enter opens: the chosen entry, or, scrolled by page, the lowest
    /// on screen.
    focus: Cell<Option<(usize, u64)>>,
    /// The actions offered for an entry, and the entry.
    acting: Option<(Vec<Act>, Entry)>,
    /// The action waiting on a clipped message's whole text.
    whole: Option<(Act, Entry)>,
    picked: Picked,
    /// The stored message the composer is rewriting.
    editing: Option<u64>,
    /// What a command put back in the composer.
    fill: Fill,
    /// The conversation shown: a command may have moved the app to another.
    key: String,
}

impl Chat {
    /// Typing on or off, counted in the app, so an approval waits rather
    /// than take the letters.
    fn set_typing(&mut self, cx: &mut Cx, on: bool) {
        if self.typing != on {
            self.typing = on;
            crate::pages::typing(&self.app, cx, on);
        }
    }

    /// The page for the conversation `app` has open.
    pub fn new(app: Shared, title: &str) -> Self {
        Self {
            app,
            title: title.to_owned(),
            editor: Editor::new(MAX_FRAME_OUT / 2),
            typing: false,
            up: Cell::new(0),
            visible: Cell::new(1),
            at_top: Cell::new(false),
            fetches: Fetches::default(),
            cache: RefCell::new(Cache::default()),
            sel: Cell::new(None),
            moved: Cell::new(None),
            hidden: Cell::new((false, false)),
            focus: Cell::new(None),
            acting: None,
            whole: None,
            picked: Picked::default(),
            editing: None,
            fill: Fill::default(),
            key: String::new(),
        }
    }

    fn send(&mut self, cx: &mut Cx) {
        if self.editor.is_blank() {
            return;
        }
        let text = self.editor.text().to_owned();
        if self.editing.is_none()
            && let Some(parsed) = commands::parse(&text)
        {
            self.editor.clear();
            cx.push(Slash::typed(self.app.clone(), self.fill.clone(), parsed));
            return;
        }
        if let Some(seq) = self.editing.take() {
            let mut a = self.app.borrow_mut();
            let Some(key) = a.store.transcript.as_ref().map(|t| t.key.clone()) else {
                return;
            };
            let id = a.new_id();
            let frame = serde_json::json!({
                "type": "user.edit", "sessionKey": key, "seq": seq,
                "content": text, "clientMessageId": id,
            });
            a.send(cx, frame.to_string());
            drop(a);
            self.editor.clear();
            self.set_typing(cx, false);
            self.up.set(0);
            return;
        }
        if self.app.borrow_mut().send_message(cx, &text) {
            self.editor.clear();
            self.up.set(0);
        } else {
            let a = self.app.borrow();
            let limit = a.tr_with(
                k::chat::KILOBYTES,
                darkwire_i18n::args!["count" => MAX_FRAME_OUT / 1024],
            );
            let why = a.tr_with(k::chat::TOO_LARGE, darkwire_i18n::args!["limit" => limit]);
            drop(a);
            cx.toast_tone(Tone::Warning, &why);
        }
    }

    fn stop_turn(&self, cx: &mut Cx) {
        let mut a = self.app.borrow_mut();
        let Some(key) = a.store.transcript.as_ref().map(|t| t.key.clone()) else {
            return;
        };
        a.send(
            cx,
            serde_json::json!({"type": "turn.stop", "sessionKey": key}).to_string(),
        );
    }

    fn scroll(&mut self, cx: &mut Cx, by: isize) {
        let up = self.up.get().saturating_add_signed(by);
        self.up.set(up);
        if by > 0 && self.at_top.get() {
            self.read(cx, Req::Older);
        }
        if up == 0
            && self
                .app
                .borrow()
                .store
                .transcript
                .as_ref()
                .is_some_and(|t| t.trimmed)
        {
            self.read(cx, Req::Tail);
        }
    }

    fn read(&mut self, cx: &mut Cx, req: Req) {
        if self.fetches.pending(&req) {
            return;
        }
        let path = {
            let a = self.app.borrow();
            let Some(t) = &a.store.transcript else { return };
            let mut path = tail_path(&t.key, a.reasoning);
            if req == Req::Older {
                let Some(cursor) = &t.older else { return };
                path.push_str("&cursor=");
                path.push_str(&encode(cursor));
            }
            path
        };
        let request = self.app.borrow().request("GET", &path, None);
        let Some((addr, request)) = request else {
            return;
        };
        if let Err(e) = self.fetches.start(cx, req, &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        match req {
            Req::Branch => return self.branched(cx, result),
            Req::Whole => return self.whole(cx, result),
            Req::Older | Req::Tail => {}
        }
        let page = self.app.borrow().json::<SessionMessagesResponse>(result);
        let page = match page {
            Ok(page) => page,
            Err(Failure::Why(why)) if req == Req::Tail => {
                self.app.borrow_mut().tail_load = Load::Failed(why);
                cx.redraw();
                return;
            }
            Err(failure) => {
                failed(&self.app, cx, failure);
                return;
            }
        };
        let mut a = self.app.borrow_mut();
        if let Some(t) = a
            .store
            .transcript
            .as_mut()
            .filter(|t| t.key == page.session_key)
        {
            if req == Req::Older {
                let added = t.add_older(&page.messages, page.next_cursor);
                t.link_runs(&page.subagent_runs);
                let shift = |c: &Cell<Option<(usize, u64)>>| {
                    c.set(c.get().map(|(i, seq)| (i + added, seq)));
                };
                shift(&self.sel);
                shift(&self.focus);
            } else {
                t.set_tail(&page.messages, page.next_cursor);
                t.link_runs(&page.subagent_runs);
                self.sel.set(None);
            }
        }
        if req == Req::Tail {
            a.tail_load = Load::Idle;
        }
        drop(a);
        cx.redraw();
    }

    fn paste(&mut self, cx: &mut Cx) {
        let text = cx.paste().map(|b| String::from_utf8_lossy(&b).into_owned());
        match text {
            Some(text) if !text.is_empty() => {
                if !self.editor.insert(&text) {
                    let a = self.app.borrow();
                    let limit = a.tr_with(
                        k::chat::KILOBYTES,
                        darkwire_i18n::args!["count" => MAX_FRAME_OUT / 2048],
                    );
                    drop(a);
                    let why = self
                        .app
                        .borrow()
                        .tr_with(k::chat::TOO_LARGE, darkwire_i18n::args!["limit" => limit]);
                    cx.toast_tone(Tone::Warning, &why);
                }
            }
            _ => {
                let why = self.app.borrow().tr(k::chat::PASTE_EMPTY);
                cx.toast(&why);
            }
        }
    }

    /// The entry the selection is on, if it is still where the last draw
    /// saw it.
    fn focused(&self) -> Option<Entry> {
        let (i, seq) = self.sel.get().or_else(|| self.focus.get())?;
        let a = self.app.borrow();
        let entry = a.store.transcript.as_ref()?.entries().nth(i)?;
        (entry.seq == seq).then(|| entry.clone())
    }

    /// The chosen entry's place, if it is still the entry chosen.
    fn chosen(&self, a: &App) -> Option<usize> {
        let (i, seq) = self.sel.get()?;
        let t = a.store.transcript.as_ref()?;
        t.entries().nth(i).filter(|e| e.seq == seq).map(|_| i)
    }

    /// Up: through a tall entry a line at a time, then to the one before.
    fn older(&mut self, cx: &mut Cx) {
        let a = self.app.borrow();
        let Some(t) = &a.store.transcript else { return };
        let count = t.entries().count();
        if count == 0 {
            return;
        }
        let to = match self.chosen(&a) {
            None => match self.focus.get() {
                Some((i, _)) if self.up.get() > 0 => i,
                _ => count - 1,
            },
            Some(_) if self.hidden.get().0 => {
                drop(a);
                self.up.set(self.up.get() + 1);
                return;
            }
            Some(0) => {
                let more = t.older.is_some();
                drop(a);
                if more {
                    self.read(cx, Req::Older);
                }
                return;
            }
            Some(i) => i - 1,
        };
        let seq = t.entries().nth(to).map_or(0, |e| e.seq);
        drop(a);
        self.sel.set(Some((to, seq)));
        self.moved.set(Some(Move::Older));
    }

    /// Down: through a tall entry a line at a time, then to the next, and
    /// past the newest back to following the end.
    fn newer(&mut self, cx: &mut Cx) {
        let a = self.app.borrow();
        let Some(t) = &a.store.transcript else { return };
        let count = t.entries().count();
        let Some(i) = self.chosen(&a) else {
            drop(a);
            self.scroll(cx, -1);
            return;
        };
        if self.hidden.get().1 {
            drop(a);
            self.up.set(self.up.get().saturating_sub(1));
            return;
        }
        if i + 1 >= count {
            drop(a);
            self.sel.set(None);
            self.scroll(cx, -isize::try_from(self.up.get()).unwrap_or(isize::MAX));
            return;
        }
        let seq = t.entries().nth(i + 1).map_or(0, |e| e.seq);
        drop(a);
        self.sel.set(Some((i + 1, seq)));
        self.moved.set(Some(Move::Newer));
    }

    /// Enter on the selection: a call opens whole; a message offers what
    /// can be done to it.
    fn open(&mut self, cx: &mut Cx) {
        let Some(entry) = self.focused() else { return };
        let a = self.app.borrow();
        let Some(t) = &a.store.transcript else { return };
        match &entry.item {
            Item::Tool(tool) => {
                let Some(turn) = entry.turn.clone().or_else(|| tool.turn.clone()) else {
                    return;
                };
                let page = Call::new(self.app.clone(), &t.key, &turn, tool);
                drop(a);
                cx.push(page);
            }
            Item::Thought(..) if entry.clipped.is_some() => {
                drop(a);
                self.act(cx, Act::ReadWhole, &entry);
            }
            Item::User(_) | Item::Answer(_) | Item::Thought(..) => {
                let acts = acts(&entry, a.store.busy, branch_point(t, &entry));
                let choices = acts
                    .iter()
                    .map(|act| Choice::new(a.tr(act_key(*act))))
                    .collect();
                let pick = Pick::new(
                    self.app.clone(),
                    &a.tr(k::actions::TITLE),
                    choices,
                    self.picked.clone(),
                );
                drop(a);
                self.acting = Some((acts, entry));
                cx.push(pick);
            }
            Item::Note(..) => {}
        }
    }

    fn act(&mut self, cx: &mut Cx, act: Act, entry: &Entry) {
        let key = {
            let a = self.app.borrow();
            let Some(t) = &a.store.transcript else { return };
            t.key.clone()
        };
        let message = matches!(entry.item, Item::User(_) | Item::Answer(_));
        if matches!(act, Act::Copy | Act::Edit) && message && entry.clipped.is_some() {
            let path = format!(
                "/api/sessions/{}/messages/{}?path=/message/content",
                encode(&key),
                entry.seq
            );
            let request = self.app.borrow().request("GET", &path, None);
            if let Some((addr, request)) = request {
                self.whole = Some((act, entry.clone()));
                if let Err(e) = self.fetches.start(cx, Req::Whole, &addr, request) {
                    self.done(cx, Req::Whole, Err(e));
                }
            }
            return;
        }
        let text = match &entry.item {
            Item::User(text) | Item::Answer(text) | Item::Thought(_, text) => text.clone(),
            _ => String::new(),
        };
        self.act_on(cx, act, entry, &key, &text);
    }

    /// The whole text of a clipped message is here: run what waited on it.
    fn whole(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        let Some((act, entry)) = self.whole.take() else {
            return;
        };
        let part = self.app.borrow().json::<MessagePartResponse>(result);
        let part = match part {
            Ok(part) => part,
            Err(failure) => return failed(&self.app, cx, failure),
        };
        let parts: Vec<ContentPart> = serde_json::from_value(part.value).unwrap_or_default();
        let text = parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.act_on(cx, act, &entry, &part.session_key, &text);
    }

    fn act_on(&mut self, cx: &mut Cx, act: Act, entry: &Entry, key: &str, text: &str) {
        match act {
            Act::Copy => {
                cx.copy(text.as_bytes());
                let done = self.app.borrow().tr(k::actions::COPIED);
                cx.toast(&done);
            }
            Act::ReadWhole => {
                let Some(path) = &entry.clipped else { return };
                let base = format!(
                    "/api/sessions/{}/messages/{}?clip=0",
                    encode(key),
                    entry.seq
                );
                let title = if matches!(entry.item, Item::Thought(..)) {
                    self.app.borrow().tr(k::actions::REASONING)
                } else {
                    self.title.clone()
                };
                cx.push(Reader::new(self.app.clone(), &title, &base, path));
            }
            Act::Edit => {
                self.editor.clear();
                if !self.editor.insert(text) {
                    self.editor.clear();
                    let a = self.app.borrow();
                    let limit = a.tr_with(
                        k::chat::KILOBYTES,
                        darkwire_i18n::args!["count" => MAX_FRAME_OUT / 2048],
                    );
                    let why = a.tr_with(
                        k::chat::TOO_LARGE,
                        darkwire_i18n::args!["limit" => limit.as_str()],
                    );
                    drop(a);
                    cx.toast_tone(Tone::Warning, &why);
                    return;
                }
                self.editing = Some(entry.seq);
                self.set_typing(cx, true);
            }
            Act::Regenerate => {
                let frame = serde_json::json!({
                    "type": "turn.regenerate", "sessionKey": key, "seq": entry.seq,
                });
                self.app.borrow_mut().send(cx, frame.to_string());
                self.up.set(0);
            }
            // A second would make a second fork, its answer never read.
            Act::Branch if self.fetches.pending(&Req::Branch) => {}
            Act::Branch => {
                let Some(seq) = self
                    .app
                    .borrow()
                    .store
                    .transcript
                    .as_ref()
                    .and_then(|t| branch_point(t, entry))
                else {
                    return;
                };
                let body = serde_json::json!({ "seq": seq }).to_string();
                let path = format!("/api/sessions/{}/branch", encode(key));
                let request = self
                    .app
                    .borrow()
                    .request("POST", &path, Some(body.as_bytes()));
                if let Some((addr, request)) = request
                    && let Err(e) = self.fetches.start(cx, Req::Branch, &addr, request)
                {
                    self.done(cx, Req::Branch, Err(e));
                }
            }
            Act::Info => {
                if let Some(turn) = &entry.turn {
                    cx.push(Info::new(self.app.clone(), key, turn));
                }
            }
        }
    }

    /// The branch is made: this page moves to it.
    fn branched(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        let made = self.app.borrow().json::<SessionSummary>(result);
        let made = match made {
            Ok(made) => made,
            Err(failure) => {
                failed(&self.app, cx, failure);
                return;
            }
        };
        let mut a = self.app.borrow_mut();
        a.attach(cx, &made.key);
        let done = a.tr(k::actions::BRANCHED);
        a.sessions.insert(0, made);
        drop(a);
        self.follow(cx);
        cx.toast(&done);
    }

    /// Shows the model's reasoning, or stops: on the socket from now, and in
    /// the rows read again.
    fn reasoning(&mut self, cx: &mut Cx) {
        let on = {
            let mut a = self.app.borrow_mut();
            a.reasoning = !a.reasoning;
            let on = a.reasoning;
            a.send(
                cx,
                serde_json::json!({"type": "socket.configure", "reasoning": on}).to_string(),
            );
            on
        };
        cx.settings().set_bool(keys::REASONING, on);
        self.sel.set(None);
        self.read(cx, Req::Tail);
    }

    /// Shows the conversation the app has open, when it is not the one
    /// shown: a branch or a command moved it.
    fn follow(&mut self, cx: &mut Cx) {
        let a = self.app.borrow();
        let Some(t) = &a.store.transcript else { return };
        let listed = a.sessions.iter().find(|s| s.key == t.key);
        if t.key == self.key {
            // A rename may have come in since.
            if let Some(s) = listed.filter(|s| !s.title.is_empty()) {
                self.title.clone_from(&s.title);
            }
            return;
        }
        self.key = t.key.clone();
        self.title = a
            .sessions
            .iter()
            .find(|s| s.key == t.key)
            .map(|s| s.title.clone())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| a.tr(k::sessions::UNTITLED));
        let loaded = t.loaded;
        drop(a);
        self.sel.set(None);
        self.focus.set(None);
        self.editing = None;
        self.up.set(0);
        self.fetches.cancel_where(cx, |_| true);
        if !loaded {
            self.read(cx, Req::Tail);
        }
    }

    /// The line over the composer: an edit under way, or an approval
    /// waiting.
    /// The line over the composer: an edit under way, then an approval
    /// waiting, then the plan and the jobs.
    fn banner(&self, a: &App) -> Option<(String, Tone)> {
        if self.editing.is_some() {
            return Some((a.tr(k::actions::EDITING), Tone::Info));
        }
        if let Some(p) = a.store.prompt.as_ref().filter(|_| !a.approval_open) {
            let text = a.tr_with(
                k::chat::APPROVAL,
                darkwire_i18n::args!["tool" => p.name.as_str()],
            );
            return Some((text, Tone::Warning));
        }
        work(a)
    }

    /// The transcript in `body`, with the chosen entry on screen.
    fn transcript(&self, ui: &mut Ui, a: &App, theme: &Theme, body: Rect, width: i32) {
        let line_h = theme.m.line_h;
        let x = body.x + theme.m.margin;
        let visible = usize::try_from((body.h / line_h).max(1)).unwrap_or(1);
        self.visible.set(visible);

        let sel = self.chosen(a);
        if sel.is_none() {
            self.sel.set(None);
        }
        let (mut blocks, mut reached_top) =
            self.lines(a, theme, width, self.up.get() + visible, sel);
        if let Some(moved) = self.moved.take()
            && let Some(span) = span(&blocks, sel)
        {
            let len = blocks.iter().map(|(_, b)| b.len()).sum();
            self.up.set(bring(len, self.up.get(), visible, span, moved));
            let want = self.up.get() + visible;
            if want > len && !reached_top {
                (blocks, reached_top) = self.lines(a, theme, width, want, sel);
            }
        }
        let lines: Vec<(Option<usize>, &Line)> = blocks
            .iter()
            .flat_map(|(i, b)| b.iter().map(move |line| (*i, line)))
            .collect();
        let max_up = lines.len().saturating_sub(visible);
        if self.up.get() > max_up {
            self.up.set(max_up);
        }
        self.at_top.set(reached_top && self.up.get() >= max_up);

        self.focus.set(None);
        self.hidden.set((false, false));
        if lines.is_empty() {
            let text = match &a.tail_load {
                Load::Loading => a.tr(k::chat::LOADING),
                Load::Failed(why) => a.tr_with(
                    k::chat::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                ),
                Load::Idle => a.tr(k::chat::EMPTY),
            };
            ui.region(body, |ui| ui.notice("sparkles", None, &text, "", &[]));
        } else {
            let end = lines.len() - self.up.get();
            let start = end.saturating_sub(visible);
            let shown = &lines[start..end];
            if let Some((first, last)) = span(&blocks, sel) {
                let len = lines.len();
                let (first, last) = (len - 1 - first, len - 1 - last);
                self.hidden.set((first < start, last >= end));
            }
            // Scrolled by page with nothing chosen, the lowest entry on
            // screen is the one Enter opens.
            let focus = sel.or_else(|| {
                (self.up.get() > 0)
                    .then(|| shown.iter().rev().find_map(|(i, _)| *i))
                    .flatten()
            });
            let seq = focus.and_then(|i| {
                a.store
                    .transcript
                    .as_ref()
                    .and_then(|t| t.entries().nth(i))
                    .map(|e| e.seq)
            });
            self.focus.set(focus.zip(seq));
            // Short transcripts sit at the bottom, by the composer.
            let mut y = body.y + body.h - i32::try_from(shown.len()).unwrap_or(0) * line_h;
            let canvas = ui.canvas();
            for (entry, line) in shown {
                if focus.is_some() && *entry == focus {
                    canvas.fill(Rect::new(body.x + 1, y, 2, line_h), theme.c.accent);
                }
                draw_line(canvas, theme, x, y, line);
                y += line_h;
            }
        }
    }

    /// The transcript's lines, newest last: only as many as reach the
    /// screen's top at the current scroll.
    fn lines(
        &self,
        a: &App,
        theme: &Theme,
        width: i32,
        want: usize,
        keep: Option<usize>,
    ) -> (Vec<Block>, bool) {
        let mut cache = self.cache.borrow_mut();
        if cache.width != width {
            cache.lines.clear();
            cache.width = width;
        }
        let mut kept = HashMap::new();
        let mut blocks: Vec<Block> = Vec::new();
        let mut count = 0;
        let Some(t) = &a.store.transcript else {
            return (blocks, true);
        };
        for p in t.pending.iter().rev() {
            let block: Lines = pending_lines(a, theme, p, width).into();
            count += block.len();
            blocks.push((None, block));
        }
        if a.store.busy
            && !matches!(
                t.live.last(),
                Some(Entry {
                    item: Item::Answer(_),
                    ..
                })
            )
        {
            let block: Lines = vec![Line {
                text: a.tr(k::chat::THINKING),
                face: Face::Body,
                ink: Ink::Muted,
            }]
            .into();
            count += 1;
            blocks.push((None, block));
        }
        let mut reached_top = true;
        for (i, entry) in t
            .entries()
            .enumerate()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if count >= want && keep.is_none_or(|k| i < k) {
                reached_top = false;
                break;
            }
            // One stored row makes several entries under one seq, so the
            // place in the list tells them apart. Loading older rows moves
            // every place, which costs one wrap, never a wrong line.
            let id = (entry.seq, i, size(entry));
            let block = cache
                .lines
                .get(&id)
                .cloned()
                .unwrap_or_else(|| entry_lines(a, theme, entry, width).into());
            count += block.len();
            kept.insert(id, block.clone());
            blocks.push((Some(i), block));
        }
        cache.lines = kept;
        blocks.reverse();
        (blocks, reached_top)
    }
}

/// Where `sel`'s lines are, counted up from the newest line: its top and
/// its bottom.
fn span(blocks: &[Block], sel: Option<usize>) -> Option<(usize, usize)> {
    let sel = sel?;
    let mut below = 0;
    for (i, block) in blocks.iter().rev() {
        if *i == Some(sel) {
            return Some((below + block.len() - 1, below));
        }
        below += block.len();
    }
    None
}

/// The scroll that shows the chosen entry after it moved: all of it where
/// it fits, else the end it was reached from, so the next key reads on
/// through it. `span` counts up from the newest line; `up` is the scroll.
pub fn bring(len: usize, up: usize, visible: usize, span: (usize, usize), moved: Move) -> usize {
    let (top, bottom) = span;
    let fits = top - bottom < visible;
    let shows_bottom = bottom >= up;
    let shows_top = top < up + visible;
    if fits && shows_bottom && shows_top {
        return up;
    }
    let align_bottom = bottom;
    let align_top = (top + 1).saturating_sub(visible);
    let up = if fits && !shows_bottom || !fits && moved == Move::Older {
        align_bottom
    } else {
        align_top
    };
    up.min(len.saturating_sub(visible))
}

/// The plan's progress and the running jobs, as one line.
fn work(a: &App) -> Option<(String, Tone)> {
    let tasks = &a.store.tasks;
    let plan = (!tasks.is_empty()).then(|| {
        let done = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Done)
            .count();
        let progress = a.tr_with(
            k::tasks::PROGRESS,
            darkwire_i18n::args![
                "done" => i64::try_from(done).unwrap_or(i64::MAX),
                "total" => i64::try_from(tasks.len()).unwrap_or(i64::MAX),
            ],
        );
        a.tr_with(
            k::chat::PLAN,
            darkwire_i18n::args!["progress" => progress.as_str()],
        )
    });
    let jobs = (!a.store.jobs.is_empty()).then(|| {
        let count = i64::try_from(a.store.jobs.len()).unwrap_or(i64::MAX);
        a.tr_with(k::jobs::COUNT, darkwire_i18n::args!["count" => count])
    });
    let line = match (plan, jobs) {
        (Some(plan), Some(jobs)) => a.tr_with(
            k::chat::WORK,
            darkwire_i18n::args!["plan" => plan.as_str(), "jobs" => jobs.as_str()],
        ),
        (Some(one), None) | (None, Some(one)) => one,
        (None, None) => return None,
    };
    Some((line, Tone::Info))
}

/// Milliseconds as seconds, to one decimal.
#[allow(clippy::cast_precision_loss, reason = "a thought is not 2^52 ms long")]
fn seconds(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

/// What can be done to `entry`: copy anything; the rest needs a stored row,
/// and Edit and Regenerate wait for a running turn to end.
pub fn acts(entry: &Entry, busy: bool, branch: Option<u64>) -> Vec<Act> {
    let mut out = vec![Act::Copy];
    if entry.clipped.is_some() {
        out.push(Act::ReadWhole);
    }
    if entry.seq == 0 || matches!(entry.item, Item::Thought(..)) {
        return out;
    }
    let user = matches!(entry.item, Item::User(_));
    if user && !busy && !entry.attached {
        out.push(Act::Edit);
    }
    if !user && !busy {
        out.push(Act::Regenerate);
    }
    if branch.is_some_and(|seq| seq > 0) {
        out.push(Act::Branch);
    }
    if !user && entry.turn.is_some() {
        out.push(Act::Info);
    }
    out
}

/// Where a branch from `entry` ends: before a question, so it can be asked
/// again; after an answer's whole step, its tool rows included, since a
/// call cut from its result is not a conversation a model can go on from.
/// None where the window cannot say: the step's end was trimmed away.
pub fn branch_point(t: &Transcript, entry: &Entry) -> Option<u64> {
    if entry.seq == 0 {
        return None;
    }
    if matches!(entry.item, Item::User(_)) {
        return Some(entry.seq - 1);
    }
    match t.stored.iter().find(|e| e.seq > entry.seq) {
        Some(next) => Some(next.seq - 1),
        None if t.trimmed => None,
        None => Some(t.newest.max(entry.seq)),
    }
}

fn act_key(act: Act) -> &'static str {
    match act {
        Act::Copy => k::actions::COPY,
        Act::ReadWhole => k::actions::READ_WHOLE,
        Act::Edit => k::actions::EDIT,
        Act::Regenerate => k::actions::REGENERATE,
        Act::Branch => k::actions::BRANCH,
        Act::Info => k::actions::INFO,
    }
}

/// Changes whenever an entry's text does, since entries only grow.
fn size(entry: &Entry) -> usize {
    match &entry.item {
        Item::User(t) | Item::Answer(t) | Item::Note(_, t) | Item::Thought(_, t) => t.len(),
        Item::Tool(tool) => {
            tool.summary.len()
                + tool
                    .result
                    .as_ref()
                    .map_or(0, |(ok, r)| r.len() * 2 + usize::from(*ok))
                + 1
        }
    }
}

fn font(theme: &Theme, face: Face) -> Font {
    match face {
        Face::Body => theme.f.small,
        Face::Bold => theme.f.small_bold,
        Face::Mono => theme.f.mono,
    }
}

fn color(theme: &Theme, ink: Ink) -> Color {
    match ink {
        Ink::Fg => theme.c.fg,
        Ink::Muted => theme.c.muted,
        Ink::Accent => theme.c.accent,
        Ink::Tone(tone) => theme.c.tone(tone),
    }
}

fn push_wrapped(out: &mut Vec<Line>, theme: &Theme, text: &str, face: Face, ink: Ink, width: i32) {
    for range in wrap(font(theme, face), text, width) {
        out.push(Line {
            text: text[range].to_owned(),
            face,
            ink,
        });
    }
}

fn gap() -> Line {
    Line {
        text: String::new(),
        face: Face::Body,
        ink: Ink::Fg,
    }
}

fn entry_lines(a: &App, theme: &Theme, entry: &Entry, width: i32) -> Vec<Line> {
    let mut out = Vec::new();
    match &entry.item {
        Item::User(text) => {
            out.push(gap());
            push_wrapped(&mut out, theme, text, Face::Body, Ink::Accent, width);
        }
        Item::Answer(text) => {
            out.push(gap());
            for para in paragraphs(text) {
                match para.style {
                    Style::Body => {
                        push_wrapped(&mut out, theme, &para.text, Face::Body, Ink::Fg, width);
                    }
                    Style::Heading => {
                        push_wrapped(&mut out, theme, &para.text, Face::Bold, Ink::Fg, width);
                    }
                    Style::Code => {
                        push_wrapped(&mut out, theme, &para.text, Face::Mono, Ink::Muted, width);
                    }
                    Style::Quote => push_wrapped(
                        &mut out,
                        theme,
                        &format!("| {}", para.text),
                        Face::Body,
                        Ink::Muted,
                        width,
                    ),
                    Style::Rule => out.push(Line {
                        text: "---".into(),
                        face: Face::Body,
                        ink: Ink::Muted,
                    }),
                    Style::Gap => out.push(gap()),
                }
            }
        }
        Item::Tool(tool) => {
            let (ink, state) = match &tool.result {
                None => (Ink::Muted, format!(" ({})", a.tr(k::chat::RUNNING))),
                Some((false, _)) => (
                    Ink::Tone(Tone::Critical),
                    format!(" ({})", a.tr(k::chat::TOOL_FAILED)),
                ),
                Some((true, _)) => (Ink::Muted, String::new()),
            };
            let line = format!("{} {}{state}", tool.name, tool.summary);
            let ranges = wrap(font(theme, Face::Body), &line, width);
            if let Some(first) = ranges.first() {
                let mut text = line[first.clone()].to_owned();
                if ranges.len() > 1 {
                    text.push('…');
                }
                out.push(Line {
                    text,
                    face: Face::Body,
                    ink,
                });
            }
        }
        Item::Thought(ms, text) => {
            out.push(gap());
            let head = match ms {
                Some(ms) => a.tr_with(
                    k::chat::THOUGHT,
                    darkwire_i18n::args!["seconds" => format!("{:.1}", seconds(*ms))],
                ),
                None => a.tr(k::chat::THINKING),
            };
            out.push(Line {
                text: head,
                face: Face::Body,
                ink: Ink::Muted,
            });
            push_wrapped(&mut out, theme, text, Face::Body, Ink::Muted, width);
        }
        Item::Note(tone, text) => {
            let tone = match tone {
                store::Tone::Info => Tone::Info,
                store::Tone::Warning => Tone::Warning,
                store::Tone::Critical => Tone::Critical,
            };
            push_wrapped(&mut out, theme, text, Face::Body, Ink::Tone(tone), width);
        }
    }
    out
}

fn pending_lines(a: &App, theme: &Theme, p: &Pending, width: i32) -> Vec<Line> {
    let mut out = vec![gap()];
    push_wrapped(&mut out, theme, &p.text, Face::Body, Ink::Muted, width);
    let note = match &p.refused {
        Some(why) => Line {
            text: a.tr_with(
                k::chat::REFUSED,
                darkwire_i18n::args!["reason" => why.as_str()],
            ),
            face: Face::Body,
            ink: Ink::Tone(Tone::Critical),
        },
        None if p.acked => Line {
            text: a.tr(k::chat::QUEUED),
            face: Face::Body,
            ink: Ink::Muted,
        },
        None => Line {
            text: a.tr(k::chat::SENDING),
            face: Face::Body,
            ink: Ink::Muted,
        },
    };
    out.push(note);
    out
}

fn draw_line(canvas: &mut Canvas, theme: &Theme, x: i32, y: i32, line: &Line) {
    let f = font(theme, line.face);
    let baseline = i32::midpoint(theme.m.line_h, f.cap());
    wrap::draw(
        f,
        canvas,
        x,
        y + baseline,
        &line.text,
        color(theme, line.ink),
    );
}

impl Page for Chat {
    fn title(&self) -> &str {
        &self.title
    }

    fn start(&mut self, _: &mut Cx) {
        let mut a = self.app.borrow_mut();
        a.depth += 1;
        self.key = a
            .store
            .transcript
            .as_ref()
            .map(|t| t.key.clone())
            .unwrap_or_default();
    }

    fn stop(&mut self, _: &mut Cx) {
        let mut a = self.app.borrow_mut();
        a.depth -= 1;
        if self.typing {
            a.typing = false;
        }
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if unwinding(&self.app, cx) {
            return;
        }
        self.follow(cx);
        let fill = self.fill.borrow_mut().take();
        if let Some(text) = fill {
            self.editor.clear();
            self.editor.insert(&text);
            self.set_typing(cx, true);
        }
        let acting = self.acting.take();
        if let (Some(i), Some((acts, entry))) = (self.picked.take(), acting)
            && let Some(act) = acts.get(i)
        {
            self.act(cx, *act, &entry);
        }
    }

    fn status(&self) -> Option<(&str, Tone)> {
        let a = self.app.borrow();
        status_word(&a).or_else(|| {
            let (used, window) = a.store.context?;
            a.words.share(used, window)
        })
    }

    fn detail(&self) -> Vec<(&str, String)> {
        let a = self.app.borrow();
        a.store
            .context
            .map(|(used, window)| {
                let value = a.tr_with(
                    k::status::TOKENS,
                    darkwire_i18n::args!["used" => a.tokens(used), "window" => a.tokens(window)],
                );
                vec![(a.words.context, value)]
            })
            .unwrap_or_default()
    }

    fn typing(&self) -> bool {
        self.typing
    }

    fn bars(&self) -> Bars {
        let w = self.app.borrow().words;
        if self.typing {
            Bars::top().hints([("Esc", w.close), ("Enter", w.send)])
        } else {
            Bars::top()
        }
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let w = a.words;
        c.add(
            Command::action(STOP, a.tr(k::chat::STOP))
                .keys("ctrl+c")
                .chip(5, "square", w.stop)
                .enabled(a.store.busy),
        );
        c.add(
            Command::action(WRITE, a.tr(k::chat::WRITE))
                .keys("i")
                .chip(7, "pencil", w.write)
                .enabled(!self.typing),
        );
        c.add(
            Command::action(OPEN, a.tr(k::chat::OPEN))
                .keys("enter")
                .enabled(!self.typing && (self.sel.get().is_some() || self.focus.get().is_some())),
        );
        c.add(
            Command::action(
                REASONING,
                a.tr(if a.reasoning {
                    k::chat::HIDE_REASONING
                } else {
                    k::chat::SHOW_REASONING
                }),
            )
            .keys("r")
            .enabled(!self.typing),
        );
        c.add(
            Command::action(TASKS, a.tr(k::chat::TASKS))
                .keys("t")
                .opens()
                .enabled(!self.typing && !a.store.tasks.is_empty()),
        );
        c.add(
            Command::action(JOBS, a.tr(k::chat::JOBS))
                .keys("j")
                .opens()
                .enabled(!self.typing && !a.store.jobs.is_empty()),
        );
        c.add(
            Command::action(CONTEXT, a.tr(k::chat::CONTEXT))
                .keys("u")
                .opens()
                .enabled(!self.typing && a.store.transcript.is_some()),
        );
        c.add(
            Command::action(WORKSPACE, a.tr(k::chat::WORKSPACE))
                .keys("w")
                .opens()
                .enabled(!self.typing && a.store.transcript.is_some()),
        );
        c.add(
            Command::action(REVIEW, a.tr(k::chat::REVIEW))
                .keys("a")
                .enabled(a.store.prompt.is_some()),
        );
        c.add(
            Command::action(LATEST, a.tr(k::chat::LATEST))
                .keys("end")
                .enabled(self.up.get() > 0 || self.sel.get().is_some()),
        );
        c.add(
            Command::action(NEW_LINE, a.tr(k::chat::LINE))
                .keys("fn+enter")
                .keys_only()
                .enabled(self.typing),
        );
        // After the new line: a chord with Fn must be tried before Enter alone.
        c.add(
            Command::action(SEND, a.tr(k::chat::SEND))
                .keys("enter")
                .keys_only()
                .enabled(self.typing),
        );
        c.add(
            Command::action(PASTE, a.tr(k::chat::COMPOSE))
                .keys("ctrl+v")
                .keys_only()
                .enabled(self.typing),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            STOP => self.stop_turn(cx),
            WRITE => self.set_typing(cx, true),
            REVIEW => {
                if !self.app.borrow().approval_open {
                    cx.push(Approval::new(self.app.clone()));
                }
            }
            LATEST => {
                self.sel.set(None);
                self.scroll(cx, -isize::try_from(self.up.get()).unwrap_or(isize::MAX));
            }
            NEW_LINE => {
                self.editor.insert("\n");
            }
            PASTE => self.paste(cx),
            SEND => self.send(cx),
            OPEN => self.open(cx),
            REASONING => self.reasoning(cx),
            TASKS => cx.push(Tasks::new(self.app.clone())),
            WORKSPACE => cx.push(Workspaces::choose(self.app.clone())),
            JOBS => cx.push(Jobs::new(self.app.clone())),
            CONTEXT => {
                let key = self
                    .app
                    .borrow()
                    .store
                    .transcript
                    .as_ref()
                    .map(|t| t.key.clone());
                if let Some(key) = key {
                    cx.push(Context::new(self.app.clone(), &key));
                }
            }
            _ => {}
        }
    }

    fn back(&mut self, cx: &mut Cx) -> bool {
        if self.editing.take().is_some() {
            self.editor.clear();
            self.set_typing(cx, false);
            return false;
        }
        if self.typing {
            self.set_typing(cx, false);
            return false;
        }
        true
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        if self.typing {
            let was_empty = self.editor.text().is_empty();
            if self.editor.key(key) == Edited::Ignored && key == Key::Tab {
                self.set_typing(cx, false);
            }
            // A slash in an empty composer lists the commands; the slash
            // stays, so Esc leaves it to type one by hand.
            if was_empty && self.editing.is_none() && self.editor.text() == "/" {
                cx.push(Slash::menu(self.app.clone(), self.fill.clone()));
            }
            return;
        }
        let page = isize::try_from(self.visible.get().max(2) - 1).unwrap_or(1);
        match key {
            Key::Up => self.older(cx),
            Key::Down => self.newer(cx),
            Key::Other(gh0st_app::codes::PAGEUP) => {
                self.sel.set(None);
                self.scroll(cx, page);
            }
            Key::Other(gh0st_app::codes::PAGEDOWN) => {
                self.sel.set(None);
                self.scroll(cx, -page);
            }
            Key::Enter | Key::Tab => self.set_typing(cx, true),
            _ => {}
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

    fn low_memory(&mut self, _: u8, _: &mut Cx) {
        let mut cache = self.cache.borrow_mut();
        cache.lines = HashMap::new();
        self.editor.forget();
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let theme = *ui.theme();
        let area = ui.rest();
        let line_h = theme.m.line_h;
        let pad = theme.m.margin;
        let x = area.x + pad;
        let width = area.w - pad * 2 - theme.m.scrollbar_w;

        let composing = self.typing || !self.editor.text().is_empty();
        let field_w = area.w - pad * 2;
        let composer_lines = i32::try_from(self.editor.line_count(theme.f.small, field_w))
            .unwrap_or(COMPOSER_LINES)
            .clamp(1, COMPOSER_LINES);
        let composer_h = if composing {
            composer_lines * line_h + theme.m.gap
        } else {
            0
        };
        let banner = self.banner(&a);
        let banner_h = if banner.is_some() { line_h } else { 0 };
        let body = Rect::new(area.x, area.y, area.w, area.h - composer_h - banner_h);
        self.transcript(ui, &a, &theme, body, width);

        let mut y = body.y + body.h;
        if let Some((text, tone)) = banner {
            let line = Line {
                text,
                face: Face::Bold,
                ink: Ink::Tone(tone),
            };
            draw_line(ui.canvas(), &theme, x, y, &line);
            y += line_h;
        }
        if composing {
            let canvas = ui.canvas();
            canvas.fill(Rect::new(area.x, y, area.w, 1), theme.c.border);
            let field = Rect::new(x, y + theme.m.gap, field_w, composer_lines * line_h);
            self.editor
                .draw(canvas, &theme, theme.f.small, field, self.typing);
        }
    }
}
