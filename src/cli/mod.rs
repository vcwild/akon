//! CLI command implementations
//!
//! This module contains the implementation of all CLI subcommands.

pub mod background;
pub mod get_password;
pub mod hidden_input;
#[cfg(target_os = "linux")]
pub mod lock;
#[cfg(target_os = "linux")]
pub mod one_time_code;
pub mod setup;
pub mod state_file;
pub mod supervision;
pub mod vpn;
