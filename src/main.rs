//! akon - OTP-Integrated VPN CLI Tool
//!
//! A secure command-line tool for managing VPN connections with
//! automatic TOTP authentication using GNOME Keyring storage.

use akon_core::{error::AkonError, init_logging};
use clap::{Parser, Subcommand};

mod cli;

#[derive(Parser)]
#[command(name = "akon")]
#[command(about = "VPN automatic authentication tool")]
#[command(version)]
#[command(disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Setup VPN credentials securely
    ///
    /// Interactive wizard to configure VPN connection settings and credentials.
    ///
    /// CONFIGURATION FIELDS:
    ///
    /// - Server: VPN server hostname or IP address (e.g., vpn.example.com)
    ///
    /// - Username: Your VPN account username
    ///
    /// - PIN: Numeric PIN for authentication (stored securely in keyring)
    ///
    /// - TOTP Secret: Base32-encoded secret for generating time-based one-time passwords
    ///   (stored securely in keyring)
    ///
    /// - Protocol: VPN protocol type
    ///   - anyconnect: Cisco AnyConnect SSL VPN
    ///   - gp: Palo Alto Networks GlobalProtect
    ///   - nc: Juniper Network Connect
    ///   - pulse: Pulse Connect Secure
    ///   - f5: F5 Big-IP SSL VPN (default)
    ///   - fortinet: Fortinet FortiGate SSL VPN
    ///   - array: Array Networks SSL VPN
    ///
    /// - Timeout: Connection timeout in seconds (default: 30)
    ///
    /// - No DTLS: Disable DTLS and use only TCP/TLS (default: false)
    ///   Use this if DTLS is blocked by firewall or causes connection issues
    ///
    /// - Lazy Mode: When enabled, running 'akon' without arguments automatically
    ///   connects to VPN. When disabled, you must use 'akon vpn on' (default: false)
    ///
    /// STORAGE:
    ///
    /// - Config file: ~/.config/akon/config.toml (non-sensitive settings)
    /// - Credentials: GNOME Keyring (PIN and TOTP secret, encrypted)
    ///
    /// EXAMPLES:
    ///
    /// # Run setup wizard
    /// akon setup
    ///
    /// # View this help
    /// akon setup --help
    Setup,
    /// Manage VPN connection (on/off/status)
    Vpn {
        #[command(subcommand)]
        action: VpnCommands,
    },
    /// Generate OTP token for manual use
    GetPassword,
}

#[derive(Subcommand)]
enum VpnCommands {
    /// Connect to VPN
    On {
        /// Force reconnection (disconnects existing connection and resets state)
        #[arg(short, long)]
        force: bool,
        /// Stay in the foreground instead of backgrounding after connect (useful
        /// for CI / supervised environments or debugging)
        #[arg(long)]
        foreground: bool,
    },
    /// Disconnect from VPN
    Off,
    /// Show VPN connection status
    Status,
}

#[tokio::main]
async fn main() {
    // The background supervisor writes to vpn.log. Put the time on every line.
    if std::env::var_os("AKON_BACKGROUND_READY_FILE").is_some() {
        if let Err(e) = akon_core::logging::timestamp_stdio() {
            eprintln!("Failed to timestamp the log: {e}");
        }
    }

    // Initialize logging
    if let Err(e) = init_logging() {
        eprintln!("Failed to initialize logging: {}", e);
        exit(2);
    }

    let cli = Cli::parse();

    let result = match cli.command {
        Some(Commands::Setup) => match cli::vpn::stop_before_setup().await {
            Ok(()) => cli::setup::run_setup(),
            Err(e) => Err(e),
        },
        Some(Commands::Vpn { action }) => match action {
            VpnCommands::On { force, foreground } => cli::vpn::run_vpn_on(force, foreground).await,
            VpnCommands::Off => cli::vpn::run_vpn_off().await,
            VpnCommands::Status => cli::vpn::run_vpn_status(),
        },
        Some(Commands::GetPassword) => cli::get_password::run_get_password(),
        None => {
            // No command provided - check for lazy mode
            use akon_core::config::toml_config::load_config;
            match load_config() {
                Ok(config) if config.lazy_mode => {
                    // Lazy mode enabled - run vpn on
                    cli::vpn::run_vpn_on(false, false).await
                }
                Ok(_) => {
                    // Config exists but lazy mode disabled - show help
                    use clap::CommandFactory;
                    Cli::command().print_help().unwrap();
                    exit(2);
                }
                Err(_) => {
                    // No config - show help
                    use clap::CommandFactory;
                    Cli::command().print_help().unwrap();
                    exit(2);
                }
            }
        }
    };

    match result {
        Ok(()) => exit(0),
        Err(e) => {
            let exit_code = match e {
                // Configuration errors (exit code 2)
                AkonError::Config(_) | AkonError::Toml(_) | AkonError::TomlSerialize(_) => 2,
                // Keyring errors (exit code 2 for configuration/setup issues)
                AkonError::Keyring(_) => 2,
                // VPN errors - distinguish between auth/network vs config
                AkonError::Vpn(ref vpn_error) => match vpn_error {
                    akon_core::error::VpnError::ConnectionFailed { .. } => 1,
                    akon_core::error::VpnError::AuthenticationFailed => 1,
                    akon_core::error::VpnError::NetworkError { .. } => 1,
                    akon_core::error::VpnError::InvalidStateTransition => 1,
                    akon_core::error::VpnError::ConnectionTimeout { .. } => 1,
                },
                // OTP errors (exit code 2 - configuration/setup)
                AkonError::Otp(_) => 2,
                // IO errors (exit code 1 - runtime)
                AkonError::Io(_) => 1,
            };

            eprintln!("{}", e);
            exit(exit_code);
        }
    }
}

/// Exit with `code` after the log has received every line written so far.
fn exit(code: i32) -> ! {
    akon_core::logging::finish_stdio();
    std::process::exit(code)
}
