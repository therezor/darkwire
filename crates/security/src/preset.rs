//! Reading a preset, and working out what installing it would write.
//!
//! A preset is a file from a stranger whose prompts a model will follow, so
//! four things are decided here rather than left to the reader's eye:
//!
//!  - **What it may grant.** A preset may `allow` only what a new agent is
//!    allowed. Everything else is at most `ask`: `exec`, `automation`, the web
//!    tools, and every tool an MCP server or extension adds. An operator who
//!    wants more raises it on the agent afterwards.
//!  - **What its container may do.** A preset picks an image and a budget. The
//!    hardening is this build's default and there is no network, whoever asks.
//!  - **What it may hide.** Text a reviewer cannot see is refused, because a
//!    model reads it all the same.
//!  - **Where it may come from.** An address goes through [`guarded_fetch`], is
//!    `https` from the first hop to the last, and answers within a size cap.

use darkwire_core::{ErrorKind, Result, WireError};
use darkwire_protocol::config::{
    AgentEntry, AgentEnvironment, AgentSettings, Config, DEFAULT_AGENT_TOOLS,
};
use darkwire_protocol::environment::{ContainerLimits, EnvironmentDefinition};
use darkwire_protocol::ids::{DEFAULT_AGENT_ID, RESERVED_AGENT_IDS, is_agent_id};
use darkwire_protocol::preset::{Preset, PresetAgent, PresetPreviewResponse};
use darkwire_protocol::tools::ToolPermission;
use indexmap::IndexSet;
use reqwest::header::CONTENT_TYPE;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::environment::{is_registry_digest, parse_manifest};
use crate::fetch::{DnsResolver, GuardedFetchOptions, NetworkPolicy, guarded_fetch};
use crate::policy_store::EnvironmentListing;

/// The largest preset this will read, from a file or an address.
pub const MAX_PRESET_BYTES: u64 = 256 * 1024;

fn refused(message: impl Into<String>) -> WireError {
    WireError::new(ErrorKind::InvalidInput, message)
}

fn too_large() -> WireError {
    refused(format!(
        "That is larger than any preset ({} KiB).",
        MAX_PRESET_BYTES / 1024
    ))
}

/// Parses a preset and refuses one that could not be installed as written.
pub fn parse_preset(text: &str) -> Result<Preset> {
    if text.len() as u64 > MAX_PRESET_BYTES {
        return Err(too_large());
    }
    // The shared parser blames a file the operator keeps. This one was sent.
    let preset: Preset = parse_manifest(text.as_bytes(), "Preset").map_err(|mut error| {
        error.kind = ErrorKind::InvalidInput;
        error.message = visible(&error.message);
        error
    })?;
    let issues = policy_issues(&preset);
    if issues.is_empty() {
        Ok(preset)
    } else {
        // Every problem at once, so an author fixes the file in one pass.
        Err(refused(visible(&format!(
            "Preset cannot be installed:\n  {}",
            issues.join("\n  ")
        ))))
    }
}

fn policy_issues(preset: &Preset) -> Vec<String> {
    let mut issues = Vec::new();
    if !is_agent_id(&preset.id) {
        issues.push(format!("id: {}", bad_id(&preset.id)));
    }
    if preset.agents.is_empty() {
        issues.push("agents: a preset needs at least one agent".to_owned());
    }
    if let Some(environment) = &preset.environment {
        if !is_registry_digest(&environment.image) {
            issues.push(
                "environment.image: must be name@sha256:<digest>, from a registry others can pull from"
                    .to_owned(),
            );
        }
        if environment.prompt.trim().is_empty() {
            issues.push("environment.prompt: must not be blank".to_owned());
        }
    }
    for (id, agent) in &preset.agents {
        agent_issues(preset, id, agent, &mut issues);
    }
    // Walked as a tree so a key or a field added later is covered too.
    match serde_json::to_value(preset) {
        Ok(tree) => hidden_text("", &tree, &mut issues),
        Err(error) => issues.push(format!("(root): {error}")),
    }
    issues
}

fn bad_id(id: &str) -> String {
    format!("\"{id}\" must be 1 to 40 lowercase letters, digits and hyphens")
}

