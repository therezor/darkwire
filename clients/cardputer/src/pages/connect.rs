//! Which server: this device's, or another computer's by address.

use std::path::PathBuf;

use darkwire_i18n::device_keys as k;
use darkwire_protocol::DEFAULT_WORKSPACE_ID;
use gh0st_app::prelude::*;

use crate::app::{Load, Shared, Status, keys};
use crate::net::conn::Conn;
use crate::net::sock::Target;
use crate::pages::unwinding;

const ADDRESS: u32 = 1;

/// Where the server the package installs listens (`darkwire.socket`).
pub const DEVICE_SOCKET: &str = "/run/darkwire/darkwire.sock";

/// The server page.
pub struct Connect {
    app: Shared,
    title: String,
    list: List,
}

impl Connect {
    /// The page over `app`.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::connect::TITLE);
        Self {
            app,
            title,
            list: List::new(),
        }
    }

    fn ask(&self, cx: &mut Cx, value: &str, error: Option<&str>) {
        let a = self.app.borrow();
        let mut dialog = Dialog::text(&a.tr(k::connect::ADDRESS), "http://192.168.1.2:3000")
            .value(value)
            .line(&a.tr(k::connect::ADDRESS_NOTE))
            .yes(&a.tr(k::connect::SAVE));
        if let Some(why) = error {
            dialog = dialog.error(why);
        }
        drop(a);
        cx.ask(ADDRESS, dialog);
    }

    /// The server in use is this device's.
    fn on_device(&self) -> bool {
        matches!(&self.app.borrow().server, Some(Target::Unix(path)) if path.as_os_str() == DEVICE_SOCKET)
    }

    /// The address of the server in use, when it is not this device's.
    fn remote(&self) -> Option<String> {
        if self.on_device() {
            return None;
        }
        self.app.borrow().server.as_ref().map(ToString::to_string)
    }

    /// Switches to `target`, keeping nothing of the server before it.
    fn choose(&mut self, cx: &mut Cx, target: Target) {
        cx.settings().set_str(keys::SERVER, &target.to_string());
        cx.settings().set_str(keys::WORKSPACE, DEFAULT_WORKSPACE_ID);
        let link = {
            let mut a = self.app.borrow_mut();
            // Nothing of the old server's carries over: not its session,
            // its cursor, nor a message it never acked.
            a.conn = Conn::new();
            a.sessions_load = Load::Idle;
            a.background = false;
            a.server = Some(target);
            a.addr = None;
            a.token = None;
            a.trusted = false;
            a.status = Status::Connecting;
            a.sessions.clear();
            a.sessions_more = None;
            DEFAULT_WORKSPACE_ID.clone_into(&mut a.workspace);
            a.unread = None;
            a.opening = None;
            a.signing_out = false;
            a.setup_read = false;
            a.store = crate::store::Store::default();
            a.link.take()
        };
        if let Some(link) = link {
            link.close(cx);
        }
        cx.back();
    }
}

impl Page for Connect {
    fn title(&self) -> &str {
        &self.title
    }

    fn start(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth += 1;
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let (ADDRESS, Answer::Yes(text)) = (id, answer) else {
            return;
        };
        let Some(target) = Target::parse(text.trim()) else {
            let why = self.app.borrow().tr(k::connect::BAD_ADDRESS);
            self.ask(cx, &text, Some(&why));
            return;
        };
        self.choose(cx, target);
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        self.list.set_len(2);
        match self.list.key(key) {
            Some(Action::Open(0)) => {
                self.choose(cx, Target::Unix(PathBuf::from(DEVICE_SOCKET)));
            }
            Some(Action::Open(1)) => {
                let current = self.remote().unwrap_or_default();
                self.ask(cx, &current, None);
            }
            _ => {}
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let remote = self.remote().unwrap_or_default();
        let this_device = a.tr(k::connect::THIS_DEVICE);
        let in_use = a.tr(k::connect::IN_USE);
        let another = a.tr(k::connect::REMOTE);
        let mut device = Row::link(&this_device).icon("cpu");
        if self.on_device() {
            device = device.value(&in_use);
        }
        ui.list(
            &self.list,
            &[device, Row::link(&another).value(&remote).icon("globe")],
        );
    }
}
