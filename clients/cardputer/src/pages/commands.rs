//! Slash commands: the menu `/` opens in an empty composer, and a typed
//! command run. The page closes once its command is done, saying how it
//! went; one that needs words puts `/name ` back in the composer.

use std::cell::RefCell;
use std::rc::Rc;

use darkwire_i18n::device_keys as k;
use darkwire_protocol::ids::DEFAULT_AGENT_ID;
use darkwire_protocol::rest::{
    AgentListResponse, AgentSummary, CommandListResponse, ExtensionCommand, ModelInfo,
    ModelsResponse, RunCommandResponse, SessionSummary,
};
use gh0st_app::prelude::*;
use serde_json::{Value, json};

use crate::app::{App, Failure, Shared, encode};
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::{failed, status_word, unwinding};
use crate::store::Item;

/// What goes back in the composer when a command needs words.
pub type Fill = Rc<RefCell<Option<String>>>;

/// The levels `/effort` takes besides `default`, as the wire spells them.
pub const EFFORTS: [&str; 6] = ["off", "minimal", "low", "medium", "high", "xhigh"];

/// What `default` means to `/effort` and `/temperature`: send none.
const DEFAULT: &str = "default";

/// A command the app knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    /// A fresh conversation.
    New,
    /// Forget the history, keep the conversation.
    Clear,
    /// Summarise into a new conversation.
    Compact,
    /// Retitle.
    Rename,
    /// Stop the turn.
    Stop,
    /// Fork at the last question.
    Branch,
    /// Move to another agent.
    Agent,
    /// Set the agent's model.
    Model,
    /// Set the agent's reasoning effort.
    Effort,
    /// Set the agent's temperature.
    Temperature,
}

impl Builtin {
    /// Every one, in the menu's order.
    pub const ALL: [Self; 10] = [
        Self::New,
        Self::Clear,
        Self::Compact,
        Self::Rename,
        Self::Stop,
        Self::Branch,
        Self::Agent,
        Self::Model,
        Self::Effort,
        Self::Temperature,
    ];

    /// What it is typed as, after the slash.
    pub fn name(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Clear => "clear",
            Self::Compact => "compact",
            Self::Rename => "rename",
            Self::Stop => "stop",
            Self::Branch => "branch",
            Self::Agent => "agent",
            Self::Model => "model",
            Self::Effort => "effort",
            Self::Temperature => "temperature",
        }
    }

    /// The one typed as `name`.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.name() == name)
    }

    fn about(self) -> &'static str {
        match self {
            Self::New => k::commands::NEW,
            Self::Clear => k::commands::CLEAR,
            Self::Compact => k::commands::COMPACT,
            Self::Rename => k::commands::RENAME,
            Self::Stop => k::commands::STOP,
            Self::Branch => k::commands::BRANCH,
            Self::Agent => k::commands::AGENT,
            Self::Model => k::commands::MODEL,
            Self::Effort => k::commands::EFFORT,
            Self::Temperature => k::commands::TEMPERATURE,
        }
    }

    /// Chosen from the menu, it asks for words in the composer.
    fn wants_words(self) -> bool {
        matches!(self, Self::Compact | Self::Rename | Self::Temperature)
    }
}

/// A typed command: its name, its words, and everything after the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    /// After the slash.
    pub name: String,
    /// The words after it.
    pub args: Vec<String>,
    /// Everything after it, trimmed.
    pub tail: String,
}

/// `/name args…`, or `None` for prose. The name is lower-case letters,
/// digits and dashes, starting with a letter, as the web reads it.
pub fn parse(text: &str) -> Option<Parsed> {
    let trimmed = text.trim();
    let word = trimmed.split_whitespace().next()?;
    let name = word.strip_prefix('/')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    if !first.is_ascii_lowercase()
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return None;
    }
    Some(Parsed {
        name: name.to_owned(),
        args: trimmed
            .split_whitespace()
            .skip(1)
            .map(str::to_owned)
            .collect(),
        tail: trimmed[word.len()..].trim().to_owned(),
    })
}

