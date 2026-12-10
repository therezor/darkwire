//! Settings: the sections a form edits, each read from the server's schema.

use darkwire_i18n::device_keys as k;
use gh0st_app::prelude::*;

use crate::app::Shared;
use crate::pages::form::Form;
use crate::pages::{status_word, unwinding};

/// The settings left to the web: the workspaces folder is the server's
/// own, and channels and extensions need flows a form cannot hold (a bot
/// token's test, an extension's approval). Environments are not settings.
pub const ON_THE_WEB: &[&str] = &["/workspaces", "/channels", "/extensions"];

/// Each section: its name and where it is in the settings.
pub const SECTIONS: &[(&str, &str)] = &[
    (k::settings::AGENTS, "/agents/list"),
    (k::settings::PROVIDERS, "/providers"),
    (k::settings::MCP, "/tools/mcpServers"),
    (k::settings::WEB, "/tools/web"),
    (k::settings::SCHEDULER, "/scheduler"),
    (k::settings::UI, "/ui"),
    (k::settings::SERVER, "/server"),
];

fn section_icon(root: &str) -> &'static str {
    match root {
        "/agents/list" => "sparkles",
        "/providers" => "server",
        "/tools/mcpServers" => "plug-zap",
        "/tools/web" => "globe",
        "/scheduler" => "clock",
        "/ui" => "sliders-horizontal",
        _ => "hard-drive",
    }
}

/// The page.
pub struct Settings {
    app: Shared,
    title: String,
    list: List,
}

impl Settings {
    /// Every section.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::settings::TITLE);
        let mut list = List::new();
        list.set_len(SECTIONS.len());
        Self { app, title, list }
    }
}

impl Page for Settings {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "settings"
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
        if let Some(Action::Open(i)) = self.list.key(key)
            && let Some((name, root)) = SECTIONS.get(i)
        {
            let title = self.app.borrow().tr(name);
            cx.push(Form::section(self.app.clone(), &title, root));
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let names: Vec<String> = SECTIONS.iter().map(|(name, _)| a.tr(name)).collect();
        let rows: Vec<Row> = names
            .iter()
            .zip(SECTIONS)
            .map(|(name, (_, root))| Row::link(name).icon(section_icon(root)))
            .collect();
        ui.list(&self.list, &rows);
    }
}
