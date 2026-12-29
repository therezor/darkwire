//! `darkwire preset check` and `darkwire preset install`.
//!
//! `check` is for whoever writes a preset and needs no install. `install`
//! prints every prompt in full before asking, because a prompt is the part of
//! somebody else's preset that decides what the agent does.

use std::io::{IsTerminal, Read, Write};
use std::path::Path;

use darkwire_core::{
    ErrorKind, LoadConfigOptions, LoadedConfig, Result, WireError, load_config, save_config,
};
use darkwire_i18n::{args, keys};
use darkwire_protocol::environment::EnvironmentDefinition;
use darkwire_protocol::preset::Preset;
use darkwire_protocol::tools::ToolPermission;
use darkwire_runtime::{assert_writable_agent_ids, merge_config_patch};
use darkwire_security::{
    HickoryResolver, MAX_PRESET_BYTES, PolicyStore, PresetFetch, fetch_preset, parse_preset,
    plan_preset, preset_environment,
};
use tokio_util::sync::CancellationToken;

use crate::Streams;
use crate::ask::{Ask, LineReader, StdinReader};
use crate::i18n::{Env, Translations};
use crate::program::{Globals, PresetCommand, PresetInstall};
use crate::runtime::load_options;

/// Runs one `darkwire preset` invocation against the process's own terminal.
pub async fn run(
    globals: &Globals,
    command: &PresetCommand,
    env: &Env,
    streams: &mut Streams,
) -> Result<u8> {
    let interactive = std::io::stdin().is_terminal();
    let reader = interactive.then(StdinReader::new);
    match reader {
        Some(mut reader) => run_with(globals, command, env, streams, Some(&mut reader)).await,
        None => run_with(globals, command, env, streams, None).await,
    }
}

/// [`run`] with the answers injected. No reader means nobody is there to ask.
pub async fn run_with(
    globals: &Globals,
    command: &PresetCommand,
    env: &Env,
    streams: &mut Streams,
    reader: Option<&mut dyn LineReader>,
) -> Result<u8> {
    let t = Translations::for_env(env, None);
    match command {
        PresetCommand::Check { file } => {
            let preset = parse_preset(&read(file).await?)?;
            describe(&preset, false, &t, streams)?;
            writeln!(streams.out, "{}", t.t(keys::preset::VALID))?;
            Ok(0)
        }
        PresetCommand::Install(install) => {
            self::install(globals, install, env, &t, streams, reader).await
        }
    }
}

async fn install(
    globals: &Globals,
    wanted: &PresetInstall,
    env: &Env,
    t: &Translations,
    streams: &mut Streams,
    reader: Option<&mut dyn LineReader>,
) -> Result<u8> {
    let preset = parse_preset(&read(&wanted.source).await?)?;
    describe(&preset, true, t, streams)?;

    let load = || {
        load_config(LoadConfigOptions {
            paths: load_options(globals, None, env),
            file: None,
        })
    };
    let plan = |loaded: &LoadedConfig| {
        let store = PolicyStore::new(loaded.paths.policy_dir.clone());
        let plan = plan_preset(preset.clone(), &loaded.config, &store.list_environments());
        (store, plan)
    };
    let (_, before) = plan(&load()?);
    let mut taken = before.conflicts;
    if before.replaces_environment {
        let args = args!["name" => preset.id.clone()];
        taken.push(t.tr(keys::preset::ENVIRONMENT, args));
    }
    if !taken.is_empty() {
        let args = args!["names" => taken.join(", ")];
        if !wanted.replace {
            writeln!(streams.err, "{}", t.tr(keys::preset::CONFLICT, args))?;
            return Ok(1);
        }
        writeln!(streams.out, "{}", t.tr(keys::preset::REPLACING, args))?;
    }

    if !wanted.yes {
        let Some(reader) = reader else {
            writeln!(streams.err, "{}", t.t(keys::preset::NEEDS_YES))?;
            return Ok(1);
        };
        let question = t.t(keys::preset::CONFIRM);
        if !Ask::new(reader, globals.color, t).confirm(&mut streams.out, &question, false)? {
            writeln!(streams.out, "{}", t.t(keys::preset::DECLINED))?;
            return Ok(0);
        }
    }

    // Read again: a server may have saved settings while the question waited.
    let loaded = load()?;
    let (store, plan) = plan(&loaded);
    let patch = serde_json::json!({"agents": {"list": plan.agents}});
    let merged = merge_config_patch(&loaded.config, &patch)?;
    assert_writable_agent_ids(&loaded.config, &merged)?;
    // First, because a server will not start on an agent whose environment is
    // missing. Left behind by a failed save, it is one nobody uses.
    if let Some(environment) = &plan.environment {
        store.save_environment(environment)?;
    }
    save_config(&loaded.file, &merged)?;

    let ids: Vec<&str> = plan.agents.keys().map(String::as_str).collect();
    let args = args!["agents" => ids.join(", ")];
    writeln!(streams.out, "{}", t.tr(keys::preset::INSTALLED, args))?;
    if let Some(environment) = &plan.environment {
        let args = args!["name" => environment.name.clone()];
        writeln!(streams.out, "{}", t.tr(keys::preset::RUNS_IN, args))?;
    }
    if plan
        .agents
        .values()
        .any(|agent| agent.settings.model.is_empty())
    {
        writeln!(streams.out, "{}", t.t(keys::preset::NO_MODEL))?;
    }
    writeln!(streams.out, "{}", t.t(keys::preset::RELOAD))?;
    Ok(0)
}

