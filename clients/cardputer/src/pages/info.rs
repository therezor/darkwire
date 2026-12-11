//! What one turn cost: its model, tokens and time.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::messages::StopReason;
use darkwire_protocol::rest::{TurnStats, TurnStatsResponse};
use gh0st_app::prelude::*;

use crate::app::{App, Failure, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::{failed, status_word, unwinding};

/// The page.
pub struct Info {
    app: Shared,
    title: String,
    key: String,
    turn: String,
    rows: Option<Result<Vec<(String, String)>, String>>,
    list: List,
    fetches: Fetches<()>,
}

impl Info {
    /// The turn `turn` of the conversation `key`.
    pub fn new(app: Shared, key: &str, turn: &str) -> Self {
        let title = app.borrow().tr(k::info::TITLE);
        Self {
            app,
            title,
            key: key.to_owned(),
            turn: turn.to_owned(),
            rows: None,
            list: List::stopping(),
            fetches: Fetches::default(),
        }
    }

    fn done(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        let answer = self.app.borrow().json::<TurnStatsResponse>(result);
        self.rows = match answer {
            Ok(stats) => {
                let a = self.app.borrow();
                Some(
                    stats
                        .turns
                        .iter()
                        .find(|t| t.turn_id == self.turn)
                        .map(|t| rows(&a, t))
                        .ok_or_else(|| a.tr(k::info::GONE)),
                )
            }
            Err(Failure::Why(why)) => Some(Err(why)),
            Err(failure) => {
                failed(&self.app, cx, failure);
                return;
            }
        };
        cx.redraw();
    }
}

fn rows(a: &App, t: &TurnStats) -> Vec<(String, String)> {
    let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    let seconds = |ms: u64| {
        a.tr_with(
            k::info::SECONDS,
            darkwire_i18n::args!["seconds" => format!("{:.1}", ms_f(ms) / 1000.0)],
        )
    };
    let mut out = vec![
        (a.tr(k::info::MODEL), t.model.clone()),
        (a.tr(k::info::PROVIDER), t.provider.clone()),
        (
            a.tr(k::info::INPUT),
            count(t.usage.prompt_tokens).to_string(),
        ),
        (
            a.tr(k::info::OUTPUT),
            count(t.usage.completion_tokens).to_string(),
        ),
    ];
    if let Some(cached) = t.usage.cached_tokens.filter(|n| *n > 0) {
        out.push((a.tr(k::info::CACHED), count(cached).to_string()));
    }
    if let Some(reasoning) = t.usage.reasoning_tokens.filter(|n| *n > 0) {
        out.push((a.tr(k::info::REASONING), count(reasoning).to_string()));
    }
    let wall = t.ended_at_ms.saturating_sub(t.started_at_ms);
    out.push((a.tr(k::info::TIME), seconds(wall)));
    if let Some(wait) = t.first_token_ms {
        out.push((a.tr(k::info::WAIT), seconds(wait)));
    }
    // Tokens over the time spent making them; the wall clock for turns
    // recorded before that was measured.
    let (made, over) = match (t.generation_tokens, t.generation_ms) {
        (Some(n), Some(ms)) if ms > 0 => (n, ms),
        _ => (t.usage.completion_tokens, wall),
    };
    if over > 0 && made > 0 {
        let rate = ms_f(made) * 1000.0 / ms_f(over);
        out.push((
            a.tr(k::info::SPEED),
            a.tr_with(
                k::info::RATE,
                darkwire_i18n::args!["rate" => format!("{rate:.1}")],
            ),
        ));
    }
    out.push((a.tr(k::info::STEPS), count(t.iterations).to_string()));
    out.push((
        a.tr(k::info::STOPPED),
        a.tr(match t.stop_reason {
            StopReason::Complete => k::info::stop::COMPLETE,
            StopReason::Aborted => k::info::stop::ABORTED,
            StopReason::MaxIterations => k::info::stop::MAX_ITERATIONS,
            StopReason::WallTimeout => k::info::stop::WALL_TIMEOUT,
            StopReason::Error => k::info::stop::ERROR,
        }),
    ));
    if let Some(error) = &t.error {
        out.push((a.tr(k::info::ERROR), error.clone()));
    }
    out
}

/// A count as a float, for a rate shown to one decimal.
#[allow(
    clippy::cast_precision_loss,
    reason = "a count past 2^52 is not a turn's"
)]
fn ms_f(n: u64) -> f64 {
    n as f64
}

impl Page for Info {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "cpu"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        let path = format!(
            "/api/sessions/{}/turns?turnId={}",
            encode(&self.key),
            encode(&self.turn)
        );
        let request = self.app.borrow().request("GET", &path, None);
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
        if let Some(Ok(rows)) = &self.rows {
            self.list.set_len(rows.len());
        }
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
        match &self.rows {
            None => ui.notice("cpu", None, &a.tr(k::call::LOADING), "", &[]),
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::call::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                );
                ui.notice("triangle-alert", None, &text, "", &[]);
            }
            Some(Ok(rows)) => {
                let rows: Vec<Row> = rows.iter().map(|(l, v)| Row::info(l, v)).collect();
                ui.list(&self.list, &rows);
            }
        }
    }
}
