//! Files: the chosen workspace's tree, one folder at a time, drawn as Gh0st
//! Files draws a folder. Esc or ".." goes up a level, and Esc closes the page
//! from the top. Enter opens a file of 64 KiB or
//! less here and a larger one in its app; "e" opens any file in its app,
//! from a copy on the device.
//!
//! The listing is not paged, so a folder keeps its first rows only and says
//! how many it left out.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use darkwire_i18n::device_keys as k;
use darkwire_i18n::format_bytes;
use darkwire_protocol::rest::{FileEntry, FileListResponse, SignedUrl};
use gh0st_app::prelude::*;
use gh0st_app::{Pick as Choosing, PickSpec};
use serde_json::{Value, json};

use crate::app::{Failure, Shared, encode};
use crate::copies::{self, Edit, Tracked};
use crate::net::fetch::{Fetches, MAX_BODY, NetError, SEND_MAX};
use crate::net::http::Response;
use crate::net::sock::Addr;
use crate::pages::document::{self, Document};
use crate::pages::pick::{Choice, Pick, Picked};
use crate::pages::{KEPT_NOTICE, failed, keep_notice, kept_told, status_word, unwinding};
use crate::render::kind::{Kind, kind_icon};

const OPEN: u32 = 1;
const NEW_FOLDER: u32 = 2;
const RENAME: u32 = 3;
const MOVE: u32 = 4;
const DELETE: u32 = 5;
const REFRESH: u32 = 6;
/// The second ask, for a folder that is not empty.
const DELETE_ALL: u32 = 7;
const UPLOAD: u32 = 8;
const OPEN_APP: u32 = 9;
/// Asked before an upload overwrites a file of the same name.
const REPLACE: u32 = 10;

/// An upload's body: the file's own bytes.
const BYTES: &str = "application/octet-stream";

/// The most rows one folder keeps.
const KEPT_ROWS: usize = 500;

/// A request this page started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    List,
    /// A change, and the note to show once it is made.
    Change(String),
    /// A delete that leaves a folder's contents be: the entry.
    Delete(FileEntry),
    /// The folder a file was chosen in, read again to see its name is free.
    Free(PathBuf, String),
    /// An upload, by the name it goes up as.
    Upload(String),
    /// A link to the entry's bytes.
    Link(FileEntry),
    /// The entry's bytes, to keep on the device and open.
    Bytes(FileEntry),
}

/// The page.
pub struct Files {
    app: Shared,
    workspace: String,
    /// The folder shown, empty at the root, as the server last named it.
    path: String,
    /// The folder's name, or the page's at the root.
    heading: String,
    rows: Option<Result<Vec<FileEntry>, String>>,
    /// Each row's icon, worked out once per listing.
    icons: Vec<&'static str>,
    /// Entries past [`KEPT_ROWS`], not kept.
    hidden: usize,
    list: List,
    fetches: Fetches<Req>,
    /// The entry a dialog or a pick was opened for.
    target: Option<FileEntry>,
    picked: Picked,
    /// Where a move can go, as folder paths: empty for the root.
    places: Vec<String>,
    /// The folder Esc came up from, selected once its parent is read.
    from: Option<String>,
    /// A folder just opened: the cursor goes to its first entry, past "..".
    top: bool,
    /// Set by a file opened from here once it is saved.
    saved: Rc<Cell<bool>>,
    /// The file to send, and its folder, once Replace is answered.
    sending: Option<(PathBuf, String)>,
}

impl Files {
    /// The root of the workspace new chats start in.
    pub fn new(app: Shared) -> Self {
        let (workspace, heading) = {
            let a = app.borrow();
            (a.workspace.clone(), a.tr(k::files::TITLE))
        };
        Self {
            app,
            workspace,
            path: String::new(),
            heading,
            rows: None,
            icons: Vec::new(),
            hidden: 0,
            list: List::new(),
            fetches: Fetches::default(),
            target: None,
            picked: Picked::default(),
            places: Vec::new(),
            from: None,
            top: false,
            saved: Rc::default(),
            sending: None,
        }
    }

