//! Environment overrides for end-to-end tests that run the real `akon` binary
//! against the F5 test server in a private network namespace.
//!
//! This module exists only in builds with the `test-actors` feature. Release
//! builds, `make install` and the packages leave the feature off, so these
//! variables have no effect there.
//!
//! - `AKON_TEST_CA_FILE`: a PEM file whose certificates the TLS client trusts
//!   in addition to the bundled roots.
//! - `AKON_TEST_NO_DNS=1`: leave the host's DNS configuration alone.
//! - `AKON_TEST_PIN` and `AKON_TEST_OTP_SECRET`: log in with these instead of
//!   reading the keyring.

use crate::auth::password::LoginSecrets;
use crate::types::{OtpSecret, Pin};
use tokio_rustls::rustls::RootCertStore;

/// Add the certificates from `AKON_TEST_CA_FILE` to `roots`.
pub fn extra_roots(roots: &mut RootCertStore) {
    let Some(path) = std::env::var_os("AKON_TEST_CA_FILE") else {
        return;
    };
    let pem = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
        let cert = cert.unwrap_or_else(|e| panic!("parse {path:?}: {e}"));
        roots
            .add(cert)
            .unwrap_or_else(|e| panic!("trust {path:?}: {e}"));
    }
}

/// Whether `AKON_TEST_NO_DNS=1` asks akon to leave DNS alone.
pub fn no_dns() -> bool {
    std::env::var("AKON_TEST_NO_DNS").as_deref() == Ok("1")
}

/// The login secrets from `AKON_TEST_PIN` and `AKON_TEST_OTP_SECRET`, when both
/// are set.
pub fn login_secrets() -> Option<LoginSecrets> {
    let pin = std::env::var("AKON_TEST_PIN").ok()?;
    let otp_secret = std::env::var("AKON_TEST_OTP_SECRET").ok()?;
    let pin = Pin::new(pin).expect("AKON_TEST_PIN is a valid PIN");
    Some(LoginSecrets::new(pin, OtpSecret::new(otp_secret)))
}
