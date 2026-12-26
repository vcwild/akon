//! Background mode for `akon vpn on`.
//!
//! When `--foreground` is NOT given (the default), `vpn on` returns the terminal
//! to the user as soon as the VPN reaches `Connected`. The VPN supervisor
//! continues running as a background process.
//!
//! # How it works
//!
//! Because forking inside a multi-threaded tokio runtime is unsafe, we use
//! **re-exec** instead: the parent spawns itself (`akon vpn on --foreground`)
//! as a background child with stdin/stdout/stderr redirected to the VPN log
//! file. Communication from child → parent (the connect result: IP, device, or
//! error) is via a small **ready file** that the child writes once `Connected`
//! (or on failure) before the parent has exited.
//!
//! Flow:
//! 1. Parent spawns `akon vpn on --foreground` with stdio → log file.
//! 2. Child reads the PIN and TOTP secret from the keyring once and keeps them
//!    in memory (ADR 0004).
//! 3. Child connects; on `Connected` it writes `<ip>\t<device>` to a temp ready
//!    file, then continues running the VPN in the background.
//! 4. Parent polls the ready file (bounded: 125 s). On success, prints the
//!    connected summary and returns (exit 0). On timeout or child exit, prints
//!    the error (exit 1).

#[cfg(target_os = "linux")]
mod imp {
    use akon_core::config::VpnConfig;
    use akon_core::error::{AkonError, VpnError};
    use colored::Colorize;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// Path to the VPN background-process log file.
    pub fn vpn_log_path() -> PathBuf {
        let base = std::env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                std::env::var("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|_| PathBuf::from("/tmp"))
                    .join(".local/share")
            });
        base.join("akon/vpn.log")
    }

    /// Launch `akon vpn on --foreground` in the background, wait for it to
    /// signal `Connected`, print the summary, and return — giving the terminal
    /// back to the user. The supervisor continues running in the background.
    pub async fn run_vpn_on_background(
        config: &VpnConfig,
        state_path: &Path,
    ) -> Result<(), AkonError> {
        // A temp file the child writes to once Connected (or on failure).
        // Format on success: "OK\t<ip>\t<device>"
        // Format on failure: "FAIL\t<error message>"
        let ready_file =
            std::env::temp_dir().join(format!("akon_ready_{}.txt", std::process::id()));
        let _ = fs::remove_file(&ready_file); // clean any leftover

        // Ensure the log directory exists.
        let log_path = vpn_log_path();
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        // Open (or create/append) the log file for the child's stdio.
        let log_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| {
                AkonError::Vpn(VpnError::ConnectionFailed {
                    reason: format!("Failed to open log file {}: {e}", log_path.display()),
                })
            })?;
        let log_file2 = log_file.try_clone().map_err(|e| {
            AkonError::Vpn(VpnError::ConnectionFailed {
                reason: format!("Failed to clone log file handle: {e}"),
            })
        })?;

        // The current executable.
        let exe = std::env::current_exe().map_err(|e| {
            AkonError::Vpn(VpnError::ConnectionFailed {
                reason: format!("Failed to locate current executable: {e}"),
            })
        })?;

        // Build the child argv.
        let mut child_cmd = std::process::Command::new(&exe);
        child_cmd
            .args(["vpn", "on", "--foreground"])
            .env("AKON_STATE_FILE", state_path.as_os_str())
            .env("AKON_BACKGROUND_READY_FILE", ready_file.as_os_str())
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_file2));

        // Propagate debug flag.
        if std::env::var("AKON_F5_DEBUG").as_deref() == Ok("1") {
            child_cmd.env("AKON_F5_DEBUG", "1");
        }

        println!(
            "{} {} {}",
            ">>".bright_cyan(),
            "Connecting to VPN server (native F5):"
                .bright_white()
                .bold(),
            config.server.bright_yellow()
        );

        // The child waits; this only tells the user why.
        let code_file = crate::cli::one_time_code::path();
        let now = crate::cli::one_time_code::now();
        if let Some(wait) = crate::cli::one_time_code::wait(&code_file, now) {
            println!(
                "{} {}",
                "[WAIT]".bright_yellow(),
                crate::cli::one_time_code::notice(wait).bright_yellow()
            );
        }

        // The child's own lines start here; an early exit reports the last one.
        let log_start = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let mut child = child_cmd.spawn().map_err(|e| {
            AkonError::Vpn(VpnError::ConnectionFailed {
                reason: format!("Failed to spawn background VPN process: {e}"),
            })
        })?;
        // The child keeps running after this function returns; `try_wait`
        // below only notices when it exits before reporting.

        // Poll for the ready file. The child writes it once Connected or on
        // failure. Its own limits add up to about 120 s: 30 for the keyring, 30
        // for a new one-time code, 20 for the login, and the rest for the name lookup, the connection and
        // the host's DNS. An earlier end here would report a failure for a VPN
        // that then connects.
        const TIMEOUT: Duration = Duration::from_secs(125);
        let start = Instant::now();
        let ready = loop {
            if let Ok(content) = fs::read_to_string(&ready_file) {
                break Some(content);
            }
            if let Ok(Some(status)) = child.try_wait() {
                // The child may have written its result just before exiting.
                break Some(fs::read_to_string(&ready_file).unwrap_or_else(|_| {
                    format!("FAIL\t{}", early_exit_reason(&log_path, log_start, status))
                }));
            }
            if start.elapsed() >= TIMEOUT {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        let _ = fs::remove_file(&ready_file);

        match ready {
            Some(content) if content.starts_with("OK\t") => {
                let parts: Vec<&str> = content.trim().splitn(3, '\t').collect();
                let ip = parts.get(1).copied().unwrap_or("unknown");
                let device = parts.get(2).copied().unwrap_or("unknown");
                println!(
                    "{} {}",
                    "[OK]".bright_green().bold(),
                    "VPN connection established".bright_green().bold()
                );
                println!(
                    "   {} {}",
                    "IP address:".bright_white(),
                    ip.bright_cyan().bold()
                );
                println!("   {} {}", "Device:".bright_white(), device.bright_cyan());
                println!(
                    "   {} {}",
                    "Logs:".dimmed(),
                    log_path.display().to_string().dimmed()
                );
                println!(
                    "\n   {} {} to disconnect",
                    "Run".dimmed(),
                    "akon vpn off".bright_cyan()
                );
                Ok(())
            }
            Some(content) if content.starts_with("FAIL\t") => {
                let msg = content
                    .trim()
                    .strip_prefix("FAIL\t")
                    .unwrap_or("connection failed");
                Err(AkonError::Vpn(VpnError::ConnectionFailed {
                    reason: msg.to_string(),
                }))
            }
            _ => Err(AkonError::Vpn(VpnError::ConnectionFailed {
                reason: format!(
                    "VPN did not signal ready within {}s; check logs at {}",
                    TIMEOUT.as_secs(),
                    log_path.display()
                ),
            })),
        }
    }

    /// Why the child exited before it reported: the last line it wrote to the
    /// log, without its timestamp.
    fn early_exit_reason(
        log_path: &std::path::Path,
        log_start: u64,
        status: std::process::ExitStatus,
    ) -> String {
        use std::io::{Read, Seek, SeekFrom};

        // A child that exits early writes a few lines. The limit is for a log
        // path that is no plain file.
        let mut tail = Vec::new();
        let _ = fs::File::open(log_path).and_then(|mut log| {
            log.seek(SeekFrom::Start(log_start))?;
            log.take(64 * 1024).read_to_end(&mut tail)
        });
        let tail = String::from_utf8_lossy(&tail);
        match tail.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
            Some(line) => super::strip_log_time(line).to_string(),
            None => format!(
                "the VPN process exited ({status}); check logs at {}",
                log_path.display()
            ),
        }
    }
}

