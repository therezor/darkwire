//! One notification or automation run, read whole: when it was, its text,
//! and the chat it is about when it names one.

use darkwire_i18n::device_keys as k;
use gh0st_app::prelude::*;

use crate::app::Shared;
use crate::net::fetch::Fetches;
use crate::pages::{ask_open, opened, status_word, unwinding};

const OPEN_CHAT: u32 = 1;

/// The page.
pub struct Detail {
    app: Shared,
    title: String,
    meta: String,
    body: String,
    chat: Option<String>,
    scroll: Scroll,
    fetches: Fetches<()>,
}

impl Detail {
    /// `body` under `meta`, with Open chat when `chat` names one.
    pub fn new(app: Shared, title: &str, meta: String, body: String, chat: Option<String>) -> Self {
        Self {
            app,
            title: title.to_owned(),
            meta,
            body,
            chat,
            scroll: Scroll::new(),
            fetches: Fetches::default(),
        }
    }
}

impl Page for Detail {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "file-text"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth += 1;
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn commands(&self, c: &mut Commands) {
        if self.chat.is_some() {
            let label = self.app.borrow().tr(k::notifications::OPEN_CHAT);
            c.add(Command::action(OPEN_CHAT, label).keys("enter o"));
        }
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        if id == OPEN_CHAT
            && let Some(key) = &self.chat
        {
            ask_open(&self.app, &mut self.fetches, cx, (), key);
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        if self.scroll.key(key) {
            cx.redraw();
        }
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some(((), result)) = self.fetches.ready(watch, cx) {
            opened(&self.app, cx, result);
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if let Some(((), result)) = self.fetches.timer(timer, cx) {
            opened(&self.app, cx, result);
        }
    }

    fn draw(&self, ui: &mut Ui) {
        ui.note(&self.meta);
        ui.scroll_text(&self.scroll, &self.body);
    }
}
