//! Signing in to a server: a username and a password, for a token kept in
//! the keyring. A server with no password yet is claimed here with the code
//! it printed, and given its first password.
//!
//! The app on this device may need none of it: the server says so when
//! asked who the app is, and Login closes.
//!
//! None of these 401s refuses the app's session, since there is none yet,
//! so each is read here rather than by `App::answer`.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::{AuthSessionResponse, SetupStatusResponse};
use gh0st_app::prelude::*;
use serde_json::json;

use crate::app::{Shared, keys};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::password::Form;

const USER: u32 = 1;
const PASSWORD: u32 = 2;
const SIGN_IN: u32 = 3;
const CODE: u32 = 4;

/// The cookie a claim sets.
const COOKIE: &str = "darkwire_session";

/// How the console prints a code.
const CODE_SHAPE: &str = "XXXX-XXXX-XXXX";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    /// Whether the server lets this app in as it is.
    Me,
    Setup,
    Login,
    Claim,
    /// The first password, and the name it is set with.
    Password(String),
}

/// What the server needs from the person.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    /// A name and its password.
    SignIn,
    /// No password yet: the code from the console.
    Unclaimed,
    /// Claimed with this session: the first password.
    Claimed(String),
}

/// The sign-in page.
pub struct Login {
    app: Shared,
    title: String,
    list: List,
    user: String,
    /// Held only until the request is written.
    password: String,
    code: String,
    form: Form,
    fetches: Fetches<Req>,
    mode: Mode,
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
            code: String::new(),
            form: Form::default(),
            fetches: Fetches::default(),
            mode: Mode::SignIn,
            error: None,
        }
    }

    fn send(&mut self, cx: &mut Cx, req: Req, token: Option<&str>, path: &str, body: &str) {
        let request = self
            .app
            .borrow()
            .request_as(token, "POST", path, Some(body.as_bytes()));
        let Some((addr, request)) = request else {
            return;
        };
        self.error = None;
        let busy = self.app.borrow().tr(match req {
            Req::Claim => k::login::CLAIMING,
            Req::Password(_) => k::login::SETTING_PASSWORD,
            Req::Me | Req::Setup | Req::Login => k::login::SIGNING_IN,
        });
        cx.busy(&busy);
        if let Err(e) = self.fetches.start(cx, req.clone(), &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    fn read_me(&mut self, cx: &mut Cx) {
        let request = self
            .app
            .borrow()
            .request_as(None, "GET", "/api/auth/me", None);
        if let Some((addr, request)) = request {
            let _ = self.fetches.start(cx, Req::Me, &addr, request);
        }
    }

    /// Trusted: in with no token, and nothing to ask.
    fn me_read(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        let trusted = result
            .ok()
            .and_then(|r| serde_json::from_slice::<AuthSessionResponse>(&r.body).ok())
            .is_some_and(|me| me.trusted == Some(true));
        if trusted {
            self.app.borrow_mut().trusted = true;
            cx.back();
        } else {
            self.checked(cx);
        }
    }

    /// The first reads are back: the form is the one to show.
    fn checked(&self, cx: &mut Cx) {
        if !self.fetches.any() {
            cx.idle();
        }
    }

    fn read_setup(&mut self, cx: &mut Cx) {
        let request = self
            .app
            .borrow()
            .request_as(None, "GET", "/api/setup", None);
        if let Some((addr, request)) = request {
            let _ = self.fetches.start(cx, Req::Setup, &addr, request);
        }
    }

    fn sign_in(&mut self, cx: &mut Cx) {
        if self.user.is_empty() || self.password.is_empty() || self.fetches.any() {
            return;
        }
        let body = json!({ "username": self.user, "password": self.password }).to_string();
        self.password.clear();
        self.send(cx, Req::Login, None, "/api/auth/login", &body);
    }

    fn claim(&mut self, cx: &mut Cx) {
        if self.code.is_empty() || self.fetches.any() {
            return;
        }
        let body = json!({ "code": self.code }).to_string();
        self.send(cx, Req::Claim, None, "/api/setup/claim", &body);
    }

    /// Keeps a claim's session in the keyring under its own name until the
    /// password replaces it, or forgets it.
    fn keep_claim(&mut self, token: Option<String>) {
        let mut a = self.app.borrow_mut();
        if let Some(key) = a.claim_key() {
            match &token {
                Some(token) => a.vault.store(&key, token),
                None => a.vault.forget(&key),
            }
        }
        drop(a);
        self.mode = token.map_or(Mode::Unclaimed, Mode::Claimed);
    }

    fn setup_read(&mut self, cx: &mut Cx, result: Result<Response, NetError>) {
        // Said now, not after a sign-in: a refused certificate is no
        // password's fault.
        if let Err(e) = &result {
            self.error = Some(self.app.borrow().net_error(e));
        }
        let required = result
            .ok()
            .and_then(|r| serde_json::from_slice::<SetupStatusResponse>(&r.body).ok())
            .map(|s| s.required);
        match required {
            Some(true) if self.mode == Mode::SignIn => self.mode = Mode::Unclaimed,
            // A password was set from somewhere else.
            Some(false) => {
                if matches!(self.mode, Mode::Claimed(_)) {
                    self.keep_claim(None);
                }
                self.mode = Mode::SignIn;
            }
            _ => {}
        }
        self.checked(cx);
        self.list = List::new();
        cx.redraw();
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        if req == Req::Me {
            return self.me_read(cx, result);
        }
        if req == Req::Setup {
            return self.setup_read(cx, result);
        }
        cx.idle();
        let response = match result {
            Ok(response) => response,
            Err(e) => {
                let why = self.app.borrow().net_error(&e);
                return self.failed(cx, &why);
            }
        };
        let app = self.app.clone();
        let tr = |key: &str| app.borrow().tr(key);
        match (req, response.head.status) {
            (Req::Login, 200..=299) => self.signed_in(cx, &response),
            (Req::Password(name), 200..=299) => {
                self.user = name;
                self.signed_in(cx, &response);
            }
            (Req::Claim, 200..=299) => {
                let Some(token) = response.head.cookie(COOKIE).map(str::to_owned) else {
                    self.error = Some(tr(k::error::UNREADABLE));
                    return cx.redraw();
                };
                self.code.clear();
                self.keep_claim(Some(token));
                self.list = List::new();
                self.form.open(&self.app.borrow(), cx, "", false);
            }
            (Req::Login, 401) => self.error = Some(tr(k::login::WRONG)),
            (Req::Claim, 401) => self.error = Some(tr(k::login::WRONG_CODE)),
            // Claimed meanwhile, from somewhere else.
            (Req::Claim, 400) => {
                self.mode = Mode::SignIn;
                self.list = List::new();
                self.error = Some(tr(k::login::ALREADY_CLAIMED));
            }
            // The claim's session is gone, and only a new code helps.
            (Req::Password(_), 401) => {
                self.keep_claim(None);
                self.list = List::new();
                self.error = Some(tr(k::login::ENDED));
            }
            (_, 429) => self.error = Some(tr(k::login::THROTTLED)),
            // Set meanwhile, or refused: the server's word, and whether a
            // sign-in is what it wants now.
            (Req::Password(_), 400) => {
                self.error = Some(self.app.borrow().status_error(&response));
                self.read_setup(cx);
            }
            _ => {
                let why = self.app.borrow().status_error(&response);
                return self.failed(cx, &why);
            }
        }
        cx.redraw();
    }

    fn failed(&mut self, cx: &mut Cx, why: &str) {
        self.error = Some(
            self.app
                .borrow()
                .tr_with(k::login::FAILED, darkwire_i18n::args!["reason" => why]),
        );
        cx.redraw();
    }

    /// A session issued: the app's from now on.
    fn signed_in(&mut self, cx: &mut Cx, response: &Response) {
        if !self.app.borrow_mut().adopt(response) {
            self.error = Some(self.app.borrow().tr(k::error::UNREADABLE));
            return cx.redraw();
        }
        if matches!(self.mode, Mode::Claimed(_)) {
            self.keep_claim(None);
        }
        cx.settings().set_str(keys::USER, &self.user);
        cx.back();
    }

    fn ask_code(&self, cx: &mut Cx) {
        let title = self.app.borrow().tr(k::login::CODE_TITLE);
        cx.ask(CODE, Dialog::text(&title, CODE_SHAPE).value(&self.code));
    }

    fn ask_password(&self, cx: &mut Cx) {
        let title = self.app.borrow().tr(k::login::PASSWORD);
        cx.ask(PASSWORD, Dialog::password(&title));
    }

    fn act(&mut self, cx: &mut Cx, row: usize) {
        // Keys work for 300 ms before the busy card shows.
        if self.fetches.any() {
            return;
        }
        match (&self.mode, row) {
            (Mode::SignIn, 0) => {
                let title = self.app.borrow().tr(k::login::USERNAME);
                cx.ask(USER, Dialog::text(&title, "").value(&self.user));
            }
            (Mode::SignIn, 1) => self.ask_password(cx),
            (Mode::SignIn, _) if self.password.is_empty() => self.ask_password(cx),
            (Mode::SignIn, _) => self.sign_in(cx),
            (Mode::Unclaimed, 0) => self.ask_code(cx),
            (Mode::Unclaimed, _) if self.code.is_empty() => self.ask_code(cx),
            (Mode::Unclaimed, _) => self.claim(cx),
            (Mode::Claimed(_), _) => self.form.open(&self.app.borrow(), cx, "", false),
        }
    }

    /// The row a command goes to: the last one.
    fn last_row(&self) -> usize {
        match self.mode {
            Mode::SignIn => 2,
            Mode::Unclaimed => 1,
            Mode::Claimed(_) => 0,
        }
    }
}

impl Page for Login {
    fn title(&self) -> &str {
        &self.title
    }

    fn stop(&mut self, _: &mut Cx) {
        self.password.clear();
        self.form.forget();
        self.app.borrow_mut().depth -= 1;
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.user = cx
            .settings()
            .get_str(keys::USER)
            .unwrap_or_default()
            .to_owned();
        let claim = {
            let mut a = self.app.borrow_mut();
            a.claim_key().and_then(|key| a.vault.load(&key))
        };
        if let Some(token) = claim {
            self.mode = Mode::Claimed(token);
        }
        self.read_me(cx);
        self.read_setup(cx);
        // A trusted app never needs the form, so it is not shown while the
        // server may still let the app in.
        if self.fetches.any() {
            let checking = self.app.borrow().tr(k::login::CHECKING);
            cx.busy(&checking);
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let Answer::Yes(mut text) = answer else {
            self.form.forget();
            return;
        };
        if Form::owns(id) {
            let filled = self.form.answer(&self.app.borrow(), cx, id, &mut text);
            if let (Some(filled), Mode::Claimed(token)) = (filled, self.mode.clone()) {
                self.send(
                    cx,
                    Req::Password(filled.name),
                    Some(&token),
                    "/api/setup/password",
                    &filled.body,
                );
            }
        } else {
            match id {
                USER => {
                    text.trim().clone_into(&mut self.user);
                    if self.password.is_empty() {
                        self.ask_password(cx);
                    }
                }
                PASSWORD => {
                    self.password = std::mem::take(&mut text);
                    self.sign_in(cx);
                }
                CODE => {
                    text.trim().clone_into(&mut self.code);
                    self.claim(cx);
                }
                _ => {}
            }
        }
        text.clear();
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        self.list.set_len(self.last_row() + 1);
        if let Some(Action::Open(row)) = self.list.key(key) {
            self.act(cx, row);
        }
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let label = match self.mode {
            Mode::SignIn => k::login::SIGN_IN,
            Mode::Unclaimed => k::login::CLAIM,
            Mode::Claimed(_) => k::login::SET_PASSWORD,
        };
        c.add(Command::action(SIGN_IN, a.tr(label)));
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        if id == SIGN_IN {
            self.act(cx, self.last_row());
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
        let note = match self.mode {
            Mode::SignIn => {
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
                None
            }
            Mode::Unclaimed => {
                let code = a.tr(k::login::CODE);
                let claim = a.tr(k::login::CLAIM);
                let rows = [
                    Row::link(&code).value(&self.code).icon("lock"),
                    Row::text(&claim).icon("arrow-right"),
                ];
                ui.list(&self.list, &rows);
                Some(a.tr(k::login::UNCLAIMED))
            }
            Mode::Claimed(_) => {
                let set = a.tr(k::login::SET_PASSWORD);
                ui.list(&self.list, &[Row::link(&set).icon("key-round")]);
                Some(a.tr(k::login::CLAIMED))
            }
        };
        if let Some(why) = self.error.as_ref().or(note.as_ref()) {
            ui.note(why);
        }
    }
}
