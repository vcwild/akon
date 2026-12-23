//! What `akon vpn status` reports when no session is recorded.

use std::process::Command;
use tempfile::TempDir;

#[test]
fn status_reports_not_connected_without_a_session() {
    let dir = TempDir::new().expect("create temp dir");
    let output = Command::new(env!("CARGO_BIN_EXE_akon"))
        .args(["vpn", "status"])
        .env("AKON_STATE_FILE", dir.path().join("state.json"))
        .env("XDG_DATA_HOME", dir.path())
        .env("NO_COLOR", "1")
        .output()
        .expect("run akon vpn status");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("inactive (dead) (not connected)"),
        "{stdout}"
    );
}