/// Why a command cannot run as typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Nothing is stored here to act on yet.
    NothingYet,
    /// `/stop` with no turn running.
    NotRunning,
    /// Not how it is used: the key that says how.
    Usage(&'static str),
}

/// Whether `builtin` can run with `parsed`, in a conversation that is
/// `busy` and has a `stored` row: the web's checks, in the web's order.
pub fn refusal(builtin: Builtin, parsed: &Parsed, busy: bool, stored: bool) -> Option<Refusal> {
    let first = parsed.args.first().map(String::as_str);
    let usage = |key| Some(Refusal::Usage(key));
    match builtin {
        Builtin::Stop => (!busy).then_some(Refusal::NotRunning),
        Builtin::Clear | Builtin::Compact | Builtin::Branch => {
            (!stored).then_some(Refusal::NothingYet)
        }
        Builtin::Rename if parsed.tail.is_empty() => usage(k::commands::errors::USAGE_RENAME),
        Builtin::Rename => (!stored).then_some(Refusal::NothingYet),
        Builtin::Agent if first.is_none() => usage(k::commands::errors::USAGE_AGENT),
        Builtin::Model if first.is_none() => usage(k::commands::errors::USAGE_MODEL),
        Builtin::New | Builtin::Agent | Builtin::Model => None,
        Builtin::Effort => first
            .is_none_or(|l| l != DEFAULT && !EFFORTS.contains(&l))
            .then_some(Refusal::Usage(k::commands::errors::USAGE_EFFORT)),
        Builtin::Temperature => first
            .is_none_or(|t| t != DEFAULT && temperature(t).is_none())
            .then_some(Refusal::Usage(k::commands::errors::USAGE_TEMPERATURE)),
    }
}

/// A temperature the server takes: a number from 0 to 2.
fn temperature(text: &str) -> Option<f64> {
    text.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && (0.0..=2.0).contains(v))
}

/// A change to one agent's entry.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// The model and the provider it is on, as a pair.
    Model {
        /// The model.
        id: String,
        /// Its provider.
        provider: String,
    },
    /// A level, or none at all.
    Effort(Option<String>),
    /// A temperature, or none at all.
    Temperature(Option<f64>),
}

/// The settings patch that makes `change` to `agent`, from the settings
/// read just now. The entry goes back whole, since `agents.list.*` replaces
/// wholesale: every field this does not know about must survive. "None at
/// all" is the key left out, never a null.
pub fn agent_patch(settings: &Value, agent: &str, change: &Change) -> Value {
    let mut entry = settings["config"]["agents"]["list"][agent]
        .as_object()
        .cloned()
        .unwrap_or_default();
    match change {
        Change::Model { id, provider } => {
            entry.insert("model".to_owned(), json!(id));
            entry.insert("provider".to_owned(), json!(provider));
        }
        Change::Effort(None) => {
            entry.remove("reasoningEffort");
        }
        Change::Effort(Some(level)) => {
            entry.insert("reasoningEffort".to_owned(), json!(level));
        }
        Change::Temperature(None) => {
            entry.remove("temperature");
        }
        Change::Temperature(Some(t)) => {
            entry.insert("temperature".to_owned(), json!(t));
        }
    }
    json!({"agents": {"list": {agent: entry}}})
}

/// A request out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Extensions,
    Agents,
    Models,
    Settings,
    Save,
    Session,
    Clear,
    Branch,
    Run,
}

/// A command waiting on its requests.
#[derive(Debug, Clone, PartialEq)]
enum Job {
    Rename(String),
    Clear,
    Branch(u64),
    /// Moving to an agent, once it is known to exist.
    Agent(String),
    /// A model, once it is known to exist.
    Model(String),
    /// A change to the agent, once the settings are read.
    Change(Change),
    Ext(String, String),
}

