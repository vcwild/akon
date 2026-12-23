//! Setup command implementation
//!
//! Interactive command for first-time VPN configuration with secure credential storage.

use crate::cli::hidden_input;
use akon_core::{
    auth::keyring,
    config::{toml_config, VpnConfig},
    error::AkonError,
    types::{OtpSecret, Pin},
};
use colored::Colorize;
use nix::sys::signal::{raise, Signal};
use std::io::{self, IsTerminal, Write};
use std::os::fd::AsFd;

/// Run the setup command
pub fn run_setup() -> Result<(), AkonError> {
    println!("[SETUP] {}", "akon VPN Setup".bright_white().bold());
    println!(
        "{}",
        "========================================".bright_white()
    );
    println!();
    println!(
        "{}",
        "This will configure your VPN connection securely.".bright_white()
    );
    println!(
        "{}",
        "Credentials will be stored in your system keyring.".dimmed()
    );
    println!(
        "{}",
        "Configuration will be saved to ~/.config/akon/config.toml".dimmed()
    );
    println!();

    // Check if already configured
    if let Ok(true) = toml_config::config_exists() {
        println!(
            "{} {}",
            "[WARN]".bright_yellow(),
            "Existing configuration detected.".bright_yellow()
        );
        if !prompt_yes_no("Overwrite existing setup?", false)? {
            println!("{}", "Setup cancelled.".dimmed());
            return Ok(());
        }
        println!();
    }

    // Check keyring availability
    check_keyring_availability()?;

    // Collect configuration interactively
    let config = collect_vpn_config()?;
    let otp_secret = collect_otp_secret()?;
    let pin = collect_pin()?;

    // Validate configuration
    config.validate().map_err(|e| {
        AkonError::Config(akon_core::error::ConfigError::ValidationError {
            message: format!("Configuration validation failed: {}", e),
        })
    })?;

    // Validate OTP secret
    otp_secret.validate_base32().map_err(AkonError::Otp)?;

    // Save configuration
    println!();
    println!(
        "{} {}",
        "[SAVE]".bright_cyan(),
        "Saving configuration...".bright_white()
    );

    // Save config to TOML file
    toml_config::save_complete_config(&config)?;

    // Store PIN and OTP secret in keyring
    keyring::store_pin(&config.username, &pin)?;
    keyring::store_otp_secret(&config.username, otp_secret.expose())?;

    println!(
        "{} {}",
        "[OK]".bright_green().bold(),
        "Setup complete!".bright_green().bold()
    );
    println!();
    println!("{}", "You can now use:".bright_white());
    println!("   {} - Connect to VPN", "akon vpn on".bright_cyan());
    println!("   {} - Disconnect from VPN", "akon vpn off".bright_cyan());
    println!(
        "   {} - Generate OTP token manually",
        "akon get-password".bright_cyan()
    );

    Ok(())
}

/// Check if the keyring is available
fn check_keyring_availability() -> Result<(), AkonError> {
    // Try to create a test entry to check keyring availability
    match keyring::store_otp_secret("__akon_test__", "test") {
        Ok(_) => {
            // Clean up test entry
            let _ = keyring::delete_otp_secret("__akon_test__");
            Ok(())
        }
        Err(AkonError::Keyring(_)) => {
            println!(
                "{} {}",
                "[ERROR]".bright_red().bold(),
                "Keyring is not available or locked.".bright_red().bold()
            );
            println!("   Please ensure your system keyring is unlocked and available.");
            println!("   On GNOME systems, this is usually handled automatically.");
            Err(AkonError::Keyring(
                akon_core::error::KeyringError::ServiceUnavailable,
            ))
        }
        Err(e) => Err(e),
    }
}

/// Collect VPN configuration interactively
fn collect_vpn_config() -> Result<VpnConfig, AkonError> {
    println!("{}", "VPN Configuration:".bright_white().bold());
    println!("{}", "-----------------".bright_white());

    let server = prompt_required("VPN Server (hostname or IP)", "vpn.example.com")?;
    let username = prompt_required("Username", "")?;

    println!();
    println!("Protocol selection:");
    println!("  1. AnyConnect (Cisco)");
    println!("  2. GlobalProtect (Palo Alto)");
    println!("  3. Network Connect (Juniper)");
    println!("  4. Pulse Connect Secure");
    println!("  5. F5 Big-IP [default]");
    println!("  6. Fortinet FortiGate");
    println!("  7. Array Networks");

    let protocol_choice = prompt_optional("Select protocol (1-7)", "5")?;
    let protocol = match protocol_choice.trim() {
        "1" => akon_core::config::VpnProtocol::AnyConnect,
        "2" => akon_core::config::VpnProtocol::GlobalProtect,
        "3" => akon_core::config::VpnProtocol::NC,
        "4" => akon_core::config::VpnProtocol::Pulse,
        "6" => akon_core::config::VpnProtocol::Fortinet,
        "7" => akon_core::config::VpnProtocol::Array,
        _ => akon_core::config::VpnProtocol::F5, // Default
    };

    let timeout: Option<u32> = prompt_optional("Connection timeout in seconds (optional)", "30")?
        .parse()
        .ok();

    let no_dtls_input = prompt_optional("Disable DTLS (use TCP only)?", "y")?;
    let no_dtls = matches!(no_dtls_input.trim().to_lowercase().as_str(), "y" | "yes");

    let lazy_mode_input = prompt_optional(
        "Enable lazy mode (connect VPN when running akon without arguments)?",
        "n",
    )?;
    let lazy_mode = matches!(lazy_mode_input.trim().to_lowercase().as_str(), "y" | "yes");

    Ok(VpnConfig {
        server,
        username,
        protocol,
        timeout,
        no_dtls,
        lazy_mode,
    })
}

