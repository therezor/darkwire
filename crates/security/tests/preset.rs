//! What a preset may ask for, and what installing one would write.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that does not hold is a failing test either way"
)]

use std::net::IpAddr;

use darkwire_core::{ErrorKind, Result, WireError};
use darkwire_protocol::config::{AgentEntry, Config, ReasoningEffort};
use darkwire_protocol::environment::{ContainerSecurity, EnvironmentDefinition};
use darkwire_protocol::tools::ToolPermission;
use darkwire_protocol::{AgentEnvironment, NetworkMode, Preset, PresetPreviewResponse};
use darkwire_security::testkit::StaticResolver;
use darkwire_security::{
    AllowList, EgressAllow, MAX_PRESET_BYTES, NetworkPolicy, PolicyStore, PresetFetch,
    assert_gateway_compatible, fetch_preset, parse_preset, plan_preset, weakened_in,
};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A valid preset around these agents, given as indented YAML.
fn preset(agents: &str) -> String {
    format!("schema: darkwire.preset/1\nid: demo\nagents:\n{agents}")
}

/// One agent called `helper` with these extra lines.
fn helper(extra: &str) -> String {
    preset(&format!("  helper:\n    systemPrompt: Help.\n{extra}"))
}

/// [`helper`] with a container, whose `environment` block has these extra lines.
fn contained(extra: &str) -> String {
    format!(
        "environment:\n  image: {}\n  prompt: Alpine, with git.\n{extra}{}",
        image('a'),
        helper("")
    )
}

fn image(digit: char) -> String {
    format!(
        "ghcr.io/someone/tools@sha256:{}",
        digit.to_string().repeat(64)
    )
}

fn plan(preset: Preset, config: &Config) -> PresetPreviewResponse {
    plan_preset(preset, config, &[])
}

/// One byte more than a preset may hold.
fn over_the_cap() -> usize {
    usize::try_from(MAX_PRESET_BYTES).unwrap() + 1
}

fn refusal<T: std::fmt::Debug>(result: Result<T>) -> WireError {
    let error = result.expect_err("a refusal");
    assert_eq!(error.kind, ErrorKind::InvalidInput, "{}", error.message);
    error
}

fn assert_refused(text: &str, needle: &str) {
    let error = refusal(parse_preset(text));
    assert!(error.message.contains(needle), "{}", error.message);
}

#[test]
fn a_preset_needs_a_schema_an_id_and_one_agent() {
    let parsed = parse_preset(&helper("")).expect("the smallest preset");

    assert_eq!(parsed.id, "demo");
    assert_eq!(parsed.version, "0.0.0");
    assert!(parsed.agents["helper"].tools.is_empty());
}

fn repository(path: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

fn read(path: &std::path::Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()))
}

#[test]
fn every_example_in_the_repository_installs() {
    let mut found = 0;
    for entry in std::fs::read_dir(repository("examples/presets")).expect("the examples") {
        let file = entry.expect("an entry").path();
        parse_preset(&read(&file)).unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        found += 1;
    }
    assert!(found > 0, "no example presets");
}

/// An author copies these, and so does Claude.
#[test]
fn the_presets_written_out_in_the_docs_and_the_skill_install() {
    for page in ["docs/presets.md", ".claude/skills/darkwire-preset/SKILL.md"] {
        let text = read(&repository(page));
        let blocks: Vec<&str> = text
            .split("```yaml\n")
            .skip(1)
            .filter_map(|rest| rest.split("```").next())
            .filter(|block| block.starts_with("schema:"))
            .collect();
        assert!(!blocks.is_empty(), "no preset in {page}");
        for block in blocks {
            parse_preset(block).unwrap_or_else(|error| panic!("{page}: {error}"));
        }
    }
}

#[test]
fn a_key_that_belongs_to_the_install_is_refused_by_name() {
    for key in ["model", "provider", "environment", "exec"] {
        assert_refused(&helper(&format!("    {key}: x\n")), key);
    }
    for key in ["security", "caps", "user", "env", "network", "runtime"] {
        assert_refused(&contained(&format!("  {key}: x\n")), key);
    }
}

#[test]
fn a_container_image_is_pinned_where_others_can_pull_it() {
    parse_preset(&contained("")).expect("a pinned image");
    let pinned = image('a');
    for loose in [
        "ghcr.io/someone/tools:latest".to_owned(),
        // Fixed, and on the author's machine only.
        format!("sha256:{}", "a".repeat(64)),
        format!("-v/:/host@sha256:{}", "a".repeat(64)),
    ] {
        let text = contained("").replace(&pinned, &format!("'{loose}'"));
        assert_refused(&text, "environment.image: must be name@sha256");
    }
}