/// One row of a list of values.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pick {
    value: String,
    hint: String,
    current: bool,
}

/// What the page shows.
#[derive(Debug, Clone, PartialEq)]
enum View {
    Menu,
    /// The values for a command that takes one.
    Values(Builtin, Vec<Pick>),
    Working,
}

/// The page.
pub struct Slash {
    app: Shared,
    title: String,
    /// The command whose values are listed, as typed.
    heading: String,
    fill: Fill,
    view: View,
    list: List,
    /// What the menu was for, once its list arrives: agents or models.
    listing: Option<Builtin>,
    extensions: Vec<ExtensionCommand>,
    agents: Option<Vec<AgentSummary>>,
    models: Option<Vec<ModelInfo>>,
    /// A typed command, run once the page starts.
    typed: Option<Parsed>,
    job: Option<Job>,
    fetches: Fetches<Ask>,
}

impl Slash {
    fn new(app: Shared, fill: Fill, typed: Option<Parsed>) -> Self {
        let title = app.borrow().tr(k::commands::TITLE);
        Self {
            app,
            title,
            heading: String::new(),
            fill,
            view: if typed.is_some() {
                View::Working
            } else {
                View::Menu
            },
            list: List::stopping(),
            listing: None,
            extensions: Vec::new(),
            agents: None,
            models: None,
            typed,
            job: None,
            fetches: Fetches::default(),
        }
    }

    /// The menu.
    pub fn menu(app: Shared, fill: Fill) -> Self {
        Self::new(app, fill, None)
    }

    /// Runs `parsed`.
    pub fn typed(app: Shared, fill: Fill, parsed: Parsed) -> Self {
        Self::new(app, fill, Some(parsed))
    }

    fn ask(&mut self, cx: &mut Cx, ask: Ask, method: &str, path: &str, body: Option<&Value>) {
        let body = body.map(Value::to_string);
        let request = self
            .app
            .borrow()
            .request(method, path, body.as_deref().map(str::as_bytes));
        let Some((addr, request)) = request else {
            // The menu works without the extensions' commands.
            if ask != Ask::Extensions || self.job.is_some() {
                let why = self.app.borrow().tr(k::status::OFFLINE);
                finish(cx, Err(why));
            }
            return;
        };
        if let Err(e) = self.fetches.start(cx, ask, &addr, request) {
            self.done(cx, ask, Err(e));
        }
    }

    /// Puts `/name ` in the composer and closes.
    fn words(&mut self, cx: &mut Cx, name: &str) {
        *self.fill.borrow_mut() = Some(format!("/{name} "));
        cx.back();
    }

    /// The open conversation, the agent it runs on, and whether it has a
    /// stored row to act on.
    fn conversation(a: &App) -> Option<(String, String, bool)> {
        let t = a.store.transcript.as_ref()?;
        let listed = a.sessions.iter().find(|s| s.key == t.key);
        let agent = listed
            .and_then(|s| s.agent_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| DEFAULT_AGENT_ID.to_owned());
        Some((t.key.clone(), agent, listed.is_some() || t.newest > 0))
    }

    fn agent_label(&self, id: &str) -> String {
        self.agents
            .iter()
            .flatten()
            .find(|g| g.id == id)
            .map_or_else(|| id.to_owned(), |g| g.label.clone())
    }

