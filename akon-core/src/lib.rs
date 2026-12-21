//! Core library for akon VPN CLI tool
//!
//! This crate provides the core functionality for secure credential management
//! and VPN connection handling.

pub mod error;
pub mod types;

pub mod auth;
pub mod config;
pub mod logging;
#[cfg(feature = "test-actors")]
pub mod testhooks;
pub mod vpn;

/// Initialize logging infrastructure
///
/// Sets up tracing with systemd journal logging for production use.
/// In development, logs to stderr with appropriate formatting. When
/// [`logging::timestamp_stdio`] is active, events also go to the log file as one
/// plain line each, and the stamping thread adds the time.
pub fn init_logging() -> Result<(), Box<dyn std::error::Error>> {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

    // Try to use systemd journal logging if available
    #[cfg(target_os = "linux")]
    {
        if std::env::var("JOURNAL_STREAM").is_ok() {
            // We're running under systemd, use journal logging
            let journal_layer = tracing_journald::layer()?;
            tracing_subscriber::registry()
                .with(journal_layer)
                .with(log_file_layer())
                .with(tracing_subscriber::filter::LevelFilter::INFO)
                .init();
            return Ok(());
        }
    }

    match log_file_layer() {
        Some(layer) => tracing_subscriber::registry()
            .with(layer)
            .with(tracing_subscriber::filter::LevelFilter::INFO)
            .init(),
        // Fallback to stderr logging with pretty formatting
        None => tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().pretty())
            .with(tracing_subscriber::filter::LevelFilter::INFO)
            .init(),
    }

    Ok(())
}

/// One plain line per event on stderr, for the log file, while
/// [`logging::timestamp_stdio`] is active. The stamping thread adds the time.
fn log_file_layer<S>() -> Option<impl tracing_subscriber::Layer<S>>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    logging::line_timestamps().then(|| {
        tracing_subscriber::fmt::layer()
            .compact()
            .without_time()
            .with_ansi(false)
            .with_writer(std::io::stderr)
    })
}
