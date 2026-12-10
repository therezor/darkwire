//! One settings section, or one automation job, as a form built from the
//! server's schema of it (`GET /api/settings/schema`). A field is a row; a
//! nested object, map, list or union opens a page of its own over the same
//! draft, and Save sends what changed as one request.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use darkwire_i18n::device_keys as k;
use darkwire_protocol::AutomationJob;
use gh0st_app::cycle;
use gh0st_app::prelude::*;
use serde_json::{Map, Value, json};

use crate::app::{Failure, Shared, encode};
use crate::job;
use crate::net::fetch::{Fetches, NetError};
use crate::net::http::Response;
use crate::pages::pick::{Choice, Pick, Picked};
use crate::pages::prose::{self, Prose};
use crate::pages::{failed, status_word, unwinding};
use crate::schema::{self, Kind};

const SAVE: u32 = 1;
const NEW: u32 = 2;
const RENAME: u32 = 3;
const DELETE: u32 = 4;
const EDIT: u32 = 5;
const DISCARD: u32 = 6;
const KEY: u32 = 7;
const MOVE_UP: u32 = 8;
const MOVE_DOWN: u32 = 9;

/// The labels the web's bundle gives the settings. Read for the keys a
/// section's schema names, then dropped.
const WEB: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../packages/i18n/locales/en/web.json"
));

/// What a form edits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Source {
    /// A section of the settings, at `Draft::root` in them.
    #[default]
    Settings,
    /// An automation job: its id once it is made.
    Job(Option<String>),
}

/// A section being edited, shared by every page open on it.
#[derive(Default)]
struct Draft {
    source: Source,
    /// The section, a JSON Pointer into the settings.
    root: String,
    schema: Option<Value>,
    /// The settings as last read or saved, for choices that name agents
    /// and providers.
    config: Value,
    before: Value,
    after: Value,
    /// Agents renamed since the last save: from, to.
    renames: Vec<(String, String)>,
    /// Provider instance to whether its key is stored.
    present: HashMap<String, bool>,
    /// Choices by where they come from, once read.
    options: HashMap<String, Vec<String>>,
    /// The web's words for the keys the schema names.
    words: HashMap<String, String>,
    /// Why the last save was refused, by pointer from the settings' root.
    errors: Vec<(String, String)>,
}

impl Draft {
    /// The patch for this section, or `None` when nothing changed.
    fn changed(&self) -> Option<Value> {
        let schema = self.schema.as_ref()?;
        // A renamed agent is compared with itself under its new name.
        let mut before = self.before.clone();
        for (from, to) in &self.renames {
            if let Some(value) = schema::remove(&mut before, &schema::join("", from)) {
                schema::put(&mut before, &schema::join("", to), value);
            }
        }
        schema::diff(schema, &before, &self.after)
            .or_else(|| (!self.renames.is_empty()).then(|| Value::Object(Map::new())))
    }

    fn word(&self, key: Option<&str>) -> Option<String> {
        key.and_then(|key| self.words.get(key)).cloned()
    }

    /// The settings read or saved: the section's value starts again.
    fn take(&mut self, body: &Value) {
        self.take_config(body);
        self.before = self
            .config
            .pointer(&self.root)
            .cloned()
            .unwrap_or_else(|| json!({}));
        self.after = self.before.clone();
        self.renames.clear();
        self.errors.clear();
    }

    /// The settings read, for the choices and the zone drawn from them.
    fn take_config(&mut self, body: &Value) {
        self.config = body.get("config").cloned().unwrap_or(Value::Null);
        // Read from the settings, so they are read again from these.
        self.options.remove("agents");
        self.options.remove("providers");
        if let Some(present) = body.get("credentialsPresent").and_then(Value::as_object) {
            self.present = present
                .iter()
                .map(|(k, v)| (k.clone(), v.as_bool().unwrap_or(false)))
                .collect();
        }
    }

    /// A job read or saved: its value starts again, under its id.
    fn take_job(&mut self, body: &[u8]) {
        let Ok(job) = serde_json::from_slice::<AutomationJob>(body) else {
            return;
        };
        self.source = Source::Job(Some(job.id.clone()));
        self.before = job::editable(&job);
        self.after = self.before.clone();
        self.errors.clear();
    }

    /// Drops what a refused save said about anything under `at`: a list
    /// reordered or cut names its items by places that moved.
    fn forget_under(&mut self, at: &str) {
        let under = format!("{}{at}/", self.root);
        self.errors.retain(|(p, _)| !p.starts_with(&under));
    }

    /// The zone the install reads times in.
    fn zone(&self) -> &str {
        self.config
            .pointer("/ui/timezone")
            .and_then(Value::as_str)
            .unwrap_or("UTC")
    }
}

/// A request this page started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    Settings,
    Schema,
    /// The job being edited.
    Job,
    Save,
    /// A key stored (true) or removed, for this entry.
    Key(String, bool),
    /// Choices, by where they come from.
    Options(String),
}

/// One row: a field of an object, or an entry of a map or a list.
#[derive(Debug, Clone)]
struct Field {
    /// From the section's root.
    pointer: String,
    /// The field's name, the map key or the list index.
    name: String,
    label: String,
    help: Option<String>,
    kind: Kind,
    /// How many of the stored unit make one of the label's.
    scale: Option<f64>,
    /// Where its choices come from.
    options: Option<String>,
    /// It may be left out, so it can go back to its default.
    clears: bool,
    /// How a value is typed.
    entry: Entry,
    /// An item of a list, named by its own value.
    item: bool,
    /// The words for a union's tags.
    names: Vec<(String, String)>,
}

/// How a field's value is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// One line, in a dialog.
    Line,
    /// Text that runs to many lines: the editor.
    Lines,
    /// A time in ms, typed as a date and time in the install's zone.
    Instant,
}

/// What a dialog or a pick was opened for.
#[derive(Debug, Clone)]
enum Target {
    Edit(Field),
    New,
    Rename(String),
    Delete(String),
}

/// The page.
pub struct Form {
    app: Shared,
    title: String,
    draft: Rc<RefCell<Draft>>,
    /// Where this page is, from the section's root.
    at: String,
    list: List,
    fetches: Fetches<Req>,
    target: Option<Target>,
    picked: Picked,
    /// The values behind a pick's rows: `None` clears the field.
    picks: Vec<Option<Value>>,
    load_error: Option<String>,
    /// What the editor handed back for a long text field.
    prose: Rc<RefCell<Option<String>>>,
    /// An entry just made whose value is being asked: a dialog or a pick
    /// cancelled takes it away again.
    fresh: Option<String>,
    /// The text a dialog or the editor opened with: handed back as it was,
    /// it changes nothing.
    opened: Option<String>,
}

