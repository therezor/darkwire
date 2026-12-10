//! First run: who answers the chats, and with which model. The list opens
//! it when the server says it is not configured; Esc skips the rest, as
//! the web's Skip does.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::ids::DEFAULT_AGENT_ID;
use darkwire_protocol::rest::{ModelsResponse, ProviderInfo, ProvidersResponse};
use gh0st_app::prelude::*;
use serde_json::{Value, json};

use crate::app::{Failure, Shared};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::commands::{Change, agent_patch};
use crate::pages::{failed, status_word, unwinding};

const ADDRESS: u32 = 1;
const KEY: u32 = 2;
const MODEL_ID: u32 = 3;
const TYPE_ID: u32 = 4;

/// A request out.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    Providers,
    /// The instance made, by its id.
    Add(String),
    Key(String),
    Models,
    /// The settings read before a model is saved, and the model with its
    /// provider.
    Settings(String, String),
    Save(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Provider,
    Model,
}

/// The page.
pub struct Setup {
    app: Shared,
    title: String,
    list: List,
    fetches: Fetches<Req>,
    step: Stage,
    /// The provider types an operator adds with a key. Sign-in types need
    /// a browser.
    types: Option<Result<Vec<ProviderInfo>, String>>,
    /// Instance ids in use, so a new one gets a free id.
    taken: Vec<String>,
    /// The type whose dialogs are up.
    chosen: Option<ProviderInfo>,
    api_base: String,
    /// Held only until the request is written.
    key: String,
    /// The instance made here and its type: a retry writes to it again
    /// rather than making a second.
    made: Option<(String, String)>,
    /// The instance whose models are offered.
    instance: String,
    models: Option<Vec<String>>,
    /// Why the provider could not list its models.
    failure: Option<String>,
}

impl Setup {
    /// From the provider step, or from the model step for `provider`, the
    /// one the server already has.
    pub fn new(app: Shared, provider: Option<String>) -> Self {
        let title = app.borrow().tr(k::setup::TITLE);
        let step = if provider.is_some() {
            Stage::Model
        } else {
            Stage::Provider
        };
        Self {
            app,
            title,
            list: List::new(),
            fetches: Fetches::default(),
            step,
            types: None,
            taken: Vec::new(),
            chosen: None,
            api_base: String::new(),
            key: String::new(),
            made: None,
            instance: provider.unwrap_or_default(),
            models: None,
            failure: None,
        }
    }

