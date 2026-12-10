//! One tool call: what it was asked and what it answered, with strings
//! clipped as the socket clips them. A clipped string opens whole in the
//! reader.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::messages::Clip;
use darkwire_protocol::rest::{CallPart, CallResponse};
use gh0st_app::prelude::*;
use serde_json::Value;

use crate::app::{App, CLIP, Failure, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::pick::{Choice, Pick, Picked};
use crate::pages::reader::Reader;
use crate::pages::run::Run;
use crate::pages::{failed, status_word, unwinding};
use crate::store::{Item, Tool};
use crate::widgets::text_view::TextView;

const READ: u32 = 1;
const REFRESH: u32 = 2;
const RUN: u32 = 3;

/// Where a half stands.
#[derive(Debug, Clone, PartialEq)]
enum Half {
    Loading,
    Got(Value, Vec<Clip>),
    /// Not there yet: a result is stored when its step ends.
    Missing,
    Failed(String),
}

/// The call page.
pub struct Call {
    app: Shared,
    title: String,
    /// The conversation, the call and the turn it ran in.
    key: String,
    id: String,
    turn: String,
    scope: Option<String>,
    args: Half,
    result: Half,
    /// Whether it failed, once it answered.
    ok: Option<bool>,
    fetches: Fetches<CallPart>,
    tick: Option<Timer>,
    picked: Picked,
    view: TextView,
}

impl Call {
    /// The page for `tool`, which ran in `turn` of the conversation `key`.
    pub fn new(app: Shared, key: &str, turn: &str, tool: &Tool) -> Self {
        Self {
            app,
            title: tool.name.clone(),
            key: key.to_owned(),
            id: tool.call.clone(),
            turn: tool.turn.clone().unwrap_or_else(|| turn.to_owned()),
            scope: tool.scope.clone(),
            args: Half::Loading,
            result: Half::Loading,
            ok: tool.result.as_ref().map(|(ok, _)| *ok),
            fetches: Fetches::default(),
            tick: None,
            picked: Picked::default(),
            view: TextView::new(),
        }
    }

    /// The route for one half, its query begun.
    fn base(&self, part: CallPart) -> String {
        let part = match part {
            CallPart::Args => "args",
            CallPart::Result => "result",
        };
        let mut base = format!(
            "/api/sessions/{}/calls/{}?turnId={}&part={part}",
            encode(&self.key),
            encode(&self.id),
            encode(&self.turn)
        );
        if let Some(scope) = &self.scope {
            base.push_str("&scope=");
            base.push_str(&encode(scope));
        }
        base
    }

    fn fetch(&mut self, cx: &mut Cx, part: CallPart) {
        if self.fetches.pending(&part) {
            return;
        }
        let path = format!("{}&clip={CLIP}", self.base(part));
        let request = self.app.borrow().request("GET", &path, None);
        let Some((addr, request)) = request else {
            return;
        };
        if let Err(e) = self.fetches.start(cx, part, &addr, request) {
            self.done(cx, part, Err(e));
        }
    }

    fn done(&mut self, cx: &mut Cx, part: CallPart, result: Result<Response, NetError>) {
        let missing = matches!(&result, Ok(r) if r.head.status == 404);
        let answer = self.app.borrow().json::<CallResponse>(result);
        let half = match answer {
            Ok(call) => Half::Got(call.value, call.clipped),
            Err(_) if missing => Half::Missing,
            Err(Failure::Why(why)) => Half::Failed(why),
            Err(failure) => {
                failed(&self.app, cx, failure);
                return;
            }
        };
        match part {
            CallPart::Args => self.args = half,
            CallPart::Result => self.result = half,
        }
        self.show();
        cx.redraw();
    }

    /// Every clipped string, by half.
    fn clips(&self) -> Vec<(CallPart, Clip)> {
        let mut out = Vec::new();
        for (part, half) in [
            (CallPart::Args, &self.args),
            (CallPart::Result, &self.result),
        ] {
            if let Half::Got(_, clips) = half {
                out.extend(clips.iter().map(|c| (part, c.clone())));
            }
        }
        out
    }

    fn show(&mut self) {
        let a = self.app.borrow();
        let mut out = String::new();
        for (part, clip) in self.clips() {
            out.push_str(&a.tr_with(
                k::call::CLIPPED,
                darkwire_i18n::args![
                    "path" => label(&a, part, &clip.path),
                    "chars" => i64::try_from(clip.chars).unwrap_or(i64::MAX)
                ],
            ));
            out.push('\n');
        }
        for (heading, half) in [(k::call::ARGS, &self.args), (k::call::RESULT, &self.result)] {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&a.tr(heading));
            out.push('\n');
            match half {
                Half::Loading => out.push_str(&a.tr(k::call::LOADING)),
                Half::Missing => out.push_str(&a.tr(k::call::NONE)),
                Half::Failed(why) => out.push_str(&a.tr_with(
                    k::call::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                )),
                // A result is text the tool wrote: shown as it is, not quoted.
                Half::Got(Value::String(text), _) => out.push_str(text),
                Half::Got(value, _) => {
                    out.push_str(&serde_json::to_string_pretty(value).unwrap_or_default());
                }
            }
            out.push('\n');
        }
        drop(a);
        self.view.set(out);
    }

    fn read(&mut self, cx: &mut Cx, i: usize) {
        let Some((part, clip)) = self.clips().into_iter().nth(i) else {
            return;
        };
        let a = self.app.borrow();
        let title = label(&a, part, &clip.path);
        drop(a);
        let reader = Reader::new(self.app.clone(), &title, &self.base(part), &clip.path);
        cx.push(reader);
    }

    fn choose(&mut self, cx: &mut Cx) {
        let clips = self.clips();
        if clips.len() < 2 {
            self.read(cx, 0);
            return;
        }
        let a = self.app.borrow();
        let choices = clips
            .iter()
            .map(|(part, c)| {
                Choice::new(label(&a, *part, &c.path)).hint(a.tr_with(
                    k::call::CHARS,
                    darkwire_i18n::args!["chars" => i64::try_from(c.chars).unwrap_or(i64::MAX)],
                ))
            })
            .collect();
        let pick = Pick::new(
            self.app.clone(),
            &a.tr(k::call::READ),
            choices,
            self.picked.clone(),
        );
        drop(a);
        cx.push(pick);
    }

    /// The call as the store has it now: whether it answered.
    fn answered(&self, a: &App) -> Option<bool> {
        self.tool(a)?.result.as_ref().map(|(ok, _)| *ok)
    }

    /// The conversation a subagent ran in: the one this call started, once
    /// known, or the one a subagent's own call ran in.
    fn child(&self, a: &App) -> Option<String> {
        self.tool(a)
            .and_then(|t| t.child.clone())
            .or_else(|| self.scope.clone())
    }

    fn tool<'a>(&self, a: &'a App) -> Option<&'a Tool> {
        a.store
            .transcript
            .as_ref()?
            .entries()
            .find_map(|e| match &e.item {
                Item::Tool(t)
                    if t.call == self.id
                        && t.turn.as_ref().or(e.turn.as_ref()) == Some(&self.turn) =>
                {
                    Some(t)
                }
                _ => None,
            })
    }
}

