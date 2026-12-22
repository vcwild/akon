//! Integration tests for the config file: saving, loading, and the tables
//! akon no longer reads.

use akon_core::config::toml_config::{self, TomlConfig};
use akon_core::config::VpnConfig;
use tempfile::TempDir;

fn test_vpn_config() -> VpnConfig {
    VpnConfig {
        server: "vpn.example.com".to_string(),
        username: "testuser".to_string(),
        protocol: Default::default(),
        timeout: Some(30),
        no_dtls: false,
        lazy_mode: false,
    }
}

#[test]
fn a_saved_config_loads_back() {
    let dir = TempDir::new().expect("create temp dir");
    let path = dir.path().join("config.toml");
    toml_config::save_complete_config_to_path(&test_vpn_config(), &path).expect("save config");

    let loaded = TomlConfig::from_file(&path).expect("load config");
    assert_eq!(loaded.vpn_config, test_vpn_config());
    let written = std::fs::read_to_string(&path).expect("read config");
    assert!(written.contains("[vpn]"), "{written}");
    assert!(!written.contains("[reconnection]"), "{written}");
}

#[test]
fn a_config_from_akon_2_with_a_reconnection_table_still_loads() {
    let dir = TempDir::new().expect("create temp dir");
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
[vpn]
server = "vpn.example.com"
username = "testuser"
protocol = "f5"

[reconnection]
max_attempts = 5
base_interval_secs = 5
backoff_multiplier = 2
max_interval_secs = 60
consecutive_failures_threshold = 1
health_check_interval_secs = 10
health_check_endpoint = "https://vpn.example.com/health"
"#,
    )
    .expect("write config");

    let loaded = TomlConfig::from_file(&path).expect("load config");
    assert_eq!(loaded.vpn_config.server, "vpn.example.com");
    assert_eq!(loaded.vpn_config.username, "testuser");
}
