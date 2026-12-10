//! A subagent's run: the end of the conversation it ran in, read only.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::SessionMessagesResponse;
use gh0st_app::prelude::*;

use crate::app::{App, Failure, Shared, tail_path};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::{failed, status_word, unwinding};
use crate::store::{Item, Transcript};
use crate::widgets::text_view::TextView;

/// The page.
pub struct Run {
    app: Shared,
    title: String,
    key: String,
    /// Read, or why not.
    read: Option<Result<(), String>>,
    fetches: Fetches<()>,
    view: TextView,
}

impl Run {
    /// The run in the conversation `key`, under `title`.
    pub fn new(app: Shared, title: &str, key: &str) -> Self {
        Self {
            app,
            title: title.to_owned(),
            key: key.to_owned(),
            read: None,
            fetches: Fetches::default(),
            view: TextView::new(),
        }
    }

    fn done(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        let page = self.app.borrow().json::<SessionMessagesResponse>(result);
        match page {
            Ok(page) => {
                let mut t = Transcript::new(&self.key);
                t.set_tail(&page.messages, page.next_cursor);
                let text = text(&self.app.borrow(), &t);
                self.view.set(text);
                self.read = Some(Ok(()));
            }
            Err(Failure::Why(why)) => self.read = Some(Err(why)),
            Err(failure) => return failed(&self.app, cx, failure),
        }
        cx.redraw();
    }
}

/// The run as plain text: what it was asked, what it did, what it said.
pub fn text(a: &App, t: &Transcript) -> String {
    let mut out = String::new();
    if t.older.is_some() {
        out.push_str(&a.tr(k::run::EARLIER));
        out.push_str("\n\n");
    }
    for e in t.entries() {
        match &e.item {
            Item::User(text) => {
                out.push_str("› ");
                out.push_str(text);
            }
            Item::Thought(_, text) if text.is_empty() => continue,
            Item::Answer(text) | Item::Note(_, text) | Item::Thought(_, text) => {
                out.push_str(text);
            }
            Item::Tool(tool) => {
                out.push_str(&tool.name);
                out.push(' ');
                out.push_str(&tool.summary);
                if matches!(tool.result, Some((false, _))) {
                    out.push_str(" (");
                    out.push_str(&a.tr(k::chat::TOOL_FAILED));
                    out.push(')');
                }
            }
        }
        out.push_str("\n\n");
    }
    if out.is_empty() {
        out = a.tr(k::run::EMPTY);
    }
    out.trim_end().to_owned()
}

impl Page for Run {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "sparkles"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        let request = {
            let a = self.app.borrow();
            a.request("GET", &tail_path(&self.key, a.reasoning), None)
        };
        if let Some((addr, request)) = request
            && let Err(e) = self.fetches.start(cx, (), &addr, request)
        {
            self.done(cx, Err(e));
        }
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn key(&mut self, key: Key, _: &mut Cx) {
        self.view.key(key);
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some(((), result)) = self.fetches.ready(watch, cx) {
            self.done(cx, result);
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if let Some(((), result)) = self.fetches.timer(timer, cx) {
            self.done(cx, result);
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        match &self.read {
            None => ui.notice("sparkles", None, &a.tr(k::call::LOADING), "", &[]),
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::call::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                );
                ui.notice("triangle-alert", None, &text, "", &[]);
            }
            Some(Ok(())) => {
                drop(a);
                let body = ui.theme().f.body;
                self.view.draw(ui, body);
            }
        }
    }
}