fn agent_issues(preset: &Preset, id: &str, agent: &PresetAgent, issues: &mut Vec<String>) {
    if !is_agent_id(id) {
        issues.push(format!("agents.{id}: {}", bad_id(id)));
    } else if id == DEFAULT_AGENT_ID || RESERVED_AGENT_IDS.contains(&id) {
        issues.push(format!("agents.{id}: \"{id}\" is a reserved id"));
    }
    if agent.system_prompt.trim().is_empty() {
        issues.push(format!("agents.{id}.systemPrompt: must not be blank"));
    }
    for (tool, permission) in &agent.tools {
        if *permission == ToolPermission::Allow && !may_allow(tool) {
            issues.push(format!(
                "agents.{id}.tools.{tool}: a preset may not allow this tool, only ask"
            ));
        }
    }
    let mut seen: IndexSet<&str> = IndexSet::new();
    for reference in &agent.subagents {
        let to = reference.id.as_str();
        if to == id {
            issues.push(format!("agents.{id}.subagents: it names itself"));
        } else if !preset.agents.contains_key(to) {
            issues.push(format!(
                "agents.{id}.subagents: \"{to}\" is not an agent in this preset"
            ));
        }
        if !seen.insert(to) {
            issues.push(format!("agents.{id}.subagents: \"{to}\" is listed twice"));
        }
    }
}

/// Whether a new agent has this tool without being asked.
fn may_allow(tool: &str) -> bool {
    DEFAULT_AGENT_TOOLS.contains(&(tool, ToolPermission::Allow))
}

fn hidden_text(at: &str, value: &Value, issues: &mut Vec<String>) {
    match value {
        Value::String(text) => push_if_hidden(at, text, issues),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                hidden_text(&format!("{at}[{index}]"), item, issues);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                let path = if at.is_empty() {
                    key.clone()
                } else {
                    format!("{at}.{key}")
                };
                push_if_hidden(&path, key, issues);
                hidden_text(&path, item, issues);
            }
        }
        _ => {}
    }
}

fn push_if_hidden(at: &str, text: &str, issues: &mut Vec<String>) {
    if let Some(found) = text.chars().find(|c| is_hidden(*c)) {
        issues.push(format!(
            "{at}: holds a character a reader cannot see (U+{:04X})",
            u32::from(found)
        ));
    }
}

/// Characters that reach a model and not a person.
///
/// Terminal escapes and other controls, the bidirectional overrides that show
/// text in an order it does not have, the zero-width space and marks, and the
/// tag block, which spells out whole sentences invisibly. The zero-width
/// joiners stay legal: emoji and several scripts need them.
fn is_hidden(c: char) -> bool {
    match c {
        '\n' | '\t' => false,
        '\u{200B}'
        | '\u{2060}'
        | '\u{FEFF}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2066}'..='\u{2069}'
        | '\u{E0000}'..='\u{E007F}' => true,
        _ => c.is_control(),
    }
}

