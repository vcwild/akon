//! The state file: where it is, and whether akon may believe it.
//!
//! The file is in `/tmp`, where any local user can put a file with its name
//! before akon does. What it says decides which process akon stops and what akon
//! undoes on the host. So akon believes a file only from the user who runs it or
//! from root (ADR 0006).
//!
//! What each reader does with a file that it cannot use:
//!
//! | Reader | another user's file | a damaged file |
//! | --- | --- | --- |
//! | `vpn on` | fails | goes on, and replaces it |
//! | `vpn off`, `setup` | warn, and stop a running akon | stop a running akon, or fail |
//! | `vpn status` | warns, or fails when an akon runs that this user may stop | fails |
//! | the supervisor | keeps the session, and logs it | keeps the session, and logs it |

use akon_core::error::{AkonError, VpnError};
use nix::unistd::geteuid;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The path of the state file.
pub fn path() -> PathBuf {
    std::env::var("AKON_STATE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/akon_vpn_state.json"))
}

/// What is at the path of the state file.
#[derive(Debug, PartialEq)]
pub enum StateFile {
    /// No session is recorded.
    Missing,
    /// Another user put a file there. It says nothing about this user's session.
    Foreign { owner: u32 },
    /// The state that `vpn on` recorded.
    Recorded(serde_json::Value),
}

/// Read the state file, if akon may believe it.
pub fn read(path: &Path) -> Result<StateFile, AkonError> {
    read_from(path, believed)
}

fn read_from(path: &Path, believed: impl Fn(u32) -> bool) -> Result<StateFile, AkonError> {
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        AkonError::Vpn(VpnError::ConnectionFailed {
            reason: format!("Failed to {what} state file: {e}"),
        })
    };
    let text = match read_text(path, believed) {
        Ok(Text::Believed(text)) => text,
        Ok(Text::Foreign { owner }) => return Ok(StateFile::Foreign { owner }),
        // The supervisor removes its file when it stops.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(StateFile::Missing),
        Err(e) => return Err(failed("read", &e)),
    };
    serde_json::from_str(&text)
        .map(StateFile::Recorded)
        .map_err(|e| failed("parse", &e))
}

enum Text {
    Believed(String),
    Foreign { owner: u32 },
}

fn read_text(path: &Path, believed: impl Fn(u32) -> bool) -> io::Result<Text> {
    // Another user's file can be a link or unreadable, so look before opening it.
    let owner = fs::symlink_metadata(path)?.uid();
    if !believed(owner) {
        return Ok(Text::Foreign { owner });
    }
    // A pipe must not block akon, and a link could lead to another user's file.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    // The file at this path can be another one by now.
    let opened = file.metadata()?;
    if !believed(opened.uid()) {
        return Ok(Text::Foreign {
            owner: opened.uid(),
        });
    }
    if !opened.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Text::Believed(text))
}

/// Remove the state file. A missing file is fine, and another user's file stays:
/// only that user's akon can undo what it records.
pub fn remove(path: &Path) -> io::Result<()> {
    remove_from(path, believed)
}

fn remove_from(path: &Path, believed: impl Fn(u32) -> bool) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(found) if !believed(found.uid()) => Ok(()),
        Ok(_) => fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Whether akon believes a file of the user `owner`.
fn believed(owner: u32) -> bool {
    let sudo_user = std::env::var("SUDO_UID")
        .ok()
        .and_then(|uid| uid.parse().ok());
    believes(owner, geteuid().as_raw(), sudo_user)
}

/// akon believes its own user and root. Under `sudo`, it also believes the user
/// who called `sudo`, so that `sudo akon vpn off` ends that user's session.
fn believes(owner: u32, user: u32, sudo_user: Option<u32>) -> bool {
    owner == user || owner == 0 || (user == 0 && sudo_user == Some(owner))
}

/// Why akon does not use the file at `path`, and what the user can do.
pub fn foreign(path: &Path, owner: u32) -> String {
    format!(
        "{} belongs to another user (uid {owner}). That user can run `akon vpn off`, or an \
         administrator can remove the file",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_file(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(&path, text).unwrap();
        (dir, path)
    }

    #[test]
    fn akon_believes_its_user_and_root() {
        assert!(believes(1000, 1000, None));
        assert!(believes(0, 1000, None), "as after `sudo akon`");
        assert!(!believes(1001, 1000, None));
        assert!(!believes(1001, 1000, Some(1001)), "only sudo sets this");
    }

    #[test]
    fn root_believes_only_the_user_who_called_sudo() {
        assert!(believes(1000, 0, Some(1000)));
        assert!(!believes(1001, 0, Some(1000)));
        assert!(!believes(1000, 0, None));
    }

    #[test]
    fn a_recorded_session_is_read() {
        let (_dir, path) = state_file(r#"{"pid":1}"#);
        assert_eq!(
            read(&path).unwrap(),
            StateFile::Recorded(serde_json::json!({"pid": 1}))
        );
    }

    #[test]
    fn another_users_file_is_neither_read_nor_removed() {
        let (_dir, path) = state_file("not even JSON");
        let owner = geteuid().as_raw();

        let found = read_from(&path, |_| false).unwrap();
        remove_from(&path, |_| false).unwrap();

        assert_eq!(found, StateFile::Foreign { owner });
        assert!(path.exists());
    }

    #[test]
    fn no_file_means_no_session() {
        let (dir, path) = state_file("{}");
        remove(&path).unwrap();
        remove(&path).unwrap();
        assert_eq!(read(&path).unwrap(), StateFile::Missing);
        assert_eq!(
            read(&dir.path().join("no/state.json")).unwrap(),
            StateFile::Missing
        );
    }

    #[test]
    fn only_a_regular_file_is_read() {
        let (dir, path) = state_file("{}");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let pipe = dir.path().join("pipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();

        for odd in [link.as_path(), pipe.as_path(), dir.path()] {
            assert!(read(odd).is_err(), "{}", odd.display());
        }
    }

    #[test]
    fn a_damaged_file_is_an_error() {
        let (_dir, path) = state_file("{\"pid\":");
        let error = read(&path).unwrap_err().to_string();
        assert!(error.contains("Failed to parse state file"), "{error}");
    }
}