#[test]
fn a_container_says_what_it_holds_and_has_a_budget() {
    let blank = contained("").replace("Alpine, with git.", "' '");
    assert_refused(&blank, "environment.prompt: must not be blank");
    let hidden = contained("").replace("Alpine, with git.", "\"a\\u202E\"");
    assert_refused(&hidden, "environment.prompt");
    // Zero is how a definition spells "no limit".
    assert_refused(&contained("  limits: {memoryMb: 0}\n"), "limits.memory");
    assert_refused(&contained("  limits: {cpus: 0}\n"), "cpus");
}

#[test]
fn a_file_that_is_not_a_preset_says_what_is_wrong() {
    assert_refused("agents: [", "not valid YAML");
    assert_refused(
        "schema: darkwire.preset/9\nid: demo\nagents: {}\n",
        "schema",
    );
    assert_refused(&helper("    temperature: 9\n"), "helper.temperature");
    assert_refused(&" ".repeat(over_the_cap()), "larger");
}

#[test]
fn every_problem_is_reported_at_once() {
    let text = "schema: darkwire.preset/1\nid: Not An Id\nagents:\n  \
                Loud:\n    systemPrompt: ' '\n  \
                default:\n    systemPrompt: Mine now.\n";
    let message = refusal(parse_preset(text)).message;

    for needle in [
        "id: \"Not An Id\"",
        "agents.Loud: \"Loud\"",
        "agents.Loud.systemPrompt: must not be blank",
        "agents.default: \"default\" is a reserved id",
    ] {
        assert!(message.contains(needle), "{needle} missing from {message}");
    }
}

#[test]
fn an_empty_agent_map_is_refused() {
    assert_refused(
        "schema: darkwire.preset/1\nid: demo\nagents: {}\n",
        "at least one agent",
    );
}

#[test]
fn a_preset_may_allow_only_what_a_new_agent_may() {
    let seeded = helper("    tools: {read: allow, edit: allow, exec: ask, web_fetch: ask}\n");
    parse_preset(&seeded).expect("the seeded permissions");

    for tool in ["exec", "automation", "web_fetch", "mcp_github_merge"] {
        assert_refused(
            &helper(&format!("    tools: {{{tool}: allow}}\n")),
            &format!("agents.helper.tools.{tool}"),
        );
    }
}

#[test]
fn a_subagent_has_to_be_another_agent_in_the_preset() {
    assert_refused(&helper("    subagents: [{id: helper}]\n"), "names itself");
    assert_refused(
        &helper("    subagents: [{id: someone}]\n"),
        "\"someone\" is not an agent in this preset",
    );
    let twice = preset(
        "  lead:\n    systemPrompt: Lead.\n    subagents: [{id: other}, {id: other}]\n  \
         other:\n    systemPrompt: Help.\n",
    );
    assert_refused(&twice, "listed twice");
}

#[test]
fn text_a_reviewer_cannot_see_is_refused_wherever_it_sits() {
    // An escape, a bidirectional override, a zero-width space and a tag.
    for (escape, code) in [
        ("\\e[2J", "U+001B"),
        ("\\u202E", "U+202E"),
        ("\\u200B", "U+200B"),
        ("\\U000E0041", "U+E0041"),
    ] {
        let text = preset(&format!("  helper:\n    systemPrompt: \"Help{escape}\"\n"));
        assert_refused(&text, "agents.helper.systemPrompt");
        assert_refused(&text, code);
    }
    assert_refused(&helper("    tools: {\"re\\u200Bad\": ask}\n"), "U+200B");
    let guidance = preset(
        "  lead:\n    systemPrompt: Lead.\n    subagents: [{id: other, prompt: \"\\u202E\"}]\n  \
         other:\n    systemPrompt: Help.\n",
    );
    assert_refused(&guidance, "agents.lead.subagents[0].prompt");
}

#[test]
fn a_refusal_never_repeats_a_terminal_escape() {
    for text in [
        preset("  \"a\\e[2J\":\n    systemPrompt: Help.\n"),
        helper("    \"\\e[2J\": x\n"),
        "schema: [\u{1b}[2J".to_owned(),
    ] {
        let message = refusal(parse_preset(&text)).message;
        assert!(!message.contains('\u{1b}'), "{message:?}");
    }
}