    fn run(&mut self, cx: &mut Cx, parsed: &Parsed) {
        self.view = View::Working;
        let Some(builtin) = Builtin::named(&parsed.name) else {
            let known = self.extensions.iter().any(|c| c.id == parsed.name);
            self.job = Some(Job::Ext(parsed.name.clone(), parsed.tail.clone()));
            if known {
                self.next(cx);
            } else {
                // A typed name may be an extension's: the list says.
                self.ask(cx, Ask::Extensions, "GET", "/api/commands", None);
            }
            return;
        };
        let a = self.app.borrow();
        let Some((key, _, stored)) = Self::conversation(&a) else {
            return;
        };
        if let Some(refused) = refusal(builtin, parsed, a.store.busy, stored) {
            let why = match refused {
                Refusal::NothingYet => a.tr(k::commands::errors::NOTHING_YET),
                Refusal::NotRunning => a.tr(k::commands::errors::NOT_RUNNING),
                Refusal::Usage(key) if key == k::commands::errors::USAGE_EFFORT => {
                    a.tr_with(key, darkwire_i18n::args!["levels" => EFFORTS.join(", ")])
                }
                Refusal::Usage(key) => a.tr(key),
            };
            drop(a);
            return finish(cx, Err(why));
        }
        let last_question = a.store.transcript.as_ref().and_then(|t| {
            t.stored
                .iter()
                .rev()
                .find(|e| matches!(e.item, Item::User(_)) && e.seq > 0)
                .map(|e| e.seq)
        });
        drop(a);
        self.begin(cx, builtin, parsed, &key, last_question);
    }

    /// Starts `builtin`, which passed its checks.
    fn begin(
        &mut self,
        cx: &mut Cx,
        builtin: Builtin,
        parsed: &Parsed,
        key: &str,
        last_question: Option<u64>,
    ) {
        let first = parsed.args.first().cloned().unwrap_or_default();
        let session = format!("/api/sessions/{}", encode(key));
        match builtin {
            Builtin::New => {
                let note = {
                    let mut a = self.app.borrow_mut();
                    a.new_session(cx);
                    a.tr(k::commands::notes::STARTED)
                };
                finish(cx, Ok(note));
            }
            Builtin::Stop => {
                let mut a = self.app.borrow_mut();
                a.send(
                    cx,
                    json!({"type": "turn.stop", "sessionKey": key}).to_string(),
                );
                let note = a.tr(k::commands::notes::STOPPING);
                drop(a);
                finish(cx, Ok(note));
            }
            Builtin::Compact => {
                let mut frame = json!({"type": "session.compact", "sessionKey": key});
                if !parsed.tail.is_empty() {
                    frame["instructions"] = json!(parsed.tail);
                }
                let mut a = self.app.borrow_mut();
                a.send(cx, frame.to_string());
                let note = a.tr(k::commands::notes::COMPACTING);
                drop(a);
                finish(cx, Ok(note));
            }
            Builtin::Rename => {
                self.job = Some(Job::Rename(parsed.tail.clone()));
                let body = json!({"title": parsed.tail});
                self.ask(cx, Ask::Session, "PATCH", &session, Some(&body));
            }
            Builtin::Clear => {
                self.job = Some(Job::Clear);
                self.ask(
                    cx,
                    Ask::Clear,
                    "DELETE",
                    &format!("{session}/messages"),
                    None,
                );
            }
            Builtin::Branch => {
                let Some(seq) = last_question else {
                    let why = self.app.borrow().tr(k::commands::errors::NOTHING_TO_BRANCH);
                    return finish(cx, Err(why));
                };
                self.job = Some(Job::Branch(seq));
                let body = json!({"seq": seq});
                self.ask(
                    cx,
                    Ask::Branch,
                    "POST",
                    &format!("{session}/branch"),
                    Some(&body),
                );
            }
            Builtin::Agent => {
                self.job = Some(Job::Agent(first));
                self.gather(cx);
            }
            Builtin::Model => {
                self.job = Some(Job::Model(first));
                self.gather(cx);
            }
            Builtin::Effort => {
                let level = Some(first).filter(|l| l != DEFAULT);
                self.job = Some(Job::Change(Change::Effort(level)));
                self.ask(cx, Ask::Settings, "GET", "/api/settings", None);
            }
            Builtin::Temperature => {
                self.job = Some(Job::Change(Change::Temperature(temperature(&first))));
                self.ask(cx, Ask::Settings, "GET", "/api/settings", None);
            }
        }
    }

