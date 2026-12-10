//! An approval: what the call wants to do, and Once, Session, Always or
//! Deny. A string the socket clipped opens whole in the reader.

use darkwire_i18n::device_keys as k;
use darkwire_protocol::tools::ToolRisk;
use gh0st_app::prelude::*;

use crate::app::{App, Shared, encode};
use crate::pages::pick::{Choice, Pick, Picked};
use crate::pages::reader::Reader;
use crate::pages::{status_word, unwinding};
use crate::widgets::text_view::TextView;

const ONCE: u32 = 1;
const SESSION: u32 = 2;
const DENY: u32 = 3;
const READ: u32 = 4;
const ALWAYS: u32 = 5;

/// How long a new page takes no answer, so a key meant for what was there
/// before, or pressed twice, cannot approve a call nobody has read.
pub const ARM_MS: u64 = 500;

/// What a pick on top of the page was for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Picking {
    Read,
    /// The command rules offered, in the order shown.
    Rule(Vec<Vec<String>>),
}

/// The approval page.
pub struct Approval {
    app: Shared,
    title: String,
    /// The call it was opened for.
    call: Option<String>,
    /// What was chosen on the pick above, and what it was for.
    picked: Picked,
    picking: Option<Picking>,
    tick: Option<Timer>,
    /// Running until the page takes an answer.
    arming: Option<Timer>,
    view: TextView,
}

impl Approval {
    /// The page for the approval `app` holds.
    pub fn new(app: Shared) -> Self {
        let title = app.borrow().tr(k::approval::TITLE);
        Self {
            app,
            title,
            call: None,
            picked: Picked::default(),
            picking: None,
            tick: None,
            arming: None,
            view: TextView::new(),
        }
    }

    /// Whether the call it shows still waits.
    fn live(&self, a: &App) -> bool {
        a.store
            .prompt
            .as_ref()
            .is_some_and(|p| Some(&p.call) == self.call.as_ref())
            && left(a).is_some_and(|s| s > 0)
    }

    fn reply(&mut self, cx: &mut Cx, approved: bool, scope: &str, rule: Option<Vec<String>>) {
        let mut a = self.app.borrow_mut();
        if !self.live(&a) {
            return;
        }
        let Some(call) = self.call.clone() else {
            return;
        };
        let mut frame = serde_json::json!({"type": "tool.approve", "callId": call, "approved": approved, "scope": scope});
        if let Some(argv) = rule {
            frame["rule"] = serde_json::json!({"action": "allow", "argv": argv});
        }
        a.send(cx, frame.to_string());
        a.store.prompt = None;
        drop(a);
        cx.back();
    }

    /// Opens the clipped string at `i` in the reader.
    fn read(&mut self, cx: &mut Cx, i: usize) {
        let a = self.app.borrow();
        let (Some(p), Some(t)) = (&a.store.prompt, &a.store.transcript) else {
            return;
        };
        let Some(clip) = p.clipped.get(i) else {
            return;
        };
        let mut base = format!(
            "/api/sessions/{}/calls/{}?turnId={}&part=args",
            encode(&t.key),
            encode(&p.call),
            encode(&p.turn)
        );
        if let Some(scope) = &p.scope {
            base.push_str("&scope=");
            base.push_str(&encode(scope));
        }
        let reader = Reader::new(self.app.clone(), &clip.path, &base, &clip.path);
        drop(a);
        cx.push(reader);
    }

    /// One clipped string opens at once; several ask which.
    fn choose(&mut self, cx: &mut Cx) {
        let a = self.app.borrow();
        let Some(p) = &a.store.prompt else { return };
        if p.clipped.len() < 2 {
            drop(a);
            self.read(cx, 0);
            return;
        }
        let choices = p
            .clipped
            .iter()
            .map(|c| {
                Choice::new(c.path.as_str()).hint(a.tr_with(
                    k::call::CHARS,
                    darkwire_i18n::args!["chars" => i64::try_from(c.chars).unwrap_or(i64::MAX)],
                ))
            })
            .collect();
        let pick = Pick::new(
            self.app.clone(),
            &a.tr(k::call::READ),
            choices,
            self.picked.clone(),
        );
        drop(a);
        self.picking = Some(Picking::Read);
        cx.push(pick);
    }