    fn entries(&self) -> &[FileEntry] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }

    /// A ".." row heads a folder below the root once it is read. A failed
    /// read says Esc goes back, and nothing else does.
    fn up_row(&self) -> bool {
        !self.path.is_empty() && matches!(self.rows, Some(Ok(_)))
    }

    /// Rows above the entries.
    fn offset(&self) -> usize {
        usize::from(self.up_row())
    }

    /// The cursor is on "..".
    fn on_up(&self) -> bool {
        self.up_row() && self.list.selected() == 0
    }

    fn selected(&self) -> Option<FileEntry> {
        let i = self.list.selected().checked_sub(self.offset())?;
        self.entries().get(i).cloned()
    }

    fn send(&mut self, cx: &mut Cx, req: Req, method: &str, path: &str, body: Option<&Value>) {
        let body = body.map(Value::to_string);
        let request = self
            .app
            .borrow()
            .request(method, path, body.as_deref().map(str::as_bytes));
        self.start(cx, req, request);
    }

    fn start(&mut self, cx: &mut Cx, req: Req, request: Option<(Addr, Vec<u8>)>) {
        let Some((addr, request)) = request else {
            // No server to ask: no card for work that never starts.
            cx.idle();
            return;
        };
        if let Err(e) = self.fetches.start(cx, req.clone(), &addr, request) {
            self.done(cx, req, Err(e));
        }
    }

    fn listing(&self, folder: &str) -> String {
        let dir = if folder.is_empty() { "." } else { folder };
        format!(
            "/api/files?path={}&workspace={}",
            encode(dir),
            encode(&self.workspace)
        )
    }

    fn load(&mut self, cx: &mut Cx) {
        let path = self.listing(&self.path);
        self.send(cx, Req::List, "GET", &path, None);
    }

    /// Shows the folder at `path`, read afresh.
    fn go(&mut self, cx: &mut Cx, path: String) {
        self.heading = match path.rsplit('/').next() {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => self.app.borrow().tr(k::files::TITLE),
        };
        self.path = path;
        self.rows = None;
        self.hidden = 0;
        self.list = List::new();
        self.top = true;
        self.load(cx);
        cx.redraw();
    }

    /// To the parent, with the folder left selected there.
    fn up(&mut self, cx: &mut Cx) {
        self.from = Some(self.path.clone());
        let up = parent(&self.path);
        self.go(cx, up);
    }

    fn done(&mut self, cx: &mut Cx, req: Req, result: Result<Response, NetError>) {
        // A link read goes on to the download under the same card.
        let linked =
            matches!(&req, Req::Link(_)) && matches!(&result, Ok(r) if r.head.status == 200);
        if matches!(req, Req::Upload(_) | Req::Link(_) | Req::Bytes(_)) && !linked {
            cx.idle();
        }
        if let Req::Bytes(entry) = &req {
            return self.fetched(cx, entry, result);
        }
        if let (Req::Delete(entry), Ok(r)) = (&req, &result)
            && r.head.status == 409
            && let Some(count) = entry_count(&r.body)
        {
            return self.ask_all(cx, entry.clone(), count);
        }
        let answer = self.app.borrow().answer(result);
        let response = match answer {
            Ok(response) => response,
            Err(Failure::Why(why)) => {
                if req == Req::List {
                    self.rows = Some(Err(why));
                } else {
                    cx.toast_tone(Tone::Critical, &why);
                    self.load(cx);
                }
                cx.redraw();
                return;
            }
            Err(failure) => return failed(&self.app, cx, failure),
        };
        match req {
            Req::List => self.listed(&response.body),
            Req::Change(note) => {
                cx.toast(&note);
                self.load(cx);
            }
            Req::Delete(entry) => {
                let note = self.note(k::files::DELETED, &entry.name);
                cx.toast(&note);
                self.load(cx);
            }
            Req::Free(file, folder) => self.free(cx, file, folder, &response.body),
            Req::Upload(name) => {
                let note = self.note(k::files::SENT, &name);
                cx.toast(&note);
                self.load(cx);
            }
            Req::Link(entry) => self.linked(cx, entry, &response.body),
            Req::Bytes(_) => {}
        }
        cx.redraw();
    }

    fn listed(&mut self, body: &[u8]) {
        let Ok(listing) = serde_json::from_slice::<FileListResponse>(body) else {
            self.rows = Some(Err(self.app.borrow().tr(k::error::UNREADABLE)));
            return;
        };
        self.show(listing);
    }

    fn show(&mut self, listing: FileListResponse) {
        self.path = normalise(&listing.path);
        let mut entries = listing.entries;
        self.hidden = entries.len().saturating_sub(KEPT_ROWS);
        entries.truncate(KEPT_ROWS);
        let came_from = self
            .from
            .take()
            .and_then(|from| entries.iter().position(|e| e.path == from));
        self.icons = entries
            .iter()
            .map(|e| kind_icon(Kind::of(&e.name, e.is_directory)))
            .collect();
        let len = entries.len();
        self.rows = Some(Ok(entries));
        let up = self.offset();
        self.list.set_len(len + up);
        let top = std::mem::take(&mut self.top);
        if let Some(i) = came_from {
            self.list.select(i + up);
        } else if top {
            // Past "..": in an empty folder the list keeps it in range.
            self.list.select(up);
        }
    }

    fn note(&self, key: &str, name: &str) -> String {
        self.app
            .borrow()
            .tr_with(key, darkwire_i18n::args!["name" => name])
    }

    /// Enter: up on "..", into a folder, or a text file open.
    fn open(&mut self, cx: &mut Cx) {
        if self.fetches.any() {
            return;
        }
        if self.on_up() {
            return self.up(cx);
        }
        let Some(entry) = self.selected() else { return };
        if entry.is_directory {
            self.go(cx, normalise(&entry.path));
        } else if entry.size_bytes > document::OPEN_LIMIT {
            self.open_app(cx, entry);
        } else {
            cx.push(Document::new(
                self.app.clone(),
                &self.workspace,
                entry,
                self.saved.clone(),
            ));
        }
    }

    /// Where the copy of `entry` is kept on the device, if copies are.
    fn copy_of(&self, cx: &Cx, entry: &FileEntry) -> Option<PathBuf> {
        let a = self.app.borrow();
        let root = a.copies_dir(cx)?;
        let server = a.server.as_ref()?.to_string();
        Some(copies::place(
            &root,
            &server,
            &self.workspace,
            &entry.path,
            &entry.name,
        ))
    }

    /// The tracking for a copy that can be sent back: plain text whose save
    /// fits one request as it stands.
    fn trackable(&self, entry: &FileEntry, copy: &Path, bytes: &[u8]) -> Option<Tracked> {
        // Its request could not be smaller: not worth building to see.
        if bytes.len() > SEND_MAX {
            return None;
        }
        let text = std::str::from_utf8(bytes).ok()?;
        let a = self.app.borrow();
        let t = Tracked {
            copy: copy.to_path_buf(),
            server: a.server.as_ref()?.to_string(),
            workspace: self.workspace.clone(),
            path: entry.path.clone(),
            base_ms: entry.modified_at_ms,
            digest: copies::digest(bytes),
            seen: None,
            sending: None,
        };
        let (_, request) = a.save_request(&t, text)?;
        (request.len() <= SEND_MAX).then_some(t)
    }

    /// Whether the copy can be opened as it is, without a download. An edit
    /// not yet on the server is never downloaded over.
    fn reusable(&self, cx: &mut Cx, entry: &FileEntry, copy: &Path) -> bool {
        let tracked = {
            let a = self.app.borrow();
            a.tracked.iter().find(|t| t.copy == copy).cloned()
        };
        if let Some(t) = tracked {
            let sent =
                t.sending.is_none() && matches!(copies::edit_of(&t), Edit::Same(_) | Edit::Gone);
            if !sent {
                let why = self.note(k::files::UNSENT, &entry.name);
                cx.toast_tone(Tone::Warning, &why);
                return true;
            }
            // A time no later than the last save's is a listing read before
            // it: only a later one means the server moved on.
            return entry.modified_at_ms <= t.base_ms && copy.exists();
        }
        let Some(folder) = copy.parent() else {
            return false;
        };
        // Edited in an earlier run, which could not send it.
        if !copies::clean(folder) {
            let moved = copies::aside_of(copy)
                .ok_or(std::io::ErrorKind::InvalidInput.into())
                .and_then(|aside| copies::set_aside(copy, &aside));
            return match moved {
                Ok(to) => {
                    keep_notice(&self.app, cx, k::files::EARLIER, &to);
                    false
                }
                Err(e) => {
                    let why = self.app.borrow().tr_with(
                        k::files::ASIDE_FAILED,
                        darkwire_i18n::args!["name" => entry.name.as_str(), "reason" => e.to_string()],
                    );
                    cx.toast_tone(Tone::Critical, &why);
                    true
                }
            };
        }
        // Not this run's to vouch for: a writable copy is fetched again.
        !copies::writable(folder) && copies::fresh(copy, entry.size_bytes, entry.modified_at_ms)
    }

    /// A file in the app its type opens with, from a copy on the device.
    fn open_app(&mut self, cx: &mut Cx, entry: FileEntry) {
        if entry.size_bytes > MAX_BODY as u64 {
            let size = format_bytes(entry.size_bytes);
            let why = self.app.borrow().tr_with(
                k::files::TOO_BIG,
                darkwire_i18n::args!["size" => size.as_str()],
            );
            return cx.toast(&why);
        }
        // The server names the file, and the name becomes a path here.
        if !fits(&entry.name) || entry.name == copies::BASE {
            let why = self.note(k::files::UNSAVABLE, &entry.name);
            return cx.toast_tone(Tone::Warning, &why);
        }
        let Some(copy) = self.copy_of(cx, &entry) else {
            let why = self.note(k::files::UNSAVABLE, &entry.name);
            return cx.toast_tone(Tone::Warning, &why);
        };
        if self.reusable(cx, &entry, &copy) {
            return cx.open_file(&copy);
        }
        let body = json!({"path": entry.path, "workspaceId": self.workspace});
        cx.busy(&self.note(k::files::FETCHING, &entry.name));
        self.send(
            cx,
            Req::Link(entry),
            "POST",
            "/api/files/signed-url",
            Some(&body),
        );
    }

    fn linked(&mut self, cx: &mut Cx, entry: FileEntry, body: &[u8]) {
        // The link goes on the request line as it is, so it must be one.
        let url = serde_json::from_slice::<SignedUrl>(body)
            .ok()
            .map(|link| link.url)
            .filter(|url| {
                url.starts_with("/api/media/") && url.bytes().all(|b| b.is_ascii_graphic())
            });
        let Some(url) = url else {
            cx.idle();
            let why = self.app.borrow().tr(k::error::UNREADABLE);
            return cx.toast_tone(Tone::Critical, &why);
        };
        // The link is the credential: the session stays home.
        let request = self.app.borrow().request_as(None, "GET", &url, None);
        self.start(cx, Req::Bytes(entry), request);
    }

    fn fetched(&mut self, cx: &mut Cx, entry: &FileEntry, result: Result<Response, NetError>) {
        // A link refused or gone is about the link, never the session, so a
        // 401 here does not sign out.
        let bytes = match result {
            Ok(r) if r.head.status == 200 => r.body,
            Ok(r) => {
                let why = self.app.borrow().status_error(&r);
                return cx.toast_tone(Tone::Critical, &why);
            }
            Err(e) => {
                let why = self.app.borrow().net_error(&e);
                return cx.toast_tone(Tone::Critical, &why);
            }
        };
        let Some(copy) = self.copy_of(cx, entry) else {
            return;
        };
        if let Some(root) = copy.parent().and_then(Path::parent) {
            copies::prune(root, copies::KEPT - 1);
        }
        let tracked = self.trackable(entry, &copy, &bytes);
        match copies::keep(&copy, &bytes, entry.modified_at_ms, tracked.is_some()) {
            Ok(()) => {
                let mut a = self.app.borrow_mut();
                a.tracked.retain(|t| t.copy != copy);
                a.tracked.extend(tracked);
                drop(a);
                cx.open_file(&copy);
            }
            Err(e) => {
                let why = self.app.borrow().tr_with(
                    k::files::KEEP_FAILED,
                    darkwire_i18n::args!["name" => entry.name.as_str(), "reason" => e.to_string()],
                );
                cx.toast_tone(Tone::Critical, &why);
            }
        }
    }

    fn upload_path(&self, folder: &str, name: &str) -> String {
        format!(
            "/api/files/upload?path={}&workspace={}",
            encode(&join(folder, name)),
            encode(&self.workspace)
        )
    }

    /// Whether `size` bytes sent as `name` fit in one request.
    fn sendable(&self, name: &str, size: u64) -> bool {
        let Ok(size) = usize::try_from(size) else {
            return false;
        };
        let path = self.upload_path(&self.path, name);
        let head = self.app.borrow().head_len("POST", &path, size, BYTES);
        head.saturating_add(size) <= SEND_MAX
    }

    /// A file from the chooser: checked before a byte of it is read, then
    /// the folder read again to see its name is free.
    fn choose(&mut self, cx: &mut Cx, file: PathBuf) {
        let Some(name) = local_name(&file) else {
            let why = self.app.borrow().tr(k::files::UNSENDABLE);
            return cx.toast_tone(Tone::Warning, &why);
        };
        let size = match fs::metadata(&file) {
            Ok(m) => m.len(),
            Err(e) => return self.unread(cx, &name, &e),
        };
        if size == 0 {
            let why = self.note(k::files::EMPTY_FILE, &name);
            return cx.toast_tone(Tone::Warning, &why);
        }
        if !self.sendable(&name, size) {
            return self.too_big_to_send(cx, size);
        }
        let folder = self.path.clone();
        let path = self.listing(&folder);
        self.send(cx, Req::Free(file, folder), "GET", &path, None);
    }

    fn free(&mut self, cx: &mut Cx, file: PathBuf, folder: String, body: &[u8]) {
        let Ok(listing) = serde_json::from_slice::<FileListResponse>(body) else {
            let why = self.app.borrow().tr(k::error::UNREADABLE);
            return cx.toast_tone(Tone::Critical, &why);
        };
        let name = local_name(&file).unwrap_or_default();
        // Every entry, not only the rows kept.
        let there = listing
            .entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.is_directory);
        // The user may have gone up a level meanwhile.
        if folder == self.path {
            self.show(listing);
        }
        match there {
            Some(true) => {
                let why = self.note(k::files::FOLDER_THERE, &name);
                cx.toast_tone(Tone::Warning, &why);
            }
            Some(false) => {
                let dialog = {
                    let a = self.app.borrow();
                    Dialog::confirm(
                        &self.note(k::files::REPLACE_TITLE, &name),
                        &a.tr(k::files::REPLACE_LINE),
                    )
                    .yes(&a.tr(k::files::REPLACE))
                    .hold()
                };
                self.sending = Some((file, folder));
                cx.ask(REPLACE, dialog);
            }
            None => self.send_file(cx, &file, &folder),
        }
    }

    fn send_file(&mut self, cx: &mut Cx, file: &Path, folder: &str) {
        let name = local_name(file).unwrap_or_default();
        let mut bytes = Vec::new();
        // A file that grew since it was checked is read one byte past what
        // can go, and Fetch refuses it.
        let read =
            File::open(file).and_then(|f| f.take(SEND_MAX as u64 + 1).read_to_end(&mut bytes));
        if let Err(e) = read {
            return self.unread(cx, &name, &e);
        }
        if bytes.is_empty() {
            let why = self.note(k::files::EMPTY_FILE, &name);
            return cx.toast_tone(Tone::Warning, &why);
        }
        let request = self.app.borrow().request_typed(
            "POST",
            &self.upload_path(folder, &name),
            &bytes,
            BYTES,
        );
        drop(bytes);
        cx.busy(&self.note(k::files::SENDING, &name));
        self.start(cx, Req::Upload(name), request);
    }

    fn unread(&self, cx: &mut Cx, name: &str, e: &std::io::Error) {
        let why = self.app.borrow().tr_with(
            k::files::READ_LOCAL_FAILED,
            darkwire_i18n::args!["name" => name, "reason" => e.to_string()],
        );
        cx.toast_tone(Tone::Critical, &why);
    }

    fn too_big_to_send(&self, cx: &mut Cx, size: u64) {
        let size = format_bytes(size);
        let why = self.app.borrow().tr_with(
            k::files::TOO_BIG_TO_SEND,
            darkwire_i18n::args!["size" => size.as_str()],
        );
        cx.toast_tone(Tone::Warning, &why);
    }

    fn ask(&mut self, cx: &mut Cx, id: u32) {
        // Keys work for 300 ms before the busy card shows.
        if self.fetches.any() {
            return;
        }
        let target = if id == NEW_FOLDER {
            None
        } else {
            self.selected()
        };
        if id != NEW_FOLDER && target.is_none() {
            return;
        }
        let dialog = {
            let a = self.app.borrow();
            match (id, &target) {
                (NEW_FOLDER, _) => Dialog::text(&a.tr(k::files::NEW_FOLDER), &a.tr(k::files::NAME))
                    .yes(&a.tr(k::files::CREATE)),
                (RENAME, Some(entry)) => Dialog::text(&a.tr(k::files::RENAME), "")
                    .value(&entry.name)
                    .yes(&a.tr(k::sessions::SAVE)),
                (DELETE, Some(entry)) => Dialog::confirm(
                    &self.note(k::files::DELETE_TITLE, &entry.name),
                    &a.tr(k::files::DELETE_LINE),
                )
                .yes(&a.tr(k::sessions::DELETE_YES))
                .hold(),
                _ => return,
            }
        };
        self.target = target;
        cx.ask(id, dialog);
    }

    /// The same name dialog again, saying why the last answer would not do.
    fn ask_again(&mut self, cx: &mut Cx, id: u32, text: &str) {
        let dialog = {
            let a = self.app.borrow();
            let (title, placeholder, yes) = if id == NEW_FOLDER {
                (k::files::NEW_FOLDER, a.tr(k::files::NAME), k::files::CREATE)
            } else {
                (k::files::RENAME, String::new(), k::sessions::SAVE)
            };
            Dialog::text(&a.tr(title), &placeholder)
                .value(text)
                .yes(&a.tr(yes))
                .error(&a.tr(k::files::BAD_NAME))
        };
        cx.ask(id, dialog);
    }

    /// A folder that is not empty: whether its contents go too.
    fn ask_all(&mut self, cx: &mut Cx, entry: FileEntry, count: u64) {
        let dialog = {
            let a = self.app.borrow();
            let line = a.tr_with(
                k::files::FULL_LINE,
                darkwire_i18n::args!["count" => i64::try_from(count).unwrap_or(i64::MAX)],
            );
            Dialog::confirm(&self.note(k::files::FULL_TITLE, &entry.name), &line)
                .yes(&a.tr(k::sessions::DELETE_YES))
                .hold()
        };
        self.target = Some(entry);
        cx.ask(DELETE_ALL, dialog);
    }

    /// Move: a pick of the folder above and the folders beside it.
    fn ask_where(&mut self, cx: &mut Cx) {
        if self.fetches.any() {
            return;
        }
        let Some(entry) = self.selected() else { return };
        let mut places = Vec::new();
        let mut choices = Vec::new();
        if !self.path.is_empty() {
            places.push(parent(&self.path));
            choices.push(Choice::new(self.app.borrow().tr(k::files::UP)));
        }
        for folder in self
            .entries()
            .iter()
            .filter(|e| e.is_directory && e.path != entry.path)
        {
            places.push(normalise(&folder.path));
            choices.push(Choice::new(&folder.name));
        }
        if places.is_empty() {
            return;
        }
        let title = self.note(k::files::MOVE_TITLE, &entry.name);
        self.places = places;
        self.target = Some(entry);
        cx.push(Pick::new(
            self.app.clone(),
            &title,
            choices,
            self.picked.clone(),
        ));
    }

    fn move_to(&mut self, cx: &mut Cx, place: usize) {
        let (Some(entry), Some(place)) = (self.target.take(), self.places.get(place).cloned())
        else {
            return;
        };
        let body = json!({
            "from": entry.path,
            "to": join(&place, &entry.name),
            "workspaceId": self.workspace,
        });
        let note = self.note(k::files::MOVED, &entry.name);
        self.send(
            cx,
            Req::Change(note),
            "POST",
            "/api/files/move",
            Some(&body),
        );
    }

    fn delete(&mut self, cx: &mut Cx, entry: FileEntry, all: bool) {
        let mut path = format!(
            "/api/files?path={}&workspace={}",
            encode(&entry.path),
            encode(&self.workspace)
        );
        if all {
            path.push_str("&recursive=true");
            let note = self.note(k::files::DELETED, &entry.name);
            self.send(cx, Req::Change(note), "DELETE", &path, None);
        } else {
            self.send(cx, Req::Delete(entry), "DELETE", &path, None);
        }
    }
}

