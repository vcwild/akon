//! The lock that keeps one akon at a time in charge of the host's VPN.
//!
//! A supervisor takes the lock before it reads the keyring and holds it until
//! it exits. The state file appears only once the tunnel is up, so without the
//! lock two `akon vpn on` commands could both connect, and each new login or
//! resume would end the other one's tunnel. `akon vpn off` holds the lock while
//! it cleans up after a supervisor.
//!
//! The kernel frees the lock when its holder exits, however it exits. The file
//! stays: removing a lock file would let two processes lock two files of the
//! same name.

use crate::cli::supervision::is_akon;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often to try again while another process holds the lock.
const RETRY: Duration = Duration::from_millis(50);

/// The lock, held until this value is dropped.
#[derive(Debug)]
pub struct SupervisorLock {
    _file: File,
}

impl SupervisorLock {
    /// Take the lock that belongs to `state_path`, waiting up to `patience`
    /// for its holder. Returns `None` when the holder keeps it.
    pub async fn acquire(state_path: &Path, patience: Duration) -> io::Result<Option<Self>> {
        let mut file = open(state_path)?;
        let deadline = tokio::time::Instant::now() + patience;
        while !try_lock(&file)? {
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(RETRY).await;
        }
        file.set_len(0)?;
        file.rewind()?;
        write!(file, "{}", std::process::id())?;
        Ok(Some(Self { _file: file }))
    }
}

/// The running akon that holds the lock for `state_path`.
///
/// The PID in the file can be that of a dead akon, and another program can have
/// it now: a command that only looks at the lock also holds it for a moment. So
/// a PID counts only with akon's name, or when the kernel says that it holds the
/// lock, as for a copy of akon with another name.
pub fn holder(state_path: &Path) -> Option<u64> {
    let mut file = File::open(lock_path(state_path)).ok()?;
    if try_lock(&file).ok()? {
        return None;
    }
    let mut pid = String::new();
    file.read_to_string(&mut pid).ok()?;
    let pid = pid.trim().parse().ok()?;
    let inode = file.metadata().ok()?.ino();
    let holds = || {
        std::fs::read_to_string("/proc/locks").is_ok_and(|locks| holds_flock(&locks, pid, inode))
    };
    (is_akon(pid) || holds()).then_some(pid)
}

/// Whether `/proc/locks` lists an flock of process `pid` on file `inode`. A line
/// reads `1: FLOCK  ADVISORY  WRITE 4321 00:2d:77 0 EOF`. The device is left
/// out, because btrfs shows another one there than in the file's metadata.
fn holds_flock(locks: &str, pid: u64, inode: u64) -> bool {
    locks.lines().any(
        |line| match line.split_whitespace().collect::<Vec<_>>()[..] {
            [_, "FLOCK", _, "WRITE", holder, file, ..] => {
                holder.parse() == Ok(pid)
                    && file.rsplit(':').next().map(str::parse) == Some(Ok(inode))
            }
            _ => false,
        },
    )
}

fn lock_path(state_path: &Path) -> PathBuf {
    let mut path = state_path.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

fn open(state_path: &Path) -> io::Result<File> {
    let path = lock_path(state_path);
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// Lock `file` if nobody else has. The lock ends when the file closes.
fn try_lock(file: &File) -> io::Result<bool> {
    // SAFETY: flock(2) on an open file descriptor that `file` owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    match io::Error::last_os_error() {
        e if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
        e => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("state.json")
    }

    #[tokio::test]
    async fn only_one_holder_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(&dir);

        let first = SupervisorLock::acquire(&path, Duration::ZERO)
            .await
            .unwrap();
        let second = SupervisorLock::acquire(&path, Duration::ZERO)
            .await
            .unwrap();

        assert!(first.is_some());
        assert!(second.is_none());
    }

    #[tokio::test]
    async fn a_waiting_akon_gets_the_lock_when_the_holder_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(&dir);
        let first = SupervisorLock::acquire(&path, Duration::ZERO)
            .await
            .unwrap();

        let (second, ()) = tokio::join!(
            SupervisorLock::acquire(&path, Duration::from_secs(5)),
            async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                drop(first);
            }
        );

        assert!(second.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_held_lock_names_its_holder_whatever_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(&dir);

        let _lock = SupervisorLock::acquire(&path, Duration::ZERO)
            .await
            .unwrap();

        // This test process is no `akon`, as a renamed copy is not.
        assert_eq!(holder(&path), Some(u64::from(std::process::id())));
    }

    #[test]
    fn an_old_pid_that_another_program_has_now_is_no_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(&dir);
        let mut program = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        std::fs::write(lock_path(&path), program.id().to_string()).unwrap();
        // Another command looks at the lock at the same moment.
        let looking = open(&path).unwrap();
        assert!(try_lock(&looking).unwrap());

        let found = holder(&path);

        program.kill().unwrap();
        program.wait().unwrap();
        assert_eq!(found, None);
    }

    #[test]
    fn only_a_held_flock_on_the_same_file_counts() {
        let locks = "1: FLOCK  ADVISORY  WRITE 4321 00:2d:77 0 EOF\n\
                     1: -> FLOCK  ADVISORY  WRITE 5000 00:2d:77 0 EOF\n\
                     2: POSIX  ADVISORY  WRITE 6000 00:2d:77 0 EOF\n";
        assert!(holds_flock(locks, 4321, 77));
        assert!(!holds_flock(locks, 4321, 78));
        assert!(!holds_flock(locks, 5000, 77), "it waits for the lock");
        assert!(!holds_flock(locks, 6000, 77), "another kind of lock");
        assert!(!holds_flock("", 4321, 77));
    }

    #[tokio::test]
    async fn a_free_lock_has_no_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(&dir);
        assert_eq!(holder(&path), None, "no lock file yet");

        drop(SupervisorLock::acquire(&path, Duration::ZERO).await);

        assert_eq!(holder(&path), None, "the PID in the file is old");
    }
}
