//! Text that scrolls a line at a time, in one face, wrapped once per width.

use std::cell::{Cell, RefCell};
use std::ops::Range;

use gh0st_app::gfx::{Font, Rect};
use gh0st_app::{Key, Ui};

use crate::render::wrap::{self, wrap};

/// The view.
#[derive(Debug, Default)]
pub struct TextView {
    text: String,
    first: Cell<usize>,
    visible: Cell<usize>,
    /// The width the text was wrapped at, and its lines.
    wrapped: RefCell<(i32, Vec<Range<usize>>)>,
}

impl TextView {
    /// An empty view.
    pub fn new() -> Self {
        Self::default()
    }

    /// Shows `text`, keeping the scroll where it was.
    pub fn set(&mut self, text: String) {
        self.text = text;
        self.wrapped.borrow_mut().0 = 0;
    }

    /// What it shows.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Scrolls on Up, Down and the page keys. True when the key was one.
    pub fn key(&self, key: Key) -> bool {
        let page = self.visible.get().max(2) - 1;
        let first = self.first.get();
        let to = match key {
            Key::Up => first.saturating_sub(1),
            Key::Down => first + 1,
            Key::Other(gh0st_app::codes::PAGEUP) => first.saturating_sub(page),
            Key::Other(gh0st_app::codes::PAGEDOWN) => first + page,
            _ => return false,
        };
        let max = self
            .wrapped
            .borrow()
            .1
            .len()
            .saturating_sub(self.visible.get());
        self.first.set(to.min(max));
        true
    }

    /// Draws in what is left of the page.
    pub fn draw(&self, ui: &mut Ui, font: Font) {
        let theme = *ui.theme();
        let area = ui.rest();
        let width = area.w - theme.m.margin * 2 - theme.m.scrollbar_w;
        let mut wrapped = self.wrapped.borrow_mut();
        if wrapped.0 != width {
            *wrapped = (width, wrap(font, &self.text, width));
        }
        let line_h = theme.m.line_h;
        let visible = usize::try_from((area.h / line_h).max(1)).unwrap_or(1);
        self.visible.set(visible);
        let first = self
            .first
            .get()
            .min(wrapped.1.len().saturating_sub(visible));
        self.first.set(first);
        let baseline = i32::midpoint(line_h, font.cap());
        let canvas = ui.canvas();
        for (i, range) in wrapped.1.iter().skip(first).take(visible).enumerate() {
            let y = area.y + i32::try_from(i).unwrap_or(0) * line_h + baseline;
            wrap::draw(
                font,
                canvas,
                area.x + theme.m.margin,
                y,
                &self.text[range.clone()],
                theme.c.fg,
            );
        }
        let track = Rect::new(
            area.x + area.w - theme.m.scrollbar_w - 2,
            area.y,
            theme.m.scrollbar_w,
            area.h,
        );
        gh0st_app::gfx::widgets::scrollbar(canvas, &theme, track, first, visible, wrapped.1.len());
    }
}