    /// Asks for what the job or the list waits on, or goes on once it is
    /// all here: the agents for any list (to mark what is in use) and for
    /// `/agent`; the models for `/model`.
    fn gather(&mut self, cx: &mut Cx) {
        let models =
            matches!(self.job, Some(Job::Model(_))) || self.listing == Some(Builtin::Model);
        let agents = self.listing.is_some() || matches!(self.job, Some(Job::Agent(_)));
        if agents && self.agents.is_none() {
            return self.ask(cx, Ask::Agents, "GET", "/api/agents", None);
        }
        if models && self.models.is_none() {
            return self.ask(cx, Ask::Models, "GET", "/api/models", None);
        }
        match self.listing.take() {
            Some(builtin) => self.values(cx, builtin),
            None => self.next(cx),
        }
    }

    /// The job's next step, with what has arrived.
    fn next(&mut self, cx: &mut Cx) {
        let Some(job) = self.job.clone() else { return };
        let Some((key, _, _)) = Self::conversation(&self.app.borrow()) else {
            return;
        };
        match job {
            Job::Agent(id) => {
                if !self.agents.iter().flatten().any(|g| g.id == id) {
                    let why = self.app.borrow().tr_with(
                        k::commands::errors::NO_AGENT,
                        darkwire_i18n::args!["id" => id.as_str()],
                    );
                    return finish(cx, Err(why));
                }
                let body = json!({"agentId": id});
                let path = format!("/api/sessions/{}", encode(&key));
                self.ask(cx, Ask::Session, "PATCH", &path, Some(&body));
            }
            Job::Model(id) => {
                let Some(model) = self.models.iter().flatten().find(|m| m.id == id) else {
                    let why = self.app.borrow().tr_with(
                        k::commands::errors::NO_MODEL,
                        darkwire_i18n::args!["id" => id.as_str()],
                    );
                    return finish(cx, Err(why));
                };
                self.job = Some(Job::Change(Change::Model {
                    id: model.id.clone(),
                    provider: model.provider_id.clone(),
                }));
                // Read now, not earlier: what is sent back is the entry as
                // it stands, and another client may have just changed it.
                self.ask(cx, Ask::Settings, "GET", "/api/settings", None);
            }
            Job::Ext(id, args) => {
                if !self.extensions.iter().any(|c| c.id == id) {
                    let why = self.app.borrow().tr_with(
                        k::commands::errors::UNKNOWN,
                        darkwire_i18n::args!["name" => id.as_str()],
                    );
                    return finish(cx, Err(why));
                }
                let body = json!({"args": args, "sessionKey": key});
                let path = format!("/api/commands/{}", encode(&id));
                self.ask(cx, Ask::Run, "POST", &path, Some(&body));
            }
            Job::Rename(_) | Job::Clear | Job::Branch(_) | Job::Change(_) => {}
        }
    }

