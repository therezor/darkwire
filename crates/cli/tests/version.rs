//! The one version lives in the root `Cargo.toml` and the root `package.json`, and
//! they must agree: the web bundle and the binary ship together. The
//! CardputerZero client is its own workspace and ships beside the server, so
//! its manifest carries the same version.

// `allow-unwrap-in-tests` covers a `#[test]` body; the fixture helpers beside
// them are ordinary functions, and a helper that returned `Result` would make
// every case carry a `?` for a temporary directory that cannot fail in a way
// the case could act on.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "fixture helpers in an integration test"
)]

use std::path::Path;

#[test]
fn workspace_version_matches_root_package_json() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = std::fs::read_to_string(root.join("package.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn cardputer_client_version_matches_the_workspace() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = std::fs::read_to_string(root.join("clients/cardputer/Cargo.toml")).unwrap();
    let version = text
        .lines()
        .skip_while(|line| line.trim() != "[package]")
        .find_map(|line| line.strip_prefix("version = "))
        .map(|v| v.trim().trim_matches('"'))
        .unwrap();
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
}
