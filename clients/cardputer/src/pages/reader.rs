//! One long string, read a slice at a time: a call's argument or result, or
//! a part of a stored row. A few slices are held, and the rest are read
//! again on the way back, so a 2 MiB `write` never sits in memory whole.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::Range;

use darkwire_i18n::device_keys as k;
use gh0st_app::gfx::{Font, Rect};
use gh0st_app::prelude::*;
use serde::Deserialize;
use serde_json::Value;

use crate::app::{Failure, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::{failed, status_word, unwinding};
use crate::render::wrap::wrap;

/// Characters read at a time, in UTF-16 units as the server counts them.
pub const SLICE: u64 = 8 * 1024;

/// Slices held at once.
const HELD: usize = 3;

/// The longest end of a line moved across a slice's edge, in bytes, so a
/// line is not broken where a slice happens to end.
const CARRY: usize = 2048;

/// What a slice's answer carries. The call and the row routes share it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Slice {
    value: Value,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    next_offset: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    First,
    Next,
    Prev,
}

/// Text from `start` to `end`, in UTF-16 units of the whole string.
#[derive(Debug)]
struct Chunk {
    start: u64,
    end: u64,
    text: String,
}

/// The slices held: one run of the string, cut only where lines end.
#[derive(Debug)]
pub struct Window {
    chunks: VecDeque<Chunk>,
    held: usize,
}

impl Window {
    /// Holds at most `held` slices.
    pub fn new(held: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            held: held.max(2),
        }
    }

    /// Starts again with one slice.
    pub fn reset(&mut self, start: u64, end: u64, text: String) {
        self.chunks.clear();
        self.chunks.push_back(Chunk { start, end, text });
    }

    /// Adds the slice after the last. Returns the first slice's text when
    /// it went to make room.
    pub fn append(&mut self, start: u64, end: u64, text: String) -> Option<String> {
        self.chunks.push_back(Chunk { start, end, text });
        let last = self.chunks.len() - 2;
        carry(&mut self.chunks, last);
        (self.chunks.len() > self.held)
            .then(|| self.chunks.pop_front().map(|c| c.text))
            .flatten()
    }

    /// Adds the slice before the first, dropping the last to make room.
    pub fn prepend(&mut self, start: u64, end: u64, text: String) {
        self.chunks.push_front(Chunk { start, end, text });
        carry(&mut self.chunks, 0);
        if self.chunks.len() > self.held {
            self.chunks.pop_back();
        }
    }

    /// Keeps only the first slice.
    pub fn shrink(&mut self) {
        self.chunks.truncate(1);
    }

    /// Where the held run starts and ends, in UTF-16 units.
    pub fn span(&self) -> Option<(u64, u64)> {
        Some((self.chunks.front()?.start, self.chunks.back()?.end))
    }

    /// Each slice's text, in order.
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.chunks.iter().map(|c| c.text.as_str())
    }

    /// Slice `i`'s text.
    pub fn text(&self, i: usize) -> &str {
        self.chunks.get(i).map_or("", |c| c.text.as_str())
    }

    /// Where slice `i` starts.
    fn start(&self, i: usize) -> u64 {
        self.chunks.get(i).map_or(0, |c| c.start)
    }

    /// Nothing held.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }
}

/// The width the held text was wrapped at, and each line: its slice and
/// its bytes there.
type Wrapped = (i32, Vec<(usize, Range<usize>)>);

/// The reader.
pub struct Reader {
    app: Shared,
    title: String,
    /// The route, its query begun.
    base: String,
    /// A JSON Pointer to the string.
    pointer: String,
    window: Window,
    total: u64,
    fetches: Fetches<Dir>,
    failure: Option<String>,
    first: Cell<usize>,
    visible: Cell<usize>,
    width: Cell<i32>,
    lines: RefCell<Wrapped>,
}

