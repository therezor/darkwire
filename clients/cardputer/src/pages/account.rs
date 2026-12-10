//! Account: the name this server knows the user by, a new password, the
//! zone every schedule and timestamp is read in, and signing out.
//!
//! The password route answers 401 for a wrong current password as well as
//! for a dead session, so a 401 there asks `/api/auth/me` which it was.

use darkwire_i18n::device_keys as k;
use darkwire_i18n::time_zone_names;
use darkwire_protocol::rest::{
    AuthSessionResponse, DEFAULT_USERNAME, PASSWORD_MIN_LENGTH, USERNAME_MAX_LENGTH,
};
use gh0st_app::prelude::*;
use serde_json::{Value, json};

use crate::app::{Failure, Shared, keys};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::pick::{Choice, Pick, Picked};
use crate::pages::{failed, refused, status_word, unwinding};

const PASSWORD: u32 = 1;
const TIMEZONE: u32 = 2;
const SIGN_OUT: u32 = 3;
const NAME: u32 = 10;
const CURRENT: u32 = 11;
const NEW: u32 = 12;
const CONFIRM: u32 = 13;
const FIND: u32 = 14;

/// The rows, in order.
const ROW_NAME: usize = 0;
const ROW_PASSWORD: usize = 1;
const ROW_ZONE: usize = 2;
const ROW_SIGN_OUT: usize = 4;

/// A read this page started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    Me,
    Settings,
    /// The new password, and the name it was set with.
    Password(String),
    /// After a 401 on the password: whether the session still holds.
    Check,
    Zone(String),
}

/// The page.
pub struct Account {
    app: Shared,
    title: String,
    list: List,
    me: Option<Result<AuthSessionResponse, String>>,
    /// `ui.timezone`, once read.
    zone: Option<String>,
    fetches: Fetches<Req>,
    /// A password change in progress: each held only until it is sent.
    name: String,
    current: String,
    new: String,
    /// The zones a search matched, and the one picked.
    zones: Vec<String>,
    picked: Picked,
}

