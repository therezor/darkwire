//! A long text setting, such as a prompt, in the editor. A dialog's field
//! is one line of 255 bytes, so it would cut such a value on its way back.
//!
//! What is typed goes back to the form when the page closes. Nothing is
//! sent until the form saves.

use std::cell::RefCell;
use std::rc::Rc;

use darkwire_i18n::device_keys as k;
use darkwire_i18n::format_bytes;
use gh0st_app::codes;
use gh0st_app::gfx::Rect;
use gh0st_app::prelude::*;

use crate::app::Shared;
use crate::pages::{status_word, unwinding};
use crate::widgets::editor::Editor;

/// The most a value holds here.
pub const LIMIT: usize = 64 * 1024;

const WRITE: u32 = 1;
const PASTE: u32 = 2;

/// The page.
pub struct Prose {
    app: Shared,
    title: String,
    editor: Editor,
    typing: bool,
    /// Where the text goes when the page closes.
    out: Rc<RefCell<Option<String>>>,
}

impl Prose {
    /// `text` under `title`, handed back through `out`. A value past the
    /// limit never reaches here: the form shows it read only.
    pub fn new(app: Shared, title: &str, text: String, out: Rc<RefCell<Option<String>>>) -> Self {
        let mut editor = Editor::new(LIMIT);
        editor.load(text);
        Self {
            app,
            title: title.to_owned(),
            editor,
            typing: false,
            out,
        }
    }

    fn set_typing(&mut self, cx: &mut Cx, on: bool) {
        if self.typing != on {
            self.typing = on;
            crate::pages::typing(&self.app, cx, on);
        }
    }

    fn insert(&mut self, cx: &mut Cx, text: &str) {
        if !self.editor.insert(text) {
            let size = format_bytes(LIMIT as u64);
            let why = self.app.borrow().tr_with(
                k::files::FULL,
                darkwire_i18n::args!["size" => size.as_str()],
            );
            cx.toast_tone(Tone::Warning, &why);
        }
    }
}

impl Page for Prose {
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
        self.set_typing(cx, true);
    }

    fn stop(&mut self, _: &mut Cx) {
        let mut a = self.app.borrow_mut();
        a.depth -= 1;
        if self.typing {
            a.typing = false;
        }
        *self.out.borrow_mut() = Some(self.editor.text().to_owned());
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
        true
    }

    fn can_back(&self) -> bool {
        self.typing
    }

    fn typing(&self) -> bool {
        self.typing
    }

    fn bars(&self) -> Bars {
        if self.typing {
            Bars::top().hints([("Esc", self.app.borrow().words.close)])
        } else {
            Bars::top()
        }
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        c.add(
            Command::action(WRITE, a.tr(k::files::EDIT))
                .keys("i")
                .chip(6, "pencil", a.words.write)
                .enabled(!self.typing),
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
            WRITE => self.set_typing(cx, true),
            PASTE => {
                if let Some(bytes) = cx.paste().filter(|b| !b.is_empty()) {
                    let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
                    self.insert(cx, &text);
                } else {
                    let why = self.app.borrow().tr(k::chat::PASTE_EMPTY);
                    cx.toast(&why);
                }
            }
            _ => {}
        }
        cx.redraw();
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        if !self.typing {
            match key {
                Key::Enter => self.set_typing(cx, true),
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
            Key::Enter => self.insert(cx, "\n"),
            Key::Tab => self.insert(cx, "\t"),
            Key::Char(ch) => self.insert(cx, ch.encode_utf8(&mut [0u8; 4])),
            _ => {
                self.editor.key(key);
            }
        }
        cx.redraw();
    }

    fn draw(&self, ui: &mut Ui) {
        let theme = *ui.theme();
        let area = ui.rest();
        let pad = theme.m.margin;
        let field = Rect::new(area.x + pad, area.y, area.w - pad * 2, area.h);
        self.editor
            .draw(ui.canvas(), &theme, theme.f.mono, field, self.typing);
    }
}
