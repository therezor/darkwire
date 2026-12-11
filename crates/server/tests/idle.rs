//! When a server started on demand may stop: the wait, and what the hub
//! counts as open.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use darkwire_server::hub::ConnectOptions;
use darkwire_server::idle::quiet_for;
use tokio::task::JoinHandle;

use crate::hub::{HarnessOptions, SESSION, harness, until_turns, user};

const AFTER: Duration = Duration::from_mins(15);
const SECOND: Duration = Duration::from_secs(1);

#[derive(Default)]
struct World {
    changes: AtomicU64,
    busy: AtomicBool,
}

/// The wait, started and its first timer armed at the current instant.
async fn waiting(world: &Arc<World>) -> JoinHandle<()> {
    let world = Arc::clone(world);
    let wait = tokio::spawn(async move {
        quiet_for(
            AFTER,
            || world.changes.load(Ordering::SeqCst),
            || std::future::ready(!world.busy.load(Ordering::SeqCst)),
        )
        .await;
    });
    after(Duration::ZERO).await;
    wait
}

/// Waits for the hub to drop the sockets it was told are closing.
async fn until_quiet(h: &crate::hub::Harness) {
    for _ in 0..2_000 {
        if h.hub.quiet() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the hub never went quiet");
}

/// Moves the paused clock on, then lets the waiting task run.
async fn after(span: Duration) {
    tokio::time::advance(span).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_quiet_server_stops_after_one_whole_window_and_not_before() {
    let world = Arc::new(World::default());
    let wait = waiting(&world).await;
    after(AFTER.saturating_sub(SECOND)).await;
    assert!(!wait.is_finished());
    after(SECOND).await;
    assert!(wait.is_finished());
}

#[tokio::test(start_paused = true)]
async fn a_change_inside_the_window_starts_another() {
    let world = Arc::new(World::default());
    let wait = waiting(&world).await;
    after(Duration::from_mins(10)).await;
    // A tab came and went: the hub is quiet again, but not for long enough.
    world.changes.fetch_add(1, Ordering::SeqCst);
    after(Duration::from_mins(5)).await;
    assert!(!wait.is_finished());
    after(AFTER.saturating_sub(SECOND)).await;
    assert!(!wait.is_finished());
    after(SECOND).await;
    assert!(wait.is_finished());
}

#[tokio::test(start_paused = true)]
async fn it_waits_while_anything_is_open() {
    let world = Arc::new(World::default());
    world.busy.store(true, Ordering::SeqCst);
    let wait = waiting(&world).await;
    after(AFTER * 3).await;
    assert!(!wait.is_finished());
    world.busy.store(false, Ordering::SeqCst);
    after(AFTER).await;
    assert!(wait.is_finished());
}

#[tokio::test]
async fn a_socket_keeps_the_hub_busy_even_before_it_joins_a_session() {
    let h = harness(&HarnessOptions::default());
    assert!(h.hub.quiet());
    let before = h.hub.changes();

    let tab = h.connect(ConnectOptions {
        awaits_resume: true,
        ..ConnectOptions::default()
    });
    assert!(!h.hub.quiet());
    let opened = h.hub.changes();
    assert_ne!(opened, before);

    tab.client.close();
    until_quiet(&h).await;
    assert_ne!(h.hub.changes(), opened);
}

#[tokio::test]
async fn a_turn_keeps_the_hub_busy_after_its_socket_closes_and_its_end_counts() {
    let h = harness(&HarnessOptions::default());
    let tab = h.connect(ConnectOptions::default());
    tab.until_seen("connected").await;
    tab.send(user(SESSION, "go"));
    until_turns(&h, 1).await;
    let turn = h.runner.turn(0);
    turn.start();
    let open = h.hub.changes();
    tab.client.close();
    for _ in 0..2_000 {
        if h.hub.changes() != open {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // The socket is gone; only the turn holds the hub now.
    let closed = h.hub.changes();
    assert_ne!(closed, open);
    assert!(!h.hub.quiet());
    turn.end();
    until_quiet(&h).await;
    assert_ne!(h.hub.changes(), closed);
}