/// Collect OTP secret interactively
fn collect_otp_secret() -> Result<OtpSecret, AkonError> {
    println!();
    println!("OTP Configuration:");
    println!("-----------------");

    println!("Enter your TOTP secret (Base32-encoded, e.g., JBSWY3DPEHPK3PXP)");
    println!("This will be stored securely in your system keyring.");
    println!();

    loop {
        let secret = prompt_password("TOTP Secret")?;

        if secret.trim().is_empty() {
            println!(
                "{} {}",
                "[ERROR]".bright_red().bold(),
                "Secret cannot be empty. Please try again."
                    .bright_red()
                    .bold()
            );
            continue;
        }

        let otp_secret = OtpSecret::new(secret);

        match otp_secret.validate_base32() {
            Ok(_) => return Ok(otp_secret),
            Err(_) => {
                println!(
                    "{} {}",
                    "[ERROR]".bright_red().bold(),
                    "Invalid Base32 format. Please check your secret and try again."
                        .bright_red()
                        .bold()
                );
                println!("        Valid characters: A-Z, 2-7, =, /");
                continue;
            }
        }
    }
}

/// Collect 4-digit PIN interactively
fn collect_pin() -> Result<Pin, AkonError> {
    println!();
    println!("PIN Configuration:");
    println!("-----------------");

    println!(
        "Enter your VPN PIN (any format). This will be stored securely in your system keyring."
    );
    println!();

    loop {
        let pin_str = prompt_password("PIN")?;
        let candidate = pin_str.trim().to_string();

        if candidate.is_empty() {
            println!(
                "{} {}",
                "[ERROR]".bright_red().bold(),
                "PIN cannot be empty. Please try again.".bright_red().bold()
            );
            continue;
        }

        // Enforce a hard internal limit of 30 characters for stored PINs.
        // This truncation is silent (hidden from the user) per request.
        let stored = if candidate.chars().count() > 30 {
            candidate.chars().take(30).collect::<String>()
        } else {
            candidate.clone()
        };

        return Ok(Pin::from_unchecked(stored));
    }
}

/// Prompt for a required value with default
fn prompt_required(prompt: &str, default: &str) -> Result<String, AkonError> {
    let prompt_text = if default.is_empty() {
        format!("{}: ", prompt)
    } else {
        format!("{} [{}]: ", prompt, default)
    };

    loop {
        let input = prompt_input(&prompt_text)?;

        if input.trim().is_empty() {
            if !default.is_empty() {
                return Ok(default.to_string());
            }
            println!(
                "{} {}",
                "[ERROR]".bright_red().bold(),
                "This field is required. Please enter a value."
                    .bright_red()
                    .bold()
            );
            continue;
        }

        return Ok(input.trim().to_string());
    }
}

/// Prompt for an optional value
fn prompt_optional(prompt: &str, default: &str) -> Result<String, AkonError> {
    let prompt_text = format!("{} [{}]: ", prompt, default);
    let input = prompt_input(&prompt_text)?;

    if input.trim().is_empty() {
        Ok(default.to_string())
    } else {
        Ok(input.trim().to_string())
    }
}

/// Prompt for a secret. A terminal does not show it. Input from a pipe is read
/// as for any other prompt.
fn prompt_password(prompt: &str) -> Result<String, AkonError> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return prompt_input(&format!("{prompt}: "));
    }
    loop {
        print!("{prompt} (hidden): ");
        io::stdout().flush().map_err(AkonError::Io)?;

        match hidden_input::read_line(stdin.as_fd(), &mut stdin.lock()) {
            Ok(input) => return Ok(input.trim_end().to_string()),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => println!(
                "{} {}",
                "[ERROR]".bright_red().bold(),
                "The input has a control key in it. Please try again."
                    .bright_red()
                    .bold()
            ),
            Err(e) => {
                println!();
                if e.kind() == io::ErrorKind::Interrupted {
                    // The terminal is as before, so Ctrl-C can end akon as usual.
                    let _ = raise(Signal::SIGINT);
                }
                return Err(AkonError::Io(e));
            }
        }
    }
}

/// Prompt for yes/no with default
fn prompt_yes_no(prompt: &str, default_yes: bool) -> Result<bool, AkonError> {
    let default_indicator = if default_yes { "[Y/n]" } else { "[y/N]" };
    let prompt_text = format!("{} {}: ", prompt, default_indicator);

    loop {
        let input = prompt_input(&prompt_text)?.to_lowercase();

        match input.as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            "" => return Ok(default_yes),
            _ => {
                println!("Please enter 'y' for yes or 'n' for no.");
                continue;
            }
        }
    }
}

/// Low-level input prompting
fn prompt_input(prompt: &str) -> Result<String, AkonError> {
    print!("{}", prompt);
    io::stdout().flush().map_err(AkonError::Io)?;

    let mut input = String::new();
    let read = io::stdin().read_line(&mut input).map_err(AkonError::Io)?;
    if read == 0 {
        // The input is closed, so asking again can get no answer.
        return Err(AkonError::Io(io::ErrorKind::UnexpectedEof.into()));
    }

    Ok(input.trim_end().to_string())
}
