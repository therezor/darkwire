//! `darkwire preset`: what it shows, when it asks, and what it writes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::path::{Path, PathBuf};

use darkwire::Streams;
use darkwire::ask::{LineReader, ScriptedReader};
use darkwire::i18n::Env;
use darkwire::program::{Globals, PresetCommand, PresetInstall};
use darkwire_core::config::parse_config;
use darkwire_core::{ErrorKind, Result};
use darkwire_protocol::{Config, EnvironmentDefinition};
use darkwire_security::PolicyStore;
use tempfile::TempDir;

const PRESET: &str = "schema: darkwire.preset/1\nid: demo\nversion: 2.1.0\nlabel: Demo\n\
description: Shows how.\nagents:\n  lead:\n    label: Lead\n    systemPrompt: |\n      \
Lead the work.\n      Ask the helper.\n    tools: {read: allow, exec: ask}\n    \
subagents: [{id: helper, prompt: Ask it to look things up.}]\n  helper:\n    \
systemPrompt: Help.\n";

const CONTAINER: &str = "environment:\n  \
image: ghcr.io/someone/tools@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n  \
prompt: Alpine, with git.\n";

const CONFIG: &str = "agents:\n  list:\n    default:\n      model: qwen3\n      provider: ollama\n";

/// A sink that keeps what was written to it.
#[derive(Clone, Default)]
struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Sink {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Run {
    code: Result<u8>,
    output: String,
    errors: String,
}

/// One temporary install with a preset file beside it.
struct Home {
    dir: TempDir,
}

impl Home {
    fn new() -> Home {
        let dir = TempDir::new().expect("a temporary home");
        std::fs::write(dir.path().join("config.yaml"), CONFIG).expect("a config file");
        std::fs::write(dir.path().join("demo.yaml"), PRESET).expect("a preset file");
        Home { dir }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn config(&self) -> Config {
        let file = self.file("config.yaml");
        parse_config(&std::fs::read_to_string(&file).unwrap(), &file).expect("a readable config")
    }

    async fn run(&self, command: PresetCommand, answers: Option<&[&str]>) -> Run {
        let out = Sink::default();
        let err = Sink::default();
        let mut streams = Streams {
            out: Box::new(out.clone()),
            err: Box::new(err.clone()),
        };
        let globals = Globals {
            home: Some(self.dir.path().to_string_lossy().into_owned()),
            color: Some(false),
            ..Globals::default()
        };
        let mut reader = ScriptedReader::new(answers.unwrap_or_default().iter().copied());
        let code = darkwire::preset::run_with(
            &globals,
            &command,
            &Env::default(),
            &mut streams,
            answers
                .is_some()
                .then_some(&mut reader as &mut dyn LineReader),
        )
        .await;
        Run {
            code,
            output: out.text(),
            errors: err.text(),
        }
    }

    async fn install(&self, replace: bool, yes: bool, answers: Option<&[&str]>) -> Run {
        let source = self.file("demo.yaml").to_string_lossy().into_owned();
        self.run(
            PresetCommand::Install(PresetInstall {
                source,
                replace,
                yes,
            }),
            answers,
        )
        .await
    }
}

fn check(file: &Path) -> PresetCommand {
    PresetCommand::Check {
        file: file.to_string_lossy().into_owned(),
    }
}

#[tokio::test]
async fn check_reads_the_file_and_leaves_the_install_alone() {
    let home = Home::new();
    let before = std::fs::read_to_string(home.file("config.yaml")).unwrap();

    let run = home.run(check(&home.file("demo.yaml")), None).await;

    assert_eq!(run.code.unwrap(), 0);
    assert!(run.output.contains("Demo 2.1.0"), "{}", run.output);
    assert!(run.output.contains("can be installed"), "{}", run.output);
    assert_eq!(
        std::fs::read_to_string(home.file("config.yaml")).unwrap(),
        before
    );
}

#[tokio::test]
async fn check_fails_on_a_file_that_is_missing_or_wrong() {
    let home = Home::new();
    std::fs::write(home.file("bad.yaml"), "schema: darkwire.preset/1\n").unwrap();

    for name in ["bad.yaml", "nowhere.yaml"] {
        let error = home
            .run(check(&home.file(name)), None)
            .await
            .code
            .expect_err("a refusal");
        assert_eq!(error.kind, ErrorKind::InvalidInput, "{}", error.message);
    }
}

#[tokio::test]
async fn install_shows_every_prompt_and_permission_before_it_asks() {
    let home = Home::new();

    let run = home.install(false, false, Some(&["y"])).await;

    assert_eq!(run.code.unwrap(), 0, "{}", run.errors);
    let (shown, _) = run
        .output
        .split_once("Install this?")
        .expect("the question");
    for needle in [
        "Shows how.",
        "lead  Lead",
        "read",
        "exec",
        "helper",
        "Ask the helper.",
        "Ask it to look things up.",
        "Help.",
    ] {
        assert!(shown.contains(needle), "{needle} missing from {shown}");
    }
    let config = home.config();
    assert_eq!(config.agents.list["lead"].settings.model, "qwen3");
    assert_eq!(config.agents.list["lead"].subagents[0].id, "helper");
    assert_eq!(config.agents.list["helper"].system_prompt, "Help.");
    assert_eq!(config.agents.list["default"].settings.model, "qwen3");
}

#[tokio::test]
async fn nothing_is_written_without_a_yes() {
    let home = Home::new();

    let declined = home.install(false, false, Some(&[""])).await;
    assert_eq!(declined.code.unwrap(), 0);
    let unattended = home.install(false, false, None).await;
    assert_eq!(unattended.code.unwrap(), 1);
    assert!(unattended.errors.contains("--yes"), "{}", unattended.errors);

    assert!(!home.config().agents.list.contains_key("lead"));
}

#[tokio::test]
async fn an_agent_that_exists_is_replaced_only_when_told_to() {
    let home = Home::new();
    let taken = format!("{CONFIG}    helper: {{model: mine, systemPrompt: Old.}}\n");
    std::fs::write(home.file("config.yaml"), taken).unwrap();

    let refused = home.install(false, true, None).await;
    assert_eq!(refused.code.unwrap(), 1);
    assert!(refused.errors.contains("helper"), "{}", refused.errors);
    assert_eq!(home.config().agents.list["helper"].system_prompt, "Old.");

    let replaced = home.install(true, true, None).await;
    assert_eq!(replaced.code.unwrap(), 0, "{}", replaced.errors);
    let config = home.config();
    assert_eq!(config.agents.list["helper"].system_prompt, "Help.");
    assert_eq!(config.agents.list["helper"].settings.model, "mine");
}

#[tokio::test]
async fn a_container_is_shown_then_installed_beside_the_agents() {
    let home = Home::new();
    std::fs::write(home.file("demo.yaml"), format!("{PRESET}{CONTAINER}")).unwrap();

    let run = home.install(false, false, Some(&["y"])).await;

    assert_eq!(run.code.unwrap(), 0, "{}", run.errors);
    let (shown, after) = run
        .output
        .split_once("Install this?")
        .expect("the question");
    for needle in [
        "ghcr.io/someone/tools@sha256:aaaa",
        "512 MB",
        "none, until you allow it",
        "Alpine, with git.",
    ] {
        assert!(shown.contains(needle), "{needle} missing from {shown}");
    }
    assert!(after.contains("Docker or Podman"), "{after}");
    let store = PolicyStore::new(home.file("policy"));
    let installed = store.require_environment("demo").expect("an environment");
    assert_eq!(installed.definition.limits.memory_mb, 512);
    for agent in ["lead", "helper"] {
        assert_eq!(home.config().agents.list[agent].environment.name, "demo");
    }
}

#[tokio::test]
async fn an_environment_that_exists_is_replaced_only_when_told_to() {
    let home = Home::new();
    std::fs::write(home.file("demo.yaml"), format!("{PRESET}{CONTAINER}")).unwrap();
    let store = PolicyStore::new(home.file("policy"));
    let mine = EnvironmentDefinition::new("demo", format!("mine@sha256:{}", "b".repeat(64)));
    store.save_environment(&mine).unwrap();

    let refused = home.install(false, true, None).await;
    assert_eq!(refused.code.unwrap(), 1);
    assert!(
        refused.errors.contains("the environment \"demo\""),
        "{}",
        refused.errors
    );
    assert_eq!(store.require_environment("demo").unwrap().definition, mine);
    assert!(!home.config().agents.list.contains_key("lead"));

    let replaced = home.install(true, true, None).await;
    assert_eq!(replaced.code.unwrap(), 0, "{}", replaced.errors);
    let now = store.require_environment("demo").unwrap().definition;
    assert!(now.image.starts_with("ghcr.io/"), "{}", now.image);
}

#[tokio::test]
async fn an_install_with_no_model_is_told_so() {
    let home = Home::new();
    std::fs::remove_file(home.file("config.yaml")).unwrap();

    let run = home.install(false, true, None).await;

    assert_eq!(run.code.unwrap(), 0, "{}", run.errors);
    assert!(run.output.contains("No model"), "{}", run.output);
    assert!(home.config().agents.list.contains_key("lead"));
}

#[tokio::test]
async fn an_address_has_to_be_https() {
    let home = Home::new();

    let error = home
        .run(
            PresetCommand::Check {
                file: "http://example.com/a.yaml".to_owned(),
            },
            None,
        )
        .await
        .code
        .expect_err("a refusal");

    assert!(error.message.contains("https://"), "{}", error.message);
}
