//! When a server that a supervisor starts on demand may stop.

use std::future::Future;
use std::time::Duration;

/// Returns once a whole `after` has passed with `changes` unmoved, and
/// `quiet` still holds when it ends.
///
/// The timer is read, not the edges: a change that happens mid-window is seen
/// when the window ends, and starts another. So the server is quiet for at
/// least `after` and stops within two, and a change nobody counted can only
/// cut a window short, never keep the server up. While anything is open it
/// wakes once per `after`.
pub async fn quiet_for<C, Q, F>(after: Duration, changes: C, mut quiet: Q)
where
    C: Fn() -> u64,
    Q: FnMut() -> F,
    F: Future<Output = bool>,
{
    let mut seen = changes();
    loop {
        tokio::time::sleep(after).await;
        let now = changes();
        if now == seen && quiet().await {
            return;
        }
        seen = now;
    }
}