#[test]
fn a_file_saved_on_windows_is_ordinary_text() {
    let text = preset("  helper:\n    systemPrompt: |\n      One.\n      Two.\n");

    let parsed = parse_preset(&text.replace('\n', "\r\n")).expect("a preset");

    assert_eq!(parsed.agents["helper"].system_prompt, "One.\nTwo.\n");
}

#[test]
fn joined_emoji_and_line_breaks_are_ordinary_text() {
    let text = preset("  helper:\n    systemPrompt: \"One\\n\\tTwo \u{1F469}\u{200D}\u{1F4BB}\"\n");

    parse_preset(&text).expect("ordinary text");
}

fn config(yaml: &str) -> Config {
    darkwire_core::config::parse_config(yaml, std::path::Path::new("config.yaml")).expect("config")
}

#[test]
fn a_new_agent_runs_on_what_the_default_agent_runs_on() {
    let config = config(
        "agents:\n  list:\n    default:\n      model: qwen3\n      provider: ollama\n      \
         maxTokens: 900\n      temperature: 0.3\n      reasoningEffort: low\n      \
         environment: {name: dev}\n      exec: {rules: [{argv: [git, push], action: allow}]}\n",
    );
    let text = helper(
        "    label: Helper\n    tools: {read: allow}\n    reasoningEffort: high\n    \
         maxToolIterations: 7\n",
    );

    let plan = plan(parse_preset(&text).unwrap(), &config);
    let entry = &plan.agents["helper"];

    assert_eq!(entry.settings.model, "qwen3");
    assert_eq!(entry.settings.provider, "ollama");
    assert_eq!(entry.settings.max_tokens, 900);
    assert_eq!(entry.settings.temperature, Some(0.3));
    assert_eq!(entry.settings.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(entry.settings.max_tool_iterations, 7);
    assert_eq!(entry.environment, config.agents.list["default"].environment);
    assert_eq!(entry.label, "Helper");
    assert_eq!(entry.system_prompt, "Help.");
    // Only what the preset named: no seeded tools, no standing exec rules.
    assert_eq!(entry.tools.len(), 1);
    assert_eq!(entry.tools["read"], ToolPermission::Allow);
    assert_eq!(entry.settings.exec, AgentEntry::default().settings.exec);
    assert!(plan.conflicts.is_empty());
}

#[test]
fn a_replaced_agent_keeps_the_model_it_was_given() {
    let config = config(
        "agents:\n  list:\n    default: {model: qwen3}\n    helper: {model: mine, label: Old}\n",
    );

    let plan = plan(parse_preset(&helper("")).unwrap(), &config);

    assert_eq!(plan.conflicts, ["helper"]);
    assert_eq!(plan.agents["helper"].settings.model, "mine");
    assert_eq!(plan.agents["helper"].label, "");
}

#[test]
fn a_container_installs_hardened_and_its_agents_run_there_offline() {
    let config = config(
        "agents:\n  list:\n    default: {environment: {name: dev}}\n    helper:\n      \
         environment: {name: demo, network: {mode: open}}\n",
    );
    let text = contained("  limits: {memoryMb: 900}\n");

    let plan = plan(parse_preset(&text).unwrap(), &config);

    let environment = plan.environment.expect("a definition");
    assert_eq!(environment.name, "demo");
    assert_eq!(environment.image, image('a'));
    assert_eq!(environment.prompt.as_deref(), Some("Alpine, with git."));
    assert_eq!(environment.limits.memory_mb, 900);
    assert_eq!(environment.security, ContainerSecurity::default());
    assert_eq!(weakened_in(&environment), Vec::<String>::new());
    // So replacing one never breaks an allow-list another agent relies on.
    assert_gateway_compatible(&environment).expect("a gateway can guard it");
    assert_eq!(
        plan.agents["helper"].environment,
        AgentEnvironment {
            name: "demo".to_owned(),
            always_use_own: true,
            ..AgentEnvironment::default()
        }
    );
    assert_eq!(
        plan.agents["helper"].environment.network.mode,
        NetworkMode::None
    );
}

#[test]
fn an_environment_is_replaced_only_by_a_different_one() {
    let home = tempfile::tempdir().expect("a policy directory");
    let store = PolicyStore::new(home.path());
    let config = config("{}");
    let replaces = |text: &str| {
        plan_preset(
            parse_preset(text).unwrap(),
            &config,
            &store.list_environments(),
        )
        .replaces_environment
    };
    assert!(!replaces(&contained("")));

    let ours = plan(parse_preset(&contained("")).unwrap(), &config).environment;
    store.save_environment(&ours.unwrap()).expect("a save");
    assert!(!replaces(&contained("")), "the same one again");
    assert!(!replaces(&helper("")), "a preset with no container");
    assert!(replaces(&contained("  limits: {cpus: 4}\n")));

    let theirs = EnvironmentDefinition::new("demo", image('b'));
    store.save_environment(&theirs).expect("a save");
    assert!(replaces(&contained("")));
    std::fs::write(home.path().join("environments/demo.yaml"), "not one").unwrap();
    assert!(replaces(&contained("")), "one that cannot be read");
}

/// A local server standing in for a public one.
struct Site {
    server: MockServer,
    resolver: StaticResolver,
}

impl Site {
    async fn start() -> Site {
        Site {
            server: MockServer::start().await,
            resolver: StaticResolver::new()
                .with("presets.test", &[IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)]),
        }
    }

    async fn serve(&self, at: &str, response: ResponseTemplate) {
        Mock::given(path(at))
            .respond_with(response)
            .mount(&self.server)
            .await;
    }

    async fn fetch(&self, at: &str) -> Result<String> {
        let port = self.server.address().port();
        let mut from = PresetFetch::new(&self.resolver, CancellationToken::new());
        from.prefix = "http://presets.test";
        from.policy = NetworkPolicy {
            allow: EgressAllow::Only(
                AllowList::parse(&["presets.test".to_owned(), "127.0.0.1".to_owned()]).unwrap(),
            ),
            ..from.policy
        };
        fetch_preset(&format!("http://presets.test:{port}{at}"), from).await
    }
}