/// A log line without the leading timestamp that the background log adds.
#[cfg(target_os = "linux")]
fn strip_log_time(line: &str) -> &str {
    match line.split_once(' ') {
        Some((time, rest)) if time.len() >= 20 && time.as_bytes().get(10) == Some(&b'T') => {
            rest.trim_start()
        }
        _ => line,
    }
}

#[cfg(target_os = "linux")]
pub use imp::{run_vpn_on_background, vpn_log_path};

/// Leave the terminal's session before the parent returns the terminal, so that
/// closing it does not send SIGHUP to the background akon. Until then a Ctrl-C in
/// the terminal must still reach it. Does nothing in the foreground.
#[cfg(target_os = "linux")]
pub fn leave_terminal() {
    if std::env::var_os("AKON_BACKGROUND_READY_FILE").is_some() {
        if let Err(e) = nix::unistd::setsid() {
            tracing::warn!("cannot leave the terminal's session: {e}");
        }
    }
}

/// Write the connect result to the ready file so the parent process (which
/// spawned us as a background child) can read it and print the summary.
/// Called from `native_connect_once` once `Connected` (or `Failed`) is received.
pub fn signal_ready(result: BackgroundReady) {
    let Some(path) = std::env::var_os("AKON_BACKGROUND_READY_FILE") else {
        return; // not running as a background child
    };
    let content = match result {
        BackgroundReady::Connected { ip, device } => format!("OK\t{ip}\t{device}"),
        BackgroundReady::Failed { message } => format!("FAIL\t{message}"),
    };
    // The parent reads the file as soon as it exists, so it must be complete.
    let _ = crate::cli::supervision::write_atomic(std::path::Path::new(&path), &content);
}