/// A refusal quotes the file it refuses, and is printed to a terminal.
fn visible(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    for c in message.chars() {
        if is_hidden(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// The environment a preset's container installs as, named after the preset.
pub fn preset_environment(preset: &Preset) -> Option<EnvironmentDefinition> {
    let wanted = preset.environment.as_ref()?;
    let defaults = ContainerLimits::default();
    Some(EnvironmentDefinition {
        prompt: Some(wanted.prompt.clone()),
        limits: ContainerLimits {
            memory_mb: wanted.limits.memory_mb.unwrap_or(defaults.memory_mb),
            cpus: wanted.limits.cpus.unwrap_or(defaults.cpus),
            ..defaults
        },
        ..EnvironmentDefinition::new(&preset.id, &wanted.image)
    })
}

/// What installing `preset` would write, over `config` and the `environments`
/// already here.
///
/// What an agent runs on is the install's business, so the model and its limits
/// come from the default agent, and so does the environment unless the preset
/// brings one. A replaced agent keeps its own, so taking a newer version does
/// not undo a model chosen since. Exec rules are never carried over, and nor is
/// network access into a preset's container: each was granted to the prompt or
/// the image being replaced.
pub fn plan_preset(
    preset: Preset,
    config: &Config,
    environments: &[EnvironmentListing],
) -> PresetPreviewResponse {
    let environment = preset_environment(&preset);
    let runs_in = environment.as_ref().map(|definition| AgentEnvironment {
        name: definition.name.clone(),
        // The agents exist for what this image holds, whoever asks them.
        always_use_own: true,
        ..AgentEnvironment::default()
    });
    let replaces_environment = environment.as_ref().is_some_and(|wanted| {
        environments
            .iter()
            .any(|here| here.name == wanted.name && here.value.as_ref() != Some(wanted))
    });
    let installed = &config.agents.list;
    let fallback = installed.get(DEFAULT_AGENT_ID).cloned().unwrap_or_default();
    let agents = preset
        .agents
        .iter()
        .map(|(id, agent)| {
            let base = installed.get(id).unwrap_or(&fallback);
            let mut entry = entry_from(agent, base);
            if let Some(own) = &runs_in {
                entry.environment = own.clone();
            }
            (id.clone(), entry)
        })
        .collect();
    let conflicts = preset
        .agents
        .keys()
        .filter(|id| installed.contains_key(*id))
        .cloned()
        .collect();
    PresetPreviewResponse {
        preset,
        agents,
        conflicts,
        environment,
        replaces_environment,
    }
}

fn entry_from(agent: &PresetAgent, base: &AgentEntry) -> AgentEntry {
    let runs_on = &base.settings;
    let defaults = AgentSettings::default();
    AgentEntry {
        settings: AgentSettings {
            model: runs_on.model.clone(),
            provider: runs_on.provider.clone(),
            max_tokens: runs_on.max_tokens,
            context_window_tokens: runs_on.context_window_tokens,
            vision_enabled: runs_on.vision_enabled,
            tools_enabled: runs_on.tools_enabled,
            auto_compact: runs_on.auto_compact,
            temperature: agent.temperature.or(runs_on.temperature),
            reasoning_effort: agent.reasoning_effort.or(runs_on.reasoning_effort),
            max_tool_iterations: agent
                .max_tool_iterations
                .unwrap_or(defaults.max_tool_iterations),
            ..defaults
        },
        label: agent.label.clone(),
        system_prompt: agent.system_prompt.clone(),
        tools: agent.tools.clone(),
        environment: base.environment.clone(),
        subagents: agent.subagents.clone(),
        ..AgentEntry::default()
    }
}

/// How a preset is fetched.
pub struct PresetFetch<'a> {
    /// Resolves the address's name.
    pub resolver: &'a dyn DnsResolver,
    /// Cancels the request.
    pub token: CancellationToken,
    /// Public addresses only, and capped at [`MAX_PRESET_BYTES`].
    pub policy: NetworkPolicy,
    /// What every hop has to start with. Anything but `https://` is a test,
    /// whose local server speaks plain HTTP.
    pub prefix: &'a str,
}

impl std::fmt::Debug for PresetFetch<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresetFetch")
            .field("policy", &self.policy)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl<'a> PresetFetch<'a> {
    /// The only settings anything but a test uses.
    pub fn new(resolver: &'a dyn DnsResolver, token: CancellationToken) -> PresetFetch<'a> {
        PresetFetch {
            resolver,
            token,
            policy: NetworkPolicy {
                max_bytes: MAX_PRESET_BYTES,
                ..NetworkPolicy::default()
            },
            prefix: "https://",
        }
    }
}

/// Downloads a preset's text. Parsing it is the caller's next step.
pub async fn fetch_preset(url: &str, from: PresetFetch<'_>) -> Result<String> {
    if !url.starts_with(from.prefix) {
        return Err(refused("A preset address has to start with https://."));
    }
    let mut options = GuardedFetchOptions::new(&from.policy, from.resolver);
    options.token = from.token.clone();
    let result = guarded_fetch(url, options).await?;
    let strayed = |hop: &String| !hop.starts_with(from.prefix);
    if result.redirects.iter().any(strayed) {
        return Err(refused("That address redirects to one without https."));
    }
    let status = result.response.status;
    if !status.is_success() {
        return Err(WireError::new(
            ErrorKind::Network,
            format!("{} answered {status}.", result.url),
        ));
    }
    // Asked of the header, because a page is often too large to read whole.
    let kind = result.response.headers.get(CONTENT_TYPE);
    if kind.is_some_and(|kind| kind.as_bytes().starts_with(b"text/html")) {
        return Err(refused(
            "That address is a web page, not a preset file. On GitHub, use the Raw link.",
        ));
    }
    result.response.text().await
}