    fn done(&mut self, cx: &mut Cx, ask: Ask, result: Result<Response, NetError>) {
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(Failure::SignedOut) => return failed(&self.app, cx, Failure::SignedOut),
            // The menu works without them.
            Err(Failure::Why(_)) if ask == Ask::Extensions && self.job.is_none() => return,
            Err(Failure::Why(why)) => {
                let failed = self.app.borrow().tr(k::commands::errors::FAILED);
                return finish(cx, Err(format!("{failed}: {why}")));
            }
        };
        let body = &response.body;
        let unreadable = || self.app.borrow().tr(k::error::UNREADABLE);
        match ask {
            Ask::Extensions => {
                let Ok(list) = serde_json::from_slice::<CommandListResponse>(body) else {
                    return;
                };
                self.extensions = list.commands;
                if self.job.is_some() {
                    self.next(cx);
                } else if self.view == View::Menu {
                    self.list.set_len(self.rows_len());
                    cx.redraw();
                }
            }
            Ask::Agents => {
                let Ok(list) = serde_json::from_slice::<AgentListResponse>(body) else {
                    return finish(cx, Err(unreadable()));
                };
                self.agents = Some(list.agents);
                self.gather(cx);
            }
            Ask::Models => {
                let Ok(list) = serde_json::from_slice::<ModelsResponse>(body) else {
                    return finish(cx, Err(unreadable()));
                };
                self.models = Some(list.models);
                self.gather(cx);
            }
            Ask::Settings => {
                let (Ok(settings), Some(Job::Change(change))) =
                    (serde_json::from_slice::<Value>(body), self.job.clone())
                else {
                    return finish(cx, Err(unreadable()));
                };
                let agent = Self::conversation(&self.app.borrow()).map(|(_, agent, _)| agent);
                let Some(agent) = agent else { return };
                let patch = agent_patch(&settings, &agent, &change);
                self.ask(cx, Ask::Save, "PATCH", "/api/settings", Some(&patch));
            }
            Ask::Save => {
                let note = self.saved();
                finish(cx, Ok(note));
            }
            Ask::Session => self.session_saved(cx, body),
            Ask::Clear => {
                let note = self.app.borrow().tr(k::commands::notes::CLEARED);
                finish(cx, Ok(note));
            }
            Ask::Branch => self.branched(cx, body),
            Ask::Run => {
                let answer = serde_json::from_slice::<RunCommandResponse>(body);
                match answer {
                    Ok(r) if r.ok => finish(cx, Ok(r.message)),
                    Ok(r) => finish(cx, Err(r.message)),
                    Err(_) => finish(cx, Err(unreadable())),
                }
            }
        }
    }

    /// The conversation's row changed: its title or its agent.
    fn session_saved(&mut self, cx: &mut Cx, body: &[u8]) {
        let summary = serde_json::from_slice::<SessionSummary>(body).ok();
        let mut a = self.app.borrow_mut();
        if let Some(summary) = summary {
            match a.sessions.iter_mut().find(|s| s.key == summary.key) {
                Some(listed) => *listed = summary,
                // A chat started here is not listed until the list is read.
                None => a.sessions.insert(0, summary),
            }
        }
        let note = match self.job.take() {
            Some(Job::Rename(title)) => a.tr_with(
                k::commands::notes::RENAMED,
                darkwire_i18n::args!["title" => title.as_str()],
            ),
            Some(Job::Agent(id)) => a.tr_with(
                k::commands::notes::AGENT_SET,
                darkwire_i18n::args!["id" => id.as_str()],
            ),
            _ => String::new(),
        };
        drop(a);
        finish(cx, Ok(note));
    }

    /// The fork is made: the app moves to it, and the chat follows.
    fn branched(&mut self, cx: &mut Cx, body: &[u8]) {
        let Ok(made) = serde_json::from_slice::<SessionSummary>(body) else {
            let why = self.app.borrow().tr(k::error::UNREADABLE);
            return finish(cx, Err(why));
        };
        let mut a = self.app.borrow_mut();
        a.attach(cx, &made.key);
        let seq = match self.job {
            Some(Job::Branch(seq)) => i64::try_from(seq).unwrap_or(i64::MAX),
            _ => 0,
        };
        a.sessions.insert(0, made);
        let note = a.tr_with(
            k::commands::notes::BRANCHED,
            darkwire_i18n::args!["seq" => seq],
        );
        drop(a);
        finish(cx, Ok(note));
    }

    /// The note for a saved change to the agent.
    fn saved(&self) -> String {
        let a = self.app.borrow();
        let agent = Self::conversation(&a)
            .map(|(_, agent, _)| agent)
            .unwrap_or_default();
        let label = self.agent_label(&agent);
        let label = label.as_str();
        match &self.job {
            Some(Job::Change(Change::Model { id, .. })) => a.tr_with(
                k::commands::notes::MODEL_SET,
                darkwire_i18n::args!["id" => id.as_str(), "agent" => label],
            ),
            Some(Job::Change(Change::Effort(Some(level)))) => a.tr_with(
                k::commands::notes::EFFORT_SET,
                darkwire_i18n::args!["level" => level.as_str(), "agent" => label],
            ),
            Some(Job::Change(Change::Effort(None))) => a.tr_with(
                k::commands::notes::EFFORT_DEFAULT,
                darkwire_i18n::args!["agent" => label],
            ),
            Some(Job::Change(Change::Temperature(Some(t)))) => a.tr_with(
                k::commands::notes::TEMPERATURE_SET,
                darkwire_i18n::args!["value" => t.to_string(), "agent" => label],
            ),
            Some(Job::Change(Change::Temperature(None))) => a.tr_with(
                k::commands::notes::TEMPERATURE_DEFAULT,
                darkwire_i18n::args!["agent" => label],
            ),
            _ => String::new(),
        }
    }

    /// The values to choose from for `builtin`, all here.
    fn values(&mut self, cx: &mut Cx, builtin: Builtin) {
        let a = self.app.borrow();
        let agent = Self::conversation(&a)
            .map(|(_, agent, _)| agent)
            .unwrap_or_default();
        let picks: Vec<Pick> = match builtin {
            Builtin::Agent => self
                .agents
                .iter()
                .flatten()
                .map(|g| Pick {
                    value: g.id.clone(),
                    hint: g.label.clone(),
                    current: g.id == agent,
                })
                .collect(),
            Builtin::Model => {
                let now = self.agents.iter().flatten().find(|g| g.id == agent);
                self.models
                    .iter()
                    .flatten()
                    .map(|m| Pick {
                        value: m.id.clone(),
                        hint: m.provider_id.clone(),
                        current: now
                            .is_some_and(|g| g.model == m.id && g.provider == m.provider_id),
                    })
                    .collect()
            }
            _ => {
                let now = self
                    .agents
                    .iter()
                    .flatten()
                    .find(|g| g.id == agent)
                    .and_then(|g| g.reasoning_effort)
                    .and_then(|e| serde_json::to_value(e).ok())
                    .and_then(|v| v.as_str().map(str::to_owned));
                std::iter::once(Pick {
                    value: DEFAULT.to_owned(),
                    hint: a.tr(k::commands::efforts::DEFAULT),
                    current: now.is_none(),
                })
                .chain(EFFORTS.iter().map(|level| Pick {
                    value: (*level).to_owned(),
                    hint: if *level == "off" {
                        a.tr(k::commands::efforts::OFF)
                    } else {
                        String::new()
                    },
                    current: now.as_deref() == Some(level),
                }))
                .collect()
            }
        };
        drop(a);
        self.list = List::stopping();
        self.list.set_len(picks.len());
        if let Some(i) = picks.iter().position(|p| p.current) {
            self.list.select(i);
        }
        self.heading = format!("/{}", builtin.name());
        self.view = View::Values(builtin, picks);
        cx.redraw();
    }

    fn rows_len(&self) -> usize {
        Builtin::ALL.len() + self.extensions.len()
    }

    /// Enter on the menu's row `i`.
    fn chose(&mut self, cx: &mut Cx, i: usize) {
        if let Some(builtin) = Builtin::ALL.get(i).copied() {
            if builtin.wants_words() {
                return self.words(cx, builtin.name());
            }
            match builtin {
                Builtin::Agent | Builtin::Model | Builtin::Effort => {
                    self.listing = Some(builtin);
                    self.view = View::Working;
                    self.gather(cx);
                }
                _ => {
                    let parsed = Parsed {
                        name: builtin.name().to_owned(),
                        args: Vec::new(),
                        tail: String::new(),
                    };
                    self.run(cx, &parsed);
                }
            }
            return;
        }
        let Some(ext) = self.extensions.get(i - Builtin::ALL.len()).cloned() else {
            return;
        };
        if ext.args_hint.is_empty() {
            let parsed = Parsed {
                name: ext.id,
                args: Vec::new(),
                tail: String::new(),
            };
            self.run(cx, &parsed);
        } else {
            self.words(cx, &ext.id);
        }
    }
}