impl Reader {
    /// Reads the string at `pointer` from `base`, a route with a `?`.
    pub fn new(app: Shared, title: &str, base: &str, pointer: &str) -> Self {
        Self {
            app,
            title: title.to_owned(),
            base: base.to_owned(),
            pointer: pointer.to_owned(),
            window: Window::new(HELD),
            total: 0,
            fetches: Fetches::default(),
            failure: None,
            first: Cell::new(0),
            visible: Cell::new(1),
            width: Cell::new(0),
            lines: RefCell::new((0, Vec::new())),
        }
    }

    fn fetch(&mut self, cx: &mut Cx, dir: Dir, offset: u64, limit: u64) {
        let path = format!(
            "{}&path={}&offset={offset}&limit={limit}",
            self.base,
            encode(&self.pointer)
        );
        let request = self.app.borrow().request("GET", &path, None);
        let Some((addr, request)) = request else {
            return;
        };
        if let Err(e) = self.fetches.start(cx, dir, &addr, request) {
            self.done(cx, dir, Err(e));
        }
    }

    /// Reads the next or the previous slice when the screen nears an end.
    fn more(&mut self, cx: &mut Cx) {
        if self.fetches.any() {
            return;
        }
        let len = self.line_count(cx.theme().f.mono);
        let (first, visible) = (self.first.get(), self.visible.get());
        let Some((start, end)) = self.window.span() else {
            return;
        };
        if first + 2 * visible >= len && end < self.total {
            self.fetch(cx, Dir::Next, end, SLICE);
        } else if first < visible && start > 0 {
            let at = start.saturating_sub(SLICE);
            self.fetch(cx, Dir::Prev, at, start - at);
        }
    }

    fn done(&mut self, cx: &mut Cx, dir: Dir, result: Result<Response, NetError>) {
        let slice = self.app.borrow().json::<Slice>(result);
        let slice = match slice {
            Ok(slice) => slice,
            Err(Failure::Why(why)) if self.window.is_empty() => {
                self.failure = Some(why);
                cx.redraw();
                return;
            }
            Err(failure) => {
                failed(&self.app, cx, failure);
                return;
            }
        };
        let start = slice.offset.unwrap_or(0);
        let (text, paged) = match slice.value {
            Value::String(text) => (text, true),
            other => (
                serde_json::to_string_pretty(&other).unwrap_or_default(),
                false,
            ),
        };
        let end = slice
            .next_offset
            .or(slice.total)
            .unwrap_or_else(|| start + utf16(&text));
        self.total = if paged {
            slice.total.unwrap_or(end)
        } else {
            end
        };
        let font = cx.theme().f.mono;
        match dir {
            Dir::First => {
                self.window.reset(start, end, text);
                self.first.set(0);
            }
            Dir::Next => {
                if let Some(gone) = self.window.append(start, end, text) {
                    let gone = self.wrapped(font, &gone);
                    self.first.set(self.first.get().saturating_sub(gone));
                }
            }
            Dir::Prev => {
                let was = self.wrapped(font, self.window.text(0));
                self.window.prepend(start, end, text);
                // All of it lands above the top line: the new slice, and the
                // end of its last line, carried onto the old first one.
                let added = self.wrapped(font, self.window.text(0))
                    + self.wrapped(font, self.window.text(1));
                self.first.set(self.first.get() + added.saturating_sub(was));
            }
        }
        self.lines.borrow_mut().0 = 0;
        cx.redraw();
    }

    fn wrapped(&self, font: Font, text: &str) -> usize {
        let width = self.width.get();
        if width <= 0 {
            return 0;
        }
        wrap(font, text, width).len()
    }

    /// Wraps the held text at the last width, if it changed since.
    fn ensure(&self, font: Font) {
        let width = self.width.get();
        let mut lines = self.lines.borrow_mut();
        if lines.0 == width && width > 0 {
            return;
        }
        lines.0 = width;
        lines.1.clear();
        if width <= 0 {
            return;
        }
        for (i, text) in self.window.texts().enumerate() {
            for range in wrap(font, text, width) {
                lines.1.push((i, range));
            }
        }
    }

    fn line_count(&self, font: Font) -> usize {
        self.ensure(font);
        self.lines.borrow().1.len()
    }
}

