//! One job's runs, newest first, a page at a time. Enter reads a run's
//! answer; the chat it ran in opens from here.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::AutomationRunListResponse;
use darkwire_protocol::{AutomationRun, RunStatus};
use gh0st_app::prelude::*;

use crate::app::{App, Failure, KEPT, Shared, cut, duration, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::automation::run_icon;
use crate::pages::detail::Detail;
use crate::pages::{ask_open, failed, opened, unwinding};

const READ: u32 = 1;
const OPEN_CHAT: u32 = 2;
const REFRESH: u32 = 3;

/// Runs read at a time. The server clips each long answer, so ten fit one
/// read.
const PAGE: u32 = 10;

/// The UTF-16 units the server keeps of a run's text. Below [`KEPT`] by
/// room for its "characters truncated" marker, so a clipped answer in ASCII
/// keeps its end here too.
pub const CLIP: usize = KEPT - 128;

/// Cuts `run`'s answer and error to what the list keeps. True when part of
/// the run is not here, cut now or clipped by the server.
pub fn keep(run: &mut AutomationRun) -> bool {
    let output = run.output.as_mut().is_some_and(|o| cut(o, KEPT));
    let error = run.error.as_mut().is_some_and(|e| cut(e, KEPT));
    output || error || !run.clipped.is_empty()
}

/// A read this page started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    List,
    /// The page after this cursor.
    More(String),
    Open,
}

/// A run as the list keeps it, and whether its answer was cut to fit.
struct Kept {
    run: AutomationRun,
    cut: bool,
}

/// The page.
pub struct Runs {
    app: Shared,
    title: String,
    job: String,
    rows: Option<Result<Vec<Kept>, String>>,
    more: Option<String>,
    list: List,
    fetches: Fetches<Req>,
}

impl Runs {
    /// The runs of the job `id`, called `name`.
    pub fn new(app: Shared, id: &str, name: &str) -> Self {
        Self {
            app,
            title: name.to_owned(),
            job: id.to_owned(),
            rows: None,
            more: None,
            list: List::new(),
            fetches: Fetches::default(),
        }
    }

