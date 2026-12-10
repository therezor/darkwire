//! Automation: the scheduled jobs, each with when it runs next and how its
//! last run went. Enter reads its runs. A job is made and edited in the
//! settings form; a duplicate is made at once, switched off, as the web
//! makes one.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::{AutomationJob, AutomationJobListResponse, AutomationPayload, RunStatus};
use gh0st_app::prelude::*;
use serde_json::json;

use crate::app::{Failure, KEPT, Shared, cut, encode};
use crate::job;
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::form::Form;
use crate::pages::runs::Runs;
use crate::pages::{failed, status_word, unwinding};

const RUNS: u32 = 1;
const RUN_NOW: u32 = 2;
const TOGGLE: u32 = 3;
const DELETE: u32 = 4;
const REFRESH: u32 = 5;
const NEW: u32 = 6;
const EDIT: u32 = 7;
const DUPLICATE: u32 = 8;

/// A read this page started, with the job's name for the note.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    List,
    Run(String),
    Toggle(String, bool),
    Delete(String),
    /// The job a duplicate is made from, read whole: the list cuts its
    /// message.
    Source,
    /// The duplicate made, by name.
    Copy(String),
}

/// The page.
pub struct Automation {
    app: Shared,
    title: String,
    rows: Option<Result<Vec<AutomationJob>, String>>,
    list: List,
    fetches: Fetches<Req>,
    /// The job the delete dialog was opened for.
    target: Option<AutomationJob>,
}

impl Automation {
    /// Every job.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::automation::TITLE);
        Self {
            app,
            title,
            rows: None,
            list: List::new(),
            fetches: Fetches::default(),
            target: None,
        }
    }

    fn jobs(&self) -> &[AutomationJob] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }

    fn selected(&self) -> Option<AutomationJob> {
        self.jobs().get(self.list.selected()).cloned()
    }

    fn send(&mut self, cx: &mut Cx, req: Req, method: &str, path: &str, body: Option<&str>) {
        let request = self
            .app
            .borrow()
            .request(method, path, body.map(str::as_bytes));
        let Some((addr, request)) = request else {
            return;
        };
        if let Err(e) = self.fetches.start(cx, req.clone(), &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    fn load(&mut self, cx: &mut Cx) {
        self.send(cx, Req::List, "GET", "/api/automation/jobs", None);
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        // The job went in another client: the list says how things stand.
        if req != Req::List && matches!(&result, Ok(r) if r.head.status == 404) {
            return self.load(cx);
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(Failure::Why(why)) if req == Req::List => {
                self.rows = Some(Err(why));
                self.list.set_len(0);
                return cx.redraw();
            }
            Err(failure) => return failed(&self.app, cx, failure),
        };
        let note = |key: &str, name: &str| {
            self.app
                .borrow()
                .tr_with(key, darkwire_i18n::args!["name" => name])
        };
        match req {
            Req::List => {
                self.rows = Some(
                    serde_json::from_slice::<AutomationJobListResponse>(&response.body)
                        .map(|list| list.jobs.into_iter().map(lean).collect())
                        .map_err(|_| self.app.borrow().tr(k::error::UNREADABLE)),
                );
                self.list.set_len(self.jobs().len());
            }
            Req::Run(name) => {
                cx.toast(&note(k::automation::STARTED, &name));
                self.load(cx);
            }
            Req::Toggle(name, on) => {
                let key = if on {
                    k::automation::ON
                } else {
                    k::automation::OFF
                };
                cx.toast(&note(key, &name));
                if let Ok(job) = serde_json::from_slice::<AutomationJob>(&response.body)
                    && let Some(Ok(rows)) = &mut self.rows
                    && let Some(row) = rows.iter_mut().find(|r| r.id == job.id)
                {
                    *row = lean(job);
                }
            }
            Req::Delete(name) => {
                cx.toast(&note(k::automation::DELETED, &name));
                self.load(cx);
            }
            Req::Source => {
                let Ok(source) = serde_json::from_slice::<AutomationJob>(&response.body) else {
                    return;
                };
                let name = note(k::automation::COPY_OF, &source.name);
                let mut copy = job::editable(&source);
                copy["name"] = json!(name);
                // Off, whatever the original was: two jobs on one schedule is
                // rarely what a copy is for.
                copy["enabled"] = json!(false);
                let body = copy.to_string();
                self.send(
                    cx,
                    Req::Copy(name),
                    "POST",
                    "/api/automation/jobs",
                    Some(&body),
                );
            }
            Req::Copy(name) => {
                cx.toast(&note(k::automation::COPIED, &name));
                self.load(cx);
            }
        }
        cx.redraw();
    }

    /// Whether a duplicate is being made: a second press would make two.
    fn copying(&self) -> bool {
        self.fetches.pending(&Req::Source) || self.fetches.any_where(|r| matches!(r, Req::Copy(_)))
    }

    fn ask_delete(&mut self, cx: &mut Cx) {
        let Some(job) = self.selected() else { return };
        let a = self.app.borrow();
        let line = a.tr_with(
            k::automation::DELETE_LINE,
            darkwire_i18n::args!["name" => job.name.as_str()],
        );
        let dialog = Dialog::confirm(&a.tr(k::automation::DELETE_TITLE), &line)
            .yes(&a.tr(k::sessions::DELETE_YES))
            .hold();
        drop(a);
        self.target = Some(job);
        cx.ask(DELETE, dialog);
    }
}

/// A job as the list keeps it: its message no longer than a row's text.
fn lean(mut job: AutomationJob) -> AutomationJob {
    if let AutomationPayload::Scheduled(payload) = &mut job.payload {
        cut(&mut payload.message, KEPT);
    }
    job
}

/// How a job's last run went, or a clock when it has not run.
fn status_icon(job: &AutomationJob) -> &'static str {
    if job.state.run_count == 0 {
        return "clock";
    }
    run_icon(job.state.last_status)
}

