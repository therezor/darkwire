//! The plan the agent is running on, and Clear.
//!
//! The store's list is the truth, not the transcript: `/tasks clear` from
//! another client leaves no call behind.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::tasks::TaskStatus;
use gh0st_app::prelude::*;

use crate::app::{Failure, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::{failed, status_word, unwinding};

const CLEAR: u32 = 1;

/// The page.
pub struct Tasks {
    app: Shared,
    title: String,
    list: List,
    fetches: Fetches<()>,
}

impl Tasks {
    /// The open conversation's plan.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::tasks::TITLE);
        Self {
            app,
            title,
            list: List::new(),
            fetches: Fetches::default(),
        }
    }

    fn clear(&mut self, cx: &mut Cx) {
        let request = {
            let a = self.app.borrow();
            let Some(t) = &a.store.transcript else { return };
            let path = format!("/api/sessions/{}/tasks", encode(&t.key));
            a.request("DELETE", &path, None)
        };
        if let Some((addr, request)) = request
            && let Err(e) = self.fetches.start(cx, (), &addr, request)
        {
            self.done(cx, Err(e));
        }
    }

    fn done(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        let answer = self.app.borrow().answer(result);
        match answer {
            Ok(_) => self.app.borrow_mut().store.tasks.clear(),
            Err(Failure::Why(why)) => cx.toast_tone(Tone::Critical, &why),
            Err(failure) => return failed(&self.app, cx, failure),
        }
        cx.redraw();
    }
}

impl Page for Tasks {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "list"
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
        let a = self.app.borrow();
        c.add(
            Command::action(CLEAR, a.tr(k::tasks::CLEAR))
                .keys("d")
                .confirm()
                .enabled(!a.store.tasks.is_empty() && !self.fetches.pending(&())),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        if id == CLEAR {
            self.clear(cx);
        }
    }

    fn key(&mut self, key: Key, _: &mut Cx) {
        self.list.set_len(self.app.borrow().store.tasks.len());
        self.list.key(key);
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
        if a.store.tasks.is_empty() {
            ui.notice("list", None, &a.tr(k::tasks::EMPTY), "", &[]);
            return;
        }
        let rows: Vec<Row> = a
            .store
            .tasks
            .iter()
            .map(|task| {
                let row = Row::text(&task.text);
                match task.status {
                    TaskStatus::Done => row.icon("check").dim(),
                    TaskStatus::Doing => row.icon("play"),
                    TaskStatus::Todo => row.blank(),
                }
            })
            .collect();
        ui.list(&self.list, &rows);
    }
}