    fn runs(&self) -> &[Kept] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }

    fn selected(&self) -> Option<&Kept> {
        self.runs().get(self.list.selected())
    }

    fn send(&mut self, cx: &mut Cx, req: &Req, cursor: Option<&str>) {
        let mut path = format!(
            "/api/automation/jobs/{}/runs?limit={PAGE}&clip={CLIP}",
            encode(&self.job)
        );
        if let Some(cursor) = cursor {
            path.push_str("&cursor=");
            path.push_str(&encode(cursor));
        }
        let request = self.app.borrow().request("GET", &path, None);
        let Some((addr, request)) = request else {
            return;
        };
        if let Err(e) = self.fetches.start(cx, req.clone(), &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    fn load(&mut self, cx: &mut Cx) {
        self.fetches.cancel_where(cx, |r| matches!(r, Req::More(_)));
        self.send(cx, &Req::List, None);
    }

    fn load_more(&mut self, cx: &mut Cx) {
        let Some(cursor) = self.more.clone() else {
            return;
        };
        let req = Req::More(cursor.clone());
        if !self.fetches.pending(&Req::List) && !self.fetches.pending(&req) {
            self.send(cx, &req, Some(&cursor));
        }
    }

    fn done(&mut self, cx: &mut Cx, req: &Req, result: Result<Response, NetError>) {
        if *req == Req::Open {
            return opened(&self.app, cx, result);
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(Failure::Why(why)) if *req == Req::List => {
                self.rows = Some(Err(why));
                self.list.set_len(0);
                return cx.redraw();
            }
            Err(failure) => return failed(&self.app, cx, failure),
        };
        let Ok(page) = serde_json::from_slice::<AutomationRunListResponse>(&response.body) else {
            if *req == Req::List {
                self.rows = Some(Err(self.app.borrow().tr(k::error::UNREADABLE)));
                cx.redraw();
            }
            return;
        };
        // A page asked for before the list was read again is stale.
        if let Req::More(cursor) = req
            && self.more.as_ref() != Some(cursor)
        {
            return;
        }
        let rows = page.runs.into_iter().map(|mut run| Kept {
            cut: keep(&mut run),
            run,
        });
        match (&mut self.rows, req) {
            (Some(Ok(held)), Req::More(_)) => held.extend(rows),
            _ => self.rows = Some(Ok(rows.collect())),
        }
        self.more = page.next_cursor;
        self.list.set_len(self.runs().len());
        cx.redraw();
    }

    /// Enter: the run's answer, or why it failed or was skipped.
    fn read(&self, cx: &mut Cx) {
        let Some(kept) = self.selected() else { return };
        let a = self.app.borrow();
        let run = &kept.run;
        let mut meta = a.ago(a.server_ms(), run.started_at_ms);
        if let Some(finished) = run.finished_at_ms {
            meta.push_str(" · ");
            meta.push_str(&duration(finished.saturating_sub(run.started_at_ms)));
        }
        let mut parts: Vec<String> = Vec::new();
        parts.extend(run.error.clone());
        if let Some(reason) = &run.skip_reason {
            parts.push(a.tr_with(
                k::runs::SKIPPED,
                darkwire_i18n::args!["reason" => reason.as_str()],
            ));
        }
        parts.extend(run.output.clone().filter(|o| !o.trim().is_empty()));
        for warning in &run.warnings {
            parts.push(a.tr_with(
                k::runs::WARNING,
                darkwire_i18n::args!["text" => warning.as_str()],
            ));
        }
        if kept.cut {
            parts.push(a.tr(k::runs::CUT));
        }
        let title = ended(&a, run.status);
        drop(a);
        cx.push(Detail::new(
            self.app.clone(),
            &title,
            meta,
            parts.join("\n\n"),
            run.session_key.clone(),
        ));
    }
}

/// How a run ended, as the web words it.
fn ended(a: &App, status: RunStatus) -> String {
    a.tr(match status {
        RunStatus::Pending => k::runs::status::PENDING,
        RunStatus::Ok => k::runs::status::OK,
        RunStatus::Error => k::runs::status::ERROR,
        RunStatus::Skipped => k::runs::status::SKIPPED,
    })
}

impl Page for Runs {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "clock"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        crate::pages::status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.load(cx);
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let picked = self.selected();
        c.add(
            Command::action(READ, a.tr(k::runs::READ))
                .keys("enter")
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(OPEN_CHAT, a.tr(k::notifications::OPEN_CHAT))
                .keys("o")
                .enabled(picked.is_some_and(|k| k.run.session_key.is_some())),
        );
        c.add(Command::action(REFRESH, a.tr(k::sessions::REFRESH)).keys("g"));
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            READ => self.read(cx),
            OPEN_CHAT => {
                if let Some(key) = self.selected().and_then(|k| k.run.session_key.clone()) {
                    ask_open(&self.app, &mut self.fetches, cx, Req::Open, &key);
                }
            }
            REFRESH => self.load(cx),
            _ => {}
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        let len = self.runs().len();
        self.list.set_len(len);
        self.list.key(key);
        if len > 0 && self.list.selected() + 1 == len {
            self.load_more(cx);
        }
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some((req, result)) = self.fetches.ready(watch, cx) {
            self.done(cx, &req, result);
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if let Some((req, result)) = self.fetches.timer(timer, cx) {
            self.done(cx, &req, result);
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let runs = match &self.rows {
            None => return ui.notice("clock", None, &a.tr(k::runs::LOADING), "", &[]),
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::runs::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                );
                return ui.notice("triangle-alert", None, &text, "", &[]);
            }
            Some(Ok(rows)) if rows.is_empty() => {
                return ui.notice("clock", None, &a.tr(k::runs::EMPTY), "", &[]);
            }
            Some(Ok(rows)) => rows,
        };
        let now = a.server_ms();
        let words: Vec<(String, String)> = runs
            .iter()
            .map(|k| (ended(&a, k.run.status), a.ago(now, k.run.started_at_ms)))
            .collect();
        let rows: Vec<Row> = runs
            .iter()
            .zip(&words)
            .map(|(k, (word, when))| Row::info(word, when).icon(run_icon(k.run.status)))
            .collect();
        ui.list(&self.list, &rows);
    }
}
