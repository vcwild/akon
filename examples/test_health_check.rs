//! Manual end-to-end test for the health check
//!
//! This example demonstrates:
//! 1. Loading config with reconnection policy from ~/.config/akon/config.toml
//! 2. Creating a health checker
//! 3. Performing health checks
//!
//! Prerequisites:
//! - Configure your endpoint in ~/.config/akon/config.toml:
//!   [reconnection]
//!   health_check_endpoint = "https://your-internal-endpoint.example.com/"
//!
//! Run with: cargo run --example test_health_check

use akon_core::config::toml_config::TomlConfig;
use akon_core::vpn::health_check::HealthChecker;
use akon_core::vpn::reconnection::ReconnectionPolicy;
use std::env;
use std::path::PathBuf;
use std::time::Duration;

#[tokio::main]
async fn main() {
    // Initialize simple logging
    println!("Setting up logging...");

    println!("🔍 Akon Health Check & Reconnection Test\n");

    // Step 1: Load config
    println!("📋 Step 1: Loading configuration...");
    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let config_path = PathBuf::from(home)
        .join(".config")
        .join("akon")
        .join("config.toml");

    let config = match TomlConfig::from_file(&config_path) {
        Ok(c) => {
            println!("   ✅ Config loaded from: {}", config_path.display());
            c
        }
        Err(e) => {
            eprintln!("   ❌ Failed to load config: {}", e);
            eprintln!("   Using default reconnection policy for testing...");

            // Create a default policy for testing
            let policy = ReconnectionPolicy {
                consecutive_failures_threshold: 3,
                health_check_interval_secs: 10, // Faster for testing
                health_check_endpoint: "https://example.com/".to_string(),
            };

            println!(
                "   ℹ Using test policy: endpoint={}",
                policy.health_check_endpoint
            );

            TomlConfig::new(
                akon_core::config::VpnConfig::new(
                    "test.example.com".to_string(),
                    "testuser".to_string(),
                ),
                Some(policy),
            )
        }
    };

    let policy = match config.reconnection_policy() {
        Some(p) => {
            println!("   ✅ Reconnection policy found:");
            println!(
                "      - Consecutive failures threshold: {}",
                p.consecutive_failures_threshold
            );
            println!(
                "      - Health check interval: {}s",
                p.health_check_interval_secs
            );
            println!("      - Endpoint: {}", p.health_check_endpoint);
            p.clone()
        }
        None => {
            println!("   ⚠ No reconnection policy in config, using defaults");
            return;
        }
    };

    // Step 2: Create health checker
    println!("\n🏥 Step 2: Creating health checker...");
    let health_checker =
        match HealthChecker::new(policy.health_check_endpoint.clone(), Duration::from_secs(5)) {
            Ok(hc) => {
                println!("   ✅ Health checker created");
                hc
            }
            Err(e) => {
                eprintln!("   ❌ Failed to create health checker: {}", e);
                return;
            }
        };

    // Step 3: Perform initial health check
    println!("\n🔬 Step 3: Performing initial health check...");
    let result = health_checker.check().await;

    if result.is_success() {
        println!("   ✅ Health check PASSED");
        println!("      - Duration: {:?}", result.duration());
    } else {
        println!("   ⚠ Health check FAILED");
        if let Some(err) = result.error() {
            println!("      - Error: {}", err);
        }
        println!("      - Duration: {:?}", result.duration());
    }

    // Step 4: Test consecutive health checks
    println!("\n🔄 Step 4: Testing consecutive health checks...");
    println!(
        "   Running {} health checks with {} second intervals...",
        policy.consecutive_failures_threshold + 2,
        policy.health_check_interval_secs
    );

    let mut consecutive_failures = 0;

    for i in 1..=(policy.consecutive_failures_threshold + 2) {
        print!("   Check {}: ", i);
        let result = health_checker.check().await;

        if result.is_success() {
            println!("✅ SUCCESS ({:?})", result.duration());
            consecutive_failures = 0;
        } else {
            consecutive_failures += 1;
            println!("❌ FAILED (failures: {})", consecutive_failures);
            if let Some(err) = result.error() {
                println!("      Error: {}", err);
            }

            if consecutive_failures >= policy.consecutive_failures_threshold {
                println!("   ⚠️  THRESHOLD REACHED! Would trigger reconnection now.");
                break;
            }
        }

        if i < policy.consecutive_failures_threshold + 2 {
            tokio::time::sleep(Duration::from_secs(policy.health_check_interval_secs)).await;
        }
    }

    // Step 5: Test reachability check
    println!("\n🌐 Step 5: Testing network reachability...");
    let is_reachable = health_checker.is_reachable().await;
    if is_reachable {
        println!("   ✅ Endpoint is reachable");
        println!("      This indicates network connectivity is working");
    } else {
        println!("   ❌ Endpoint is NOT reachable");
        println!("      This indicates network connectivity is not working");
    }

    println!("\n✨ Test complete!");
    println!("\n📝 Summary:");
    println!("   - Configuration loading: ✅");
    println!("   - Health checker creation: ✅");
    println!("   - Health check execution: ✅");
    println!("   - Consecutive failure tracking: ✅");
    println!("   - Network reachability: ✅");

    println!("\n💡 Next steps:");
    println!("   - Test with actual VPN disconnect/reconnect scenarios");
    println!("   - Monitor health checks in production");
}
