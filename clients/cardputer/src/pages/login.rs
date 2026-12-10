//! Signing in to a server: a username and a password, for a token kept in
//! the keyring.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::SetupStatusResponse;
use gh0st_app::prelude::*;

use crate::app::{Shared, keys};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;

const USER: u32 = 1;
const PASSWORD: u32 = 2;
const SIGN_IN: u32 = 3;

/// The cookie the server signs in with.
const COOKIE: &str = "darkwire_session";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Req {
    Setup,
    Login,
}

/// The sign-in page.
pub struct Login {
    app: Shared,
    title: String,
    list: List,
    user: String,
    /// Held only until the request is written.
    password: String,
    fetches: Fetches<Req>,
    /// The server has no account yet.
    unclaimed: bool,
    error: Option<String>,
}

impl Login {
    /// The page over `app`.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::login::TITLE);
        Self {
            app,
            title,
            list: List::new(),
            user: String::new(),
            password: String::new(),
            fetches: Fetches::default(),
            unclaimed: false,
            error: None,
        }
    }

    fn send(&mut self, cx: &mut Cx) {
        if self.user.is_empty() || self.password.is_empty() || self.fetches.any() {
            return;
        }
        let body =
            serde_json::json!({ "username": self.user, "password": self.password }).to_string();
        self.password.clear();
        let request = self
            .app
            .borrow()
            .request("POST", "/api/auth/login", Some(body.as_bytes()));
        let Some((addr, request)) = request else {
            return;
        };
        self.error = None;
        let busy = self.app.borrow().tr(k::login::SIGNING_IN);
        cx.busy(&busy);
        if let Err(e) = self.fetches.start(cx, Req::Login, &addr, request) {
            self.done(cx, Req::Login, Err(e));
        }
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        if req == Req::Setup {
            self.unclaimed = result
                .ok()
                .and_then(|r| serde_json::from_slice::<SetupStatusResponse>(&r.body).ok())
                .is_some_and(|s| s.required);
            cx.redraw();
            return;
        }
        cx.idle();
        let a = self.app.borrow();
        let outcome = match result {
            Ok(r) if (200..300).contains(&r.head.status) => r
                .head
                .cookie(COOKIE)
                .map(str::to_owned)
                .ok_or_else(|| a.tr(k::error::UNREADABLE)),
            Ok(r) if r.head.status == 401 => Err(a.tr(k::login::WRONG)),
            Ok(r) if r.head.status == 429 => Err(a.tr(k::login::THROTTLED)),
            Ok(r) => Err(a.tr_with(
                k::login::FAILED,
                darkwire_i18n::args!["reason" => a.status_error(&r)],
            )),
            Err(e) => Err(a.tr_with(
                k::login::FAILED,
                darkwire_i18n::args!["reason" => a.net_error(&e)],
            )),
        };
        drop(a);
        match outcome {
            Ok(token) => {
                cx.settings().set_str(keys::USER, &self.user);
                let mut a = self.app.borrow_mut();
                if let Some(server) = a.server.as_ref().map(ToString::to_string) {
                    a.vault.store(&server, &token);
                }
                a.token = Some(token);
                drop(a);
                cx.back();
            }
            Err(why) => {
                self.error = Some(why);
                cx.redraw();
            }
        }
    }
}

impl Page for Login {
    fn title(&self) -> &str {
        &self.title
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.user = cx
            .settings()
            .get_str(keys::USER)
            .unwrap_or_default()
            .to_owned();
        let request = self.app.borrow().request("GET", "/api/setup", None);
        if let Some((addr, request)) = request {
            let _ = self.fetches.start(cx, Req::Setup, &addr, request);
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let Answer::Yes(mut text) = answer else {
            return;
        };
        match id {
            USER => {
                text.trim().clone_into(&mut self.user);
                if self.password.is_empty() {
                    let dialog = Dialog::password(&self.app.borrow().tr(k::login::PASSWORD));
                    cx.ask(PASSWORD, dialog);
                }
            }
            PASSWORD => {
                self.password = std::mem::take(&mut text);
                self.send(cx);
            }
            _ => {}
        }
        text.clear();
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        self.list.set_len(3);
        match self.list.key(key) {
            Some(Action::Open(0)) => {
                let dialog =
                    Dialog::text(&self.app.borrow().tr(k::login::USERNAME), "").value(&self.user);
                cx.ask(USER, dialog);
            }
            Some(Action::Open(1)) => {
                let dialog = Dialog::password(&self.app.borrow().tr(k::login::PASSWORD));
                cx.ask(PASSWORD, dialog);
            }
            Some(Action::Open(2)) => self.command(SIGN_IN, Step::Run, cx),
            _ => {}
        }
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        if id == SIGN_IN {
            if self.password.is_empty() {
                let dialog = Dialog::password(&self.app.borrow().tr(k::login::PASSWORD));
                cx.ask(PASSWORD, dialog);
            } else {
                self.send(cx);
            }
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
        if self.unclaimed {
            ui.notice(
                "lock",
                Some(Tone::Warning),
                &a.tr(k::login::UNCLAIMED),
                "",
                &[],
            );
            return;
        }
        let username = a.tr(k::login::USERNAME);
        let password = a.tr(k::login::PASSWORD);
        let sign_in = a.tr(k::login::SIGN_IN);
        let dots = if self.password.is_empty() {
            ""
        } else {
            "••••••"
        };
        let rows = [
            Row::link(&username).value(&self.user).icon("user"),
            Row::link(&password).value(dots).icon("key-round"),
            Row::text(&sign_in).icon("arrow-right"),
        ];
        ui.list(&self.list, &rows);
        if let Some(why) = &self.error {
            ui.note(why);
        }
    }
}