impl Form {
    /// The section at `root`, read whole.
    pub fn section(app: Shared, title: &str, root: &str) -> Self {
        let draft = Draft {
            root: root.to_owned(),
            ..Draft::default()
        };
        Self::over(app, title, Rc::new(RefCell::new(draft)), String::new())
    }

    /// The job `id`, or a new one.
    pub fn job(app: Shared, title: &str, id: Option<String>) -> Self {
        let made = id.is_none();
        let draft = Draft {
            source: Source::Job(id),
            before: if made { job::new_job() } else { Value::Null },
            after: if made { job::new_job() } else { Value::Null },
            ..Draft::default()
        };
        Self::over(app, title, Rc::new(RefCell::new(draft)), String::new())
    }

    fn over(app: Shared, title: &str, draft: Rc<RefCell<Draft>>, at: String) -> Self {
        Self {
            app,
            title: title.to_owned(),
            draft,
            at,
            list: List::new(),
            fetches: Fetches::default(),
            target: None,
            picked: Rc::new(Cell::new(None)),
            picks: Vec::new(),
            load_error: None,
            prose: Rc::new(RefCell::new(None)),
            fresh: None,
            opened: None,
        }
    }

    fn is_root(&self) -> bool {
        self.at.is_empty()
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

    fn load(&mut self, cx: &mut Cx) {
        let (source, root) = {
            let d = self.draft.borrow();
            (d.source.clone(), d.root.clone())
        };
        self.send(cx, Req::Settings, "GET", "/api/settings", None);
        match source {
            Source::Settings => {
                let path = format!("/api/settings/schema?path={}", encode(&root));
                self.send(cx, Req::Schema, "GET", &path, None);
            }
            Source::Job(id) => {
                let path = "/api/settings/schema?of=automationJob";
                self.send(cx, Req::Schema, "GET", path, None);
                if let Some(id) = id {
                    let path = format!("/api/automation/jobs/{}", encode(&id));
                    self.send(cx, Req::Job, "GET", &path, None);
                }
            }
        }
    }

    fn ready_to_show(&self) -> bool {
        let d = self.draft.borrow();
        d.schema.is_some() && !d.config.is_null() && !d.before.is_null()
    }

    /// The node this page shows, and whether a patch sends it, or a node
    /// above it, whole.
    fn node(&self, d: &Draft) -> Option<(Value, bool)> {
        let whole = d.schema.as_ref()?;
        let node = schema::at(whole, &self.at)?.clone();
        let mut replaced = false;
        let mut prefix = String::new();
        for segment in std::iter::once("").chain(self.at.split('/').skip(1)) {
            if !segment.is_empty() {
                prefix = format!("{prefix}/{segment}");
            }
            // A union goes whole: its members take no stray field.
            replaced |= schema::at(whole, &prefix)
                .is_some_and(|n| schema::replaced(n) || matches!(schema::kind(n), Kind::Union(_)));
        }
        Some((node, replaced))
    }

    /// The credential this entry stands for: its namespace and key.
    fn secret(&self, d: &Draft, node: &Value) -> Option<(String, String)> {
        let secret = schema::unwrap(node).get("x-darkwire-secret")?;
        let namespace = secret.get("namespace")?.as_str()?.to_owned();
        let key = match secret.get("key").and_then(Value::as_str) {
            Some(key) => key.to_owned(),
            None => format!("{}{}", d.root, self.at)
                .rsplit('/')
                .next()?
                .replace("~1", "/")
                .replace("~0", "~"),
        };
        Some((namespace, key))
    }

    fn fields(&self) -> Vec<Field> {
        let d = self.draft.borrow();
        let Some((node, replaced)) = self.node(&d) else {
            return Vec::new();
        };
        let value = d.after.pointer(&self.at).cloned().unwrap_or(Value::Null);
        // A union shows the member its tag names: the tag, then its fields.
        let tag = schema::tag_field(&node);
        let shape = tag
            .and_then(|t| value.get(t))
            .and_then(Value::as_str)
            .and_then(|t| schema::member(&node, t))
            .or_else(|| tag.and_then(|_| schema::member_first(&node)))
            .unwrap_or(&node);
        let required = schema::required(shape);
        let names = tag_words(&d, &node);
        let zone = d.zone();
        let inherited = schema::note(&node, "x-darkwire-options");
        let field = |pointer: String, name: &str, label: String, sub: &Value, clears: bool| {
            let help = d
                .word(schema::note(sub, "x-darkwire-help"))
                .map(|h| h.replace("{{zone}}", zone));
            let is_tag = Some(name) == tag;
            let own = schema::note(sub, "x-darkwire-options");
            let options = match schema::kind(&node) {
                Kind::Map | Kind::List => own.or(inherited),
                _ => own,
            };
            Field {
                pointer,
                name: name.to_owned(),
                label,
                help,
                kind: match schema::kind(&node) {
                    Kind::Union(tags) if is_tag => Kind::Choice(tags),
                    _ => schema::kind(sub),
                },
                scale: schema::unwrap(sub)
                    .get("x-darkwire-scale")
                    .and_then(Value::as_f64),
                options: options.map(str::to_owned),
                clears,
                entry: entry(sub),
                item: schema::kind(&node) == Kind::List,
                names: if is_tag { names.clone() } else { Vec::new() },
            }
        };
        match schema::kind(&node) {
            Kind::Object | Kind::Union(_) => {
                let mut order = schema::fields(shape);
                // The tag first: it says what the rest are.
                order.sort_by_key(|(name, _)| Some(*name) != tag);
                order
                    .into_iter()
                    .map(|(name, sub)| {
                        let label = d
                            .word(schema::note(sub, "x-darkwire-label"))
                            .unwrap_or_else(|| schema::readable(name));
                        let clears = replaced && !required.contains(&name);
                        field(schema::join(&self.at, name), name, label, sub, clears)
                    })
                    .collect()
            }
            Kind::Map => {
                let empty = Map::new();
                let entries = value.as_object().unwrap_or(&empty);
                entries
                    .iter()
                    .filter_map(|(key, entry)| {
                        let sub = schema::child(&node, key)?;
                        let label = entry_label(key, entry);
                        Some(field(schema::join(&self.at, key), key, label, sub, false))
                    })
                    .collect()
            }
            Kind::List => {
                let items = value.as_array().map(Vec::as_slice).unwrap_or_default();
                let Some(sub) = schema::unwrap(&node).get("items") else {
                    return Vec::new();
                };
                items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        let name = i.to_string();
                        let label = item_label(i, item);
                        field(schema::join(&self.at, &name), &name, label, sub, false)
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Whether row 0 is the entry's key.
    fn keyed(&self) -> bool {
        let d = self.draft.borrow();
        self.node(&d)
            .is_some_and(|(node, _)| self.secret(&d, &node).is_some())
    }

    fn rows_len(&self) -> usize {
        self.fields().len() + usize::from(self.keyed())
    }

    fn selected(&self) -> Option<Field> {
        let i = self
            .list
            .selected()
            .checked_sub(usize::from(self.keyed()))?;
        self.fields().into_iter().nth(i)
    }

    fn node_kind(&self) -> Kind {
        let d = self.draft.borrow();
        self.node(&d)
            .map_or(Kind::Other, |(node, _)| schema::kind(&node))
    }

    /// An entry may go: a map whose `null` deletes, anything a patch sends
    /// whole, and any list.
    fn deletable(&self) -> bool {
        let d = self.draft.borrow();
        self.node(&d).is_some_and(|(node, replaced)| {
            let nulls = schema::unwrap(&node)
                .get("x-darkwire-null-deletes")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match schema::kind(&node) {
                Kind::Map => nulls || replaced,
                Kind::List => true,
                _ => false,
            }
        })
    }

    /// Reads every choice source this page's fields name.
    fn want_options(&mut self, cx: &mut Cx) {
        let mut sources: Vec<String> = self
            .fields()
            .into_iter()
            .filter_map(|f| f.options)
            .collect();
        let d = self.draft.borrow();
        if let Some(source) = self
            .node(&d)
            .and_then(|(node, _)| schema::note(&node, "x-darkwire-options").map(str::to_owned))
        {
            sources.push(source);
        }
        sources.sort();
        sources.dedup();
        let wanted: Vec<String> = sources
            .into_iter()
            .filter(|s| !d.options.contains_key(s))
            .collect();
        drop(d);
        for source in wanted {
            let local = match source.as_str() {
                "agents" => Some(self.keys_at("/agents/list")),
                "providers" => {
                    let mut names = vec!["auto".to_owned()];
                    names.extend(self.keys_at("/providers"));
                    Some(names)
                }
                "timezones" => Some(darkwire_i18n::time_zone_names()),
                "locales" => Some(
                    darkwire_i18n::SUPPORTED_LOCALES
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                ),
                _ => None,
            };
            if let Some(names) = local {
                self.draft.borrow_mut().options.insert(source, names);
                continue;
            }
            let path = match source.as_str() {
                "models" => "/api/models",
                "tools" => "/api/tools",
                "environments" => "/api/environments",
                "workspaces" => "/api/workspaces",
                _ => continue,
            };
            if !self.fetches.pending(&Req::Options(source.clone())) {
                self.send(cx, Req::Options(source), "GET", path, None);
            }
        }
    }

    fn keys_at(&self, pointer: &str) -> Vec<String> {
        self.draft
            .borrow()
            .config
            .pointer(pointer)
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        // A refused save names its fields.
        if req == Req::Save {
            cx.idle();
            // A job's save names a workspace that went, or the job itself.
            let job = matches!(self.draft.borrow().source, Source::Job(_));
            if let Ok(r) = &result
                && (matches!(r.head.status, 400 | 422) || (job && r.head.status == 404))
            {
                return self.refused(cx, &r.body);
            }
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(Failure::Why(why)) if matches!(req, Req::Settings | Req::Schema | Req::Job) => {
                self.load_error = Some(why);
                return cx.redraw();
            }
            // A choice read late is typed instead.
            Err(Failure::Why(_)) if matches!(req, Req::Options(_)) => return,
            Err(failure) => return failed(&self.app, cx, failure),
        };
        let body: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        let settings = self.draft.borrow().source == Source::Settings;
        match req {
            Req::Settings if settings => self.draft.borrow_mut().take(&body),
            Req::Settings => self.draft.borrow_mut().take_config(&body),
            Req::Job => self.draft.borrow_mut().take_job(&response.body),
            Req::Schema => {
                let schema = body.get("schema").cloned().unwrap_or(Value::Null);
                let words = words_for(&schema);
                let mut d = self.draft.borrow_mut();
                d.schema = Some(schema);
                d.words = words;
            }
            Req::Save => {
                if settings {
                    self.draft.borrow_mut().take(&body);
                } else {
                    self.draft.borrow_mut().take_job(&response.body);
                }
                let note = self.app.borrow().tr(k::settings::SAVED);
                cx.toast(&note);
            }
            Req::Key(key, set) => {
                self.draft.borrow_mut().present.insert(key, set);
                let note = self.app.borrow().tr(if set {
                    k::settings::KEY_SAVED
                } else {
                    k::settings::KEY_REMOVED
                });
                cx.toast(&note);
            }
            Req::Options(source) => {
                let names = option_names(&source, &body);
                self.draft.borrow_mut().options.insert(source, names);
            }
        }
        if self.ready_to_show() {
            self.want_options(cx);
        }
        self.list.set_len(self.rows_len());
        cx.redraw();
    }

    fn refused(&mut self, cx: &mut Cx, body: &[u8]) {
        let body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let error = &body["error"];
        let errors: Vec<(String, String)> = error["details"]
            .as_object()
            .map(|d| d.iter().map(|(p, m)| (p.clone(), shown(m, None))).collect())
            .unwrap_or_default();
        // The server's sentence; each field it names is marked on its row.
        let reason = error["message"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| errors.first().map(|(p, m)| format!("{p}: {m}")))
            .unwrap_or_default();
        self.draft.borrow_mut().errors = errors;
        let note = self.app.borrow().tr_with(
            k::settings::REFUSED,
            darkwire_i18n::args!["reason" => reason.as_str()],
        );
        cx.toast_tone(Tone::Critical, &note);
        cx.redraw();
    }

    fn save(&mut self, cx: &mut Cx) {
        let (method, path, body) = {
            let d = self.draft.borrow();
            let Some(change) = d.changed() else { return };
            match &d.source {
                Source::Settings => {}
                Source::Job(None) => {
                    let body = d.after.to_string();
                    drop(d);
                    return self.send_save(cx, "POST", "/api/automation/jobs", &body);
                }
                Source::Job(Some(id)) => {
                    let path = format!("/api/automation/jobs/{}", encode(id));
                    let body = change.to_string();
                    drop(d);
                    return self.send_save(cx, "PATCH", &path, &body);
                }
            }
            let mut body = schema::at_path(&d.root, change);
            if !d.renames.is_empty()
                && let Value::Object(map) = &mut body
            {
                let renames: Vec<Value> = d
                    .renames
                    .iter()
                    .map(|(from, to)| json!({"from": from, "to": to}))
                    .collect();
                map.insert("renameAgents".into(), Value::Array(renames));
            }
            ("PATCH", "/api/settings", body.to_string())
        };
        self.send_save(cx, method, path, &body);
    }

    fn send_save(&mut self, cx: &mut Cx, method: &str, path: &str, body: &str) {
        cx.busy(&self.app.borrow().tr(k::settings::SAVING));
        self.send(cx, Req::Save, method, path, Some(body));
    }

    fn set(&mut self, cx: &mut Cx, pointer: &str, value: Option<Value>) {
        if let Some(Value::String(tag)) = &value
            && let Some((at, shape)) = self.retag(pointer, tag)
        {
            return self.set(cx, &at, Some(shape));
        }
        let mut d = self.draft.borrow_mut();
        match value {
            Some(value) => schema::put(&mut d.after, pointer, value),
            None => {
                schema::remove(&mut d.after, pointer);
            }
        }
        drop(d);
        self.list.set_len(self.rows_len());
        cx.redraw();
    }

    /// A union's tag set to `tag`: the union as that member starts, keeping
    /// the fields it shares with the one before, so the same tag changes
    /// nothing. `None` when `pointer` is not a tag.
    fn retag(&self, pointer: &str, tag: &str) -> Option<(String, Value)> {
        let (at, name) = pointer.rsplit_once('/')?;
        let d = self.draft.borrow();
        let node = schema::at(d.schema.as_ref()?, at)?;
        let field = schema::tag_field(node)?;
        if name != field {
            return None;
        }
        let old = d.after.pointer(at).cloned().unwrap_or(Value::Null);
        let shape = schema::member(node, tag)?;
        let mut start = match d.source {
            Source::Job(_) => job::start(tag, self.server_ms()),
            Source::Settings => None,
        }
        .unwrap_or_else(|| json!({ field: tag }));
        if let Value::Object(map) = &mut start {
            for (key, _) in schema::fields(shape) {
                if key != field
                    && let Some(kept) = old.get(key)
                {
                    map.insert(key.to_owned(), kept.clone());
                }
            }
        }
        Some((at.to_owned(), start))
    }

    fn server_ms(&self) -> i64 {
        i64::try_from(self.app.borrow().server_ms()).unwrap_or(0)
    }

    /// A value as `field`'s row and dialog show it.
    fn text_of(&self, field: &Field, value: &Value) -> String {
        if field.entry == Entry::Instant
            && let Some(ms) = value.as_i64()
        {
            return schema::instant_text(ms, self.draft.borrow().zone());
        }
        if let Some((_, word)) = field.names.iter().find(|(t, _)| value.as_str() == Some(t)) {
            return word.clone();
        }
        shown(value, field.scale)
    }

    fn edit(&mut self, cx: &mut Cx) {
        if self.keyed() && self.list.selected() == 0 {
            return self.ask_key(cx);
        }
        let Some(field) = self.selected() else { return };
        let current = self.draft.borrow().after.pointer(&field.pointer).cloned();
        match &field.kind {
            Kind::Bool => {
                let on = current.and_then(|v| v.as_bool()).unwrap_or(false);
                self.set(cx, &field.pointer, Some(Value::Bool(!on)));
            }
            Kind::Object | Kind::Map | Kind::List | Kind::Union(_) => {
                let page = Form::over(
                    self.app.clone(),
                    &field.label,
                    self.draft.clone(),
                    field.pointer.clone(),
                );
                cx.push(page);
            }
            Kind::Choice(words) => {
                let picks = words
                    .iter()
                    .map(|w| Some(Value::String(w.clone())))
                    .collect();
                self.pick(cx, field.clone(), picks, current.as_ref());
            }
            Kind::Text if field.entry == Entry::Lines || current.as_ref().is_some_and(long) => {
                let text = current.as_ref().map(|v| shown(v, None)).unwrap_or_default();
                if text.len() > prose::LIMIT {
                    let note = self.app.borrow().tr(k::settings::READ_ONLY);
                    return cx.toast(&note);
                }
                *self.prose.borrow_mut() = None;
                self.opened = Some(text.clone());
                self.target = Some(Target::Edit(field.clone()));
                cx.push(Prose::new(
                    self.app.clone(),
                    &field.label,
                    text,
                    self.prose.clone(),
                ));
            }
            Kind::Text if self.options_of(&field).is_some_and(|o| !o.is_empty()) => {
                let names = self.options_of(&field).unwrap_or_default();
                let picks = names.into_iter().map(|n| Some(Value::String(n))).collect();
                self.pick(cx, field.clone(), picks, current.as_ref());
            }
            Kind::Text | Kind::Integer { .. } | Kind::Number { .. } => {
                let shown = current
                    .as_ref()
                    .map(|v| self.text_of(&field, v))
                    .unwrap_or_default();
                self.ask_value(cx, &field, &shown, None);
            }
            Kind::Other => {
                let note = self.app.borrow().tr(k::settings::READ_ONLY);
                cx.toast(&note);
            }
        }
    }

    /// Left or Right on the selected row: a switch flips, and a choice
    /// moves to the next one, Default among them where the field may go.
    fn step(&mut self, cx: &mut Cx, d: i32) {
        let Some(field) = self.selected() else { return };
        let current = self.draft.borrow().after.pointer(&field.pointer).cloned();
        let words = match &field.kind {
            Kind::Bool => {
                let on = current.and_then(|v| v.as_bool()).unwrap_or(false);
                return self.set(cx, &field.pointer, Some(Value::Bool(!on)));
            }
            Kind::Choice(words) => words.clone(),
            Kind::Text if field.entry != Entry::Lines => {
                self.options_of(&field).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        if words.is_empty() {
            return;
        }
        let mut values: Vec<Option<Value>> =
            words.into_iter().map(|w| Some(Value::String(w))).collect();
        if field.clears {
            values.insert(0, None);
        }
        let next = match values.iter().position(|v| *v == current) {
            Some(i) => cycle(i, d, values.len()),
            None if d < 0 => values.len() - 1,
            None => 0,
        };
        let value = values.swap_remove(next);
        self.set(cx, &field.pointer, value);
    }

    fn options_of(&self, field: &Field) -> Option<Vec<String>> {
        let source = field.options.as_ref()?;
        self.draft.borrow().options.get(source).cloned()
    }

    /// A pick of `picks` for `field`, with Default first when it may go.
    fn pick(
        &mut self,
        cx: &mut Cx,
        field: Field,
        mut picks: Vec<Option<Value>>,
        current: Option<&Value>,
    ) {
        if field.clears {
            picks.insert(0, None);
        }
        let a = self.app.borrow();
        let choices: Vec<Choice> = picks
            .iter()
            .map(|p| match p {
                Some(value) => {
                    Choice::new(self.text_of(&field, value)).current(Some(value) == current)
                }
                None => Choice::new(a.tr(k::settings::DEFAULT)).current(current.is_none()),
            })
            .collect();
        let page = Pick::new(
            self.app.clone(),
            self.ask_title(&field),
            choices,
            self.picked.clone(),
        );
        drop(a);
        self.picks = picks;
        self.target = Some(Target::Edit(field));
        cx.push(page);
    }

    /// What a dialog or a pick for `field` is called: a list's item is
    /// named by its value, so it is asked for under the list's name.
    fn ask_title<'a>(&'a self, field: &'a Field) -> &'a str {
        if field.item {
            &self.title
        } else {
            &field.label
        }
    }

    fn ask_value(&mut self, cx: &mut Cx, field: &Field, value: &str, error: Option<&str>) {
        let a = self.app.borrow();
        let mut dialog = Dialog::text(self.ask_title(field), "")
            .value(value)
            .yes(&a.tr(k::settings::SAVE));
        if let Some(help) = &field.help {
            dialog = dialog.line(help);
        }
        if let Some(why) = error {
            dialog = dialog.error(why);
        }
        drop(a);
        // Asked again after a refusal, it still compares with the first.
        if error.is_none() {
            self.opened = Some(value.to_owned());
        }
        self.target = Some(Target::Edit(field.clone()));
        cx.ask(EDIT, dialog);
    }

    /// The value typed for `field`, or why it is not one.
    fn parse(&self, field: &Field, typed: &str) -> Result<Option<Value>, String> {
        let a = self.app.borrow();
        if typed.trim().is_empty() && field.clears {
            return Ok(None);
        }
        if field.entry == Entry::Instant {
            let zone = self.draft.borrow().zone().to_owned();
            let Some(ms) = schema::instant_from(typed, &zone) else {
                let example = schema::instant_text(self.server_ms(), &zone);
                return Err(a.tr_with(
                    k::settings::NOT_TIME,
                    darkwire_i18n::args!["example" => example.as_str()],
                ));
            };
            return Ok(Some(json!(ms)));
        }
        let (min, max, whole) = match field.kind {
            Kind::Integer { min, max } => (min, max, true),
            Kind::Number { min, max } => (min, max, false),
            // Text keeps its spaces and line ends.
            _ => return Ok(Some(Value::String(typed.to_owned()))),
        };
        let typed = typed.trim();
        let Ok(number) = typed.parse::<f64>() else {
            return Err(a.tr(k::settings::NOT_NUMBER));
        };
        let mut stored = number * field.scale.unwrap_or(1.0);
        if whole {
            if field.scale.is_none() && stored.fract() != 0.0 {
                return Err(a.tr(k::settings::NOT_WHOLE));
            }
            stored = stored.round();
        }
        let bound = |n: f64| shown(&json!(n), field.scale);
        if let Some(min) = min.filter(|m| stored < *m) {
            let min = bound(min);
            return Err(a.tr_with(
                k::settings::AT_LEAST,
                darkwire_i18n::args!["min" => min.as_str()],
            ));
        }
        if let Some(max) = max.filter(|m| stored > *m) {
            let max = bound(max);
            return Err(a.tr_with(
                k::settings::AT_MOST,
                darkwire_i18n::args!["max" => max.as_str()],
            ));
        }
        Ok(Some(number_value(stored, whole)))
    }

    fn ask_key(&mut self, cx: &mut Cx) {
        let d = self.draft.borrow();
        let Some((_, key)) = self.node(&d).and_then(|(node, _)| self.secret(&d, &node)) else {
            return;
        };
        let saved = d.before.pointer(&self.at).is_some();
        drop(d);
        let a = self.app.borrow();
        if !saved {
            let note = a.tr(k::settings::KEY_FIRST);
            drop(a);
            return cx.toast(&note);
        }
        let title = a.tr_with(
            k::settings::KEY_TITLE,
            darkwire_i18n::args!["name" => key.as_str()],
        );
        let dialog = Dialog::password(&title)
            .line(&a.tr(k::settings::KEY_LINE))
            .yes(&a.tr(k::settings::SAVE));
        drop(a);
        cx.ask(KEY, dialog);
    }

    fn send_key(&mut self, cx: &mut Cx, value: &str) {
        let d = self.draft.borrow();
        let Some((namespace, key)) = self.node(&d).and_then(|(node, _)| self.secret(&d, &node))
        else {
            return;
        };
        drop(d);
        let set = !value.is_empty();
        let body = json!({
            "namespace": namespace,
            "key": key,
            "value": if set { Value::String(value.to_owned()) } else { Value::Null },
        })
        .to_string();
        self.send(
            cx,
            Req::Key(key, set),
            "PUT",
            "/api/settings/credentials",
            Some(&body),
        );
    }

    fn ask_new(&mut self, cx: &mut Cx, error: Option<&str>) {
        if self.node_kind() == Kind::List {
            return self.add(cx, None);
        }
        let names = self.new_names();
        if !names.is_empty() {
            let choices = names.iter().map(|n| Choice::new(n.clone())).collect();
            let title = self.app.borrow().tr(k::settings::NEW_TITLE);
            let page = Pick::new(self.app.clone(), &title, choices, self.picked.clone());
            self.picks = names.into_iter().map(|n| Some(Value::String(n))).collect();
            self.target = Some(Target::New);
            return cx.push(page);
        }
        let a = self.app.borrow();
        let mut dialog = Dialog::text(&a.tr(k::settings::NEW_TITLE), &a.tr(k::settings::NAME))
            .yes(&a.tr(k::settings::NEW));
        if let Some(why) = error {
            dialog = dialog.error(why);
        }
        drop(a);
        self.target = Some(Target::New);
        cx.ask(NEW, dialog);
    }

    /// The keys a new entry may take, when this map's keys are choices:
    /// those not taken yet. Empty means the name is typed.
    fn new_names(&self) -> Vec<String> {
        let d = self.draft.borrow();
        let Some(source) = self
            .node(&d)
            .and_then(|(node, _)| schema::note(&node, "x-darkwire-options").map(str::to_owned))
        else {
            return Vec::new();
        };
        let taken = d.after.pointer(&self.at).and_then(Value::as_object);
        d.options
            .get(&source)
            .map(|names| {
                names
                    .iter()
                    .filter(|n| !taken.is_some_and(|t| t.contains_key(n.as_str())))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A new entry under `key` (a map) or at the end (a list), made as
    /// its schema starts one, and opened when it has fields of its own.
    fn add(&mut self, cx: &mut Cx, key: Option<&str>) {
        let d = self.draft.borrow();
        let Some((node, _)) = self.node(&d) else {
            return;
        };
        let len = d
            .after
            .pointer(&self.at)
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let name = key.map_or_else(|| len.to_string(), str::to_owned);
        let Some(sub) = schema::child(&node, &name)
            .or_else(|| schema::unwrap(&node).get("items"))
            .cloned()
        else {
            return;
        };
        drop(d);
        let pointer = schema::join(&self.at, &name);
        let kind = schema::kind(&sub);
        let start = match &kind {
            Kind::Object | Kind::Map => json!({}),
            Kind::List => json!([]),
            Kind::Bool => json!(false),
            Kind::Integer { min, .. } | Kind::Number { min, .. } => {
                number_value(min.unwrap_or(0.0), true)
            }
            Kind::Choice(words) => words.first().map_or(Value::Null, |w| json!(w)),
            Kind::Union(tags) => {
                let field = schema::tag_field(&sub).unwrap_or("kind");
                json!({ field: tags.first() })
            }
            Kind::Text | Kind::Other => json!(""),
        };
        if self.draft.borrow().after.pointer(&self.at).is_none() {
            let empty = if self.node_kind() == Kind::List {
                json!([])
            } else {
                json!({})
            };
            self.set(cx, &self.at.clone(), Some(empty));
        }
        self.set(cx, &pointer, Some(start));
        let fields = self.fields();
        if let Some(i) = fields.iter().position(|f| f.pointer == pointer) {
            self.list.select(i + usize::from(self.keyed()));
        }
        if matches!(kind, Kind::Object | Kind::Map | Kind::List | Kind::Union(_)) {
            let title = fields
                .iter()
                .find(|f| f.pointer == pointer)
                .map_or(name, |f| f.label.clone());
            cx.push(Form::over(
                self.app.clone(),
                &title,
                self.draft.clone(),
                pointer,
            ));
        } else {
            self.fresh = Some(pointer);
            self.edit(cx);
        }
    }

    /// A map entry may be renamed where it may be deleted, since a rename
    /// deletes the old key, and unless it stands for a stored key: the key
    /// stays under the old name.
    fn renamable(&self) -> bool {
        if !self.deletable() {
            return false;
        }
        let d = self.draft.borrow();
        self.node(&d).is_some_and(|(node, _)| {
            schema::kind(&node) == Kind::Map
                && schema::child(&node, "*")
                    .is_none_or(|sub| schema::unwrap(sub).get("x-darkwire-secret").is_none())
        })
    }

    fn ask_rename(&mut self, cx: &mut Cx, from: &str, value: &str, error: Option<&str>) {
        let a = self.app.borrow();
        let title = a.tr_with(
            k::settings::RENAME_TITLE,
            darkwire_i18n::args!["name" => from],
        );
        let mut dialog = Dialog::text(&title, "")
            .value(value)
            .yes(&a.tr(k::settings::SAVE));
        if let Some(why) = error {
            dialog = dialog.error(why);
        }
        drop(a);
        self.target = Some(Target::Rename(from.to_owned()));
        cx.ask(RENAME, dialog);
    }

    fn rename(&mut self, cx: &mut Cx, from: &str, to: &str) {
        let at = self.at.clone();
        let mut d = self.draft.borrow_mut();
        let Some(Value::Object(map)) = d.after.pointer_mut(&at) else {
            return;
        };
        if !map.contains_key(from) {
            return;
        }
        // Rebuilt, so the entry keeps its place.
        *map = std::mem::take(map)
            .into_iter()
            .map(|(key, value)| {
                if key == from {
                    (to.to_owned(), value)
                } else {
                    (key, value)
                }
            })
            .collect();
        // An agent keeps its chats and its references under a new name; an
        // entry not saved yet has nothing to carry.
        let agents = format!("{}{at}", d.root) == "/agents/list";
        let saved = d.before.pointer(&schema::join(&at, from)).is_some();
        if agents {
            if let Some(chain) = d.renames.iter_mut().find(|(_, t)| t == from) {
                to.clone_into(&mut chain.1);
            } else if saved {
                d.renames.push((from.to_owned(), to.to_owned()));
            }
            d.renames.retain(|(f, t)| f != t);
        }
        drop(d);
        cx.redraw();
    }

    /// The selected item of a list moved `d` places, the selection with it.
    /// At an end it stays.
    fn shift(&mut self, cx: &mut Cx, d: isize) {
        let Some(field) = self.selected() else { return };
        let Ok(i) = field.name.parse::<usize>() else {
            return;
        };
        let at = self.at.clone();
        let mut draft = self.draft.borrow_mut();
        let Some(Value::Array(items)) = draft.after.pointer_mut(&at) else {
            return;
        };
        let Some(j) = i.checked_add_signed(d).filter(|j| *j < items.len()) else {
            return;
        };
        items.swap(i, j);
        draft.forget_under(&at);
        drop(draft);
        self.list.select(j);
        cx.redraw();
    }

    fn taken(&self, name: &str) -> Option<String> {
        let d = self.draft.borrow();
        let exists = d
            .after
            .pointer(&self.at)
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(name));
        drop(d);
        exists.then(|| {
            self.app
                .borrow()
                .tr_with(k::settings::TAKEN, darkwire_i18n::args!["name" => name])
        })
    }
}

/// How a field is typed, by its notes.
fn entry(sub: &Value) -> Entry {
    let marked = |key: &str| {
        schema::unwrap(sub)
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    if marked("x-darkwire-instant") {
        Entry::Instant
    } else if marked("x-darkwire-multiline") {
        Entry::Lines
    } else {
        Entry::Line
    }
}

/// A union's tags and the words for them.
fn tag_words(d: &Draft, node: &Value) -> Vec<(String, String)> {
    let Kind::Union(tags) = schema::kind(node) else {
        return Vec::new();
    };
    tags.into_iter()
        .map(|t| {
            let word = schema::member(node, &t)
                .and_then(|m| d.word(schema::note(m, "x-darkwire-label")))
                .unwrap_or_else(|| t.clone());
            (t, word)
        })
        .collect()
}

/// The word for the shape a union at `pointer` holds.
fn union_word(d: &Draft, pointer: &str, value: &Value) -> String {
    let at = d
        .schema
        .as_ref()
        .and_then(|whole| schema::at(whole, pointer));
    let tag = at.and_then(schema::tag_field);
    let chosen = tag.and_then(|t| value.get(t)).and_then(Value::as_str);
    tag_words(d, at.unwrap_or(&Value::Null))
        .into_iter()
        .find(|(t, _)| Some(t.as_str()) == chosen)
        .map(|(_, word)| word)
        .unwrap_or_default()
}

/// Text a one-line dialog would cut: past its 255 bytes, or many lines.
fn long(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() > 255 || s.contains('\n'))
}

/// A map entry's row: its own label when it has one, else its key.
fn entry_label(key: &str, entry: &Value) -> String {
    match entry.get("label").and_then(Value::as_str) {
        Some(label) if !label.is_empty() && label != key => format!("{label} ({key})"),
        _ => key.to_owned(),
    }
}

/// A list item's row: a word of its own, else its place.
fn item_label(i: usize, item: &Value) -> String {
    match item {
        Value::Object(map) => ["id", "name", "label", "url", "argv"]
            .iter()
            .find_map(|k| map.get(*k).map(|v| shown(v, None)))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("#{}", i + 1)),
        other => shown(other, None),
    }
}

/// A value as a row shows it, in its label's unit.
fn shown(value: &Value, scale: Option<f64>) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            let n = n.as_f64().unwrap_or(0.0) / scale.unwrap_or(1.0);
            if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{n:.0}")
            } else {
                format!("{n}")
            }
        }
        Value::Bool(b) => b.to_string(),
        Value::Array(items) => items
            .iter()
            .map(|v| shown(v, None))
            .collect::<Vec<_>>()
            .join(" "),
        Value::Object(_) | Value::Null => String::new(),
    }
}

fn number_value(n: f64, whole: bool) -> Value {
    // Through text: a cast would truncate without a word past i64's range.
    match format!("{n:.0}").parse::<i64>() {
        Ok(i) if whole => json!(i),
        _ => json!(n),
    }
}

/// The web's words for every label and help key `schema` names.
fn words_for(schema: &Value) -> HashMap<String, String> {
    let mut keys = Vec::new();
    collect(schema, &mut keys);
    if keys.is_empty() {
        return HashMap::new();
    }
    let web: Value = serde_json::from_str(WEB).unwrap_or(Value::Null);
    keys.into_iter()
        .filter_map(|key| {
            let word = key
                .split('.')
                .try_fold(&web, |n, part| n.get(part))?
                .as_str()?;
            Some((key, word.to_owned()))
        })
        .collect()
}

fn collect(schema: &Value, out: &mut Vec<String>) {
    match schema {
        Value::Object(map) => {
            for (key, value) in map {
                if matches!(key.as_str(), "x-darkwire-label" | "x-darkwire-help")
                    && let Some(word) = value.as_str()
                {
                    out.push(word.to_owned());
                }
                collect(value, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| collect(v, out)),
        _ => {}
    }
}

/// The names in an answer that lists choices.
fn option_names(source: &str, body: &Value) -> Vec<String> {
    let (list, field) = match source {
        "models" => ("models", "id"),
        "tools" => ("tools", "name"),
        "environments" => ("environments", "name"),
        "workspaces" => ("workspaces", "id"),
        _ => return Vec::new(),
    };
    let mut names: Vec<String> = body[list]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|i| i[field].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    names.dedup();
    names
}

impl Page for Form {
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
        if self.is_root() {
            self.load(cx);
        } else {
            self.want_options(cx);
            self.list.set_len(self.rows_len());
        }
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if unwinding(&self.app, cx) {
            return;
        }
        let picked = self.picked.take().and_then(|i| self.picks.get(i).cloned());
        let text = self.prose.borrow_mut().take();
        let fresh = self.fresh.take();
        self.picks.clear();
        match (self.target.take(), picked, text) {
            (Some(Target::Edit(field)), Some(value), _) => self.set(cx, &field.pointer, value),
            (Some(Target::Edit(field)), None, Some(text)) => {
                if self.opened.take().as_ref() != Some(&text)
                    && let Ok(value) = self.parse(&field, &text)
                {
                    let current = self.draft.borrow().after.pointer(&field.pointer).cloned();
                    if value != current {
                        self.set(cx, &field.pointer, value);
                    }
                }
            }
            (Some(Target::New), Some(Some(Value::String(name))), _) => {
                return self.add(cx, Some(&name));
            }
            // A pick left with Esc, over an entry just made for it.
            (Some(Target::Edit(_)), None, None) => {
                if let Some(pointer) = fresh {
                    self.set(cx, &pointer, None);
                }
            }
            _ => {}
        }
        self.list.set_len(self.rows_len());
        cx.redraw();
    }

    fn back(&mut self, cx: &mut Cx) -> bool {
        // Closed now, the save's answer would land nowhere.
        if self.fetches.pending(&Req::Save) {
            cx.busy(&self.app.borrow().tr(k::settings::SAVING));
            return false;
        }
        // A close from code (the discard's yes) does not come through here.
        if self.is_root() && self.draft.borrow().changed().is_some() {
            let a = self.app.borrow();
            let dialog = Dialog::confirm(
                &a.tr(k::settings::DISCARD_TITLE),
                &a.tr(k::settings::DISCARD_LINE),
            )
            .yes(&a.tr(k::settings::DISCARD))
            .hold();
            drop(a);
            cx.ask(DISCARD, dialog);
            return false;
        }
        true
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let ready = self.ready_to_show() && !self.fetches.pending(&Req::Save);
        let kind = self.node_kind();
        let entries = matches!(kind, Kind::Map | Kind::List);
        let picked = self.selected().is_some();
        c.add(
            Command::action(EDIT, a.tr(k::settings::EDIT))
                .keys("enter")
                .enabled(ready && (picked || self.keyed())),
        );
        // One chip sits on 6, two on 5 and 7.
        c.add(
            Command::action(SAVE, a.tr(k::settings::SAVE))
                .keys("ctrl+s")
                .chip(if entries { 5 } else { 6 }, "check", a.words.save)
                .enabled(ready && self.draft.borrow().changed().is_some()),
        );
        if !entries {
            return;
        }
        c.add(
            Command::action(NEW, a.tr(k::settings::NEW))
                .keys("n")
                .chip(7, "plus", a.words.new)
                .enabled(ready),
        );
        if self.renamable() {
            c.add(
                Command::action(RENAME, a.tr(k::settings::RENAME))
                    .keys("r")
                    .opens()
                    .enabled(ready && picked),
            );
        }
        c.add(
            Command::action(DELETE, a.tr(k::settings::DELETE))
                .keys("d")
                .opens()
                .enabled(ready && picked && self.deletable()),
        );
        // On at an end too: a key whose command is off reaches the list,
        // which would move the selection instead.
        if kind == Kind::List {
            c.add(
                Command::action(MOVE_UP, a.tr(k::settings::MOVE_UP))
                    .keys("ctrl+up")
                    .enabled(ready && picked),
            );
            c.add(
                Command::action(MOVE_DOWN, a.tr(k::settings::MOVE_DOWN))
                    .keys("ctrl+down")
                    .enabled(ready && picked),
            );
        }
    }

    /// Each command is off until the section is read and while a save is
    /// out, and a command that is off never arrives.
    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            EDIT => self.edit(cx),
            SAVE => self.save(cx),
            NEW if matches!(self.node_kind(), Kind::Map | Kind::List) => self.ask_new(cx, None),
            RENAME if self.renamable() => {
                if let Some(field) = self.selected() {
                    self.ask_rename(cx, &field.name, &field.name, None);
                }
            }
            MOVE_UP => self.shift(cx, -1),
            MOVE_DOWN => self.shift(cx, 1),
            DELETE if self.deletable() => {
                let Some(field) = self.selected() else { return };
                let a = self.app.borrow();
                let title = a.tr_with(
                    k::settings::DELETE_TITLE,
                    darkwire_i18n::args!["name" => field.label.as_str()],
                );
                let dialog = Dialog::confirm(&title, &a.tr(k::settings::DELETE_LINE))
                    .yes(&a.tr(k::settings::DELETE))
                    .hold();
                drop(a);
                self.target = Some(Target::Delete(field.pointer));
                cx.ask(DELETE, dialog);
            }
            _ => {}
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        let target = self.target.take();
        let fresh = self.fresh.take();
        let Answer::Yes(text) = answer else {
            if let Some(pointer) = fresh {
                self.set(cx, &pointer, None);
            }
            return;
        };
        match (id, target) {
            (DISCARD, _) => cx.back(),
            (KEY, _) => self.send_key(cx, &text),
            (EDIT, Some(Target::Edit(_))) if self.opened.as_ref() == Some(&text) => {
                self.opened = None;
            }
            (EDIT, Some(Target::Edit(field))) => match self.parse(&field, &text) {
                Ok(value) => self.set(cx, &field.pointer, value),
                Err(why) => {
                    self.fresh = fresh;
                    self.ask_value(cx, &field, &text, Some(&why));
                }
            },
            (NEW, Some(Target::New)) => {
                let name = text.trim();
                if name.is_empty() {
                    return;
                }
                match self.taken(name) {
                    Some(why) => self.ask_new(cx, Some(&why)),
                    None => self.add(cx, Some(name)),
                }
            }
            (RENAME, Some(Target::Rename(from))) => {
                let to = text.trim();
                if to.is_empty() || to == from {
                    return;
                }
                match self.taken(to) {
                    Some(why) => self.ask_rename(cx, &from, to, Some(&why)),
                    None => self.rename(cx, &from, to),
                }
            }
            (DELETE, Some(Target::Delete(pointer))) => {
                let list = self.node_kind() == Kind::List;
                // A renamed agent deleted goes under the name it was saved as.
                let mut d = self.draft.borrow_mut();
                if format!("{}{}", d.root, self.at) == "/agents/list" {
                    let name = pointer.rsplit('/').next().unwrap_or_default();
                    let name = name.replace("~1", "/").replace("~0", "~");
                    d.renames.retain(|(_, to)| *to != name);
                }
                if list {
                    d.forget_under(&self.at);
                }
                drop(d);
                self.set(cx, &pointer, None);
            }
            _ => {}
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        self.list.set_len(self.rows_len());
        if let Some(Action::Change(_, d)) = self.list.key(key)
            && !self.fetches.pending(&Req::Save)
        {
            self.step(cx, d);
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
        if !self.ready_to_show() {
            return match &self.load_error {
                Some(why) => {
                    let text = a.tr_with(
                        k::settings::FAILED,
                        darkwire_i18n::args!["reason" => why.as_str()],
                    );
                    ui.notice("triangle-alert", None, &text, "", &[]);
                }
                None => ui.notice("settings", None, &a.tr(k::settings::LOADING), "", &[]),
            };
        }
        let fields = self.fields();
        let keyed = self.keyed();
        if fields.is_empty() && !keyed {
            return ui.notice(
                "settings",
                None,
                &a.tr(k::settings::EMPTY),
                &a.tr(k::settings::EMPTY_NOTE),
                &[],
            );
        }
        let d = self.draft.borrow();
        let key_row = keyed
            .then(|| {
                let d = &d;
                self.node(d).and_then(|(node, _)| self.secret(d, &node))
            })
            .flatten()
            .map(|(_, key)| {
                let word = if d.present.get(&key).copied().unwrap_or(false) {
                    k::settings::SET
                } else {
                    k::settings::NOT_SET
                };
                (a.tr(k::settings::KEY), a.tr(word))
            });
        let values: Vec<(String, Option<String>)> = fields
            .iter()
            .map(|f| {
                let value = d.after.pointer(&f.pointer);
                let text = match (&f.kind, value) {
                    (Kind::List | Kind::Map, Some(v)) => {
                        let count = v.as_array().map_or_else(
                            || v.as_object().map_or(0, Map::len),
                            Vec::len,
                        );
                        a.tr_with(
                            k::settings::ITEMS,
                            darkwire_i18n::args!["count" => i64::try_from(count).unwrap_or(i64::MAX)],
                        )
                    }
                    (Kind::Union(_), Some(v)) => union_word(&d, &f.pointer, v),
                    (_, Some(v)) => self.text_of(f, v).lines().next().unwrap_or_default().to_owned(),
                    (_, None) => a.tr(k::settings::DEFAULT),
                };
                let full = format!("{}{}", d.root, f.pointer);
                // A link row carries what is wrong anywhere under it.
                let under = format!("{full}/");
                let link = matches!(f.kind, Kind::Object | Kind::Map | Kind::List | Kind::Union(_));
                let error = d
                    .errors
                    .iter()
                    .find(|(p, _)| *p == full || (link && p.starts_with(&under)))
                    .map(|(_, m)| m.clone());
                (text, error)
            })
            .collect();
        let mut rows: Vec<Row> = Vec::with_capacity(fields.len() + 1);
        if let Some((label, word)) = &key_row {
            rows.push(Row::link(label).value(word).icon("key-round"));
        }
        for (f, (text, error)) in fields.iter().zip(&values) {
            let value = d.after.pointer(&f.pointer);
            let mut row = match &f.kind {
                Kind::Bool => {
                    Row::toggle(&f.label, value.and_then(Value::as_bool).unwrap_or(false))
                }
                Kind::Object | Kind::Map | Kind::List | Kind::Union(_) => {
                    Row::link(&f.label).value(text)
                }
                // Its label is its value.
                _ if f.item => Row::link(&f.label),
                Kind::Choice(_) => Row::choice(&f.label, text),
                Kind::Other => Row::info(&f.label, text).dim(),
                _ if f.options.is_some() => Row::choice(&f.label, text),
                _ => Row::link(&f.label).value(text),
            };
            if let Some(why) = error {
                row = row.note(why).danger();
            }
            rows.push(row);
        }
        ui.list(&self.list, &rows);
    }
}
