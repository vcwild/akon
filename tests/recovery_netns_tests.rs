//! End-to-end recovery tests: the real `akon vpn on` against the F5 test server
//! in a private network, with the path broken in four ways,
//! and with `akon vpn` commands that overlap.
//!
//! `test-support/recovery_netns.py` builds the network inside `unshare -rnm`,
//! starts both programs, breaks the path and reports what the user's traffic
//! saw. These tests check its report against the recovery bar: traffic flows
//! again within 5 s, on the same tun with the same address.
//!
//! They need `ip`, `nft`, `nsenter`, `ss` and `python3`, so they skip unless
//! `AKON_RUN_TUN_TESTS=1`:
//!
//!   AKON_RUN_TUN_TESTS=1 cargo test --workspace --features test-actors \
//!     --test recovery_netns_tests
#![cfg(all(feature = "test-actors", target_os = "linux"))]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The longest time without echoes that a recovery may cause.
const OUTAGE_BAR_MS: u64 = 5_000;
/// The test server polls this often, so the silence limit is 2 × 6 + 5 s.
const POLL_SECS: u64 = 6;

fn enabled() -> bool {
    std::env::var("AKON_RUN_TUN_TESTS").as_deref() == Ok("1")
}

fn server_binary() -> PathBuf {
    let server = Path::new(env!("CARGO_BIN_EXE_akon")).with_file_name("f5_test_server");
    assert!(
        server.exists(),
        "{} is missing; build it with cargo build -p akon-core --features test-actors --bins",
        server.display()
    );
    server
}

/// Run one recovery scenario and check what every recovery must keep.
fn run(scenario: &str) -> Option<Value> {
    let report = report(scenario)?;
    assert_eq!(
        report["same_tunnel"], true,
        "{scenario} rebuilt the tun: {}",
        report["tunnel"]
    );
    assert_eq!(
        report["pin_after"], report["pin_before"],
        "{scenario} lost the pin route"
    );
    assert_eq!(
        report["tun_ipv6_off"], true,
        "{scenario} left IPv6 on the tun"
    );
    Some(report)
}

