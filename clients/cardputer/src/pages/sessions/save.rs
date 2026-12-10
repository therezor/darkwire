//! Copies edited in other apps, sent back by the root, which outlives the
//! Files page that kept them. Only the copies this run tracks are sent,
//! each to the server it came from, against the version it was read at.

use std::io;
use std::path::Path;

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::FileEntry;
use gh0st_app::prelude::*;

use super::{Req, Sessions};
use crate::app::Failure;
use crate::copies::{self, Edit, Tracked};
use crate::net::fetch::{NetError, SEND_MAX};
use crate::net::http::Response;
use crate::pages::keep_notice;

impl Sessions {
    /// Sends each tracked copy edited since it was kept or last sent. Safe
    /// to call at any time: a copy is read only when its size or time moved,
    /// and one with a save out waits for its answer.
    pub(super) fn save_copies(&mut self, cx: &mut Cx) {
        let tracked = self.app.borrow().tracked.clone();
        for mut t in tracked {
            let key = Req::Save(t.copy.clone());
            if self.fetches.pending(&key) {
                continue;
            }
            // Dropped unanswered, as a sign-out drops it: read it again.
            if t.sending.take().is_some() {
                t.seen = None;
            }
            match copies::edit_of(&t) {
                Edit::Same(seen) => {
                    t.seen = seen.or(t.seen);
                    self.update(t);
                }
                // Read again on the next look.
                Edit::Busy => self.update(t),
                Edit::Gone => self.untrack(&t.copy),
                Edit::Binary => self.aside(cx, &t, k::files::NOT_TEXT),
                Edit::TooBig => self.aside(cx, &t, k::files::TOO_BIG_TO_SAVE),
                Edit::Text(text, digest, seen) => {
                    let request = self.app.borrow().save_request(&t, &text);
                    drop(text);
                    // Another server, or none to ask yet: it waits.
                    let Some((addr, request)) = request else {
                        self.update(t);
                        continue;
                    };
                    if request.len() > SEND_MAX {
                        self.aside(cx, &t, k::files::TOO_BIG_TO_SAVE);
                        continue;
                    }
                    t.sending = Some(digest);
                    t.seen = Some(seen);
                    let copy = t.copy.clone();
                    self.update(t);
                    if let Err(e) = self.fetches.start(cx, key, &addr, request) {
                        self.saved(cx, &copy, Err(e));
                    }
                }
            }
        }
    }

    /// A save's answer for the copy at `copy`.
    pub(super) fn saved(&mut self, cx: &mut Cx, copy: &Path, result: Result<Response, NetError>) {
        let found = self
            .app
            .borrow()
            .tracked
            .iter()
            .find(|t| t.copy == copy)
            .cloned();
        let Some(mut t) = found else { return };
        let sent = t.sending.take();
        t.seen = None;
        let name = name_of(copy);
        match &result {
            // Changed or gone on the server since it was read: nothing is
            // overwritten, and the edit is moved where it is kept.
            Ok(r) if r.head.status == 409 => return self.aside(cx, &t, k::files::CHANGED_THERE),
            Ok(r) if (200..300).contains(&r.head.status) => {
                let entry = serde_json::from_slice::<FileEntry>(&r.body).ok();
                if let (Some(entry), Some(sent)) = (entry, sent) {
                    t.base_ms = entry.modified_at_ms;
                    t.digest = sent;
                    // Only to keep the edit from being pruned or fetched over.
                    let _ = copies::note(&t.copy, sent);
                    self.update(t);
                    let note = self
                        .app
                        .borrow()
                        .tr_with(k::files::SAVED_BACK, darkwire_i18n::args!["name" => name]);
                    cx.toast(&note);
                    // An edit made while this one was out.
                    return self.save_copies(cx);
                }
            }
            _ => {}
        }
        self.update(t);
        let answer = self.app.borrow().answer(result);
        let why = match answer {
            Err(Failure::SignedOut) => return self.signed_out(cx),
            Err(Failure::Why(why)) => why,
            // A success that does not say the server's new time.
            Ok(_) => self.app.borrow().tr(k::error::UNREADABLE),
        };
        let why = self.app.borrow().tr_with(
            k::files::SAVE_FAILED,
            darkwire_i18n::args!["name" => name, "reason" => why],
        );
        cx.toast_tone(Tone::Critical, &why);
    }

    /// Stops tracking `t` and moves its copy where it is kept, saying why
    /// with `key`.
    fn aside(&mut self, cx: &mut Cx, t: &Tracked, key: &str) {
        self.untrack(&t.copy);
        let name = name_of(&t.copy);
        let moved = copies::aside_of(&t.copy)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
            .and_then(|aside| copies::set_aside(&t.copy, &aside));
        match moved {
            Ok(to) => keep_notice(&self.app, cx, key, &to),
            Err(e) => {
                let why = self.app.borrow().tr_with(
                    k::files::ASIDE_FAILED,
                    darkwire_i18n::args!["name" => name, "reason" => e.to_string()],
                );
                cx.toast_tone(Tone::Critical, &why);
            }
        }
    }

    fn update(&self, t: Tracked) {
        let mut a = self.app.borrow_mut();
        if let Some(slot) = a.tracked.iter_mut().find(|x| x.copy == t.copy) {
            *slot = t;
        }
    }

    fn untrack(&self, copy: &Path) {
        self.app.borrow_mut().tracked.retain(|t| t.copy != copy);
    }
}

fn name_of(copy: &Path) -> &str {
    copy.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
}
