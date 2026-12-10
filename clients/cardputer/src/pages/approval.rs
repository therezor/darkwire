//! An approval: what the call wants to do, whole, and Once, Session or Deny.

use std::cell::{Cell, RefCell};

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::CallResponse;
use darkwire_protocol::tools::ToolRisk;
use gh0st_app::prelude::*;

use crate::app::{App, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::status_word;
use crate::render::wrap::wrap;

const ONCE: u32 = 1;
const SESSION: u32 = 2;
const DENY: u32 = 3;

/// The most of a call's arguments read for reading on screen, in characters.
const READ_CHARS: u32 = 32 * 1024;

/// The approval page.
pub struct Approval {
    app: Shared,
    title: String,
    /// The call it was opened for.
    call: Option<String>,
    /// The whole arguments, once read.
    whole: Option<String>,
    fetches: Fetches<()>,
    tick: Option<Timer>,
    first: Cell<usize>,
    visible: Cell<usize>,
    /// Wrapped body lines, by width.
    wrapped: RefCell<(i32, Vec<String>)>,
}

impl Approval {
    /// The page for the approval `app` holds.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::approval::TITLE);
        Self {
            app,
            title,
            call: None,
            whole: None,
            fetches: Fetches::default(),
            tick: None,
            first: Cell::new(0),
            visible: Cell::new(1),
            wrapped: RefCell::new((0, Vec::new())),
        }
    }

    /// Whether the call it shows still waits.
    fn live(&self, a: &App) -> bool {
        a.store
            .prompt
            .as_ref()
            .is_some_and(|p| Some(&p.call) == self.call.as_ref())
            && left(a).is_some_and(|s| s > 0)
    }

    fn reply(&mut self, cx: &mut Cx, approved: bool, scope: &str) {
        let mut a = self.app.borrow_mut();
        if !self.live(&a) {
            return;
        }
        let Some(call) = self.call.clone() else {
            return;
        };
        let frame = serde_json::json!({"type": "tool.approve", "callId": call, "approved": approved, "scope": scope});
        a.send(cx, frame.to_string());
        a.store.prompt = None;
        drop(a);
        cx.back();
    }

    fn body(&self, a: &App) -> String {
        let Some(p) = &a.store.prompt else {
            return String::new();
        };
        let mut out = String::new();
        if let Some(argv) = &p.argv {
            out.push_str(&a.tr(k::approval::COMMAND));
            out.push_str(":\n$ ");
            out.push_str(&argv.join(" "));
            out.push_str("\n\n");
        }
        match &self.whole {
            Some(whole) => out.push_str(whole),
            None => out.push_str(&serde_json::to_string_pretty(&p.args).unwrap_or_default()),
        }
        out
    }

    fn done(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        if let Ok(r) = result
            && (200..300).contains(&r.head.status)
            && let Ok(call) = serde_json::from_slice::<CallResponse>(&r.body)
        {
            let mut whole = String::new();
            if !call.clipped.is_empty() {
                // Still longer than a screen can page through: say how much.
                let a = self.app.borrow();
                let total = call.total.map_or_else(|| "?".to_owned(), |t| t.to_string());
                let args = darkwire_i18n::args!["shown" => i64::from(READ_CHARS), "total" => total];
                whole.push_str(&a.tr_with(k::call::SHOWN, args));
                whole.push_str("\n\n");
            }
            whole.push_str(&serde_json::to_string_pretty(&call.value).unwrap_or_default());
            self.whole = Some(whole);
            self.wrapped.borrow_mut().0 = 0;
        }
        cx.redraw();
    }
}

impl Page for Approval {
    fn title(&self) -> &str {
        &self.title
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        let request = {
            let mut a = self.app.borrow_mut();
            a.approval_open = true;
            a.depth += 1;
            let Some(p) = a.store.prompt.clone() else {
                return;
            };
            self.call = Some(p.call.clone());
            let key = a
                .store
                .transcript
                .as_ref()
                .map(|t| t.key.clone())
                .unwrap_or_default();
            let mut path = format!(
                "/api/sessions/{}/calls/{}?turnId={}&part=args&clip={READ_CHARS}",
                encode(&key),
                encode(&p.call),
                encode(&p.turn)
            );
            if let Some(scope) = &p.scope {
                path.push_str("&scope=");
                path.push_str(&encode(scope));
            }
            p.clipped.then(|| a.request("GET", &path, None)).flatten()
        };
        if let Some((addr, request)) = request {
            let _ = self.fetches.start(cx, (), &addr, request);
        }
        self.tick = Some(cx.after(1000));
    }

    fn stop(&mut self, _: &mut Cx) {
        let mut a = self.app.borrow_mut();
        a.approval_open = false;
        a.depth -= 1;
    }

