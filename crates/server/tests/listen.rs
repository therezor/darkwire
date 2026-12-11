//! Binding a Unix socket, and who its peer is.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a fixture that cannot load is a failing test either way"
)]

use darkwire_core::ErrorKind;
use darkwire_server::listen::{UnixPeer, UnixSocket};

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
    assert_eq!(UnixPeer { uid: Some(1000) }.client(), "unix:1000");
    assert_eq!(UnixPeer { uid: None }.client(), "unix");
}