/// Run one scenario and return its report.
fn report(scenario: &str) -> Option<Value> {
    if !enabled() {
        eprintln!("skipping: set AKON_RUN_TUN_TESTS=1 to run the recovery scenarios");
        return None;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test-support/recovery_netns.py");
    let output = Command::new("unshare")
        .args(["-rnm", "--propagation", "private", "--", "python3", "-I"])
        .arg(script)
        .arg("--akon")
        .arg(env!("CARGO_BIN_EXE_akon"))
        .arg("--server")
        .arg(server_binary())
        .args(["--scenario", scenario])
        .output()
        .expect("run unshare");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: Value = stdout
        .lines()
        .last()
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| {
            panic!(
                "no report from {scenario}\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    eprintln!("{scenario}: {report:#}");
    assert_eq!(report["ok"], true, "{scenario} failed: {}", report["error"]);
    if let Some(why) = report["skipped"].as_str() {
        eprintln!("skipping {scenario}: {why}");
        return None;
    }
    Some(report)
}

fn ms(report: &Value, key: &str) -> u64 {
    report[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key} missing"))
}

fn said(command: &Value, text: &str) -> bool {
    command["said"].as_array().is_some_and(|lines| {
        lines
            .iter()
            .any(|line| line.as_str().is_some_and(|line| line.contains(text)))
    })
}

fn logged(report: &Value, text: &str) -> bool {
    report["akon_after_fault"].as_array().is_some_and(|lines| {
        lines
            .iter()
            .any(|l| l.as_str().is_some_and(|l| l.contains(text)))
    })
}

#[test]
fn a_blackholed_path_resumes_from_unacknowledged_data() {
    let Some(report) = run("blackhole") else {
        return;
    };
    assert!(ms(&report, "outage_ms") <= OUTAGE_BAR_MS, "{report:#}");
    assert!(logged(
        &report,
        "the server stopped acknowledging sent data"
    ));
    assert!(logged(&report, "resumed the session on a new connection"));
    assert!(logged(&report, "the connection then: local="));
}

#[test]
fn a_silent_idle_path_resumes_from_the_missing_polls() {
    let Some(report) = run("silent") else {
        return;
    };
    // The limit runs from the last poll, which can be up to one interval
    // before the fault, and the watch looks every 5 s.
    let bound = (2 * POLL_SECS + 5 + 5) * 1_000;
    assert!(ms(&report, "detect_ms") <= bound, "{report:#}");
    assert!(logged(&report, "path suspect: nothing arrived"));
    assert!(logged(&report, "the connection then: local="));
    assert!(ms(&report, "first_echo_ms") <= 1_000, "{report:#}");
}

#[test]
fn a_removed_pin_route_comes_back_without_a_resume() {
    let Some(report) = run("pin") else {
        return;
    };
    assert!(ms(&report, "outage_ms") <= OUTAGE_BAR_MS, "{report:#}");
    assert!(logged(
        &report,
        "pinned the VPN server to the physical network again"
    ));
}

#[test]
fn a_roam_to_a_new_address_resumes_at_once() {
    let Some(report) = run("roam") else {
        return;
    };
    assert!(ms(&report, "outage_ms") <= OUTAGE_BAR_MS, "{report:#}");
    assert!(logged(
        &report,
        "the tunnel connection's local address is gone"
    ));
    assert!(logged(&report, "resumed the session on a new connection"));
}

#[test]
fn an_expired_session_logs_in_again_and_carries_traffic_at_once() {
    let Some(report) = report("relogin") else {
        return;
    };
    assert_eq!(report["new_tun"], true, "{report:#}");
    assert!(ms(&report, "outage_ms") <= OUTAGE_BAR_MS, "{report:#}");
}

#[test]
fn two_vpn_on_at_once_leave_one_supervisor() {
    let Some(report) = report("two_on") else {
        return;
    };
    assert_eq!(report["running"], 1, "{report:#}");
    assert_eq!(report["tunnels"], 1, "{report:#}");
    assert_eq!(report["refused"], true, "{report:#}");
    assert_eq!(report["connections_lost"], 0, "{report:#}");
}

#[test]
fn vpn_off_stops_an_akon_that_still_connects() {
    let Some(report) = report("off_early") else {
        return;
    };
    assert_eq!(report["off_exit"], 0, "{report:#}");
    assert!(ms(&report, "off_ms") <= 2_000, "{report:#}");
    assert_eq!(report["running"], 0, "{report:#}");
    assert_eq!(report["tunnels"], 0, "{report:#}");
}

#[test]
fn vpn_on_after_a_crash_undoes_what_the_dead_akon_left() {
    let Some(report) = report("crash") else {
        return;
    };
    assert_ne!(report["left_behind"], report["before"], "{report:#}");
    assert!(
        report["log"].to_string().contains("one-time code once"),
        "the second login reused the code: {report:#}"
    );
    assert_eq!(report["off_exit"], 0, "{report:#}");
    assert_eq!(report["after"], report["before"], "{report:#}");
}

#[test]
fn vpn_off_after_a_crash_undoes_what_the_dead_akon_left() {
    let Some(report) = report("crash_off") else {
        return;
    };
    assert_ne!(report["left_behind"], report["before"], "{report:#}");
    assert_eq!(report["off"]["exit"], 0, "{report:#}");
    assert_eq!(report["after"], report["before"], "{report:#}");
}

#[test]
fn vpn_off_leaves_nothing_behind_when_it_has_to_kill_akon() {
    let Some(report) = report("stuck_off") else {
        return;
    };
    assert_eq!(report["akon_exit"], -libc::SIGKILL, "{report:#}");
    assert_eq!(report["off"]["exit"], 0, "{report:#}");
    assert_eq!(report["after"], report["before"], "{report:#}");
}

#[test]
fn vpn_off_says_so_when_it_cannot_undo_what_a_hung_akon_changed() {
    let Some(report) = report("stuck_lost") else {
        return;
    };
    let off = &report["off"];
    assert_eq!(report["akon_exit"], -libc::SIGKILL, "{report:#}");
    assert!(said(off, "Restart the host"), "{report:#}");
    assert!(!said(off, "networking restored"), "{report:#}");
}

#[test]
fn a_running_akon_is_named_and_stopped_behind_another_users_file() {
    let Some(report) = report("hidden") else {
        return;
    };
    let akon = format!("akon (PID {}) runs", report["pid"]);
    for command in ["status", "on"] {
        let command = &report[command];
        assert_ne!(command["exit"], 0, "{report:#}");
        assert!(said(command, &akon), "{report:#}");
        assert!(!said(command, "not connected"), "{report:#}");
    }
    assert_eq!(report["off"]["exit"], 0, "{report:#}");
    assert_eq!(report["akon_exit"], 0, "{report:#}");
    assert_eq!(report["after"], report["before"], "{report:#}");
}

#[test]
fn vpn_off_stops_an_akon_that_lost_its_state_file_to_a_pipe() {
    let Some(report) = report("pipe") else {
        return;
    };
    assert_eq!(report["akon_exit"], 0, "{report:#}");
    assert_eq!(report["off"]["exit"], 0, "{report:#}");
    assert!(ms(&report, "off_ms") <= 5_000, "{report:#}");
    assert_eq!(report["after"], report["before"], "{report:#}");
}

#[test]
fn a_forged_state_file_changes_nothing_on_the_host() {
    let Some(report) = report("forged") else {
        return;
    };
    assert_eq!(report["off"]["exit"], 0, "{report:#}");
    assert_eq!(report["before"]["wg0"], true, "{report:#}");
    assert_eq!(report["after"], report["before"], "{report:#}");
    assert_eq!(report["state_file_left"], false, "{report:#}");
}

#[test]
fn akon_ignores_the_state_file_of_another_user() {
    let Some(report) = report("foreign") else {
        return;
    };
    for command in ["status", "off", "on"] {
        let command = &report[command];
        assert!(said(command, "belongs to another user"), "{report:#}");
    }
    assert_eq!(report["status"]["exit"], 1, "not connected: {report:#}");
    assert_eq!(report["off"]["exit"], 0, "{report:#}");
    assert!(said(&report["off"], "No active VPN connection found"));
    assert_eq!(report["on"]["exit"], 1, "{report:#}");
    assert_eq!(report["tunnels"], 0, "{report:#}");
}

#[test]
fn the_vpn_outlives_the_terminal_that_started_it() {
    let Some(report) = report("hangup") else {
        return;
    };
    assert_eq!(report["on_exit"], 0, "{report:#}");
    assert_eq!(report["tunnels"], 1, "{report:#}");
    assert_eq!(report["off_exit"], 0, "{report:#}");
    assert_eq!(report["tunnels_after_off"], 0, "{report:#}");
}
