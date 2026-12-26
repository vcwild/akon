//! Integration tests for lazy mode behavior
//!
//! These tests verify that running `akon` without arguments respects the
//! `lazy_mode` flag from the user configuration as described in the README.

use std::{
    fs,
    process::Command,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const AKON_BINARY: &str = "target/debug/akon";
/// A session bus that does not exist, so `akon` never reaches the keyring.
const NO_SESSION_BUS: &str = "unix:path=/nonexistent/akon-test-bus";

fn write_config(temp_dir: &TempDir, lazy_mode: bool) {
    let config_path = temp_dir.path().join("config.toml");
    let bool_literal = if lazy_mode { "true" } else { "false" };
    let contents = format!(
        "server = \"vpn.example.com\"\nusername = \"lazy_user\"\nprotocol = \"f5\"\nlazy_mode = {bool_literal}\n\n[vpn]\nserver = \"vpn.example.com\"\nusername = \"lazy_user\"\nprotocol = \"f5\"\nlazy_mode = {bool_literal}\n"
    );

    fs::write(config_path, contents).expect("failed to write config.toml");
}

#[test]
fn test_lazy_mode_disabled_shows_help() {
    let temp_dir = TempDir::new().expect("failed to create temp dir");
    write_config(&temp_dir, false);
    let state_path = temp_dir.path().join("state.json");

    let output = Command::new(AKON_BINARY)
        .env("AKON_CONFIG_DIR", temp_dir.path())
        .env("AKON_STATE_FILE", &state_path)
        .env("NO_COLOR", "1")
        .env("DBUS_SESSION_BUS_ADDRESS", NO_SESSION_BUS)
        .env("XDG_DATA_HOME", temp_dir.path())
        .output()
        .expect("failed to run akon binary");

    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit code 2 when lazy mode is disabled"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("VPN automatic authentication tool"),
        "expected help output when lazy mode is disabled"
    );
    assert!(
        output.stderr.is_empty(),
        "expected no stderr output when showing help"
    );
}

#[test]
fn test_lazy_mode_enabled_invokes_vpn_on() {
    let temp_dir = TempDir::new().expect("failed to create temp dir");
    write_config(&temp_dir, true);
    let state_path = temp_dir.path().join("state.json");

    let started = Instant::now();
    let output = Command::new(AKON_BINARY)
        .env("AKON_CONFIG_DIR", temp_dir.path())
        .env("AKON_STATE_FILE", &state_path)
        .env("NO_COLOR", "1")
        .env("DBUS_SESSION_BUS_ADDRESS", NO_SESSION_BUS)
        .env("XDG_DATA_HOME", temp_dir.path())
        .output()
        .expect("failed to run akon binary");

    assert!(
        !output.status.success(),
        "expected lazy mode to fail when prerequisites are missing"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    // The background child fails on the keyring at once; the parent must
    // report it then, not after its long wait for the child to connect.
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "lazy mode took {:?} to report a missing keyring entry, stderr: {stderr}",
        started.elapsed()
    );
    // With the native backend, lazy mode fails on a missing prerequisite —
    // typically the keyring credentials or the connection itself (never
    // "openconnect not installed", which no longer exists).
    assert!(
        stderr.to_lowercase().contains("keyring")
            || stderr.contains("Connection failed")
            || stderr.contains("config"),
        "expected lazy mode failure to surface a prerequisite error, stderr: {}",
        stderr
    );
}
