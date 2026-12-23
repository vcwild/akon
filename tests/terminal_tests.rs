//! What happens to `akon vpn on --foreground` when its terminal closes.
//!
//! akon asks a D-Bus socket for the keyring, and nobody answers there. So it
//! stays in its start phase, far from any server.
#![cfg(target_os = "linux")]

use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Far less than the 30 s that akon waits for the keyring.
const SOON: Duration = Duration::from_secs(5);

struct Setup {
    dir: tempfile::TempDir,
    _bus: UnixListener,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bus = UnixListener::bind(dir.path().join("bus")).unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[vpn]\nserver = \"127.0.0.1:1\"\nusername = \"tester\"\nprotocol = \"f5\"\n",
        )
        .unwrap();
        Self { dir, _bus: bus }
    }

    fn akon(&self) -> Command {
        let dir: &Path = self.dir.path();
        let mut akon = Command::new(env!("CARGO_BIN_EXE_akon"));
        akon.args(["vpn", "on", "--foreground"])
            .env("HOME", dir)
            .env("XDG_DATA_HOME", dir)
            .env("AKON_CONFIG_DIR", dir)
            .env("AKON_STATE_FILE", dir.join("state.json"))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", dir.join("bus").display()),
            )
            .stdin(Stdio::null());
        akon
    }

    /// Wait until akon holds the supervisor lock, which it takes after it
    /// listens for signals.
    fn wait_for_start(&self, akon: &Child) {
        let lock = self.dir.path().join("state.json.lock");
        let pid = akon.id().to_string();
        let end = Instant::now() + SOON;
        while std::fs::read_to_string(&lock).ok().as_deref() != Some(&pid) {
            assert!(Instant::now() < end, "akon takes the lock");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn exits_within(akon: &mut Child, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if akon.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn send(akon: &Child, signal: libc::c_int) {
    // SAFETY: kill(2) only sends a signal to the child, which is not reaped yet.
    assert_eq!(unsafe { libc::kill(akon.id() as libc::pid_t, signal) }, 0);
}

/// A terminal, as (its window, the side that a program gets).
fn terminal() -> (OwnedFd, OwnedFd) {
    let (mut window, mut program) = (-1, -1);
    // SAFETY: openpty writes two descriptors, and the other arguments may be null.
    let opened = unsafe {
        libc::openpty(
            &mut window,
            &mut program,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(opened, 0);
    // SAFETY: both descriptors are open, and nothing else owns them.
    unsafe {
        // The program must not keep the window open.
        libc::fcntl(window, libc::F_SETFD, libc::FD_CLOEXEC);
        (OwnedFd::from_raw_fd(window), OwnedFd::from_raw_fd(program))
    }
}

#[test]
fn akon_stops_when_its_terminal_closes() {
    let setup = Setup::new();
    let (window, program) = terminal();
    let mut command = setup.akon();
    command
        .stdin(program.try_clone().unwrap())
        .stdout(program.try_clone().unwrap())
        .stderr(program);
    // SAFETY: setsid and ioctl are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY, 0);
            Ok(())
        });
    }
    let mut akon = command.spawn().unwrap();
    // The command holds the program's side of the terminal.
    drop(command);
    setup.wait_for_start(&akon);

    drop(window);

    let stopped = exits_within(&mut akon, SOON);
    let _ = akon.kill();
    let _ = akon.wait();
    assert!(stopped, "akon hangs without its terminal");
}

#[test]
fn akon_under_nohup_ignores_a_hangup() {
    let setup = Setup::new();
    let mut command = setup.akon();
    command.stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: signal(2) is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut akon = command.spawn().unwrap();
    setup.wait_for_start(&akon);

    send(&akon, libc::SIGHUP);
    let stopped = exits_within(&mut akon, Duration::from_millis(500));
    send(&akon, libc::SIGTERM);
    let stops_on_request = exits_within(&mut akon, SOON);
    let _ = akon.kill();
    let _ = akon.wait();

    assert!(!stopped, "nohup means that akon goes on");
    assert!(stops_on_request);
}
