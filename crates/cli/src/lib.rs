//! The `darkwire` command line, as a library.
//!
//! The binary is a shim: it builds a tokio runtime, calls [`run`], and turns
//! the answer into an exit code. Everything else is here, because a test in
//! `tests/` is a separate crate that cannot reach into a `main.rs` — and
//! because coverage measures `src/`, so code that only the binary could run is
//! code nothing measures.
//!
//! The layering below this crate is enforced by Cargo rather than by review: a
//! crate that does not list another in `[dependencies]` cannot `use` it. This
//! one lists all of them, which is the definition of a composition root.
#![forbid(unsafe_code)]

pub mod agent;
pub mod app;
pub mod approval;
pub mod ask;
pub mod ask_overlay;
pub mod bottom_pane;
pub mod chat;
pub mod chat_widget;
pub mod commands;
pub mod environment;
pub mod extension;
pub mod header;
pub mod history_cell;
pub mod i18n;
pub mod inherited;
pub mod init;
pub mod log_line;
pub mod menu;
pub mod messages;
pub mod models;
pub mod pickers;
pub mod preset;
pub mod program;
pub mod render;
pub mod runtime;
pub mod sandbox_service;
pub mod select_overlay;
pub mod serve;
pub mod server_runtime;
pub mod stream;
pub mod telegram;
pub mod threads;
pub mod transcript_overlay;
pub mod update;
// Compiled only into a `test-hooks` build, and armed only by the environment on
// top of that. See the module for the two-switch rule.
#[cfg(feature = "test-hooks")]
pub mod test_hooks;

use std::io::Write;

use darkwire_core::WireError;
use darkwire_server::listen::Inherited;

use crate::i18n::{Env, Translations, describe_error};
use crate::program::{Invocation, Parsed, SandboxAction, Subcommand};

pub use crate::program::VERSION;

/// The exit code a SIGINT during a one-shot turn produces.
///
/// 128 + SIGINT, which is what a shell reports for a process killed by the
/// signal — so a script that branches on "the user pressed Ctrl-C" reads the
/// same number from this program as from `cat`.
pub const INTERRUPTED: u8 = 130;

/// Where a command writes.
///
/// Injected rather than reached for, so a test drives a whole run and reads
/// what it printed without a terminal, a pipe or a captured global.
pub struct Streams {
    /// The answer.
    pub out: Box<dyn Write + Send>,
    /// Everything that is not the answer.
    pub err: Box<dyn Write + Send>,
}

impl Streams {
    /// The process's own streams.
    #[must_use]
    pub fn process() -> Streams {
        Streams {
            out: Box::new(std::io::stdout()),
            err: Box::new(std::io::stderr()),
        }
    }
}

impl std::fmt::Debug for Streams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Streams")
    }
}

/// The refusal for a build that was asked for the test seams and has none.
///
/// `DARKWIRE_TEST_HOOKS=1` is how the e2e harness says "use the key file, not
/// the operator's keychain". A build without the feature ignored it silently and
/// went to the real keychain instead, which on macOS is one authorisation
/// prompt per boot, aimed at whoever happened to be at the machine. Refusing is
/// the only honest answer: the caller asked for something this binary cannot do.
///
/// Compiled to a constant `None` when the feature is on, so the check costs a
/// branch that is never taken in the build that matters.
#[cfg(feature = "test-hooks")]
fn hooks_were_asked_for_and_are_not_here(env: &Env) -> Option<String> {
    let _ = env;
    None
}

/// See the `test-hooks` twin above.
#[cfg(not(feature = "test-hooks"))]
fn hooks_were_asked_for_and_are_not_here(env: &Env) -> Option<String> {
    if env.get("DARKWIRE_TEST_HOOKS") != Some("1") {
        return None;
    }
    Some(
        "✖ DARKWIRE_TEST_HOOKS=1 asks for the test seams, and this binary was \
         built without them.\n  It would fall back to the real credential \
         store, which on macOS prompts for keychain access.\n  Build it with \
         `cargo build --release -p darkwire --features test-hooks`, or unset \
         DARKWIRE_TEST_HOOKS.\n"
            .to_owned(),
    )
}

/// Runs one command line and answers with the process exit code.
///
/// Never exits the process: the caller sets the code and lets the streams
/// drain on their own, which is the difference between a piped answer arriving
/// in full and being truncated at whatever the pipe had flushed.
pub async fn run<I, S>(argv: I, env: &Env, streams: &mut Streams) -> u8
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    run_with(argv, env, streams, Inherited::default()).await
}

