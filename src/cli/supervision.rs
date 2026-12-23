//! The supervisor's record in the state file, and what other akon processes
//! read from it.
//!
//! The supervisor writes its phase, the time the phase began and a heartbeat
//! on `CLOCK_MONOTONIC` every [`HEARTBEAT_EVERY`]. The monotonic clock stops
//! while the host sleeps, so a suspend never looks like a freeze. Every write
//! goes to a temporary file that is then renamed over the state file.
//!
//! When recovery gives up, the supervisor writes `last-stop.json` next to
//! `vpn.log` and sends one desktop notification through `notify-send`, when
//! that command exists.

use crate::cli::state_file::{self, StateFile};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often the supervisor proves it is alive.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);

/// A heartbeat older than this means the supervisor is frozen.
pub const FROZEN_AFTER: Duration = Duration::from_secs(30);

/// What the supervisor is doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum Phase {
    Connected,
    Recovering {
        reason: String,
        /// The attempt in progress, counted toward the limit of 15.
        attempt: u32,
    },
    WaitingForNetwork,
}

impl Phase {
    fn same_kind(&self, other: &Phase) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

/// The last recovery that brought the tunnel back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRecovery {
    pub at: DateTime<Utc>,
    /// The signal that caught the fault.
    pub signal: String,
    /// `resume` or `login`.
    pub rung: String,
    pub took_ms: u64,
}

/// The `supervisor` entry of the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorRecord {
    #[serde(flatten)]
    pub phase: Phase,
    /// When the phase began.
    pub since: DateTime<Utc>,
    /// `CLOCK_MONOTONIC` in milliseconds at the last heartbeat.
    pub heartbeat_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_recovery: Option<LastRecovery>,
}

/// `CLOCK_MONOTONIC` in milliseconds. The same clock in every process.
pub fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec for the call to fill in.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

/// Replace `path` with `contents` in one step: write a temporary file next to
/// it, then rename. Only this user can change the file, whatever the umask is.
pub fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    // Never write into a file or a link that somebody put there.
    let _ = std::fs::remove_file(&tmp);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp)?
        .write_all(contents.as_bytes())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e
    })
}

/// The supervisor's side: keeps its record in the state file.
pub struct Supervision {
    path: PathBuf,
    record: SupervisorRecord,
    /// The last write failed, and the log says so.
    write_failed: bool,
}

impl Supervision {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            record: SupervisorRecord {
                phase: Phase::Connected,
                since: Utc::now(),
                heartbeat_ms: monotonic_ms(),
                last_recovery: None,
            },
            write_failed: false,
        }
    }

    /// Move to `phase` and write it. The start time stays while the kind of
    /// phase stays the same.
    pub fn enter(&mut self, phase: Phase) {
        if !self.record.phase.same_kind(&phase) {
            self.record.since = Utc::now();
        }
        self.record.phase = phase;
        self.beat();
    }

    /// Record a recovery that worked, and move to connected.
    pub fn recovered(&mut self, signal: &str, rung: &str, took: Duration) {
        self.record.last_recovery = Some(LastRecovery {
            at: Utc::now(),
            signal: signal.to_string(),
            rung: rung.to_string(),
            took_ms: took.as_millis() as u64,
        });
        self.enter(Phase::Connected);
    }

    /// Prove the supervisor is alive.
    pub fn beat(&mut self) {
        self.record.heartbeat_ms = monotonic_ms();
        // A heartbeat comes every few seconds, so log only a change.
        let written = self.write();
        match &written {
            Err(e) if !self.write_failed => {
                tracing::warn!("cannot write the supervisor state: {e}");
            }
            Ok(()) if self.write_failed => tracing::info!("the supervisor state is written again"),
            _ => {}
        }
        self.write_failed = written.is_err();
    }

    fn write(&self) -> io::Result<()> {
        let unusable = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
        let mut state = match state_file::read(&self.path) {
            Ok(StateFile::Recorded(state)) => state,
            Ok(StateFile::Missing) => return Ok(()),
            Ok(StateFile::Foreign { owner }) => {
                return Err(unusable(state_file::foreign(&self.path, owner)))
            }
            Err(e) => return Err(unusable(e.to_string())),
        };
        state
            .as_object_mut()
            .ok_or_else(|| unusable("the state file holds no session".to_string()))?
            .insert(
                "supervisor".to_string(),
                serde_json::to_value(&self.record)?,
            );
        write_atomic(&self.path, &state.to_string())
    }
}

