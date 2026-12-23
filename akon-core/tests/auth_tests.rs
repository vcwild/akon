//! Unit tests for authentication functionality
//!
//! Tests OTP secret validation and TOTP generation.

use akon_core::error::OtpError;
use akon_core::types::{OtpSecret, TotpToken};

#[test]
fn test_valid_base32_secret() {
    let secret = OtpSecret::new("JBSWY3DPEHPK3PXP".to_string());
    assert!(secret.validate_base32().is_ok());
}

#[test]
fn test_base32_with_padding() {
    let secret = OtpSecret::new("JBSWY3DPEHPK3PXP======".to_string());
    assert!(secret.validate_base32().is_ok());
}

#[test]
fn test_base32_with_slashes() {
    let secret = OtpSecret::new("JBSWY3DPEHPK3PXP/ABC".to_string());
    assert!(secret.validate_base32().is_ok());
}

#[test]
fn test_invalid_base32_characters() {
    let secret = OtpSecret::new("INVALID@SECRET!".to_string());
    assert!(secret.validate_base32().is_err());
    assert_eq!(
        secret.validate_base32().unwrap_err(),
        OtpError::InvalidBase32
    );
}

#[test]
fn test_empty_secret() {
    let secret = OtpSecret::new("".to_string());
    assert!(secret.validate_base32().is_ok()); // Empty is technically valid base32
}

#[test]
fn test_lowercase_base32() {
    let secret = OtpSecret::new("jbswy3dpehpk3pxp".to_string());
    assert!(secret.validate_base32().is_ok());
}

#[test]
fn test_mixed_case_base32() {
    let secret = OtpSecret::new("JbsWy3DpEhPk3PxP".to_string());
    assert!(secret.validate_base32().is_ok());
}

#[test]
fn test_otp_secret_from_string() {
    let secret_str = "JBSWY3DPEHPK3PXP".to_string();
    let secret = OtpSecret::from(secret_str.clone());
    assert_eq!(secret.expose(), secret_str);
}

#[test]
fn test_totp_token_creation() {
    let token_str = "123456".to_string();
    let token = TotpToken::new(token_str.clone());
    assert_eq!(token.expose(), token_str);
}

#[test]
fn test_totp_token_from_string() {
    let token_str = "123456".to_string();
    let token = TotpToken::from(token_str.clone());
    assert_eq!(token.expose(), token_str);
}

#[test]
fn test_totp_token_6_digits() {
    let token = TotpToken::new("123456".to_string());
    assert_eq!(token.expose().len(), 6);
    assert!(token.expose().chars().all(|c| c.is_ascii_digit()));
}

#[test]
fn test_totp_token_8_digits() {
    let token = TotpToken::new("12345678".to_string());
    assert_eq!(token.expose().len(), 8);
    assert!(token.expose().chars().all(|c| c.is_ascii_digit()));
}