    /// The command this call runs, when a standing rule may cover it: not
    /// through a shell.
    fn command(a: &App) -> Option<&[String]> {
        a.store
            .prompt
            .as_ref()
            .filter(|p| !p.shell)
            .and_then(|p| p.argv.as_deref())
            .filter(|argv| !argv.is_empty())
    }

    /// Offers the rules that would cover this call, narrowest wildcard
    /// first: the exact command is what Session already covers.
    fn always(&mut self, cx: &mut Cx) {
        let a = self.app.borrow();
        let Some(argv) = Self::command(&a) else {
            return;
        };
        let mut rules = patterns(argv);
        rules.rotate_left(1);
        let choices = rules
            .iter()
            .map(|r| Choice::new(format_pattern(r)))
            .collect();
        let pick = Pick::new(
            self.app.clone(),
            &a.tr(k::approval::ALWAYS),
            choices,
            self.picked.clone(),
        );
        drop(a);
        self.picking = Some(Picking::Rule(rules));
        cx.push(pick);
    }
}

impl Page for Approval {
    fn title(&self) -> &str {
        &self.title
    }

    fn status(&self) -> Option<(&str, Tone)> {
        status_word(&self.app.borrow())
    }

    fn start(&mut self, cx: &mut Cx) {
        let mut a = self.app.borrow_mut();
        a.approval_open = true;
        a.depth += 1;
        self.call = a.store.prompt.as_ref().map(|p| p.call.clone());
        let text = body(&a);
        drop(a);
        self.view.set(text);
        self.tick = Some(cx.after(1000));
        self.arming = Some(cx.after(ARM_MS));
    }

    fn uncovered(&mut self, cx: &mut Cx) {
        if unwinding(&self.app, cx) {
            return;
        }
        let picking = self.picking.take();
        match (self.picked.take(), picking) {
            (Some(i), Some(Picking::Read)) => self.read(cx, i),
            (Some(i), Some(Picking::Rule(mut rules))) if i < rules.len() => {
                self.reply(cx, true, "session", Some(rules.swap_remove(i)));
            }
            _ => {}
        }
    }

    fn stop(&mut self, _: &mut Cx) {
        let mut a = self.app.borrow_mut();
        a.approval_open = false;
        a.depth -= 1;
    }

    fn bars(&self) -> Bars {
        let a = self.app.borrow();
        let off = !self.live(&a);
        let w = a.words;
        // Deny is held, as a loss is: X is Down on a page that is not typing,
        // so no letter could carry it.
        Bars::top()
            .chip(5, Chip::new("check", w.once).runs(ONCE).disabled(off))
            .chip(
                6,
                Chip::new("check-check", w.session)
                    .runs(SESSION)
                    .disabled(off),
            )
            .chip(
                7,
                Chip::new("x", w.deny)
                    .runs(DENY)
                    .danger()
                    .hold()
                    .disabled(off),
            )
    }

