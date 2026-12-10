//! The pages. [`sessions::Sessions`] is the first and owns the connection;
//! the rest open over it.

pub mod account;
pub mod approval;
pub mod automation;
pub mod call;
pub mod chat;
pub mod commands;
pub mod connect;
pub mod context;
pub mod detail;
pub mod document;
pub mod files;
pub mod form;
pub mod info;
pub mod jobs;
pub mod login;
pub mod notifications;
pub mod password;
pub mod pick;
pub mod prose;
pub mod reader;
pub mod run;
pub mod runs;
pub mod sessions;
pub mod settings;
pub mod setup;
pub mod tasks;
pub mod workspaces;

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::SessionSummary;
use gh0st_app::{Cx, Tone};

use crate::app::{App, Failure, Shared, Status, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;

/// The dialog that tells of an edit moved where it is kept. Every page that
/// moves one hears its answer.
pub const KEPT_NOTICE: u32 = 1000;

/// Says that an edit went to `to`, under the title `key` names: in a
/// dialog that waits, since a toast would cut the path off. The folder
/// comes before the name, so a long name is what gets cut.
pub fn keep_notice(app: &Shared, cx: &mut Cx, key: &str, to: &std::path::Path) {
    {
        let mut a = app.borrow_mut();
        let kept = to
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let folder = to.parent().map(crate::copies::shown).unwrap_or_default();
        let line = a.tr_with(
            k::files::KEPT_LINE,
            darkwire_i18n::args!["folder" => folder.as_str(), "kept" => kept.as_str()],
        );
        let title = a.tr(key);
        a.kept.push((title, line));
    }
    tell_kept(app, cx);
}

/// Shows the next kept edit's notice, unless a dialog is up. It stays
/// waiting until answered, so another dialog that replaces it loses nothing.
pub fn tell_kept(app: &Shared, cx: &mut Cx) {
    if cx.asking() {
        return;
    }
    let a = app.borrow();
    if let Some((title, line)) = a.kept.first() {
        cx.ask(
            KEPT_NOTICE,
            gh0st_app::Dialog::confirm(title, line)
                .yes(&a.tr(k::files::OK))
                .no(&a.tr(k::files::CLOSE)),
        );
    }
}

/// The notice was answered: on to the next.
pub fn kept_told(app: &Shared, cx: &mut Cx) {
    let mut a = app.borrow_mut();
    if !a.kept.is_empty() {
        a.kept.remove(0);
    }
    drop(a);
    tell_kept(app, cx);
}

/// A page starts or stops taking text. An approval that came meanwhile
/// opens when it stops.
pub fn typing(app: &Shared, cx: &mut Cx, on: bool) {
    let waiting = {
        let mut a = app.borrow_mut();
        a.typing = on;
        !on && a.store.prompt.is_some()
    };
    if waiting && cx.in_front() {
        cx.push(approval::Approval::new(app.clone()));
    }
}

/// A page above the list was refused: it closes, and each page below
/// closes in turn as it comes back to the front, down to the list.
pub fn refused(app: &Shared, cx: &mut Cx) {
    let mut a = app.borrow_mut();
    a.forget_sign_in(cx);
    a.reauth = true;
    drop(a);
    cx.back();
}

/// For `uncovered` on a page above the list: closes it while a refusal, a
/// chat to open or a sign-out unwinds the pages. True when it closed.
pub fn unwinding(app: &Shared, cx: &mut Cx) -> bool {
    let closing = {
        let a = app.borrow();
        a.reauth || a.opening.is_some() || a.signing_out
    };
    if closing {
        cx.back();
    }
    closing
}

/// What a page above the list does with a failed request: a refusal signs
/// out, anything else is a toast.
pub fn failed(app: &Shared, cx: &mut Cx, failure: Failure) {
    match failure {
        Failure::SignedOut => refused(app, cx),
        Failure::Why(why) => cx.toast_tone(Tone::Critical, &why),
    }
}

/// The connection's word in the top bar, if it has one.
pub fn status_word(app: &App) -> Option<(&'static str, Tone)> {
    let w = app.words;
    match app.status {
        Status::Online | Status::Resting => None,
        Status::LookingUp | Status::Connecting => Some((w.connecting, Tone::Info)),
        Status::Offline(_) | Status::LookupFailed => Some((w.offline, Tone::Warning)),
        Status::NoServer => Some((w.no_server, Tone::Warning)),
        Status::SignedOut => Some((w.signed_out, Tone::Warning)),
    }
}

/// Reads the row of the chat a notification or a run names, to open it.
pub fn ask_open<K: PartialEq>(
    app: &Shared,
    fetches: &mut Fetches<K>,
    cx: &mut Cx,
    req: K,
    key: &str,
) {
    let path = format!("/api/sessions/{}", encode(key));
    let Some((addr, request)) = app.borrow().request("GET", &path, None) else {
        return;
    };
    if let Err(e) = fetches.start(cx, req, &addr, request) {
        opened(app, cx, Err(e));
    }
}

/// The answer to [`ask_open`]. A chat that is gone says so, rather than
/// opening empty under a key the next message would make again.
pub fn opened(app: &Shared, cx: &mut Cx, result: Result<Response, NetError>) {
    if matches!(&result, Ok(r) if r.head.status == 404) {
        let gone = app.borrow().tr(k::notifications::GONE);
        cx.toast_tone(Tone::Warning, &gone);
        return;
    }
    let answer = app.borrow().answer(result);
    match answer.map(|r| serde_json::from_slice::<SessionSummary>(&r.body)) {
        Ok(Ok(summary)) => {
            app.borrow_mut().opening = Some(summary);
            cx.back();
        }
        Ok(Err(_)) => {
            let why = app.borrow().tr(k::error::UNREADABLE);
            cx.toast_tone(Tone::Critical, &why);
        }
        Err(failure) => failed(app, cx, failure),
    }
}
