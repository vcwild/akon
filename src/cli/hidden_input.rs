//! Reads a secret from a terminal without showing it.

use nix::sys::termios::{
    tcgetattr, tcsetattr, LocalFlags, SetArg, SpecialCharacterIndices as Key, Termios,
};
use std::io::{self, BufRead};
use std::os::fd::BorrowedFd;

/// A terminal that does not show what the user types, until this is dropped.
///
/// The interrupt key (Ctrl-C) sends no signal meanwhile, because a signal would
/// end akon and leave the terminal hidden. It ends the line instead, so akon sees
/// it at once.
struct HiddenTerminal<'a> {
    terminal: BorrowedFd<'a>,
    before: Termios,
}

impl<'a> HiddenTerminal<'a> {
    fn new(terminal: BorrowedFd<'a>) -> io::Result<Self> {
        let before = tcgetattr(terminal)?;
        let mut hidden = before.clone();
        hidden
            .local_flags
            .remove(LocalFlags::ECHO | LocalFlags::ISIG);
        hidden.local_flags.insert(LocalFlags::ECHONL);
        hidden.control_chars[Key::VEOL as usize] = before.control_chars[Key::VINTR as usize];
        tcsetattr(terminal, SetArg::TCSANOW, &hidden)?;
        Ok(Self { terminal, before })
    }

    /// The interrupt key, unless the user turned it off.
    fn interrupt_key(&self) -> Option<u8> {
        let key = self.before.control_chars[Key::VINTR as usize];
        (key != libc::_POSIX_VDISABLE).then_some(key)
    }
}

impl Drop for HiddenTerminal<'_> {
    fn drop(&mut self) {
        let _ = tcsetattr(self.terminal, SetArg::TCSANOW, &self.before);
    }
}

/// Read one line from `input`, which reads from `terminal`, without showing it.
/// The interrupt key gives an error of the kind [`io::ErrorKind::Interrupted`].
pub fn read_line(terminal: BorrowedFd<'_>, input: &mut impl BufRead) -> io::Result<String> {
    let hidden = HiddenTerminal::new(terminal)?;
    let interrupt = hidden.interrupt_key();
    let mut line = Vec::new();
    loop {
        let typed = match input.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            typed => typed?,
        };
        if typed.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let end = typed
            .iter()
            .position(|key| *key == b'\n' || Some(*key) == interrupt);
        let (text, used) = end.map_or((typed.len(), typed.len()), |at| (at, at + 1));
        let last = typed[used - 1];
        line.extend_from_slice(&typed[..text]);
        input.consume(used);
        match end {
            None => {}
            Some(_) if last == b'\n' => break,
            Some(_) => return Err(io::ErrorKind::Interrupted.into()),
        }
    }
    String::from_utf8(line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.utf8_error()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::pty::openpty;
    use std::fs::File;
    use std::io::{BufReader, Read, Write};
    use std::os::fd::AsFd;
    use std::time::{Duration, Instant};

    /// Type `keys` at a hidden prompt. Returns what akon read and all that the
    /// terminal showed. Checks that the terminal is as it was before.
    fn type_at_prompt(keys: &[u8]) -> (io::Result<String>, String) {
        let pty = openpty(None, None).unwrap();
        let mut window = File::from(pty.master);
        let program = File::from(pty.slave);
        let before = tcgetattr(&program).unwrap();
        assert!(before.local_flags.contains(LocalFlags::ECHO));

        let read = std::thread::scope(|scope| {
            let prompt = scope.spawn(|| {
                let mut input = BufReader::new(program.try_clone().unwrap());
                read_line(program.as_fd(), &mut input)
            });
            let end = Instant::now() + Duration::from_secs(5);
            while tcgetattr(&program)
                .unwrap()
                .local_flags
                .contains(LocalFlags::ECHO)
            {
                assert!(Instant::now() < end, "the prompt hides the input");
                std::thread::sleep(Duration::from_millis(5));
            }
            window.write_all(keys).unwrap();
            prompt.join().unwrap()
        });

        assert_eq!(tcgetattr(&program).unwrap(), before);
        // A mark, so that the read below ends after everything shown so far.
        (&program).write_all(b"#").unwrap();
        let mut shown = Vec::new();
        while shown.last() != Some(&b'#') {
            let mut byte = [0];
            window.read_exact(&mut byte).unwrap();
            shown.extend(byte);
        }
        shown.pop();
        (read, String::from_utf8(shown).unwrap())
    }

    #[test]
    fn the_terminal_shows_only_the_end_of_the_line() {
        let (read, shown) = type_at_prompt(b"JBSWY3DP\n");
        assert_eq!(read.unwrap(), "JBSWY3DP");
        assert_eq!(shown, "\r\n");
    }

    #[test]
    fn backspace_still_corrects_the_input() {
        let (read, shown) = type_at_prompt(b"12\x7f34\n");
        assert_eq!(read.unwrap(), "134");
        assert_eq!(shown, "\r\n");
    }

    #[test]
    fn ctrl_c_ends_the_prompt_at_once() {
        let (read, shown) = type_at_prompt(b"JBSW\x03");
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(shown, "");
    }

    #[test]
    fn ctrl_d_on_an_empty_line_ends_the_input() {
        let (read, _) = type_at_prompt(b"\x04");
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_pipe_is_no_terminal() {
        let (read, _write) = nix::unistd::pipe().unwrap();
        // SAFETY: `pipe` just opened it, and nothing else owns it.
        let pipe = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(read) };
        assert!(read_line(pipe.as_fd(), &mut BufReader::new(&pipe)).is_err());
    }
}