    fn commands(&self, c: &mut Commands) {
        let a = self.app.borrow();
        let live = self.live(&a);
        c.add(
            Command::action(ONCE, a.tr(k::approval::ONCE))
                .keys("o")
                .enabled(live),
        );
        c.add(
            Command::action(SESSION, a.tr(k::approval::SESSION))
                .keys("s")
                .enabled(live),
        );
        c.add(
            Command::action(ALWAYS, a.tr(k::approval::ALWAYS))
                .keys("a")
                .enabled(live && Self::command(&a).is_some()),
        );
        c.add(
            Command::action(DENY, a.tr(k::approval::DENY))
                .confirm()
                .enabled(live),
        );
        c.add(
            Command::action(READ, a.tr(k::call::READ))
                .keys("enter")
                .enabled(
                    a.store
                        .prompt
                        .as_ref()
                        .is_some_and(|p| !p.clipped.is_empty()),
                ),
        );
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            ONCE | SESSION | ALWAYS | DENY if self.arming.is_some() => {}
            ONCE => self.reply(cx, true, "once", None),
            SESSION => self.reply(cx, true, "session", None),
            ALWAYS => self.always(cx),
            DENY => self.reply(cx, false, "once", None),
            READ => self.choose(cx),
            _ => {}
        }
    }

    fn key(&mut self, key: Key, _: &mut Cx) {
        self.view.key(key);
    }

    fn timer(&mut self, timer: Timer, cx: &mut Cx) {
        if self.tick == Some(timer) {
            let live = self.live(&self.app.borrow());
            self.tick = live.then(|| cx.after(1000));
        }
        if self.arming == Some(timer) {
            self.arming = None;
        }
    }

    fn draw(&self, ui: &mut Ui) {
        let a = self.app.borrow();
        let Some(p) = &a.store.prompt else {
            ui.notice("check", None, &a.tr(k::approval::EXPIRED), "", &[]);
            return;
        };
        let risk = a.tr(match p.risk {
            ToolRisk::Safe => k::approval::risk::SAFE,
            ToolRisk::Write => k::approval::risk::WRITE,
            ToolRisk::Exec => k::approval::risk::EXEC,
            ToolRisk::Network => k::approval::risk::NETWORK,
        });
        let left = match left(&a) {
            Some(s) if s > 0 => a.tr_with(k::approval::LEFT, darkwire_i18n::args!["seconds" => s]),
            _ => a.tr(k::approval::EXPIRED),
        };
        let tone = if matches!(p.risk, ToolRisk::Safe) {
            Tone::Info
        } else {
            Tone::Warning
        };
        ui.header(&Header::new(&p.name).meta(&left).tag(&risk, tone));
        let mono = ui.theme().f.mono;
        self.view.draw(ui, mono);
    }
}

/// Seconds left, by the server's clock.
fn left(a: &App) -> Option<i64> {
    let p = a.store.prompt.as_ref()?;
    let now = i64::try_from(App::wall_ms()).unwrap_or(0) + a.store.clock_skew;
    Some((i64::try_from(p.expires_at_ms).unwrap_or(0) - now) / 1000)
}

/// What the page shows: the command line, the clipped strings, and the
/// arguments.
fn body(a: &App) -> String {
    let Some(p) = &a.store.prompt else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(argv) = &p.argv {
        out.push_str(&a.tr(k::approval::COMMAND));
        out.push_str(":\n$ ");
        out.push_str(&argv.join(" "));
        out.push_str("\n\n");
    }
    for clip in &p.clipped {
        out.push_str(&a.tr_with(
            k::call::CLIPPED,
            darkwire_i18n::args!["path" => clip.path.as_str(), "chars" => i64::try_from(clip.chars).unwrap_or(i64::MAX)],
        ));
        out.push('\n');
    }
    if !p.clipped.is_empty() {
        out.push('\n');
    }
    out.push_str(&serde_json::to_string_pretty(&p.args).unwrap_or_default());
    out
}

/// The last token of a rule: any arguments after it.
const REST: &str = "*";

/// A program's name as a rule matches it: no folder, no Windows extension.
fn binary_name(program: &str) -> &str {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let lower = name.to_ascii_lowercase();
    [".exe", ".com", ".bat", ".cmd", ".ps1"]
        .iter()
        .find(|ext| lower.ends_with(*ext) && lower.len() > ext.len())
        .map_or(name, |ext| &name[..name.len() - ext.len()])
}

/// The rules offered for `argv`: the exact command, then a wildcard after
/// each of its first three tokens, widest last.
pub fn patterns(argv: &[String]) -> Vec<Vec<String>> {
    let Some((program, rest)) = argv.split_first() else {
        return Vec::new();
    };
    let mut head = vec![binary_name(program).to_owned()];
    head.extend(rest.iter().cloned());
    let mut out = vec![head.clone()];
    for keep in (1..=head.len().min(3)).rev() {
        let mut rule = head[..keep].to_vec();
        rule.push(REST.to_owned());
        out.push(rule);
    }
    out
}

/// A rule as the agent editor shows it: a token with a space or a quote
/// is quoted.
pub fn format_pattern(argv: &[String]) -> String {
    argv.iter()
        .map(|token| {
            if token.is_empty() {
                "''".to_owned()
            } else if token.contains(|c: char| c.is_whitespace() || "'\"\\".contains(c)) {
                let mut quoted = String::from('"');
                for c in token.chars() {
                    if c == '"' || c == '\\' {
                        quoted.push('\\');
                    }
                    quoted.push(c);
                }
                quoted.push('"');
                quoted
            } else {
                token.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
