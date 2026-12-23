//! Timestamps for every line the background supervisor writes to its log file.
//!
//! The background supervisor runs with stdout and stderr on `vpn.log`. Its output
//! mixes `println!` status lines, tracing events and the output of helper processes
//! such as `resolvectl`. [`timestamp_stdio`] sends file descriptors 1 and 2 through a
//! pipe to a thread that writes each line to the log with the local time in front.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

/// How long [`finish_stdio`] waits for the last lines to reach the log.
const FINISH_TIMEOUT: Duration = Duration::from_secs(1);

static LINE_TIMESTAMPS: AtomicBool = AtomicBool::new(false);
static STAMPER: Mutex<Option<Stamper>> = Mutex::new(None);

struct Stamper {
    /// The log file that stdout pointed at before [`timestamp_stdio`] ran.
    log: OwnedFd,
    /// Receives once the stamping thread has written everything and stopped.
    done: mpsc::Receiver<()>,
}

/// Whether [`timestamp_stdio`] is active. Code that adds its own timestamp skips it
/// when this is true, so a line never carries two.
pub fn line_timestamps() -> bool {
    LINE_TIMESTAMPS.load(Ordering::Relaxed)
}

/// The local time in RFC 3339 form with milliseconds, for example
/// `2026-12-20T09:15:02.481+01:00`.
pub fn timestamp() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%.3f%:z")
        .to_string()
}

/// Copy `reader` to `out` one line at a time, with `now()` and a space in front of
/// each line. A last line without a newline gets one.
///
/// A line that `out` does not take, as on a full disk, is dropped. The copy must
/// go on: without a reader on the pipe the next `println!` would panic and end
/// the VPN.
pub fn copy_stamped<R: BufRead, W: Write>(
    reader: R,
    out: &mut W,
    now: impl Fn() -> String,
) -> io::Result<()> {
    for line in reader.split(b'\n') {
        let line = line?;
        let stamp = now();
        let mut stamped = Vec::with_capacity(stamp.len() + line.len() + 2);
        stamped.extend_from_slice(stamp.as_bytes());
        stamped.push(b' ');
        stamped.extend_from_slice(&line);
        stamped.push(b'\n');
        let _ = out.write_all(&stamped);
    }
    let _ = out.flush();
    Ok(())
}

/// Send stdout and stderr through a thread that puts [`timestamp`] in front of every
/// line. The background supervisor calls this once, before anything is logged.
/// Call [`finish_stdio`] before the process exits so the last lines reach the log.
pub fn timestamp_stdio() -> io::Result<()> {
    // The log file the parent handed over as stdout. The duplicate is close-on-exec,
    // so helper processes never hold it.
    let log = io::stdout().as_fd().try_clone_to_owned()?;
    let (read, write) = pipe()?;
    redirect_stdio(write.as_raw_fd())?;
    drop(write);

    let mut out = File::from(log.try_clone()?);
    let (done_tx, done) = mpsc::channel();
    std::thread::Builder::new()
        .name("log-stamper".into())
        .spawn(move || {
            let _ = copy_stamped(BufReader::new(File::from(read)), &mut out, timestamp);
            let _ = done_tx.send(());
        })?;

    if let Ok(mut slot) = STAMPER.lock() {
        *slot = Some(Stamper { log, done });
    }
    LINE_TIMESTAMPS.store(true, Ordering::Relaxed);

    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous_hook(info);
        finish_stdio();
    }));
    Ok(())
}

/// Point stdout and stderr back at the log file, then wait up to one second for the
/// stamping thread to write what is left in the pipe. Does nothing when
/// [`timestamp_stdio`] is not active.
pub fn finish_stdio() {
    let Some(stamper) = STAMPER.lock().ok().and_then(|mut slot| slot.take()) else {
        return;
    };
    let _ = io::stdout().flush();
    LINE_TIMESTAMPS.store(false, Ordering::Relaxed);
    // Replacing fds 1 and 2 closes the last write ends of the pipe, so the thread
    // reads to the end and stops. A helper process that still holds the pipe keeps
    // it open, which is why the wait has a limit.
    if redirect_stdio(stamper.log.as_raw_fd()).is_ok() {
        let _ = stamper.done.recv_timeout(FINISH_TIMEOUT);
    }
}

/// Send everything that akon prints from now on to `/dev/null`.
pub fn discard_stdio() -> io::Result<()> {
    let null = File::options().write(true).open("/dev/null")?;
    redirect_stdio(null.as_raw_fd())
}

/// A close-on-exec pipe, as (read end, write end).
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds: [RawFd; 2] = [-1; 2];
    // SAFETY: `fds` has room for the two descriptors that pipe writes.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe succeeded, so both descriptors are open and nothing else owns them.
    let ends = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [ends.0.as_raw_fd(), ends.1.as_raw_fd()] {
        // SAFETY: `fd` is one of the open pipe ends owned above.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(ends)
}

/// Make stdout and stderr refer to `fd`.
fn redirect_stdio(fd: RawFd) -> io::Result<()> {
    for target in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: `fd` is an open descriptor owned by the caller. dup2 replaces
        // `target` in one step and leaves `fd` open.
        if unsafe { libc::dup2(fd, target) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn stamped(input: &str) -> String {
        let mut out = Vec::new();
        copy_stamped(Cursor::new(input.as_bytes()), &mut out, || "T".to_string()).expect("copy");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn every_line_gets_the_timestamp() {
        assert_eq!(stamped("one\ntwo\n"), "T one\nT two\n");
    }

    #[test]
    fn a_last_line_without_newline_is_kept_and_ended() {
        assert_eq!(stamped("one\npartial"), "T one\nT partial\n");
    }

    #[test]
    fn empty_lines_keep_their_place() {
        assert_eq!(stamped("one\n\ntwo\n"), "T one\nT \nT two\n");
    }

    /// Takes nothing while the disk is full.
    struct Disk {
        full: bool,
        lines: Vec<u8>,
    }

    impl Write for Disk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.full) {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            self.lines.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_full_disk_drops_lines_and_keeps_reading() {
        let mut disk = Disk {
            full: true,
            lines: Vec::new(),
        };

        copy_stamped(Cursor::new("lost\nkept\n"), &mut disk, || "T".to_string()).unwrap();

        assert_eq!(disk.lines, b"T kept\n");
    }

    #[test]
    fn no_input_writes_nothing() {
        assert_eq!(stamped(""), "");
    }

    #[test]
    fn timestamp_is_rfc3339_with_milliseconds() {
        let ts = timestamp();
        let parsed = chrono::DateTime::parse_from_rfc3339(&ts).expect("RFC 3339");
        assert_eq!(
            parsed.timestamp_subsec_millis() * 1_000_000,
            parsed.timestamp_subsec_nanos()
        );
        assert_eq!(
            ts.as_bytes()[19],
            b'.',
            "milliseconds follow the seconds: {ts}"
        );
    }
}
