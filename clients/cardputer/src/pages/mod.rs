//! The pages. [`sessions::Sessions`] is the first and owns the connection;
//! the rest open over it.

pub mod approval;
pub mod chat;
pub mod connect;
pub mod login;
pub mod sessions;

use gh0st_app::Tone;

use crate::app::{App, Status};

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
