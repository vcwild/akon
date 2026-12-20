//! Tests for reconnection configuration parsing

use akon_core::config::toml_config::{load_config_from_path, TomlConfig};
use std::path::PathBuf;

#[test]
fn test_parse_reconnection_config_from_file() {
    // Given: A config file with reconnection settings
    let config_path = PathBuf::from("tests/fixtures/test_config.toml");

    // When: Loading the config
    let config = TomlConfig::from_file(&config_path).expect("Should load config");

    // Then: Should have reconnection policy with correct values
    let policy = config
        .reconnection_policy()
        .expect("Should have reconnection policy");
    assert_eq!(policy.consecutive_failures_threshold, 1);
    assert_eq!(policy.health_check_interval_secs, 10);
    assert_eq!(
        policy.health_check_endpoint,
        "https://vpn.example.com/healthz"
    );
}

#[test]
fn test_parse_custom_reconnection_config() {
    // Given: A config file with custom reconnection settings
    let config_path = PathBuf::from("tests/fixtures/custom_config.toml");

    // When: Loading the config
    let config = TomlConfig::from_file(&config_path).expect("Should load config");

    // Then: Should have custom values
    let policy = config
        .reconnection_policy()
        .expect("Should have reconnection policy");
    assert_eq!(policy.consecutive_failures_threshold, 5);
    assert_eq!(policy.health_check_interval_secs, 30);
    assert_eq!(
        policy.health_check_endpoint,
        "https://vpn.test.local/health"
    );
}

#[test]
fn test_config_with_removed_retry_keys_still_loads() {
    // Given: A config written for akon 2.x, with the retry keys that 3.0 dropped
    let temp_dir = tempfile::tempdir().expect("Should create temp dir");
    let config_path = temp_dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"
        [vpn]
        server = "vpn.example.com"
        username = "testuser"

        [reconnection]
        max_attempts = 3
        base_interval_secs = 5
        backoff_multiplier = 2
        max_interval_secs = 60
        consecutive_failures_threshold = 4
        health_check_interval_secs = 20
        health_check_endpoint = "https://vpn.example.com/health"
        "#,
    )
    .expect("Should write config");

    // When: Loading it the way `akon vpn on` does
    let config = TomlConfig::from_file(&config_path).expect("Old config should still load");

    // Then: The old keys are ignored and the remaining settings keep their values
    let policy = config
        .reconnection_policy()
        .expect("Should have reconnection policy");
    assert_eq!(policy.consecutive_failures_threshold, 4);
    assert_eq!(policy.health_check_interval_secs, 20);
    assert_eq!(
        policy.health_check_endpoint,
        "https://vpn.example.com/health"
    );
    assert_eq!(config.vpn_config().server, "vpn.example.com");

    // And: The VPN-only loader accepts the same file
    let vpn_config = load_config_from_path(&config_path).expect("Old config should still load");
    assert_eq!(vpn_config.username, "testuser");
}

#[test]
fn test_reconnection_config_defaults_when_section_missing() {
    // Given: A minimal config without reconnection section
    let config_toml = r#"
        [vpn]
        server = "vpn.example.com"
        username = "testuser"
    "#;

    // When: Parsing the config
    let config: TomlConfig = toml::from_str(config_toml).expect("Should parse");

    // Then: Should return None when section is missing (use defaults at runtime instead)
    assert!(
        config.reconnection_policy().is_none(),
        "Should be None when section missing"
    );
}

#[test]
fn test_health_check_endpoint_required() {
    // Given: A config with reconnection but missing endpoint
    let config_toml = r#"
        [vpn]
        server = "vpn.example.com"
        username = "testuser"

        [reconnection]
        consecutive_failures_threshold = 3
    "#;

    // When: Parsing the config
    let result: Result<TomlConfig, _> = toml::from_str(config_toml);

    // Then: Should fail because endpoint is required
    let err = result.expect_err("Should require health_check_endpoint");
    assert!(
        err.to_string().contains("health_check_endpoint"),
        "Error should name the missing field, got: {}",
        err
    );
}