    fn bars(&self) -> Bars {
        let a = self.app.borrow();
        let off = !self.live(&a);
        let w = a.words;
        // Deny is held, as a loss is: X is Down on a page that is not typing,
        // so no letter could carry it.
        Bars::top()
            .chip(5, Chip::new("check", w.once).runs(ONCE).disabled(off))
            .chip(
                6,
                Chip::new("check-check", w.session)
                    .runs(SESSION)
                    .disabled(off),
            )
            .chip(
                7,
                Chip::new("x", w.deny)
                    .runs(DENY)
                    .danger()
                    .hold()
                    .disabled(off),
            )
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let live = self.live(&a);
        c.add(
            Command::action(ONCE, a.tr(k::approval::ONCE))
                .keys("o")
                .enabled(live),
        );
        c.add(
            Command::action(SESSION, a.tr(k::approval::SESSION))
                .keys("s")
                .enabled(live),
        );
        c.add(
            Command::action(DENY, a.tr(k::approval::DENY))
                .confirm()
                .enabled(live),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            ONCE => self.reply(cx, true, "once"),
            SESSION => self.reply(cx, true, "session"),
            DENY => self.reply(cx, false, "once"),
            _ => {}
        }
    }

    fn key(&mut self, key: Key, _: &mut Cx) {
        let max = self
            .wrapped
            .borrow()
            .1
            .len()
            .saturating_sub(self.visible.get());
        let first = self.first.get();
        match key {
            Key::Up => self.first.set(first.saturating_sub(1)),
            Key::Down => self.first.set((first + 1).min(max)),
            _ => {}
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if self.tick == Some(timer) {
            let live = self.live(&self.app.borrow());
            self.tick = live.then(|| cx.after(1000));
        } else if let Some(((), result)) = self.fetches.timer(timer, cx) {
            self.done(cx, result);
        }
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some(((), result)) = self.fetches.ready(watch, cx) {
            self.done(cx, result);
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let Some(p) = &a.store.prompt else {
            ui.notice("check", None, &a.tr(k::approval::EXPIRED), "", &[]);
            return;
        };
        let risk = a.tr(match p.risk {
            ToolRisk::Safe => k::approval::risk::SAFE,
            ToolRisk::Write => k::approval::risk::WRITE,
            ToolRisk::Exec => k::approval::risk::EXEC,
            ToolRisk::Network => k::approval::risk::NETWORK,
        });
        let left = match left(&a) {
            Some(s) if s > 0 => a.tr_with(k::approval::LEFT, darkwire_i18n::args!["seconds" => s]),
            _ => a.tr(k::approval::EXPIRED),
        };
        let tone = if matches!(p.risk, ToolRisk::Safe) {
            Tone::Info
        } else {
            Tone::Warning
        };
        ui.header(&Header::new(&p.name).meta(&left).tag(&risk, tone));
        let theme = *ui.theme();
        let area = ui.rest();
        let width = area.w - theme.m.margin * 2 - theme.m.scrollbar_w;
        {
            let mut wrapped = self.wrapped.borrow_mut();
            if wrapped.0 != width {
                let body = self.body(&a);
                let lines = wrap(theme.f.mono, &body, width)
                    .into_iter()
                    .map(|r| body[r].to_owned())
                    .collect();
                *wrapped = (width, lines);
            }
        }
        let wrapped = self.wrapped.borrow();
        let line_h = theme.m.line_h;
        let visible = usize::try_from((area.h / line_h).max(1)).unwrap_or(1);
        self.visible.set(visible);
        let first = self
            .first
            .get()
            .min(wrapped.1.len().saturating_sub(visible));
        let baseline = i32::midpoint(line_h, theme.f.mono.cap());
        let canvas = ui.canvas();
        for (i, line) in wrapped.1.iter().skip(first).take(visible).enumerate() {
            let y = area.y + i32::try_from(i).unwrap_or(0) * line_h + baseline;
            theme
                .f
                .mono
                .draw(canvas, area.x + theme.m.margin, y, line, theme.c.fg);
        }
        let track = gh0st_app::gfx::Rect::new(
            area.x + area.w - theme.m.scrollbar_w - 2,
            area.y,
            theme.m.scrollbar_w,
            area.h,
        );
        gh0st_app::gfx::widgets::scrollbar(canvas, &theme, track, first, visible, wrapped.1.len());
    }
}

/// Seconds left, by the server's clock.
fn left(a: &App) -> Option<i64> {
    let p = a.store.prompt.as_ref()?;
    let now = i64::try_from(App::wall_ms()).unwrap_or(0) + a.store.clock_skew;
    Some((i64::try_from(p.expires_at_ms).unwrap_or(0) - now) / 1000)
}
