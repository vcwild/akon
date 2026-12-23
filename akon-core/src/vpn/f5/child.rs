//! Run the host helper programs (`systemctl`, `resolvectl`, `resolvconf`) with a
//! deadline.
//!
//! These programs talk to systemd over D-Bus. On a slow system bus `sd-bus`
//! waits up to 25 s for each call, so akon kills a child that runs past
//! [`CHILD_DEADLINE`] and reports a `TimedOut` error.

use std::io;
use std::process::{ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

/// How long a helper program may run before akon kills it.
pub const CHILD_DEADLINE: Duration = Duration::from_secs(5);

/// How often the blocking variant checks whether the child has exited.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Run `cmd`, collect its output and kill it after [`CHILD_DEADLINE`].
pub async fn output(cmd: tokio::process::Command) -> io::Result<Output> {
    output_within(cmd, None, CHILD_DEADLINE).await
}

/// Run `cmd` with `input` on its stdin, collect its output and kill it after
/// [`CHILD_DEADLINE`].
pub async fn output_with_input(cmd: tokio::process::Command, input: &[u8]) -> io::Result<Output> {
    output_within(cmd, Some(input), CHILD_DEADLINE).await
}

async fn output_within(
    mut cmd: tokio::process::Command,
    input: Option<&[u8]>,
    deadline: Duration,
) -> io::Result<Output> {
    cmd.kill_on_drop(true)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let run = async {
        let mut child = cmd.spawn()?;
        if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin.write_all(bytes).await?;
        }
        child.wait_with_output().await
    };
    // Dropping `run` on timeout drops the child, and `kill_on_drop` kills it.
    tokio::time::timeout(deadline, run)
        .await
        .unwrap_or_else(|_| Err(timed_out(deadline)))
}

/// Run `cmd` to its exit status from synchronous code, such as a `Drop`, and
/// kill it after [`CHILD_DEADLINE`]. The child's output is discarded.
pub fn status_blocking(cmd: &mut std::process::Command) -> io::Result<ExitStatus> {
    status_blocking_within(cmd, CHILD_DEADLINE)
}

fn status_blocking_within(
    cmd: &mut std::process::Command,
    deadline: Duration,
) -> io::Result<ExitStatus> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let started = Instant::now();
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(status),
            None if started.elapsed() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(timed_out(deadline));
            }
            None => std::thread::sleep(POLL_INTERVAL),
        }
    }
}

fn timed_out(deadline: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("helper program still running after {deadline:?}; killed"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(200);

    fn async_cmd(program: &str, args: &[&str]) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args);
        cmd
    }

    #[tokio::test]
    async fn output_returns_what_the_child_printed() {
        let out = output_within(async_cmd("echo", &["ready"]), None, SHORT)
            .await
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"ready\n");
    }

    #[tokio::test]
    async fn output_feeds_input_to_the_child() {
        let out = output_within(
            async_cmd("cat", &[]),
            Some(b"nameserver 192.0.2.53\n"),
            SHORT,
        )
        .await
        .unwrap();
        assert_eq!(out.stdout, b"nameserver 192.0.2.53\n");
    }

    #[tokio::test]
    async fn output_kills_a_child_that_runs_past_the_deadline() {
        let started = Instant::now();
        let err = output_within(async_cmd("sleep", &["30"]), None, SHORT)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn status_blocking_returns_the_exit_status() {
        let status =
            status_blocking_within(&mut std::process::Command::new("false"), SHORT).unwrap();
        assert!(!status.success());
    }

    #[test]
    fn status_blocking_kills_a_child_that_runs_past_the_deadline() {
        let started = Instant::now();
        let err = status_blocking_within(std::process::Command::new("sleep").arg("30"), SHORT)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
