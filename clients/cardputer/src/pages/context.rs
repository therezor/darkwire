//! How full the open conversation's window is, and what fills it.
//!
//! Read as totals only (`summary=true`): the section texts are most of the
//! answer, and the device shows the figures.

use darkwire_i18n::device_keys as k;
use darkwire_i18n::format_window_share;
use darkwire_protocol::rest::ContextResponse;
use gh0st_app::prelude::*;

use crate::app::{App, Failure, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::{failed, status_word, unwinding};

const REFRESH: u32 = 1;

/// The sections in the order they reach the model.
const ORDER: [&str; 4] = ["systemPrompt", "tools", "messages", "runtimeBlock"];

/// The sections a provider can cache. The rest is paid again on every step.
const CACHEABLE: [&str; 3] = ["systemPrompt", "tools", "messages"];

/// What fills the window: each section and its tokens, in the order they
/// reach the model, then any the server adds later by name, then what no
/// section accounts for.
pub fn segments<'a>(
    breakdown: impl IntoIterator<Item = (&'a String, &'a f64)>,
    estimated: u64,
) -> Vec<(String, u64)> {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a count, clamped at zero and far under 2^53"
    )]
    let mut out: Vec<(String, u64)> = breakdown
        .into_iter()
        .map(|(key, tokens)| (key.clone(), tokens.max(0.0).round() as u64))
        .collect();
    let rank = |key: &str| ORDER.iter().position(|k| *k == key).unwrap_or(ORDER.len());
    out.sort_by(|a, b| rank(&a.0).cmp(&rank(&b.0)).then_with(|| a.0.cmp(&b.0)));
    let accounted: u64 = out.iter().map(|(_, n)| n).sum();
    if estimated > accounted {
        out.push(("other".to_owned(), estimated - accounted));
    }
    out
}

/// The tokens paid again on every step: the sections a provider cannot
/// cache.
pub fn uncached(segments: &[(String, u64)]) -> u64 {
    segments
        .iter()
        .filter(|(key, _)| !CACHEABLE.contains(&key.as_str()))
        .map(|(_, n)| n)
        .sum()
}

/// The page.
pub struct Context {
    app: Shared,
    title: String,
    key: String,
    /// Read, not there yet (404), or why not.
    read: Option<Result<Option<ContextResponse>, String>>,
    list: List,
    fetches: Fetches<()>,
}

impl Context {
    /// The window of the conversation `key`.
    pub fn new(app: Shared, key: &str) -> Self {
        let title = app.borrow().tr(k::context::TITLE);
        Self {
            app,
            title,
            key: key.to_owned(),
            read: None,
            list: List::stopping(),
            fetches: Fetches::default(),
        }
    }

    fn fetch(&mut self, cx: &mut Cx) {
        if self.fetches.pending(&()) {
            return;
        }
        let path = format!("/api/sessions/{}/context?summary=true", encode(&self.key));
        let request = self.app.borrow().request("GET", &path, None);
        if let Some((addr, request)) = request
            && let Err(e) = self.fetches.start(cx, (), &addr, request)
        {
            self.done(cx, Err(e));
        }
    }

    fn done(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        let missing = matches!(&result, Ok(r) if r.head.status == 404);
        let answer = self.app.borrow().json::<ContextResponse>(result);
        self.read = match answer {
            Ok(c) => {
                let mut a = self.app.borrow_mut();
                if a.store
                    .transcript
                    .as_ref()
                    .is_some_and(|t| t.key == self.key)
                {
                    a.store.context = Some((c.estimated_tokens, c.context_window_tokens));
                }
                Some(Ok(Some(c)))
            }
            Err(_) if missing => Some(Ok(None)),
            Err(Failure::Why(why)) => Some(Err(why)),
            Err(failure) => return failed(&self.app, cx, failure),
        };
        cx.redraw();
    }
}

/// The rows: label, value, and a tone for the ones that warn.
pub fn rows(a: &App, c: &ContextResponse) -> Vec<(String, String, Option<Tone>)> {
    let used = c.estimated_tokens;
    let window = c.context_window_tokens;
    let share = format_window_share(used, window);
    let tone = a
        .words
        .share(used, window)
        .map_or(Tone::Info, |(_, tone)| tone);
    let parts = segments(&c.breakdown, used);
    let mut out = vec![
        (
            a.tr(k::context::USED),
            a.tr_with(
                k::context::OF_WINDOW,
                darkwire_i18n::args!["used" => a.tokens(used), "window" => a.tokens(window)],
            ),
            None,
        ),
        (a.tr(k::context::SHARE), share, Some(tone)),
    ];
    if used > window {
        out.push((
            a.tr(k::context::FREE),
            a.tr(k::context::OVER),
            Some(Tone::Critical),
        ));
    } else {
        out.push((a.tr(k::context::FREE), a.tokens(window - used), None));
    }
    out.push((
        a.tr(k::context::PER_MESSAGE),
        a.tokens(uncached(&parts)),
        None,
    ));
    for (key, tokens) in &parts {
        let label = match key.as_str() {
            "systemPrompt" => a.tr(k::context::labels::SYSTEM_PROMPT),
            "tools" => a.tr(k::context::labels::TOOLS),
            "messages" => a.tr(k::context::labels::MESSAGES),
            "runtimeBlock" => a.tr(k::context::labels::RUNTIME_BLOCK),
            "other" => a.tr(k::context::labels::OTHER),
            _ => key.clone(),
        };
        let value = a.tr_with(
            k::context::PART,
            darkwire_i18n::args![
                "tokens" => a.tokens(*tokens),
                "share" => format_window_share(*tokens, window),
            ],
        );
        out.push((label, value, None));
    }
    out.push((
        a.tr(k::context::COUNT),
        a.tr(if c.measured {
            k::context::MEASURED
        } else {
            k::context::ESTIMATED
        }),
        None,
    ));
    if let Some(agent) = &c.agent_id {
        out.push((a.tr(k::context::AGENT), agent.clone(), None));
    }
    if let Some(asked) = &c.requested_agent_id {
        out.push((
            a.tr(k::context::MISSING),
            asked.clone(),
            Some(Tone::Warning),
        ));
    }
    out
}

impl Page for Context {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "memory-stick"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.fetch(cx);
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        c.add(Command::action(REFRESH, a.tr(k::sessions::REFRESH)).keys("g"));
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        if id == REFRESH {
            self.fetch(cx);
        }
    }

    fn key(&mut self, key: Key, _: &mut Cx) {
        if let Some(Ok(Some(c))) = &self.read {
            let len = rows(&self.app.borrow(), c).len();
            self.list.set_len(len);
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
        match &self.read {
            None => ui.notice("memory-stick", None, &a.tr(k::call::LOADING), "", &[]),
            Some(Ok(None)) => {
                ui.notice(
                    "memory-stick",
                    None,
                    &a.tr(k::context::NOTHING_YET),
                    "",
                    &[],
                );
            }
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::call::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                );
                ui.notice("triangle-alert", None, &text, "", &[]);
            }
            Some(Ok(Some(c))) => {
                let rows = rows(&a, c);
                let rows: Vec<Row> = rows
                    .iter()
                    .map(|(label, value, tone)| match tone {
                        Some(tone) => Row::tag(label, value, *tone),
                        None => Row::info(label, value),
                    })
                    .collect();
                ui.list(&self.list, &rows);
            }
        }
    }
}
