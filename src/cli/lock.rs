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
        while !try_lock(&file, libc::LOCK_EX)? {
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(RETRY).await;
        }
        // Another user's file cannot take the PID. The lock works without it.
        let _ = record_pid(&mut file);
        Ok(Some(Self { _file: file }))
    }
}

fn record_pid(file: &mut File) -> io::Result<()> {
    file.set_len(0)?;
    file.rewind()?;
    write!(file, "{}", std::process::id())
}

/// The running akon that holds the lock for `state_path`.
///
/// The kernel says who holds it. The PID in the file can be that of a dead akon,
/// and another program can have it now. So it counts only when the kernel names
/// the same process, or when that process has akon's name.
pub fn holder(state_path: &Path) -> Option<u64> {
    let mut file = File::open(lock_path(state_path)).ok()?;
    // Shared, so that two commands that look at once do not see each other.
    if try_lock(&file, libc::LOCK_SH).ok()? {
        return None;
    }
    let mut recorded = String::new();
    file.read_to_string(&mut recorded).ok()?;
    let recorded: Option<u64> = recorded.trim().parse().ok();
    let inode = file.metadata().ok()?.ino();
    let locks = std::fs::read_to_string("/proc/locks").unwrap_or_default();
    let holder =
        exclusive_holders(&locks, inode).find(|pid| recorded == Some(*pid) || is_akon(*pid));
    holder.or(recorded.filter(|pid| is_akon(*pid)))
}

/// The processes that `/proc/locks` lists with an exclusive flock on a file with
/// this `inode`. A line reads `1: FLOCK  ADVISORY  WRITE 4321 00:2d:77 0 EOF`.
/// Files on two devices can have the same inode number, so the caller checks the
/// process too. The device is no help: btrfs shows another one there than in the
/// file's metadata.
fn exclusive_holders(locks: &str, inode: u64) -> impl Iterator<Item = u64> + '_ {
    locks.lines().filter_map(
        move |line| match line.split_whitespace().collect::<Vec<_>>()[..] {
            [_, "FLOCK", _, "WRITE", pid, file, ..]
                if file.rsplit(':').next().map(str::parse) == Some(Ok(inode)) =>
            {
                pid.parse().ok()
            }
            _ => None,
        },
    )
}

fn lock_path(state_path: &Path) -> PathBuf {
    let mut path = state_path.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

/// Open the lock file, and create it when there is none. A file that belongs to
/// another user, as after `sudo akon`, can still be locked if akon may read it.
/// Linux can refuse to open such a file in `/tmp` with `O_CREAT`, so akon first
/// tries without.
fn open(state_path: &Path) -> io::Result<File> {
    let path = lock_path(state_path);
    let existing = |write| OpenOptions::new().read(true).write(write).open(&path);
    existing(true)
        .or_else(|e| match e.kind() {
            io::ErrorKind::NotFound => OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path),
            io::ErrorKind::PermissionDenied => existing(false),
            _ => Err(e),
        })
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// Take a lock of this `kind` on `file` if no other lock is in its way. The lock
/// ends when the file closes.
fn try_lock(file: &File, kind: libc::c_int) -> io::Result<bool> {
    // SAFETY: flock(2) on an open file descriptor that `file` owns.
    if unsafe { libc::flock(file.as_raw_fd(), kind | libc::LOCK_NB) } == 0 {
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
        assert!(try_lock(&looking, libc::LOCK_EX).unwrap());

        let found = holder(&path);

        program.kill().unwrap();
        program.wait().unwrap();
        assert_eq!(found, None);
    }

    #[test]
    fn two_commands_that_look_at_once_do_not_see_each_other() {
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(&dir);
        // A shell with akon's name that waits for input. A link, because Linux
        // refuses to run a new copy while another test's child still has it open.
        let akon = dir.path().join("akon");
        std::os::unix::fs::symlink("/bin/sh", &akon).unwrap();
        let mut other = Command::new(&akon)
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = u64::from(other.id());
        std::fs::write(lock_path(&path), pid.to_string()).unwrap();
        let looking = open(&path).unwrap();
        assert!(try_lock(&looking, libc::LOCK_SH).unwrap());

        // The kernel gives the child its name a moment after `spawn` returns.
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while !is_akon(pid) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        let counts = is_akon(pid);
        let found = holder(&path);

        other.kill().unwrap();
        other.wait().unwrap();
        assert!(counts, "the shell passes for an akon");
        assert_eq!(found, None);
    }

    #[tokio::test]
    async fn a_lock_file_that_akon_can_only_read_still_works() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(&dir);
        std::fs::write(lock_path(&path), "1").unwrap();
        let read_only = std::fs::Permissions::from_mode(0o444);
        std::fs::set_permissions(lock_path(&path), read_only).unwrap();

        let first = SupervisorLock::acquire(&path, Duration::ZERO)
            .await
            .unwrap();
        let second = SupervisorLock::acquire(&path, Duration::ZERO)
            .await
            .unwrap();

        assert!(first.is_some());
        assert!(second.is_none());
    }

    #[test]
    fn only_an_exclusive_flock_on_the_same_file_counts() {
        let locks = "1: FLOCK  ADVISORY  WRITE 4321 00:2d:77 0 EOF\n\
                     1: -> FLOCK  ADVISORY  WRITE 5000 00:2d:77 0 EOF\n\
                     2: POSIX  ADVISORY  WRITE 6000 00:2d:77 0 EOF\n\
                     3: FLOCK  ADVISORY  READ 7000 00:2d:77 0 EOF\n\
                     4: FLOCK  ADVISORY  WRITE 8000 00:2d:78 0 EOF\n";
        assert_eq!(exclusive_holders(locks, 77).collect::<Vec<_>>(), [4321]);
        assert_eq!(exclusive_holders("", 77).count(), 0);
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