impl Account {
    /// The signed-in user's account.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::account::TITLE);
        Self {
            app,
            title,
            list: List::new(),
            me: None,
            zone: None,
            fetches: Fetches::default(),
            name: String::new(),
            current: String::new(),
            new: String::new(),
            zones: Vec::new(),
            picked: Picked::default(),
        }
    }

    fn username(&self) -> &str {
        match &self.me {
            Some(Ok(me)) => me.username.as_deref().unwrap_or(DEFAULT_USERNAME),
            _ => "",
        }
    }

    fn has_password(&self) -> bool {
        matches!(&self.me, Some(Ok(me)) if me.auth_enabled)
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

    fn forget(&mut self) {
        self.current.clear();
        self.new.clear();
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        if let Req::Password(name) = &req {
            return self.changed(cx, name, result);
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(Failure::Why(why)) if req == Req::Me => {
                self.me = Some(Err(why));
                return cx.redraw();
            }
            Err(Failure::Why(_)) if req == Req::Settings => return,
            Err(failure) => return failed(&self.app, cx, failure),
        };
        match req {
            Req::Me => {
                self.me = Some(
                    serde_json::from_slice::<AuthSessionResponse>(&response.body)
                        .map_err(|_| self.app.borrow().tr(k::error::UNREADABLE)),
                );
                // After the session is known good: two refusals at once would
                // close two pages.
                if self.zone.is_none() {
                    self.send(cx, Req::Settings, "GET", "/api/settings", None);
                }
            }
            // The session holds: the password was the wrong one.
            Req::Check => {
                let wrong = self.app.borrow().tr(k::account::WRONG);
                cx.toast_tone(Tone::Critical, &wrong);
            }
            Req::Settings => {
                self.zone = serde_json::from_slice::<Value>(&response.body)
                    .ok()
                    .and_then(|v| v["config"]["ui"]["timezone"].as_str().map(str::to_owned));
            }
            Req::Zone(zone) => {
                let note = self.app.borrow().tr_with(
                    k::account::ZONE_SET,
                    darkwire_i18n::args!["zone" => zone.as_str()],
                );
                self.zone = Some(zone);
                cx.toast(&note);
            }
            Req::Password(_) => {}
        }
        cx.redraw();
    }

    /// The password route's answer: a 401 may be a wrong password or a dead
    /// session, and 429 is the login throttle.
    fn changed(&mut self, cx: &mut Cx, name: &str, result: Result<Response, NetError>) {
        cx.idle();
        let status = result.as_ref().map_or(0, |r| r.head.status);
        match status {
            401 => return self.send(cx, Req::Check, "GET", "/api/auth/me", None),
            429 => {
                let why = self.app.borrow().tr(k::login::THROTTLED);
                return cx.toast_tone(Tone::Critical, &why);
            }
            _ => {}
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(failure) => return failed(&self.app, cx, failure),
        };
        if !self.app.borrow_mut().adopt(&response) {
            // Every session went with the old password, this one too.
            return refused(&self.app, cx);
        }
        cx.settings().set_str(keys::USER, name);
        let note = self.app.borrow().tr(k::account::CHANGED);
        cx.toast(&note);
        self.send(cx, Req::Me, "GET", "/api/auth/me", None);
    }

    /// The first of the password dialogs: the name, which may change too.
    fn ask_name(&self, cx: &mut Cx, error: Option<&str>) {
        let a = self.app.borrow();
        let mut dialog = Dialog::text(&a.tr(k::account::NAME_TITLE), "")
            .value(if self.name.is_empty() {
                self.username()
            } else {
                &self.name
            })
            .yes(&a.tr(k::account::NEXT));
        if let Some(why) = error {
            dialog = dialog.error(why);
        }
        drop(a);
        cx.ask(NAME, dialog);
    }

    fn ask_new(&self, cx: &mut Cx, error: Option<&str>) {
        let a = self.app.borrow();
        let line = a.tr_with(
            k::account::NEW_LINE,
            darkwire_i18n::args!["min" => PASSWORD_MIN_LENGTH],
        );
        let mut dialog = Dialog::password(&a.tr(k::account::NEW)).line(&line);
        if let Some(why) = error {
            dialog = dialog.error(why);
        }
        drop(a);
        cx.ask(NEW, dialog);
    }

    fn ask_zone(&self, cx: &mut Cx, error: Option<&str>) {
        let a = self.app.borrow();
        let mut dialog = Dialog::text(&a.tr(k::account::TIMEZONE), &a.tr(k::account::FIND_ZONE));
        if let Some(why) = error {
            dialog = dialog.error(why);
        }
        drop(a);
        cx.ask(FIND, dialog);
    }

    /// The zones whose name holds `query`, read as words: `new york` finds
    /// `America/New_York`.
    fn find_zone(&mut self, cx: &mut Cx, query: &str) {
        let wanted = query.trim().to_lowercase().replace('_', " ");
        if wanted.is_empty() {
            return;
        }
        let matches: Vec<String> = time_zone_names()
            .into_iter()
            .filter(|name| name.to_lowercase().replace('_', " ").contains(&wanted))
            .collect();
        match matches.as_slice() {
            [] => {
                let why = self.app.borrow().tr_with(
                    k::account::NO_ZONE,
                    darkwire_i18n::args!["query" => query.trim()],
                );
                self.ask_zone(cx, Some(&why));
            }
            [only] => self.set_zone(cx, only.clone()),
            _ => {
                let current = self.zone.clone().unwrap_or_default();
                let choices = matches
                    .iter()
                    .map(|name| Choice::new(name).current(*name == current))
                    .collect();
                self.zones = matches;
                let title = self.app.borrow().tr(k::account::TIMEZONE);
                cx.push(Pick::new(
                    self.app.clone(),
                    &title,
                    choices,
                    self.picked.clone(),
                ));
            }
        }
    }

    fn set_zone(&mut self, cx: &mut Cx, zone: String) {
        if self.zone.as_deref() == Some(zone.as_str()) {
            return;
        }
        let body = json!({"ui": {"timezone": zone}}).to_string();
        self.send(cx, Req::Zone(zone), "PATCH", "/api/settings", Some(&body));
    }

    fn act(&mut self, cx: &mut Cx, id: u32) {
        match id {
            PASSWORD if self.has_password() => {
                self.name.clear();
                self.ask_name(cx, None);
            }
            TIMEZONE => self.ask_zone(cx, None),
            SIGN_OUT => {
                self.app.borrow_mut().signing_out = true;
                cx.back();
            }
            _ => {}
        }
    }
}

/// A login name the server takes: `[a-z0-9][a-z0-9._-]*`, at most 64.
fn fits_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-_".contains(c))
        && name.len() <= USERNAME_MAX_LENGTH
}