/// [`run`], with the sockets a supervisor handed this process.
pub async fn run_with<I, S>(argv: I, env: &Env, streams: &mut Streams, inherited: Inherited) -> u8
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    // From the environment only. `--help` and a bad flag are both answered
    // before any subcommand has loaded a config, so `config.ui.locale` does not
    // exist yet — see the seam documented in `i18n.rs`.
    let translations = Translations::for_env(env, None);

    if let Some(text) = hooks_were_asked_for_and_are_not_here(env) {
        let _ = streams.err.write_all(text.as_bytes());
        let _ = streams.err.flush();
        return 2;
    }

    match program::parse(argv, env, &translations) {
        Parsed::Printed(text, code) => {
            let _ = streams.out.write_all(text.as_bytes());
            let _ = streams.out.flush();
            code
        }
        Parsed::Refused(text, code) => {
            let _ = streams.err.write_all(text.as_bytes());
            let _ = streams.err.flush();
            code
        }
        Parsed::Run(invocation) => match dispatch(*invocation, env, streams, inherited).await {
            Ok(code) => code,
            Err(error) => {
                let _ = writeln!(streams.err, "✖ {}", failure_text(&error, env));
                let _ = streams.err.flush();
                1
            }
        },
    }
}

/// The sentence, or the sentence plus what the error carried.
///
/// Under `DARKWIRE_DEBUG` the structured detail is what was asked for; otherwise
/// the sentence the error carries is the whole of what a person needs. There is
/// no stack to print — the errors here are values, not unwinds — so the debug
/// form shows the kind and the details map instead, which is the same
/// information a log line would have held.
fn failure_text(error: &WireError, env: &Env) -> String {
    if !env.debug() {
        return describe_error(error);
    }
    let details = serde_json::to_string(&error.details).unwrap_or_else(|_| "{}".to_owned());
    format!(
        "{} [kind={} retryable={} details={details}]",
        error.message, error.kind, error.retryable
    )
}

async fn dispatch(
    invocation: Invocation,
    env: &Env,
    streams: &mut Streams,
    inherited: Inherited,
) -> Result<u8, WireError> {
    let Invocation { globals, command } = invocation;
    match command {
        Subcommand::Chat(args) => chat::run(&globals, *args, env, streams).await,
        Subcommand::Init => init::run(&globals, env, streams).await,
        Subcommand::Serve(args) => serve::run(&globals, *args, env, streams, inherited).await,
        Subcommand::Environment => environment::run(&globals, env, streams),
        Subcommand::Sandbox {
            action,
            id,
            environment,
            workspace,
            socket,
        } => {
            use darkwire_environment::service::{SandboxClient, socket_path};
            use darkwire_protocol::SandboxRequest;
            let required = |value: Option<String>, field: &str| {
                value.ok_or_else(|| {
                    WireError::new(
                        darkwire_core::ErrorKind::InvalidInput,
                        format!("Missing {field}"),
                    )
                })
            };
            let request = match action {
                SandboxAction::Health => SandboxRequest::Health,
                SandboxAction::List => SandboxRequest::List,
                // An operator warming an instance is asking for one a *turn*
                // will reuse, so it has to carry the same network that turn
                // will ask for — an instance's egress is part of its identity.
                // Warming with none and then running with an allow-list starts
                // a second container rather than reusing this one.
                SandboxAction::Start => SandboxRequest::Start {
                    environment: required(environment, "--environment")?,
                    workspace: required(workspace, "--workspace")?,
                    agent: "operator".into(),
                    session: "operator".into(),
                    network: darkwire_protocol::EnvironmentNetwork::default(),
                },
                SandboxAction::Stop => SandboxRequest::Stop {
                    instance: required(id, "instance id")?,
                },
                SandboxAction::Restart => SandboxRequest::Restart {
                    instance: required(id, "instance id")?,
                },
            };
            let loaded = darkwire_core::load_config(darkwire_core::LoadConfigOptions {
                paths: runtime::load_options(&globals, None, env),
                file: None,
            })?;
            let socket = socket_path(
                socket
                    .as_deref()
                    .or_else(|| env.get("DARKWIRE_SANDBOX_SOCKET")),
                &loaded.paths,
            );
            let result = SandboxClient::new(socket)
                .request(request, &tokio_util::sync::CancellationToken::new())
                .await?;
            writeln!(
                streams.out,
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| WireError::new(
                    darkwire_core::ErrorKind::Internal,
                    e.to_string()
                ))?
            )
            .map_err(WireError::from)?;
            Ok(0)
        }
        Subcommand::Extension(action, id) => {
            extension::run(&globals, action, id.as_deref(), env, streams)
        }
        Subcommand::Agent(command) => agent::run(&globals, &command, env, streams),
        Subcommand::Preset(command) => preset::run(&globals, &command, env, streams).await,
        Subcommand::Update(command) => update::run(&command, env, streams).await,
    }
}
