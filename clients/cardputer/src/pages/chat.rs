//! One conversation: the transcript, newest at the bottom, and the composer.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::SessionMessagesResponse;
use gh0st_app::gfx::{Canvas, Color, Font, Rect, Theme};
use gh0st_app::prelude::*;

use crate::app::{App, CLIP, Load, MAX_FRAME_OUT, PAGE_ROWS, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::approval::Approval;
use crate::pages::status_word;
use crate::render::markdown::{Style, paragraphs};
use crate::render::wrap::wrap;
use crate::store::{self, Entry, Item, Pending};
use crate::widgets::editor::{Edited, Editor};

const STOP: u32 = 1;
const WRITE: u32 = 2;
const NEW_LINE: u32 = 3;
const PASTE: u32 = 4;
const REVIEW: u32 = 5;
const LATEST: u32 = 6;
const SEND: u32 = 7;

/// The composer's most lines on screen.
const COMPOSER_LINES: i32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Req {
    Older,
    Tail,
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
}

impl Chat {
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
        }
    }

    fn send(&mut self, cx: &mut Cx) {
        if self.editor.is_blank() {
            return;
        }
        let text = self.editor.text().to_owned();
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
            let mut path = format!(
                "/api/sessions/{}/messages?order=desc&limit={PAGE_ROWS}&clip={CLIP}&reasoning=false",
                encode(&t.key)
            );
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
        let mut a = self.app.borrow_mut();
        let page = match result {
            Ok(r) if (200..300).contains(&r.head.status) => {
                serde_json::from_slice::<SessionMessagesResponse>(&r.body).ok()
            }
            _ => None,
        };
        let Some(page) = page else {
            let why = a.tr(k::error::UNREADABLE);
            drop(a);
            cx.toast_tone(Tone::Critical, &why);
            return;
        };
        if let Some(t) = a
            .store
            .transcript
            .as_mut()
            .filter(|t| t.key == page.session_key)
        {
            match req {
                Req::Older => t.add_older(&page.messages, page.next_cursor),
                Req::Tail => t.set_tail(&page.messages, page.next_cursor),
            }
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

    /// The transcript's lines, newest last: only as many as reach the
    /// screen's top at the current scroll.
    fn lines(&self, a: &App, theme: &Theme, width: i32, want: usize) -> (Vec<Lines>, bool) {
        let mut cache = self.cache.borrow_mut();
        if cache.width != width {
            cache.lines.clear();
            cache.width = width;
        }
        let mut kept = HashMap::new();
        let mut blocks: Vec<Lines> = Vec::new();
        let mut count = 0;
        let Some(t) = &a.store.transcript else {
            return (blocks, true);
        };
        for p in t.pending.iter().rev() {
            let block: Lines = pending_lines(a, theme, p, width).into();
            count += block.len();
            blocks.push(block);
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
            blocks.push(block);
        }
        let mut reached_top = true;
        for (i, entry) in t
            .entries()
            .enumerate()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if count >= want {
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
            blocks.push(block);
        }
        cache.lines = kept;
        blocks.reverse();
        (blocks, reached_top)
    }
}

/// Changes whenever an entry's text does, since entries only grow.
fn size(entry: &Entry) -> usize {
    match &entry.item {
        Item::User(t) | Item::Answer(t) | Item::Note(_, t) => t.len(),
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
    f.draw(canvas, x, y + baseline, &line.text, color(theme, line.ink));
}

impl Page for Chat {
    fn title(&self) -> &str {
        &self.title
    }

    fn start(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth += 1;
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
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
            Command::action(REVIEW, a.tr(k::chat::REVIEW))
                .keys("a")
                .enabled(a.store.prompt.is_some()),
        );
        c.add(
            Command::action(LATEST, a.tr(k::chat::LATEST))
                .keys("end")
                .enabled(self.up.get() > 0),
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
            WRITE => self.typing = true,
            REVIEW => {
                if !self.app.borrow().approval_open {
                    cx.push(Approval::new(self.app.clone()));
                }
            }
            LATEST => self.scroll(cx, -isize::try_from(self.up.get()).unwrap_or(isize::MAX)),
            NEW_LINE => {
                self.editor.insert("\n");
            }
            PASTE => self.paste(cx),
            SEND => self.send(cx),
            _ => {}
        }
    }

    fn back(&mut self, _: &mut Cx) -> bool {
        if self.typing {
            self.typing = false;
            return false;
        }
        true
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        if self.typing {
            if self.editor.key(key) == Edited::Ignored && key == Key::Tab {
                self.typing = false;
            }
            return;
        }
        let page = isize::try_from(self.visible.get().max(2) - 1).unwrap_or(1);
        match key {
            Key::Up => self.scroll(cx, 1),
            Key::Down => self.scroll(cx, -1),
            Key::Other(gh0st_app::codes::PAGEUP) => self.scroll(cx, page),
            Key::Other(gh0st_app::codes::PAGEDOWN) => self.scroll(cx, -page),
            Key::Enter | Key::Tab => self.typing = true,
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
        let banner = a
            .store
            .prompt
            .as_ref()
            .filter(|_| !a.approval_open)
            .map(|p| {
                a.tr_with(
                    k::chat::APPROVAL,
                    darkwire_i18n::args!["tool" => p.name.as_str()],
                )
            });
        let banner_h = if banner.is_some() { line_h } else { 0 };
        let body = Rect::new(area.x, area.y, area.w, area.h - composer_h - banner_h);
        let visible = usize::try_from((body.h / line_h).max(1)).unwrap_or(1);
        self.visible.set(visible);

        let (blocks, reached_top) = self.lines(&a, &theme, width, self.up.get() + visible);
        let lines: Vec<&Line> = blocks.iter().flat_map(|b| b.iter()).collect();
        let max_up = lines.len().saturating_sub(visible);
        if self.up.get() > max_up {
            self.up.set(max_up);
        }
        self.at_top.set(reached_top && self.up.get() >= max_up);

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
            // Short transcripts sit at the bottom, by the composer.
            let mut y = body.y + body.h - i32::try_from(shown.len()).unwrap_or(0) * line_h;
            let canvas = ui.canvas();
            for line in shown {
                draw_line(canvas, &theme, x, y, line);
                y += line_h;
            }
        }

        let mut y = body.y + body.h;
        if let Some(text) = banner {
            let line = Line {
                text,
                face: Face::Bold,
                ink: Ink::Tone(Tone::Warning),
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
