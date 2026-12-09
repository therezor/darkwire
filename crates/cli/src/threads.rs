//! How many threads the async runtime may start, read before it exists.

use std::num::NonZeroUsize;

use darkwire_core::{ErrorKind, Result, WireError};

use crate::i18n::Env;

/// Caps the runtime's blocking threads. Tokio's own `TOKIO_WORKER_THREADS`
/// already sets the worker count.
pub const MAX_BLOCKING_THREADS: &str = "DARKWIRE_MAX_BLOCKING_THREADS";

/// The cap [`MAX_BLOCKING_THREADS`] names, or `None` for tokio's default of
/// 512. An environment variable rather than a flag, because the runtime is
/// built before the arguments are parsed.
///
/// # Errors
///
/// A value that is not a whole number above zero, so a typo in a unit file
/// stops the server rather than being ignored.
pub fn max_blocking_threads(env: &Env) -> Result<Option<NonZeroUsize>> {
    let Some(value) = env.non_empty(MAX_BLOCKING_THREADS) else {
        return Ok(None);
    };
    value.trim().parse().map(Some).map_err(|_| {
        WireError::new(
            ErrorKind::Config,
            format!("{MAX_BLOCKING_THREADS} must be a whole number above zero, not \"{value}\""),
        )
    })
}