/// A run's icon by how it ended.
pub fn run_icon(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Pending => "timer",
        RunStatus::Ok => "circle-check",
        RunStatus::Error => "circle-x",
        RunStatus::Skipped => "skip-forward",
    }
}

impl Page for Automation {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "clock"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.load(cx);
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if !unwinding(&self.app, cx) {
            // A run started from here may have finished.
            self.load(cx);
        }
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let picked = self.selected();
        c.add(
            Command::action(RUNS, a.tr(k::automation::RUNS))
                .keys("enter")
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(RUN_NOW, a.tr(k::automation::RUN_NOW))
                .keys("r")
                .chip(5, "play", a.words.run)
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(NEW, a.tr(k::automation::NEW))
                .keys("n")
                .chip(7, "plus", a.words.new)
                .opens(),
        );
        c.add(
            Command::action(EDIT, a.tr(k::automation::EDIT))
                .keys("i")
                .opens()
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(DUPLICATE, a.tr(k::automation::DUPLICATE))
                .keys("y")
                .enabled(picked.is_some() && !self.copying()),
        );
        let toggle = if picked.as_ref().is_some_and(|j| j.enabled) {
            k::automation::DISABLE
        } else {
            k::automation::ENABLE
        };
        c.add(
            Command::action(TOGGLE, a.tr(toggle))
                .keys("e")
                .enabled(picked.is_some()),
        );
        c.add(Command::action(REFRESH, a.tr(k::sessions::REFRESH)).keys("g"));
        c.add(
            Command::action(DELETE, a.tr(k::sessions::DELETE))
                .keys("d")
                .opens()
                .enabled(picked.is_some()),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        if id == NEW {
            let title = self.app.borrow().tr(k::automation::NEW);
            return cx.push(Form::job(self.app.clone(), &title, None));
        }
        let Some(job) = self.selected() else {
            if id == REFRESH {
                self.load(cx);
            }
            return;
        };
        let path = format!("/api/automation/jobs/{}", encode(&job.id));
        match id {
            RUNS => cx.push(Runs::new(self.app.clone(), &job.id, &job.name)),
            // A second would cancel the first: it runs, and is told as a failure.
            RUN_NOW if self.fetches.pending(&Req::Run(job.name.clone())) => {}
            RUN_NOW => {
                let path = format!("{path}/run");
                self.send(cx, Req::Run(job.name), "POST", &path, None);
            }
            TOGGLE => {
                let body = json!({"enabled": !job.enabled}).to_string();
                let req = Req::Toggle(job.name, !job.enabled);
                self.send(cx, req, "PATCH", &path, Some(&body));
            }
            REFRESH => self.load(cx),
            DELETE => self.ask_delete(cx),
            EDIT => cx.push(Form::job(self.app.clone(), &job.name, Some(job.id))),
            DUPLICATE => self.send(cx, Req::Source, "GET", &path, None),
            _ => {}
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let target = self.target.take();
        if id == DELETE
            && matches!(answer, Answer::Yes(_))
            && let Some(job) = target
        {
            let path = format!("/api/automation/jobs/{}", encode(&job.id));
            self.send(cx, Req::Delete(job.name), "DELETE", &path, None);
        }
    }

    fn key(&mut self, key: Key, _: &mut Cx) {
        self.list.set_len(self.jobs().len());
        self.list.key(key);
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

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let jobs = match &self.rows {
            None => return ui.notice("clock", None, &a.tr(k::automation::LOADING), "", &[]),
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::automation::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                );
                return ui.notice("triangle-alert", None, &text, "", &[]);
            }
            Some(Ok(rows)) if rows.is_empty() => {
                return ui.notice(
                    "clock",
                    None,
                    &a.tr(k::automation::EMPTY),
                    &a.tr(k::automation::EMPTY_NOTE),
                    &[],
                );
            }
            Some(Ok(rows)) => rows,
        };
        let now = a.server_ms();
        let when: Vec<String> = jobs
            .iter()
            .map(|j| {
                if !j.enabled {
                    a.tr(k::automation::DISABLED)
                } else if j.state.next_run_at_ms == 0 {
                    a.tr(k::automation::NOT_SCHEDULED)
                } else {
                    a.until(now, j.state.next_run_at_ms)
                }
            })
            .collect();
        let rows: Vec<Row> = jobs
            .iter()
            .zip(&when)
            .map(|(j, when)| Row::info(&j.name, when).icon(status_icon(j)))
            .collect();
        ui.list(&self.list, &rows);
    }
}
