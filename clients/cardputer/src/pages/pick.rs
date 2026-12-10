//! One choice from a list. The page that opened it reads the answer when it
//! comes back to the front: a request made here would close with this page.

use std::cell::Cell;
use std::rc::Rc;

use gh0st_app::prelude::*;

use crate::app::Shared;
use crate::pages::{status_word, unwinding};

/// A row to choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What it reads as.
    pub label: String,
    /// A second line, or empty.
    pub hint: String,
    /// The one in use now.
    pub current: bool,
}

impl Choice {
    /// A row with no hint.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            hint: String::new(),
            current: false,
        }
    }

    /// With a second line.
    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    /// Marked as the one in use.
    #[must_use]
    pub fn current(mut self, on: bool) -> Self {
        self.current = on;
        self
    }
}

/// Where the choice goes: the opener takes it in `uncovered`.
pub type Picked = Rc<Cell<Option<usize>>>;

/// The page.
pub struct Pick {
    app: Shared,
    title: String,
    choices: Vec<Choice>,
    list: List,
    out: Picked,
}

impl Pick {
    /// A list of `choices` under `title`; Enter puts the index in `out`.
    pub fn new(app: Shared, title: &str, choices: Vec<Choice>, out: Picked) -> Self {
        let mut list = List::stopping();
        list.set_len(choices.len());
        if let Some(i) = choices.iter().position(|c| c.current) {
            list.select(i);
        }
        Self {
            app,
            title: title.to_owned(),
            choices,
            list,
            out,
        }
    }
}

impl Page for Pick {
    fn title(&self) -> &str {
        &self.title
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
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

    fn key(&mut self, key: Key, cx: &mut Cx) {
        if let Some(Action::Open(i)) = self.list.key(key) {
            self.out.set(Some(i));
            cx.back();
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let rows: Vec<Row> = self
            .choices
            .iter()
            .map(|c| {
                let row = Row::pick(&c.label, c.current);
                if c.hint.is_empty() {
                    row
                } else {
                    row.note(&c.hint)
                }
            })
            .collect();
        ui.list(&self.list, &rows);
    }
}
