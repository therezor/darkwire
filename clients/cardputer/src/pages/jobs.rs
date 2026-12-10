//! The open conversation's background jobs, each with how long it has run.
//! Enter stops the chosen one.
//!
//! The list is the server's: `session.status` brings it whenever a job
//! starts or ends, so nothing here polls. The clock ticks only while a job
//! runs.

use darkwire_i18n::device_keys as k;
use gh0st_app::prelude::*;
use serde_json::json;

use crate::app::{App, Shared, duration};
use crate::pages::{status_word, unwinding};

const STOP: u32 = 1;

/// The page.
pub struct Jobs {
    app: Shared,
    title: String,
    list: List,
    tick: Option<Timer>,
}

impl Jobs {
    /// The open conversation's jobs.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::jobs::TITLE);
        Self {
            app,
            title,
            list: List::new(),
            tick: None,
        }
    }

    fn ticking(&mut self, cx: &mut Cx) {
        if self.tick.is_none() && !self.app.borrow().store.jobs.is_empty() {
            self.tick = Some(cx.after(1000));
        }
    }

    fn stop_job(&mut self, cx: &mut Cx) {
        let mut a = self.app.borrow_mut();
        let Some(job) = a.store.jobs.get(self.list.selected()).cloned() else {
            return;
        };
        let Some(key) = a.store.transcript.as_ref().map(|t| t.key.clone()) else {
            return;
        };
        let frame = json!({"type": "job.stop", "sessionKey": key, "id": job.id});
        a.send(cx, frame.to_string());
        let note = a.tr_with(
            k::jobs::STOPPING,
            darkwire_i18n::args!["label" => job.label.as_str()],
        );
        drop(a);
        cx.toast(&note);
    }
}

/// How long a job has run, on the server's clock.
fn ran(a: &App, started_at_ms: u64) -> String {
    let now = i64::try_from(App::wall_ms())
        .unwrap_or(i64::MAX)
        .saturating_add(a.store.clock_skew);
    let started = i64::try_from(started_at_ms).unwrap_or(i64::MAX);
    duration(u64::try_from(now.saturating_sub(started)).unwrap_or(0))
}

impl Page for Jobs {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "timer"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.ticking(cx);
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if !unwinding(&self.app, cx) {
            self.ticking(cx);
        }
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        c.add(
            Command::action(STOP, a.tr(k::jobs::STOP))
                .keys("enter")
                .chip(6, "square", a.words.stop)
                .enabled(!a.store.jobs.is_empty()),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        if id == STOP {
            self.stop_job(cx);
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        self.list.set_len(self.app.borrow().store.jobs.len());
        self.list.key(key);
        self.ticking(cx);
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if self.tick == Some(timer) {
            self.tick = None;
            self.ticking(cx);
            cx.redraw();
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        if a.store.jobs.is_empty() {
            ui.notice("timer", None, &a.tr(k::jobs::EMPTY), "", &[]);
            return;
        }
        let ran: Vec<String> = a
            .store
            .jobs
            .iter()
            .map(|j| ran(&a, j.started_at_ms))
            .collect();
        let rows: Vec<Row> = a
            .store
            .jobs
            .iter()
            .zip(&ran)
            .map(|(job, ran)| Row::info(&job.label, ran))
            .collect();
        ui.list(&self.list, &rows);
    }
}
