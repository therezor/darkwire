//! The `darkwire` binary.
//!
//! Everything this file does is set an exit code. The work lives in the library
//! beside it, which is what lets the whole parser and every command be driven
//! from `tests/` without a process — and what keeps this file short enough to
//! be read in one sitting.
//!
//! `anyhow` is allowed here and nowhere else in the tree: below this line every
//! failure is a `WireError`, which carries a kind a caller can branch on. Here
//! there is no caller left, only a number.
#![forbid(unsafe_code)]

use std::process::ExitCode;

use darkwire::i18n::Env;
use darkwire::threads::max_blocking_threads;
use darkwire::{Streams, run_with};

fn main() -> ExitCode {
    // Before any HTTP client is built: each one takes the process's provider.
    darkwire_security::tls::install();
    // Before the runtime: taking them clears `LISTEN_FDS` from the environment.
    let inherited = darkwire::inherited::take();
    let env = Env::from_process();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    match max_blocking_threads(&env) {
        Ok(Some(cap)) => {
            builder.max_blocking_threads(cap.get());
        }
        Ok(None) => {}
        Err(error) => {
            eprintln!("✖ {}", error.message);
            return ExitCode::FAILURE;
        }
    }
    let runtime = match builder.build() {
        Ok(runtime) => runtime,
        Err(error) => {
            // Before the logger, before the translations, before anything: if
            // there is no reactor there is nothing to report it with.
            eprintln!("✖ Could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    let mut streams = Streams::process();
    let code = runtime.block_on(run_with(std::env::args_os(), &env, &mut streams, inherited));
    ExitCode::from(code)
}
