//! Which one-time code akon used last.
//!
//! The server takes each code once. A second login in the same 30 s would send
//! the same code, and the server answers that like a wrong PIN. That answer also
//! ends a recovery for good. So each login waits for a code that is still new.
//!
//! The file holds the number of the 30 s period, and nothing about the code.

use akon_core::auth::totp::PERIOD;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `last-code`, next to `vpn.log`.
pub fn path() -> PathBuf {
    crate::cli::background::vpn_log_path().with_file_name("last-code")
}

/// The time since the Unix epoch, which decides the code.
pub fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// How long to wait at `now` for a code that akon has not used, if at all.
///
/// Only the current period counts. After a change of the clock, the file can
/// name a later one, and akon must not wait for that.
pub fn wait(path: &Path, now: Duration) -> Option<Duration> {
    let used: u64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    let period = now.as_secs() / PERIOD;
    (used == period).then(|| Duration::from_secs((period + 1) * PERIOD) - now)
}

/// The time of a code that akon has not used, after a wait if necessary.
pub async fn next(path: &Path) -> Duration {
    loop {
        let now = now();
        let Some(wait) = wait(path, now) else {
            return now;
        };
        tracing::info!("{}", notice(wait));
        tokio::time::sleep(wait).await;
    }
}

/// Remember that a login uses the code of `now`.
pub fn record(path: &Path, now: Duration) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::cli::supervision::write_atomic(path, &(now.as_secs() / PERIOD).to_string())
}

/// What to tell the user about a wait.
pub fn notice(wait: Duration) -> String {
    format!(
        "The server takes each one-time code once; waiting {} s for the next one",
        (wait + Duration::from_millis(999)).as_secs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: Duration = Duration::from_secs(1_000 * PERIOD);

    fn file() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("akon/last-code");
        (dir, path)
    }

    #[test]
    fn a_used_code_waits_for_the_next_period() {
        let (_dir, path) = file();
        assert_eq!(wait(&path, START), None, "no login yet");

        record(&path, START + Duration::from_secs(3)).unwrap();

        for passed in [3_000, 12_500, 29_999] {
            let now = START + Duration::from_millis(passed);
            assert_eq!(
                wait(&path, now),
                Some(Duration::from_millis(30_000 - passed))
            );
        }
        assert_eq!(wait(&path, START + Duration::from_secs(30)), None);
    }

    #[test]
    fn a_clock_that_went_back_and_a_damaged_file_cause_no_wait() {
        let (_dir, path) = file();
        record(&path, START + Duration::from_secs(86_400)).unwrap();
        assert_eq!(wait(&path, START), None);

        std::fs::write(&path, "not a number").unwrap();
        assert_eq!(wait(&path, START), None);
    }
}