/// A clipped string's name: its half, and its path when it is inside one.
fn label(a: &App, part: CallPart, path: &str) -> String {
    let half = a.tr(match part {
        CallPart::Args => k::call::ARGS,
        CallPart::Result => k::call::RESULT,
    });
    if path.is_empty() {
        half
    } else {
        format!("{half} {path}")
    }
}

impl Page for Call {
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
        self.show();
        self.fetch(cx, CallPart::Args);
        self.fetch(cx, CallPart::Result);
        if self.ok.is_none() {
            // Still running: look for its answer once a second until it
            // lands or the turn ends.
            self.tick = Some(cx.after(1000));
        }
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if unwinding(&self.app, cx) {
            return;
        }
        if let Some(i) = self.picked.take() {
            self.read(cx, i);
        }
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        c.add(
            Command::action(READ, a.tr(k::call::READ))
                .keys("enter")
                .enabled(!self.clips().is_empty()),
        );
        c.add(Command::action(REFRESH, a.tr(k::sessions::REFRESH)).keys("g"));
        c.add(
            Command::action(RUN, a.tr(k::call::RUN))
                .keys("o")
                .enabled(self.child(&a).is_some()),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            READ => self.choose(cx),
            REFRESH => {
                self.fetch(cx, CallPart::Args);
                self.fetch(cx, CallPart::Result);
            }
            RUN => {
                let child = self.child(&self.app.borrow());
                if let Some(child) = child {
                    cx.push(Run::new(self.app.clone(), &self.title, &child));
                }
            }
            _ => {}
        }
    }

    fn key(&mut self, key: Key, _: &mut Cx) {
        self.view.key(key);
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if self.tick == Some(timer) {
            self.tick = None;
            let (answered, running) = {
                let a = self.app.borrow();
                (self.answered(&a), a.store.busy)
            };
            if answered.is_some() || !running {
                self.ok = answered.or(self.ok);
                self.fetch(cx, CallPart::Result);
            } else {
                self.tick = Some(cx.after(1000));
            }
        } else if let Some((part, result)) = self.fetches.timer(timer, cx) {
            self.done(cx, part, result);
        }
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some((part, result)) = self.fetches.ready(watch, cx) {
            self.done(cx, part, result);
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let (word, tone) = match self.ok {
            None => (a.tr(k::chat::RUNNING), Tone::Info),
            Some(false) => (a.tr(k::chat::TOOL_FAILED), Tone::Critical),
            Some(true) => (a.tr(k::call::DONE), Tone::Ok),
        };
        ui.header(&Header::new(&self.title).tag(&word, tone));
        drop(a);
        let mono = ui.theme().f.mono;
        self.view.draw(ui, mono);
    }
}