/// What the record says about the supervisor, for another akon process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorVerdict {
    Connected {
        last_recovery: Option<LastRecovery>,
    },
    Recovering {
        reason: String,
        since: DateTime<Utc>,
        attempt: u32,
    },
    WaitingForNetwork {
        since: DateTime<Utc>,
    },
    /// The process lives but has not written a heartbeat for this long.
    Frozen {
        silent: Duration,
    },
}

/// Judge a live akon supervisor's record at monotonic time `now_ms`.
pub fn judge(record: &SupervisorRecord, now_ms: u64) -> SupervisorVerdict {
    let silent = Duration::from_millis(now_ms.saturating_sub(record.heartbeat_ms));
    if silent > FROZEN_AFTER {
        return SupervisorVerdict::Frozen { silent };
    }
    match &record.phase {
        Phase::Connected => SupervisorVerdict::Connected {
            last_recovery: record.last_recovery.clone(),
        },
        Phase::Recovering { reason, attempt } => SupervisorVerdict::Recovering {
            reason: reason.clone(),
            since: record.since,
            attempt: *attempt,
        },
        Phase::WaitingForNetwork => SupervisorVerdict::WaitingForNetwork {
            since: record.since,
        },
    }
}

/// The supervisor record in a parsed state file, if it has one.
pub fn record_in(state: &serde_json::Value) -> Option<SupervisorRecord> {
    serde_json::from_value(state.get("supervisor")?.clone()).ok()
}

/// Whether process `pid` is a running akon. An installed copy can have another
/// name, such as `akon-dev`, so a process with this one's name counts too. The
/// kernel can give the PID of a dead akon to any program, also to this one.
pub fn is_akon(pid: u64) -> bool {
    let own = running_name(u64::from(std::process::id()));
    pid != u64::from(std::process::id())
        && running_name(pid).is_some_and(|name| name == "akon" || Some(name) == own)
}

/// Whether process `pid` exists and has not exited yet.
pub fn is_running(pid: u64) -> bool {
    running_name(pid).is_some()
}

fn running_name(pid: u64) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    name_in(&stat).map(str::to_string)
}

/// The name in a `/proc/<pid>/stat` line, or `None` for a process that has
/// exited and waits for its parent.
fn name_in(stat: &str) -> Option<&str> {
    let (_, rest) = stat.split_once(" (")?;
    let (name, state) = rest.rsplit_once(") ")?;
    (!state.starts_with(['Z', 'X'])).then_some(name)
}

/// Why and when recovery gave up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastStop {
    pub at: DateTime<Utc>,
    pub reason: String,
}

/// `last-stop.json`, next to `vpn.log`.
pub fn last_stop_path(log: &Path) -> PathBuf {
    log.with_file_name("last-stop.json")
}

pub fn write_last_stop(path: &Path, reason: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let stop = LastStop {
        at: Utc::now(),
        reason: reason.to_string(),
    };
    write_atomic(path, &serde_json::to_string(&stop)?)
}

