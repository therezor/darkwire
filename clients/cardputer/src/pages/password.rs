//! The dialogs that set a password: the name to sign in with, the current
//! password when there is one, and the new one twice. Account changes it;
//! Login sets the first one.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::rest::{DEFAULT_USERNAME, PASSWORD_MIN_LENGTH, USERNAME_MAX_LENGTH};
use gh0st_app::prelude::*;
use serde_json::json;

use crate::app::App;

/// Dialog ids, clear of each page's own.
const NAME: u32 = 100;
const CURRENT: u32 = 101;
const NEW: u32 = 102;
const CONFIRM: u32 = 103;

/// The answers so far. The passwords are held only until the request is
/// written.
#[derive(Default)]
pub struct Form {
    /// The name the server knows now, sent again only when it changes.
    /// Empty for a first password, which always sends it.
    known: String,
    /// Whether the server wants the current password: once one is set.
    rotate: bool,
    name: String,
    current: String,
    new: String,
}

/// What the last dialog completed.
pub struct Filled {
    /// The name signed in with from now on.
    pub name: String,
    /// The `POST /api/setup/password` body.
    pub body: String,
}

impl Form {
    /// Asks the first dialog. `known` is the name the server knows, or
    /// empty before there is one.
    pub fn open(&mut self, a: &App, cx: &mut Cx, known: &str, rotate: bool) {
        self.forget();
        known.clone_into(&mut self.known);
        self.rotate = rotate;
        let name = if known.is_empty() {
            DEFAULT_USERNAME
        } else {
            known
        };
        name.clone_into(&mut self.name);
        ask_name(a, cx, name, None);
    }

    /// Whether `id` is one of these dialogs.
    pub fn owns(id: u32) -> bool {
        (NAME..=CONFIRM).contains(&id)
    }

    /// Takes a dialog's answer and asks the next, or gives the request once
    /// the last is in.
    pub fn answer(&mut self, a: &App, cx: &mut Cx, id: u32, text: &mut String) -> Option<Filled> {
        match id {
            NAME => {
                // The server folds the case, so this does too.
                let name = text.trim().to_lowercase();
                if fits_name(&name) {
                    if self.rotate {
                        cx.ask(CURRENT, Dialog::password(&a.tr(k::password::CURRENT)));
                    } else {
                        ask_new(a, cx, None);
                    }
                } else {
                    ask_name(a, cx, &name, Some(&a.tr(k::password::BAD_NAME)));
                }
                self.name = name;
            }
            CURRENT => {
                self.current = std::mem::take(text);
                ask_new(a, cx, None);
            }
            NEW if text.chars().count() < PASSWORD_MIN_LENGTH => {
                let why = a.tr_with(
                    k::password::SHORT,
                    darkwire_i18n::args!["min" => PASSWORD_MIN_LENGTH],
                );
                ask_new(a, cx, Some(&why));
            }
            NEW => {
                self.new = std::mem::take(text);
                cx.ask(CONFIRM, Dialog::password(&a.tr(k::password::CONFIRM)));
            }
            CONFIRM if *text != self.new => {
                self.new.clear();
                ask_new(a, cx, Some(&a.tr(k::password::MISMATCH)));
            }
            CONFIRM => {
                let mut body = json!({"password": self.new});
                if self.rotate {
                    body["currentPassword"] = self.current.clone().into();
                }
                if self.name != self.known {
                    body["username"] = self.name.clone().into();
                }
                self.forget();
                return Some(Filled {
                    name: self.name.clone(),
                    body: body.to_string(),
                });
            }
            _ => {}
        }
        None
    }

    /// Drops the passwords typed so far.
    pub fn forget(&mut self) {
        self.current.clear();
        self.new.clear();
    }
}

fn ask_name(a: &App, cx: &mut Cx, value: &str, error: Option<&str>) {
    let mut dialog = Dialog::text(&a.tr(k::password::NAME_TITLE), "")
        .value(value)
        .yes(&a.tr(k::password::NEXT));
    if let Some(why) = error {
        dialog = dialog.error(why);
    }
    cx.ask(NAME, dialog);
}

fn ask_new(a: &App, cx: &mut Cx, error: Option<&str>) {
    let line = a.tr_with(
        k::password::NEW_LINE,
        darkwire_i18n::args!["min" => PASSWORD_MIN_LENGTH],
    );
    let mut dialog = Dialog::password(&a.tr(k::password::NEW)).line(&line);
    if let Some(why) = error {
        dialog = dialog.error(why);
    }
    cx.ask(NEW, dialog);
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