impl Page for Files {
    fn title(&self) -> &str {
        &self.heading
    }

    fn icon(&self) -> &'static str {
        "folder"
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        self.app.borrow_mut().depth += 1;
        self.load(cx);
    }

    fn stop(&mut self, _: &mut Cx) {
        self.app.borrow_mut().depth -= 1;
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if unwinding(&self.app, cx) {
            return;
        }
        if let Some(i) = self.picked.take() {
            self.move_to(cx, i);
        }
        if self.saved.take() {
            self.load(cx);
        }
    }

    fn back(&mut self, cx: &mut Cx) -> bool {
        if self.path.is_empty() {
            return true;
        }
        self.up(cx);
        false
    }

    fn can_back(&self) -> bool {
        !self.path.is_empty()
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let picked = self.selected();
        c.add(
            Command::action(OPEN, a.tr(k::chat::OPEN))
                .keys("enter")
                .enabled(picked.is_some() || self.on_up()),
        );
        c.add(
            Command::action(NEW_FOLDER, a.tr(k::files::NEW_FOLDER))
                .keys("n")
                .chip(6, "plus", a.words.new)
                .opens()
                .enabled(self.rows.as_ref().is_some_and(Result::is_ok)),
        );
        c.add(
            Command::action(RENAME, a.tr(k::files::RENAME))
                .keys("r")
                .opens()
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(MOVE, a.tr(k::files::MOVE))
                .keys("m")
                .opens()
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(DELETE, a.tr(k::sessions::DELETE))
                .keys("d")
                .opens()
                .enabled(picked.is_some()),
        );
        c.add(
            Command::action(OPEN_APP, a.tr(k::files::OPEN_APP))
                .keys("e")
                .enabled(picked.as_ref().is_some_and(|e| !e.is_directory)),
        );
        c.add(
            Command::action(UPLOAD, a.tr(k::files::UPLOAD))
                .keys("u")
                .opens(),
        );
        c.add(Command::action(REFRESH, a.tr(k::sessions::REFRESH)).keys("g"));
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            OPEN => self.open(cx),
            REFRESH if !self.fetches.pending(&Req::List) => self.load(cx),
            MOVE => self.ask_where(cx),
            NEW_FOLDER | RENAME | DELETE => self.ask(cx, id),
            // Keys work for 300 ms before the busy card shows.
            UPLOAD if !self.fetches.any() => {
                cx.pick(PickSpec::open());
            }
            OPEN_APP if !self.fetches.any() => {
                if let Some(entry) = self.selected() {
                    self.open_app(cx, entry);
                }
            }
            _ => {}
        }
    }

    fn picked(&mut self, _: Choosing, paths: Option<Vec<PathBuf>>, cx: &mut Cx) {
        if let Some(file) = paths.and_then(|p| p.into_iter().next()) {
            self.choose(cx, file);
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        if id == KEPT_NOTICE {
            return kept_told(&self.app, cx);
        }
        if id == REPLACE {
            if let (Answer::Yes(_), Some((file, folder))) = (&answer, self.sending.take()) {
                self.send_file(cx, &file, &folder);
            }
            return;
        }
        let target = self.target.take();
        let Answer::Yes(text) = answer else { return };
        let name = text.trim();
        match (id, target) {
            (NEW_FOLDER | RENAME, target) if !fits(name) => {
                self.target = target;
                self.ask_again(cx, id, name);
            }
            (NEW_FOLDER, _) => {
                let body = json!({
                    "path": join(&self.path, name),
                    "workspaceId": self.workspace,
                });
                let note = self.note(k::files::CREATED, name);
                self.send(
                    cx,
                    Req::Change(note),
                    "POST",
                    "/api/files/directory",
                    Some(&body),
                );
            }
            (RENAME, Some(entry)) if name != entry.name => {
                let body = json!({
                    "from": entry.path,
                    "to": join(&parent(&entry.path), name),
                    "workspaceId": self.workspace,
                });
                let note = self.note(k::files::RENAMED, name);
                self.send(
                    cx,
                    Req::Change(note),
                    "POST",
                    "/api/files/move",
                    Some(&body),
                );
            }
            (DELETE, Some(entry)) => self.delete(cx, entry, false),
            (DELETE_ALL, Some(entry)) => self.delete(cx, entry, true),
            _ => {}
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        self.list.set_len(self.entries().len() + self.offset());
        if let Some(Action::Open(_)) = self.list.key(key) {
            self.open(cx);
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
        let entries = match &self.rows {
            None => return ui.message("refresh-cw", &a.tr(k::files::LOADING)),
            Some(Err(why)) => {
                let back = a.tr(k::files::BACK);
                return ui.notice(
                    "triangle-alert",
                    Some(Tone::Critical),
                    &a.tr(k::files::FAILED),
                    why,
                    &[("Esc", &back)],
                );
            }
            Some(Ok(entries)) => entries,
        };
        // Plain icons, with no tile behind each: a tile on every row of a
        // long list is noise.
        let up = Row::text("..").icon("folder-up").plain();
        if entries.is_empty() {
            if self.up_row() {
                ui.list(&self.list, &[up]);
            }
            return ui.message("folder-open", &a.tr(k::files::EMPTY));
        }
        let sizes: Vec<String> = entries
            .iter()
            .map(|e| {
                if e.is_directory {
                    String::new()
                } else {
                    format_bytes(e.size_bytes)
                }
            })
            .collect();
        let more = a.tr_with(
            k::files::MORE,
            darkwire_i18n::args!["count" => i64::try_from(self.hidden).unwrap_or(i64::MAX)],
        );
        let mut rows: Vec<Row> = Vec::with_capacity(entries.len() + 2);
        if self.up_row() {
            rows.push(up);
        }
        rows.extend(
            entries
                .iter()
                .zip(&sizes)
                .zip(&self.icons)
                .map(|((e, size), icon)| {
                    let row = if e.is_directory {
                        Row::link(&e.name)
                    } else {
                        Row::info(&e.name, size)
                    };
                    row.icon(icon).plain()
                }),
        );
        if self.hidden > 0 {
            rows.push(Row::text(&more).icon("info").dim().plain());
        }
        ui.list(&self.list, &rows);
    }
}

/// One name the server can join to a folder: no slash, and not a step up
/// or in place.
fn fits(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && name != "." && name != ".."
}

/// A local file's name, when it is UTF-8 and so can go in a query.
fn local_name(file: &Path) -> Option<String> {
    file.file_name().and_then(OsStr::to_str).map(str::to_owned)
}

/// The listing's spelling of a folder: no `./` before, no `/` after, and the
/// root as the empty string.
fn normalise(path: &str) -> String {
    let mut path = path.trim();
    if let Some(rest) = path.strip_prefix("./") {
        path = rest.trim_start_matches('/');
    }
    let path = path.trim_end_matches('/');
    if path == "." {
        String::new()
    } else {
        path.to_owned()
    }
}

fn join(dir: &str, name: &str) -> String {
    let dir = normalise(dir);
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn parent(path: &str) -> String {
    let path = normalise(path);
    path.rfind('/')
        .map_or_else(String::new, |cut| path[..cut].to_owned())
}

/// How many entries a folder the server would not delete holds.
fn entry_count(body: &[u8]) -> Option<u64> {
    serde_json::from_slice::<Value>(body).ok()?["error"]["details"]["entryCount"].as_u64()
}
