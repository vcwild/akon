//! Password generation module (PIN + OTP)
//!
//! This module provides complete VPN password generation by combining
//! the 4-digit PIN with the 6-digit TOTP token.

use crate::auth::{keyring, totp};
use crate::error::AkonError;
use crate::types::{OtpSecret, Pin, VpnPassword};

/// Generate the complete VPN password (PIN + OTP)
///
/// Retrieves the PIN and OTP secret from keyring, generates a fresh OTP,
/// and returns the complete 10-character password.
///
/// # Errors
///
/// Returns an error if:
/// - PIN is not found in keyring
/// - OTP secret is not found in keyring
/// - OTP generation fails
pub fn generate_password(username: &str) -> Result<VpnPassword, AkonError> {
    // Retrieve PIN from keyring
    let pin = keyring::retrieve_pin(username)?;

    // Retrieve OTP secret from keyring
    let otp_secret_str = keyring::retrieve_otp_secret(username)?;
    let otp_secret = OtpSecret::new(otp_secret_str);

    // Generate OTP token
    let otp_token = totp::generate_otp(&otp_secret, None)?;

    // Combine PIN + OTP
    Ok(VpnPassword::from_components(&pin, &otp_token))
}

/// Generate password with explicit credentials (for testing)
pub fn generate_password_from_credentials(
    pin: &crate::types::Pin,
    otp_secret: &OtpSecret,
    timestamp: Option<u64>,
) -> Result<VpnPassword, AkonError> {
    let otp_token = totp::generate_otp(otp_secret, timestamp)?;
    Ok(VpnPassword::from_components(pin, &otp_token))
}

/// The PIN and TOTP secret one supervisor logs in with.
///
/// The supervisor reads them from the keyring once, when it starts, and keeps
/// them for its lifetime (ADR 0004). Both live in `secrecy` types, which zero
/// the memory on drop. Their pages are locked in RAM, so they never reach swap,
/// and left out of core dumps.
pub struct LoginSecrets {
    pin: Pin,
    otp_secret: OtpSecret,
}

impl LoginSecrets {
    /// Read both secrets from the keyring. The keyring client makes blocking
    /// D-Bus calls, and a locked keyring waits for its unlock prompt.
    pub fn from_keyring(username: &str) -> Result<Self, AkonError> {
        let pin = keyring::retrieve_pin(username)?;
        let otp_secret = OtpSecret::new(keyring::retrieve_otp_secret(username)?);
        Ok(Self::new(pin, otp_secret))
    }

    /// Hold `pin` and `otp_secret`, protecting the memory they live in.
    pub fn new(pin: Pin, otp_secret: OtpSecret) -> Self {
        for (name, bytes) in [
            ("PIN", pin.expose().as_bytes()),
            ("TOTP secret", otp_secret.expose().as_bytes()),
        ] {
            if let Err(e) = protect(bytes) {
                tracing::warn!("could not protect the {name} in memory: {e}");
            }
        }
        Self { pin, otp_secret }
    }

    /// The password for a login at `unix_secs`: the PIN followed by the OTP.
    pub fn password_at(&self, unix_secs: u64) -> Result<VpnPassword, AkonError> {
        generate_password_from_credentials(&self.pin, &self.otp_secret, Some(unix_secs))
    }
}

/// Lock the pages that hold `bytes` in RAM and leave them out of core dumps.
///
/// The pages stay locked until the process exits. Unlocking them on drop could
/// unlock a page that another secret shares.
#[cfg(target_os = "linux")]
fn protect(bytes: &[u8]) -> std::io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let start = bytes.as_ptr() as usize & !(page - 1);
    let end = (bytes.as_ptr() as usize + bytes.len() + page - 1) & !(page - 1);
    let range = (start as *mut libc::c_void, end - start);
    // SAFETY: the range is page aligned and covers only pages that are mapped,
    // because they hold `bytes`.
    if unsafe { libc::mlock(range.0, range.1) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: as above.
    if unsafe { libc::madvise(range.0, range.1, libc::MADV_DONTDUMP) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn protect(_bytes: &[u8]) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Pin;

    /// The kernel flags of the memory mapping that holds `ptr`, from
    /// `/proc/self/smaps`.
    #[cfg(target_os = "linux")]
    fn mapping_flags(ptr: *const u8) -> Vec<String> {
        let addr = ptr as usize;
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut inside = false;
        for line in smaps.lines() {
            let first = line.split_whitespace().next().unwrap_or("");
            if let Some((lo, hi)) = first.split_once('-') {
                if let (Ok(lo), Ok(hi)) =
                    (usize::from_str_radix(lo, 16), usize::from_str_radix(hi, 16))
                {
                    inside = lo <= addr && addr < hi;
                    continue;
                }
            }
            if inside {
                if let Some(flags) = line.strip_prefix("VmFlags:") {
                    return flags.split_whitespace().map(str::to_string).collect();
                }
            }
        }
        panic!("no mapping holds {addr:#x}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn login_secrets_are_locked_and_left_out_of_core_dumps() {
        let secrets = LoginSecrets::new(
            Pin::new("1234".to_string()).unwrap(),
            OtpSecret::new("JBSWY3DPEHPK3PXP".to_string()),
        );

        for bytes in [secrets.pin.expose(), secrets.otp_secret.expose()] {
            let flags = mapping_flags(bytes.as_ptr());
            assert!(flags.iter().any(|f| f == "lo"), "locked: {flags:?}");
            assert!(
                flags.iter().any(|f| f == "dd"),
                "left out of dumps: {flags:?}"
            );
        }
    }

    #[test]
    fn login_secrets_build_the_pin_followed_by_the_otp() {
        let secrets = LoginSecrets::new(
            Pin::new("4321".to_string()).unwrap(),
            OtpSecret::new("JBSWY3DPEHPK3PXP".to_string()),
        );

        let password = secrets.password_at(1_609_459_200).unwrap();

        assert_eq!(password.expose().len(), 10);
        assert!(password.expose().starts_with("4321"));
    }

    #[test]
    fn test_generate_password_from_credentials() {
        let pin = Pin::new("1234".to_string()).unwrap();
        let otp_secret = OtpSecret::new("JBSWY3DPEHPK3PXP".to_string());

        // Generate with fixed timestamp for reproducibility
        let timestamp = 1609459200; // 2021-01-01 00:00:00 UTC
        let result = generate_password_from_credentials(&pin, &otp_secret, Some(timestamp));

        assert!(result.is_ok());
        let password = result.unwrap();

        // Password should be exactly 10 characters
        assert_eq!(password.expose().len(), 10);

        // Should start with PIN
        assert!(password.expose().starts_with("1234"));

        // All characters should be digits
        assert!(password.expose().chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn test_password_format() {
        let pin = Pin::new("9999".to_string()).unwrap();
        let otp_secret = OtpSecret::new("JBSWY3DPEHPK3PXP".to_string());

        let result = generate_password_from_credentials(&pin, &otp_secret, None);
        assert!(result.is_ok());

        let password = result.unwrap();
        let pwd_str = password.expose();

        // Verify format: 4-digit PIN + 6-digit OTP = 10 characters
        assert_eq!(pwd_str.len(), 10);
        assert!(pwd_str.starts_with("9999"));
        assert!(pwd_str.chars().all(|c| c.is_ascii_digit()));
    }
}