/// Says how it went and closes.
fn finish(cx: &mut Cx, outcome: Result<String, String>) {
    match outcome {
        Ok(note) => cx.toast(&note),
        Err(why) => cx.toast_tone(Tone::Warning, &why),
    }
    cx.back();
}

impl Page for Slash {
    fn title(&self) -> &str {
        if matches!(self.view, View::Values(..)) {
            &self.heading
        } else {
            &self.title
        }
    }

    fn icon(&self) -> &'static str {
        "square-terminal"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.list.set_len(self.rows_len());
        if let Some(parsed) = self.typed.clone() {
            self.run(cx, &parsed);
        } else {
            self.ask(cx, Ask::Extensions, "GET", "/api/commands", None);
        }
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        unwinding(&self.app, cx);
    }

    fn back(&mut self, _: &mut Cx) -> bool {
        // Closed now, the change is made with no word of it, and a fork is
        // never moved to.
        let changing = self.fetches.any_where(|a| {
            matches!(
                a,
                Ask::Save | Ask::Session | Ask::Clear | Ask::Branch | Ask::Run
            )
        });
        if changing {
            return false;
        }
        if matches!(self.view, View::Values(..)) && self.typed.is_none() {
            self.view = View::Menu;
            self.list = List::stopping();
            self.list.set_len(self.rows_len());
            return false;
        }
        true
    }

    // The menu takes letters as the composer would, so a command typed by
    // hand goes on past the slash that opened it.
    fn typing(&self) -> bool {
        self.view == View::Menu
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        if self.view == View::Menu {
            let carried = match key {
                Key::Char(c) => Some(format!("/{c}")),
                Key::Backspace => Some(String::new()),
                _ => None,
            };
            if let Some(text) = carried {
                *self.fill.borrow_mut() = Some(text);
                cx.back();
                return;
            }
        }
        let Some(Action::Open(i)) = self.list.key(key) else {
            return;
        };
        match self.view.clone() {
            View::Menu => self.chose(cx, i),
            View::Values(builtin, picks) => {
                if let Some(pick) = picks.get(i) {
                    let parsed = Parsed {
                        name: builtin.name().to_owned(),
                        args: vec![pick.value.clone()],
                        tail: pick.value.clone(),
                    };
                    self.run(cx, &parsed);
                }
            }
            View::Working => {}
        }
    }

    fn ready(&mut self, watch: Watch, cx: &mut Cx) {
        if let Some((ask, result)) = self.fetches.ready(watch, cx) {
            self.done(cx, ask, result);
        }
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if let Some((ask, result)) = self.fetches.timer(timer, cx) {
            self.done(cx, ask, result);
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        match &self.view {
            View::Working => {
                ui.notice(
                    "square-terminal",
                    None,
                    &a.tr(k::commands::WORKING),
                    "",
                    &[],
                );
            }
            View::Menu => {
                let mut texts: Vec<(String, String)> = Builtin::ALL
                    .iter()
                    .map(|b| (format!("/{}", b.name()), a.tr(b.about())))
                    .collect();
                texts.extend(
                    self.extensions
                        .iter()
                        .map(|c| (format!("/{}", c.id), c.description.clone())),
                );
                let rows: Vec<Row> = texts
                    .iter()
                    .map(|(name, about)| Row::text(name).note(about))
                    .collect();
                ui.list(&self.list, &rows);
            }
            View::Values(_, picks) => {
                let rows: Vec<Row> = picks
                    .iter()
                    .map(|p| {
                        let row = Row::pick(&p.value, p.current);
                        if p.hint.is_empty() {
                            row
                        } else {
                            row.note(&p.hint)
                        }
                    })
                    .collect();
                ui.list(&self.list, &rows);
            }
        }
    }
}
