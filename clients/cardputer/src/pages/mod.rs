//! The pages. [`sessions::Sessions`] is the first and owns the connection;
//! the rest open over it.

pub mod approval;
pub mod call;
pub mod chat;
pub mod commands;
pub mod connect;
pub mod context;
pub mod info;
pub mod jobs;
pub mod login;
pub mod pick;
pub mod reader;
pub mod run;
pub mod sessions;
pub mod tasks;
pub mod workspaces;

use gh0st_app::{Cx, Tone};

use crate::app::{App, Failure, Shared, Status};

/// A page above the list was refused: it closes, and each page below
/// closes in turn as it comes back to the front, down to the list.
pub fn refused(app: &Shared, cx: &mut Cx) {
    let mut a = app.borrow_mut();
    a.forget_sign_in(cx);
    a.reauth = true;
    drop(a);
    cx.back();
}

/// For `uncovered` on a page above the list: closes it while a refusal
/// unwinds the pages. True when it closed.
pub fn unwinding(app: &Shared, cx: &mut Cx) -> bool {
    let closing = app.borrow().reauth;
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