pub fn read_last_stop(path: &Path) -> Option<LastStop> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Send one desktop notification when `notify-send` is on the PATH. Fedora
/// ships it in libnotify, Ubuntu and Debian in libnotify-bin.
pub fn notify(summary: &str, body: &str) {
    let spawned = std::process::Command::new("notify-send")
        .args(["--app-name=akon", summary, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut child) = spawned {
        // Reap it off the supervisor's path.
        std::thread::spawn(move || child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_running_akon_counts() {
        assert_eq!(name_in("4321 (akon) S 1 4321 4321 0 -1"), Some("akon"));
        assert_eq!(name_in("4321 (akon) Z 1 4321 4321 0 -1"), None);
        assert_eq!(name_in("4321 (a) (b) S 1 4321 4321 0 -1"), Some("a) (b"));
        assert_eq!(name_in(""), None);
    }

    fn record(phase: Phase, heartbeat_ms: u64) -> SupervisorRecord {
        SupervisorRecord {
            phase,
            since: "2026-12-20T10:00:00Z".parse().unwrap(),
            heartbeat_ms,
            last_recovery: None,
        }
    }

    #[test]
    fn a_fresh_heartbeat_reports_the_phase() {
        let recovering = Phase::Recovering {
            reason: "the server stopped acknowledging sent data".into(),
            attempt: 3,
        };

        let verdict = judge(&record(recovering, 100_000), 105_000);

        assert_eq!(
            verdict,
            SupervisorVerdict::Recovering {
                reason: "the server stopped acknowledging sent data".into(),
                since: "2026-12-20T10:00:00Z".parse().unwrap(),
                attempt: 3,
            }
        );
    }

    #[test]
    fn a_heartbeat_older_than_thirty_seconds_is_frozen() {
        assert!(matches!(
            judge(&record(Phase::Connected, 100_000), 130_000),
            SupervisorVerdict::Connected { .. }
        ));
        assert_eq!(
            judge(&record(Phase::Connected, 100_000), 131_000),
            SupervisorVerdict::Frozen {
                silent: Duration::from_secs(31)
            }
        );
    }

    #[test]
    fn the_record_round_trips_through_the_state_file() {
        let dir = std::env::temp_dir().join(format!("akon-supervision-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, r#"{"pid": 42, "device": "tun0"}"#).unwrap();

        let mut supervision = Supervision::new(&path);
        supervision.enter(Phase::WaitingForNetwork);
        let since = supervision.record.since;
        supervision.enter(Phase::WaitingForNetwork);

        let state: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(state["pid"], 42, "the rest of the state stays");
        let record = record_in(&state).unwrap();
        assert_eq!(record.phase, Phase::WaitingForNetwork);
        assert_eq!(record.since, since, "the same phase keeps its start");
        assert_eq!(state["supervisor"]["phase"], "waiting_for_network");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_state_file_is_not_created() {
        let path = std::env::temp_dir().join(format!("akon-no-state-{}.json", std::process::id()));

        Supervision::new(&path).enter(Phase::Connected);

        assert!(!path.exists());
    }

    /// Another program can put anything at the path before the first record.
    #[test]
    fn a_heartbeat_survives_whatever_is_at_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let supervision = Supervision::new(&path);

        for text in ["[]", "7", "null", "not JSON"] {
            std::fs::write(&path, text).unwrap();
            assert!(supervision.write().is_err(), "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }

        // Opening a pipe that nobody writes to would block the supervisor.
        std::fs::remove_file(&path).unwrap();
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(supervision.write().is_err());
    }

    #[test]
    fn the_last_stop_is_kept_next_to_the_log() {
        let dir = std::env::temp_dir().join(format!("akon-last-stop-{}", std::process::id()));
        let path = last_stop_path(&dir.join("vpn.log"));

        write_last_stop(&path, "the server rejected the credentials").unwrap();

        let stop = read_last_stop(&path).unwrap();
        assert_eq!(stop.reason, "the server rejected the credentials");
        assert_eq!(path, dir.join("last-stop.json"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn this_test_process_is_not_akon() {
        assert!(!is_akon(u64::from(std::process::id())));
        assert!(!is_akon(u64::MAX));
    }
}