/// UTF-16 units in `text`, as the server counts.
fn utf16(text: &str) -> u64 {
    u64::try_from(text.encode_utf16().count()).unwrap_or(u64::MAX)
}

/// Moves the unfinished last line of chunk `i` to the start of chunk
/// `i + 1`, so neither shows half a line.
fn carry(chunks: &mut VecDeque<Chunk>, i: usize) {
    let Some(left) = chunks.get_mut(i) else {
        return;
    };
    if left.text.ends_with('\n') {
        return;
    }
    let Some(newline) = left.text.rfind('\n') else {
        return;
    };
    if left.text.len() - newline - 1 > CARRY {
        return;
    }
    let tail = left.text.split_off(newline + 1);
    let units = utf16(&tail);
    left.end -= units;
    if let Some(right) = chunks.get_mut(i + 1) {
        right.start -= units;
        right.text.insert_str(0, &tail);
    }
}

impl Page for Reader {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "file-text"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.fetch(cx, Dir::First, 0, SLICE);
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        let page = self.visible.get().max(2) - 1;
        let first = self.first.get();
        let to = match key {
            Key::Up => first.saturating_sub(1),
            Key::Down => first + 1,
            Key::Other(gh0st_app::codes::PAGEUP) => first.saturating_sub(page),
            Key::Other(gh0st_app::codes::PAGEDOWN) => first + page,
            _ => return,
        };
        let max = self
            .line_count(cx.theme().f.mono)
            .saturating_sub(self.visible.get());
        self.first.set(to.min(max));
        self.more(cx);
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some((dir, result)) = self.fetches.ready(watch, cx) {
            self.done(cx, dir, result);
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if let Some((dir, result)) = self.fetches.timer(timer, cx) {
            self.done(cx, dir, result);
        }
    }

    fn low_memory(&mut self, _: u8, _: &mut Cx) {
        // One slice stays, shown from its start.
        self.window.shrink();
        self.first.set(0);
        self.lines.borrow_mut().0 = 0;
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        if self.window.is_empty() {
            let text = match &self.failure {
                Some(why) => a.tr_with(
                    k::call::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                ),
                None => a.tr(k::call::LOADING),
            };
            ui.notice("file-text", None, &text, "", &[]);
            return;
        }
        let theme = *ui.theme();
        let area = ui.rest();
        let line_h = theme.m.line_h;
        self.width
            .set(area.w - theme.m.margin * 2 - theme.m.scrollbar_w);
        self.ensure(theme.f.mono);
        let lines = self.lines.borrow();
        let visible = usize::try_from((area.h / line_h).max(1)).unwrap_or(1);
        self.visible.set(visible);
        let first = self.first.get().min(lines.1.len().saturating_sub(visible));
        self.first.set(first);
        let baseline = i32::midpoint(line_h, theme.f.mono.cap());
        let canvas = ui.canvas();
        for (i, (chunk, range)) in lines.1.iter().skip(first).take(visible).enumerate() {
            let y = area.y + i32::try_from(i).unwrap_or(0) * line_h + baseline;
            let text = self.window.text(*chunk)[range.clone()].trim_end_matches('\n');
            theme
                .f
                .mono
                .draw(canvas, area.x + theme.m.margin, y, text, theme.c.fg);
        }
        // Where the top line sits in the whole string, not in what is held.
        let at = lines.1.get(first).map_or(0, |(chunk, range)| {
            self.window.start(*chunk) + utf16(&self.window.text(*chunk)[..range.start])
        });
        let shown: u64 = lines
            .1
            .iter()
            .skip(first)
            .take(visible)
            .map(|(chunk, range)| utf16(&self.window.text(*chunk)[range.clone()]))
            .sum();
        let track = Rect::new(
            area.x + area.w - theme.m.scrollbar_w - 2,
            area.y,
            theme.m.scrollbar_w,
            area.h,
        );
        let size = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        gh0st_app::gfx::widgets::scrollbar(
            canvas,
            &theme,
            track,
            size(at),
            size(shown.max(1)),
            size(self.total.max(1)),
        );
    }
}
