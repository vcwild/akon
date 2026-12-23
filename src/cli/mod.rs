//! CLI command implementations
//!
//! This module contains the implementation of all CLI subcommands.

pub mod background;
pub mod get_password;
#[cfg(target_os = "linux")]
pub mod lock;
pub mod setup;
pub mod supervision;
pub mod vpn;