/// The result written to the ready file.
pub enum BackgroundReady {
    Connected { ip: String, device: String },
    Failed { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tests share AKON_BACKGROUND_READY_FILE, a process-wide variable, and the
    // test harness runs them on parallel threads. Each test holds this lock.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn signal_ready_writes_ok_format() {
        let _env = env_lock();
        let tmp = std::env::temp_dir().join("akon_bg_test_ok.txt");
        let _ = std::fs::remove_file(&tmp);
        // Simulate running as background child.
        std::env::set_var("AKON_BACKGROUND_READY_FILE", tmp.as_os_str());
        signal_ready(BackgroundReady::Connected {
            ip: "10.20.30.40".into(),
            device: "tun0".into(),
        });
        std::env::remove_var("AKON_BACKGROUND_READY_FILE");
        let content = std::fs::read_to_string(&tmp).unwrap();
        assert_eq!(content, "OK\t10.20.30.40\ttun0");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn signal_ready_writes_fail_format() {
        let _env = env_lock();
        let tmp = std::env::temp_dir().join("akon_bg_test_fail.txt");
        let _ = std::fs::remove_file(&tmp);
        std::env::set_var("AKON_BACKGROUND_READY_FILE", tmp.as_os_str());
        signal_ready(BackgroundReady::Failed {
            message: "bad credentials".into(),
        });
        std::env::remove_var("AKON_BACKGROUND_READY_FILE");
        let content = std::fs::read_to_string(&tmp).unwrap();
        assert_eq!(content, "FAIL\tbad credentials");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn signal_ready_is_no_op_when_env_unset() {
        let _env = env_lock();
        std::env::remove_var("AKON_BACKGROUND_READY_FILE");
        // Should not panic or write any file.
        signal_ready(BackgroundReady::Connected {
            ip: "1.2.3.4".into(),
            device: "tun0".into(),
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn strip_log_time_drops_only_the_timestamp() {
        assert_eq!(
            strip_log_time("2026-12-22T14:54:39.190+01:00 Keyring error: PIN not found"),
            "Keyring error: PIN not found"
        );
        assert_eq!(
            strip_log_time("2026-12-22T14:54:39.189+01:00  INFO akon: loaded"),
            "INFO akon: loaded"
        );
        assert_eq!(strip_log_time("Keyring error: x"), "Keyring error: x");
    }
}