    fn send(&mut self, cx: &mut Cx, req: Req, method: &str, path: &str, body: Option<&str>) {
        let request = self
            .app
            .borrow()
            .request(method, path, body.map(str::as_bytes));
        let Some((addr, request)) = request else {
            return;
        };
        if let Err(e) = self.fetches.start(cx, req.clone(), &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    fn busy(&self, cx: &mut Cx, key: &str) {
        let text = self.app.borrow().tr(key);
        cx.busy(&text);
    }

    fn read_models(&mut self, cx: &mut Cx) {
        self.step = Stage::Model;
        self.models = None;
        self.failure = None;
        self.list = List::new();
        self.send(cx, Req::Models, "POST", "/api/models/refresh", None);
        cx.redraw();
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        if !matches!(req, Req::Providers | Req::Models) {
            cx.idle();
        }
        let answer = self.app.borrow().answer(result);
        let body = match answer {
            Ok(response) => response.body,
            Err(Failure::Why(why)) if req == Req::Providers => {
                self.types = Some(Err(why));
                return cx.redraw();
            }
            // Typing an id is the way on.
            Err(Failure::Why(why)) if req == Req::Models => {
                self.models = Some(Vec::new());
                self.failure = Some(why);
                return cx.redraw();
            }
            Err(failure) => return failed(&self.app, cx, failure),
        };
        match req {
            Req::Providers => {
                self.types = Some(
                    serde_json::from_slice::<ProvidersResponse>(&body)
                        .map(|list| {
                            self.taken = list.instances.into_iter().map(|i| i.id).collect();
                            list.types.into_iter().filter(|t| !t.is_o_auth).collect()
                        })
                        .map_err(|_| self.app.borrow().tr(k::error::UNREADABLE)),
                );
            }
            Req::Add(id) => {
                self.instance.clone_from(&id);
                if self.key.is_empty() {
                    return self.read_models(cx);
                }
                let body = json!({"namespace": "providers", "key": id, "value": self.key});
                self.key.clear();
                self.busy(cx, k::setup::ADDING);
                self.send(
                    cx,
                    Req::Key(id),
                    "PUT",
                    "/api/settings/credentials",
                    Some(&body.to_string()),
                );
            }
            Req::Key(_) => return self.read_models(cx),
            Req::Models => {
                let Ok(list) = serde_json::from_slice::<ModelsResponse>(&body) else {
                    self.models = Some(Vec::new());
                    self.failure = Some(self.app.borrow().tr(k::error::UNREADABLE));
                    return cx.redraw();
                };
                self.failure = list.errors.get(&self.instance).cloned();
                let mut ids: Vec<String> = list
                    .models
                    .into_iter()
                    .filter(|m| m.provider_id == self.instance)
                    .map(|m| m.id)
                    .collect();
                ids.sort();
                ids.dedup();
                self.models = Some(ids);
            }
            Req::Settings(id, provider) => {
                let Ok(settings) = serde_json::from_slice::<Value>(&body) else {
                    let why = self.app.borrow().tr(k::error::UNREADABLE);
                    return cx.toast_tone(Tone::Critical, &why);
                };
                let patch = agent_patch(
                    &settings,
                    DEFAULT_AGENT_ID,
                    &Change::Model {
                        id: id.clone(),
                        provider,
                    },
                );
                self.busy(cx, k::setup::SAVING);
                self.send(
                    cx,
                    Req::Save(id),
                    "PATCH",
                    "/api/settings",
                    Some(&patch.to_string()),
                );
            }
            Req::Save(_) => {
                let ready = self.app.borrow().tr(k::setup::READY);
                cx.toast(&ready);
                return cx.back();
            }
        }
        cx.redraw();
    }

    /// A type picked: its address, then its key.
    fn chose(&mut self, cx: &mut Cx, i: usize) {
        let Some(Ok(types)) = &self.types else { return };
        let Some(chosen) = types.get(i).cloned() else {
            return;
        };
        self.ask_address(cx, &chosen, None);
        self.chosen = Some(chosen);
    }

    fn ask_address(&self, cx: &mut Cx, chosen: &ProviderInfo, error: Option<&str>) {
        let a = self.app.borrow();
        let mut dialog = Dialog::text(&a.tr(k::setup::ADDRESS), "");
        if let Some(address) = &chosen.default_api_base {
            dialog = dialog.placeholder(address).line(&a.tr_with(
                k::setup::ADDRESS_LINE,
                darkwire_i18n::args!["address" => address.as_str()],
            ));
        }
        if let Some(why) = error {
            dialog = dialog.error(why);
        }
        drop(a);
        cx.ask(ADDRESS, dialog);
    }

    fn add(&mut self, cx: &mut Cx) {
        let Some(chosen) = self.chosen.take() else {
            return;
        };
        let id = match &self.made {
            Some((kind, id)) if *kind == chosen.id => id.clone(),
            _ => free_id(&chosen.id, &self.taken),
        };
        self.made = Some((chosen.id.clone(), id.clone()));
        self.taken.push(id.clone());
        let body = json!({"providers": {&id: {
            "type": chosen.id, "label": "", "apiBase": self.api_base,
            "models": [], "enabled": true,
        }}});
        self.busy(cx, k::setup::ADDING);
        self.send(
            cx,
            Req::Add(id),
            "PATCH",
            "/api/settings",
            Some(&body.to_string()),
        );
    }

    fn pick_model(&mut self, cx: &mut Cx, id: String) {
        self.busy(cx, k::setup::SAVING);
        let provider = self.instance.clone();
        self.send(
            cx,
            Req::Settings(id, provider),
            "GET",
            "/api/settings",
            None,
        );
    }

    fn ask_model(&self, cx: &mut Cx) {
        let title = self.app.borrow().tr(k::setup::MODEL_TITLE);
        cx.ask(MODEL_ID, Dialog::text(&title, ""));
    }
}

/// The type's own id, or the first `-2`, `-3` free, as the web proposes.
fn free_id(kind: &str, taken: &[String]) -> String {
    if !taken.iter().any(|t| t == kind) {
        return kind.to_owned();
    }
    // One more candidate than ids taken is always enough.
    (2..taken.len() + 3)
        .map(|n| format!("{kind}-{n}"))
        .find(|id| !taken.contains(id))
        .unwrap_or_default()
}

impl Page for Setup {
    fn title(&self) -> &str {
        &self.title
    }

    fn icon(&self) -> &'static str {
        "settings"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        match self.step {
            Stage::Provider => {
                self.send(cx, Req::Providers, "GET", "/api/providers", None);
            }
            Stage::Model => self.read_models(cx),
        }
    }

    fn stop(&mut self, _: &mut Cx) {
        self.key.clear();
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        c.add(
            Command::action(TYPE_ID, a.tr(k::setup::TYPE_ID))
                .keys("t")
                .opens()
                .enabled(self.step == Stage::Model && self.models.is_some()),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        if id == TYPE_ID && !self.fetches.any() {
            self.ask_model(cx);
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let Answer::Yes(mut text) = answer else {
            self.chosen = None;
            self.key.clear();
            return;
        };
        match id {
            ADDRESS => {
                let Some(chosen) = self.chosen.clone() else {
                    return;
                };
                text.trim().clone_into(&mut self.api_base);
                if self.api_base.is_empty() && chosen.default_api_base.is_none() {
                    let why = self.app.borrow().tr(k::setup::ADDRESS_NEEDED);
                    return self.ask_address(cx, &chosen, Some(&why));
                }
                let a = self.app.borrow();
                let (title, line) = if chosen.is_local {
                    (k::setup::TOKEN, k::setup::TOKEN_LINE)
                } else {
                    (k::setup::KEY, k::setup::KEY_LINE)
                };
                let dialog = Dialog::password(&a.tr(title)).line(&a.tr(line));
                drop(a);
                cx.ask(KEY, dialog);
            }
            KEY => {
                text.trim().clone_into(&mut self.key);
                self.add(cx);
            }
            MODEL_ID => {
                let model = text.trim().to_owned();
                if !model.is_empty() {
                    self.pick_model(cx, model);
                }
            }
            _ => {}
        }
        text.clear();
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        // Keys work for 300 ms before the busy card shows, and a second
        // pick while one is saved would make a second provider.
        if self.fetches.any() {
            return;
        }
        let len = match self.step {
            Stage::Provider => match &self.types {
                Some(Ok(types)) => types.len(),
                _ => return,
            },
            // The models, then a row to type one.
            Stage::Model => match &self.models {
                Some(models) => models.len() + 1,
                None => return,
            },
        };
        self.list.set_len(len);
        let Some(Action::Open(i)) = self.list.key(key) else {
            return;
        };
        match self.step {
            Stage::Provider => self.chose(cx, i),
            Stage::Model => match self.models.as_ref().and_then(|m| m.get(i)).cloned() {
                Some(model) => self.pick_model(cx, model),
                None => self.ask_model(cx),
            },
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
        match self.step {
            Stage::Provider => {
                let types = match &self.types {
                    None => return ui.notice("server", None, &a.tr(k::setup::LOADING), "", &[]),
                    Some(Err(why)) => {
                        let text = a.tr_with(
                            k::setup::FAILED,
                            darkwire_i18n::args!["reason" => why.as_str()],
                        );
                        return ui.notice("triangle-alert", None, &text, "", &[]);
                    }
                    Some(Ok(types)) => types,
                };
                ui.note(&a.tr(k::setup::PROVIDER_NOTE));
                let local = a.tr(k::setup::LOCAL);
                let cloud = a.tr(k::setup::CLOUD);
                let rows: Vec<Row> = types
                    .iter()
                    .map(|t| {
                        Row::link(&t.display_name).note(if t.is_local { &local } else { &cloud })
                    })
                    .collect();
                ui.list(&self.list, &rows);
            }
            Stage::Model => {
                let Some(models) = &self.models else {
                    return ui.notice("cpu", None, &a.tr(k::setup::ASKING), "", &[]);
                };
                let note = match &self.failure {
                    Some(why) => a.tr_with(
                        k::setup::UNREACHABLE,
                        darkwire_i18n::args!["reason" => why.as_str()],
                    ),
                    None if models.is_empty() => a.tr(k::setup::NO_LIST),
                    None => a.tr(k::setup::MODEL),
                };
                ui.note(&note);
                let type_id = a.tr(k::setup::TYPE_ID);
                let rows: Vec<Row> = models
                    .iter()
                    .map(|m| Row::text(m))
                    .chain(std::iter::once(Row::link(&type_id).icon("pencil")))
                    .collect();
                ui.list(&self.list, &rows);
            }
        }
    }
}