impl Page for Account {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "user"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.send(cx, Req::Me, "GET", "/api/auth/me", None);
    }

    fn stop(&mut self, _: &mut Cx) {
        self.forget();
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if unwinding(&self.app, cx) {
            return;
        }
        if let Some(i) = self.picked.take()
            && let Some(zone) = self.zones.get(i).cloned()
        {
            self.set_zone(cx, zone);
        }
        self.zones = Vec::new();
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        c.add(
            Command::action(PASSWORD, a.tr(k::account::CHANGE_PASSWORD))
                .keys("p")
                .opens()
                .enabled(self.has_password()),
        );
        c.add(
            Command::action(TIMEZONE, a.tr(k::account::TIMEZONE))
                .keys("t")
                .opens()
                .enabled(matches!(self.me, Some(Ok(_)))),
        );
        c.add(Command::action(SIGN_OUT, a.tr(k::account::SIGN_OUT)));
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        self.act(cx, id);
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let Answer::Yes(mut text) = answer else {
            self.forget();
            return;
        };
        match id {
            NAME => {
                // The server folds the case, so this does too.
                let name = text.trim().to_lowercase();
                if fits_name(&name) {
                    self.name = name;
                    let title = self.app.borrow().tr(k::account::CURRENT);
                    cx.ask(CURRENT, Dialog::password(&title));
                } else {
                    self.name = name;
                    let why = self.app.borrow().tr(k::account::BAD_NAME);
                    self.ask_name(cx, Some(&why));
                }
            }
            CURRENT => {
                self.current = std::mem::take(&mut text);
                self.ask_new(cx, None);
            }
            NEW if text.chars().count() < PASSWORD_MIN_LENGTH => {
                let why = self.app.borrow().tr_with(
                    k::account::SHORT,
                    darkwire_i18n::args!["min" => PASSWORD_MIN_LENGTH],
                );
                self.ask_new(cx, Some(&why));
            }
            NEW => {
                self.new = std::mem::take(&mut text);
                let title = self.app.borrow().tr(k::account::CONFIRM);
                cx.ask(CONFIRM, Dialog::password(&title));
            }
            CONFIRM if text != self.new => {
                self.new.clear();
                let why = self.app.borrow().tr(k::account::MISMATCH);
                self.ask_new(cx, Some(&why));
            }
            CONFIRM => {
                let mut body = json!({"password": self.new, "currentPassword": self.current});
                if self.name != self.username() {
                    body["username"] = self.name.clone().into();
                }
                self.forget();
                let busy = self.app.borrow().tr(k::account::CHANGING);
                cx.busy(&busy);
                let name = self.name.clone();
                self.send(
                    cx,
                    Req::Password(name),
                    "POST",
                    "/api/setup/password",
                    Some(&body.to_string()),
                );
            }
            FIND => self.find_zone(cx, &text),
            _ => {}
        }
        text.clear();
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        // The loading and failed notices have no rows to act on.
        if !matches!(self.me, Some(Ok(_))) {
            return;
        }
        self.list.set_len(ROW_SIGN_OUT + 1);
        if let Some(Action::Open(row)) = self.list.key(key) {
            let id = match row {
                ROW_NAME | ROW_PASSWORD => PASSWORD,
                ROW_ZONE => TIMEZONE,
                ROW_SIGN_OUT => SIGN_OUT,
                _ => return,
            };
            self.act(cx, id);
        }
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
        let me = match &self.me {
            None => return ui.notice("user", None, &a.tr(k::account::LOADING), "", &[]),
            Some(Err(why)) => {
                let text = a.tr_with(
                    k::account::FAILED,
                    darkwire_i18n::args!["reason" => why.as_str()],
                );
                return ui.notice("triangle-alert", None, &text, "", &[]);
            }
            Some(Ok(me)) => me,
        };
        let name = a.tr(k::account::NAME);
        let password = a.tr(k::account::CHANGE_PASSWORD);
        let no_password = a.tr(k::account::NO_PASSWORD);
        let zone = a.tr(k::account::TIMEZONE);
        let until = a.tr(k::account::UNTIL);
        let ends = me
            .expires_at_ms
            .map(|at| a.until(a.server_ms(), at))
            .unwrap_or_default();
        let sign_out = a.tr(k::account::SIGN_OUT);
        let mut change = Row::link(&password).icon("key-round");
        if !me.auth_enabled {
            change = change.disabled(&no_password);
        }
        let rows = [
            Row::info(&name, self.username()).icon("user"),
            change,
            Row::link(&zone)
                .value(self.zone.as_deref().unwrap_or(""))
                .icon("globe"),
            Row::info(&until, &ends).icon("clock"),
            Row::text(&sign_out).icon("arrow-right"),
        ];
        ui.list(&self.list, &rows);
    }
}
