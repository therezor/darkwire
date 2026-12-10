//! A multi-line text editor. The SDK's field is one line and its dialog
//! holds 255 bytes, which is short for a message.

use std::cell::Cell;
use std::ops::Range;

use gh0st_app::Key;
use gh0st_app::gfx::{Canvas, Font, Rect, Theme, widgets};

use crate::render::wrap::wrap;

/// Room kept at a line's end for the caret, in pixels.
const CARET_ROOM: i32 = 2;

/// What a key did to the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edited {
    /// The text or the caret moved.
    Changed,
    /// The key is not the editor's.
    Ignored,
}

/// Text and a caret, wrapped to a width when drawn.
#[derive(Default)]
pub struct Editor {
    text: String,
    /// A byte offset on a char boundary.
    caret: usize,
    /// The caret's column in pixels, kept while moving up and down.
    column: Option<i32>,
    limit: usize,
    /// The first wrapped line drawn.
    top: Cell<usize>,
    /// The face and width of the last draw, for Up and Down.
    shape: Cell<Option<(Font, i32)>>,
}

impl Editor {
    /// An empty editor holding at most `limit` bytes.
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// The text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether there is nothing but blanks.
    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// Empties it.
    pub fn clear(&mut self) {
        self.text.clear();
        self.caret = 0;
        self.column = None;
        self.top.set(0);
    }

    /// The lines the text takes at `width`, for sizing the box it goes in.
    pub fn line_count(&self, font: Font, width: i32) -> usize {
        wrap(font, &self.text, (width - CARET_ROOM).max(1)).len()
    }

    /// The caret, as a byte offset.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// Puts `s` at the caret, up to the limit. Returns false when some of
    /// it did not fit.
    pub fn insert(&mut self, s: &str) -> bool {
        let room = self.limit.saturating_sub(self.text.len());
        let mut end = s.len().min(room);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.text.insert_str(self.caret, &s[..end]);
        self.caret += end;
        self.column = None;
        end == s.len()
    }

    /// Handles a key while typing.
    pub fn key(&mut self, key: Key) -> Edited {
        match key {
            Key::Char(ch) => {
                let mut buf = [0u8; 4];
                self.insert(ch.encode_utf8(&mut buf));
            }
            Key::Backspace => {
                let Some(prev) = self.prev(self.caret) else {
                    return Edited::Changed;
                };
                self.text.replace_range(prev..self.caret, "");
                self.caret = prev;
                self.column = None;
            }
            Key::Delete => {
                if let Some(next) = self.next(self.caret) {
                    self.text.replace_range(self.caret..next, "");
                }
                self.column = None;
            }
            Key::Left => {
                self.caret = self.prev(self.caret).unwrap_or(0);
                self.column = None;
            }
            Key::Right => {
                self.caret = self.next(self.caret).unwrap_or(self.text.len());
                self.column = None;
            }
            Key::Up => self.vertical(-1),
            Key::Down => self.vertical(1),
            _ => return Edited::Ignored,
        }
        Edited::Changed
    }

    fn prev(&self, at: usize) -> Option<usize> {
        self.text[..at].char_indices().next_back().map(|(i, _)| i)
    }

    fn next(&self, at: usize) -> Option<usize> {
        self.text[at..].chars().next().map(|c| at + c.len_utf8())
    }

    /// Up or Down a wrapped line, keeping the column. Before the first
    /// draw there is no wrap, so it goes to either end.
    fn vertical(&mut self, step: isize) {
        let Some((font, width)) = self.shape.get() else {
            self.caret = if step < 0 { 0 } else { self.text.len() };
            return;
        };
        let lines = wrap(font, &self.text, width);
        let line = line_of(&lines, self.caret);
        let x = self
            .column
            .unwrap_or_else(|| font.measure(&self.text[lines[line].start..self.caret]));
        let to = line.checked_add_signed(step).filter(|&l| l < lines.len());
        self.caret = match to {
            Some(l) => offset_at(&self.text, lines[l].clone(), font, x),
            None if step < 0 => 0,
            None => self.text.len(),
        };
        self.column = Some(x);
    }

    /// Draws into `area`, the caret shown when `typing`.
    pub fn draw(&self, canvas: &mut Canvas, theme: &Theme, font: Font, area: Rect, typing: bool) {
        let width = (area.w - CARET_ROOM).max(1);
        self.shape.set(Some((font, width)));
        let lines = wrap(font, &self.text, width);
        let line_h = theme.m.line_h;
        let visible = usize::try_from((area.h / line_h).max(1)).unwrap_or(1);
        let at = line_of(&lines, self.caret);
        let mut top = self.top.get();
        if at < top {
            top = at;
        } else if at >= top + visible {
            top = at + 1 - visible;
        }
        top = top.min(lines.len().saturating_sub(visible));
        self.top.set(top);
        let baseline = i32::midpoint(line_h, font.cap());
        let mut y = area.y;
        for (i, range) in lines.iter().enumerate().skip(top).take(visible) {
            font.draw(
                canvas,
                area.x,
                y + baseline,
                &self.text[range.clone()],
                theme.c.fg,
            );
            if i == at {
                let x = area.x + font.measure(&self.text[range.start..self.caret]);
                let caret_top = y + (line_h - font.cap()) / 2 - 1;
                widgets::caret(canvas, theme, x, caret_top, font.cap() + 2, typing);
            }
            y += line_h;
        }
    }
}

/// The wrapped line holding byte `at`. A caret at a soft break belongs to
/// the line after it.
fn line_of(lines: &[Range<usize>], at: usize) -> usize {
    lines.iter().rposition(|l| l.start <= at).unwrap_or(0)
}

/// The char boundary in `range` nearest to `x` pixels from its start.
fn offset_at(text: &str, range: Range<usize>, font: Font, x: i32) -> usize {
    let line = &text[range.clone()];
    line.char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(line.len()))
        .min_by_key(|&i| (font.measure(&line[..i]) - x).abs())
        .map_or(range.start, |i| range.start + i)
}