#[tokio::test]
async fn an_address_answers_with_the_file() {
    let site = Site::start().await;
    site.serve("/a", ResponseTemplate::new(200).set_body_string(helper("")))
        .await;

    let text = site.fetch("/a").await.expect("the file");

    parse_preset(&text).expect("a preset");
}

#[tokio::test]
async fn an_address_that_does_not_answer_with_a_file_is_refused() {
    let site = Site::start().await;
    site.serve("/gone", ResponseTemplate::new(404)).await;
    site.serve(
        "/page",
        ResponseTemplate::new(200)
            .set_body_raw("a".repeat(over_the_cap()), "text/html; charset=utf-8"),
    )
    .await;
    site.serve(
        "/big",
        ResponseTemplate::new(200).set_body_string("a".repeat(over_the_cap())),
    )
    .await;

    let gone = site.fetch("/gone").await.expect_err("a refusal");
    assert_eq!(gone.kind, ErrorKind::Network);
    assert!(gone.message.contains("404"), "{}", gone.message);
    let page = refusal(site.fetch("/page").await);
    assert!(page.message.contains("Raw link"), "{}", page.message);
    let big = site.fetch("/big").await.expect_err("a refusal");
    assert_eq!(big.kind, ErrorKind::Network, "{}", big.message);
}

#[tokio::test]
async fn a_redirect_may_not_leave_what_the_address_promised() {
    let site = Site::start().await;
    site.serve("/a", ResponseTemplate::new(200).set_body_string(helper("")))
        .await;
    let to = |location: String| ResponseTemplate::new(302).insert_header("location", location);
    let port = site.server.address().port();
    site.serve("/within", to("/a".to_owned())).await;
    site.serve("/away", to(format!("http://127.0.0.1:{port}/a")))
        .await;

    site.fetch("/within").await.expect("the file");
    let error = refusal(site.fetch("/away").await);
    assert!(error.message.contains("redirects"), "{}", error.message);
}

#[tokio::test]
async fn only_https_and_only_the_public_internet_by_default() {
    let resolver =
        StaticResolver::new().with("inside.test", &[IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)]);
    let from = || PresetFetch::new(&resolver, CancellationToken::new());

    for plain in ["http://inside.test/a", "file:///etc/passwd", "a.yaml"] {
        let error = refusal(fetch_preset(plain, from()).await);
        assert!(error.message.contains("https://"), "{}", error.message);
    }
    let inside = fetch_preset("https://inside.test/a", from())
        .await
        .expect_err("a refusal");
    assert_eq!(inside.kind, ErrorKind::Network, "{}", inside.message);
}
