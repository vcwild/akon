//! Integration tests for status command output
//!
//! These tests verify what `akon vpn status` reports when no session is
//! recorded.

use std::fs;
use std::process::Command;

/// Helper to cleanup test state file
fn cleanup_state_file(name: &str) {
    let _ = fs::remove_file(format!("/tmp/{}.json", name));
}

#[test]
#[ignore] // Requires release binary and serial execution
fn test_status_command_shows_disconnected_when_no_state_file() {
    // Ensure no state file exists
    cleanup_state_file("akon_vpn_state_disconnect");

    // Run status command
    let output = Command::new("cargo")
        .args(["run", "--", "vpn", "status"])
        .env("AKON_STATE_FILE", "/tmp/akon_vpn_state_disconnect.json")
        .output()
        .expect("Failed to execute command");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}{}", stdout, stderr);

    // Verify exit code is 1 (not connected)
    assert_eq!(
        output.status.code(),
        Some(1),
        "Expected exit code 1 for not connected"
    );

    // Verify disconnected message
    assert!(
        combined.contains("Not connected"),
        "Should show Not connected status"
    );

    println!("✓ Test passed: Status command shows Not connected when no state file");
}