/// A preset's text, from an address or a file.
async fn read(source: &str) -> Result<String> {
    if source.contains("://") {
        let resolver = HickoryResolver::new()?;
        return fetch_preset(
            source,
            PresetFetch::new(&resolver, CancellationToken::new()),
        )
        .await;
    }
    let unreadable = |error: std::io::Error| {
        WireError::new(
            ErrorKind::InvalidInput,
            format!("{source} could not be read: {error}"),
        )
        .with_source(error)
    };
    let mut text = String::new();
    // One byte past the cap, so the parser sees that the file is over it.
    std::fs::File::open(Path::new(source))
        .map_err(unreadable)?
        .take(MAX_PRESET_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(unreadable)?;
    Ok(text)
}

fn describe(preset: &Preset, prompts: bool, t: &Translations, streams: &mut Streams) -> Result<()> {
    let out = &mut streams.out;
    let label = named(&preset.label, &preset.id);
    writeln!(out, "{label} {}", preset.version)?;
    if !preset.description.is_empty() {
        writeln!(out, "{}", preset.description)?;
    }
    if let Some(environment) = preset_environment(preset) {
        describe_environment(&environment, prompts, t, out)?;
    }
    for (id, agent) in &preset.agents {
        writeln!(out, "\n{id}  {}", named(&agent.label, id))?;
        let tools = |wanted: ToolPermission| {
            let names: Vec<&str> = agent
                .tools
                .iter()
                .filter(|(_, permission)| **permission == wanted)
                .map(|(name, _)| name.as_str())
                .collect();
            names.join(", ")
        };
        let helpers: Vec<&str> = agent.subagents.iter().map(|to| to.id.as_str()).collect();
        for (key, value) in [
            (keys::preset::row::ALLOW, tools(ToolPermission::Allow)),
            (keys::preset::row::ASK, tools(ToolPermission::Ask)),
            (keys::preset::row::DELEGATES, helpers.join(", ")),
        ] {
            if !value.is_empty() {
                writeln!(out, "    {:<12}{value}", t.t(key))?;
            }
        }
        if prompts {
            writeln!(out, "    {}", t.t(keys::preset::row::PROMPT))?;
            for line in agent.system_prompt.lines() {
                writeln!(out, "      {line}")?;
            }
            for helper in agent.subagents.iter().filter(|to| !to.prompt.is_empty()) {
                writeln!(out, "    {}: {}", helper.id, helper.prompt.trim())?;
            }
        }
    }
    writeln!(out)?;
    Ok(())
}

fn describe_environment(
    environment: &EnvironmentDefinition,
    prompts: bool,
    t: &Translations,
    out: &mut dyn Write,
) -> Result<()> {
    writeln!(out, "\n{}", t.t(keys::preset::CONTAINER))?;
    let limits = args![
        "memory" => environment.limits.memory_mb.to_string(),
        "cpus" => environment.limits.cpus.to_string(),
    ];
    for (key, value) in [
        (keys::preset::row::IMAGE, environment.image.clone()),
        (
            keys::preset::row::LIMITS,
            t.tr(keys::preset::LIMITS, limits),
        ),
        (keys::preset::row::NETWORK, t.t(keys::preset::NO_NETWORK)),
    ] {
        writeln!(out, "    {:<12}{value}", t.t(key))?;
    }
    if prompts {
        writeln!(out, "    {}", t.t(keys::preset::row::PROMPT))?;
        for line in environment.prompt.iter().flat_map(|text| text.lines()) {
            writeln!(out, "      {line}")?;
        }
    }
    Ok(())
}

fn named<'a>(label: &'a str, id: &'a str) -> &'a str {
    if label.is_empty() { id } else { label }
}
