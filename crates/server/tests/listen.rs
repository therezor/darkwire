//! Binding a Unix socket, and who its peer is.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a fixture that cannot load is a failing test either way"
)]

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use axum::Router;
use axum::extract::ConnectInfo;
use axum::routing::get;
use darkwire_core::ErrorKind;
use darkwire_protocol::config::LocalTrustConfig;
use darkwire_server::listen::{LocalTrust, UnixPeer, UnixSocket};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[tokio::test]
async fn a_socket_nothing_answers_on_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.sock");
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    assert!(path.exists());

    let socket = UnixSocket::bind(&path).await.unwrap();

    drop(socket);
    tokio::net::UnixStream::connect(&path).await.unwrap_err();
}

#[tokio::test]
async fn a_socket_a_server_answers_on_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.sock");
    let running = std::os::unix::net::UnixListener::bind(&path).unwrap();

    let error = UnixSocket::bind(&path).await.err().unwrap();

    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error.message.contains("already listening"),
        "{}",
        error.message
    );
    assert!(error.message.contains("d.sock"), "{}", error.message);
    // Still the running server's.
    std::os::unix::net::UnixStream::connect(&path).unwrap();
    drop(running);
}

#[tokio::test]
async fn a_file_that_is_not_a_socket_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.sock");
    std::fs::write(&path, "notes").unwrap();

    let error = UnixSocket::bind(&path).await.err().unwrap();

    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error.message.contains("other than a socket"),
        "{}",
        error.message
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "notes");
}

#[test]
fn a_unix_peer_is_counted_by_its_user() {
    assert_eq!(
        UnixPeer {
            uid: Some(1000),
            trusted: false
        }
        .client(),
        "unix:1000"
    );
    assert_eq!(
        UnixPeer {
            uid: None,
            trusted: false
        }
        .client(),
        "unix"
    );
}

const APP: &str =
    "0::/user.slice/user-1000.slice/user@1000.service/app.slice/gh0st.service/app-darkwire\n";

fn rule(uid: u32, proc_root: &Path) -> LocalTrust {
    LocalTrust::new(
        LocalTrustConfig {
            uid: u64::from(uid),
            cgroup: "app-darkwire".to_owned(),
            under: vec!["gh0st.service".to_owned(), "APPLaunch.service".to_owned()],
        },
        proc_root.to_path_buf(),
    )
}

#[test]
fn the_app_right_under_the_launcher_is_trusted() {
    let trust = rule(1000, Path::new("/proc"));
    assert!(trust.trusts_cgroup(APP));
    assert!(trust.trusts_cgroup("0::/system.slice/APPLaunch.service/app-darkwire\n"));
    // A cgroup the app made inside its own is still the app.
    assert!(trust.trusts_cgroup("0::/system.slice/gh0st.service/app-darkwire/worker\n"));
}

#[test]
fn a_name_further_down_another_app_is_not_trusted() {
    let trust = rule(1000, Path::new("/proc"));
    for body in [
        "0::/x/gh0st.service/app-term/gh0st.service/app-darkwire\n",
        "0::/x/APPLaunch.service/app-term/gh0st.service/app-darkwire\n",
        "0::/x/gh0st.service/app-term\n",
        "0::/user.slice/user-1000.slice/session-3.scope\n",
        "0::/app-darkwire\n",
        // A v1 hierarchy alone names no unified path.
        "1:name=systemd:/x/gh0st.service/app-darkwire\n",
        "",
    ] {
        assert!(!trust.trusts_cgroup(body), "{body}");
    }
}

fn proc_with(pid: u32, body: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join(pid.to_string());
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("cgroup"), body).unwrap();
    root
}

#[tokio::test]
async fn the_user_and_the_cgroup_must_both_match() {
    let root = proc_with(42, APP);
    let trust = rule(1000, root.path());

    assert!(trust.trusts(Some(1000), Some(42)).await);
    assert!(!trust.trusts(Some(1001), Some(42)).await);
    assert!(!trust.trusts(None, Some(42)).await);
    assert!(!trust.trusts(Some(1000), None).await);
    assert!(!trust.trusts(Some(1000), Some(0)).await);
    // No such process, or one whose cgroup cannot be read.
    assert!(!trust.trusts(Some(1000), Some(43)).await);
}

/// Serves `socket` with a route that says whether the peer was trusted.
fn serve(socket: UnixSocket) -> tokio::task::JoinHandle<()> {
    let router = Router::new().route(
        "/",
        get(|ConnectInfo(peer): ConnectInfo<UnixPeer>| async move { peer.trusted.to_string() }),
    );
    let (acceptor, _) = socket.into_acceptor();
    let served = axum::serve(
        acceptor,
        router.into_make_service_with_connect_info::<UnixPeer>(),
    );
    tokio::spawn(async move {
        let _ = served.await;
    })
}

async fn trusted_over(path: &PathBuf) -> String {
    let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    reply.rsplit("\r\n\r\n").next().unwrap().to_owned()
}

#[tokio::test]
async fn a_connection_is_judged_by_the_process_that_made_it() {
    let dir = tempfile::tempdir().unwrap();
    let uid = std::fs::metadata(dir.path()).unwrap().uid();
    // This process is the peer.
    let root = proc_with(std::process::id(), APP);

    let path = dir.path().join("t.sock");
    let socket = UnixSocket::bind(&path)
        .await
        .unwrap()
        .trusting(rule(uid, root.path()));
    let server = serve(socket);
    assert_eq!(trusted_over(&path).await, "true");
    server.abort();

    let other = dir.path().join("o.sock");
    let socket = UnixSocket::bind(&other)
        .await
        .unwrap()
        .trusting(rule(uid.wrapping_add(1), root.path()));
    let server = serve(socket);
    assert_eq!(trusted_over(&other).await, "false");
    server.abort();

    let plain = dir.path().join("p.sock");
    let server = serve(UnixSocket::bind(&plain).await.unwrap());
    assert_eq!(trusted_over(&plain).await, "false");
    server.abort();
}
