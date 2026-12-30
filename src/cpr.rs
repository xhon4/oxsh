//! Basic interactive line-reader fallback for terminals that do not answer
//! `ESC[6n]` (Cursor Position Report), issue #48.
//!
//! `reedline` unconditionally calls `crossterm::cursor::position()` (`ESC[6n]`
//! on Unix) before drawing every prompt and on every repaint. Terminals that do
//! not answer (dumb terminals, serial consoles, CI PTYs, some multiplexers)
//! make `reedline::read_line` fail after crossterm's 2 s timeout.
//!
//! Strategy (no startup probe, no raw-mode handling of our own):
//! * `TERM=dumb` or a non-terminal stdout: start directly in `BasicLineReader`
//!   (0 ms, no `ESC[6n]` is ever written).
//! * Otherwise run `reedline` normally. If `read_line` fails with the CPR
//!   timeout error on a TTY stdin, switch permanently to `BasicLineReader`.
//! * `BasicLineReader` reads cooked-mode lines from stdin. The kernel line
//!   discipline performs editing (Backspace, Ctrl-U, Ctrl-W) and turns Ctrl-C
//!   into SIGINT, so control bytes are never executed literally.

#[cfg(any(not(unix), test))]
use std::io::Read;
use std::io::{self, IsTerminal, Write};

/// Returns true if the displayed error from `reedline::read_line` is crossterm's
/// cursor-position timeout error.
pub fn is_cpr_error_message(msg: &str) -> bool {
    msg.to_ascii_lowercase().contains("cursor position")
}

/// True when the interactive session should start directly in
/// `BasicLineReader` without ever asking `reedline` (which would emit
/// `ESC[6n]`): stdin is a terminal and either `TERM=dumb` (case-insensitive)
/// or stdout is not a terminal (so no terminal could answer the query).
/// Non-TTY stdin keeps the existing `reedline` path and its error handling.
pub fn start_in_basic_mode() -> bool {
    if !cfg!(unix) || !io::stdin().is_terminal() {
        return false;
    }
    let dumb = std::env::var("TERM")
        .map(|t| t.trim().eq_ignore_ascii_case("dumb"))
        .unwrap_or(false);
    dumb || !io::stdout().is_terminal()
}

/// Length of a well-formed `ESC[<row>;<col>R` at the very start of `buf`, if any.
/// `row` and `col` are 1-based `u16` values with 1..=5 ASCII digits each.
fn leading_cpr_len(buf: &[u8]) -> Option<usize> {
    let rest = buf.strip_prefix(b"\x1b[")?;
    let (row, i) = digits(rest, 0)?;
    if rest.get(i) != Some(&b';') {
        return None;
    }
    let (col, j) = digits(rest, i + 1)?;
    if rest.get(j) != Some(&b'R') || row == 0 || col == 0 {
        return None;
    }
    Some(2 + j + 1)
}

/// Parse 1..=5 ASCII digits at `start`; returns the value and the next index.
fn digits(buf: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut idx = start;
    let mut val: u32 = 0;
    while idx < buf.len() && buf[idx].is_ascii_digit() && idx - start < 5 {
        val = val * 10 + u32::from(buf[idx] - b'0');
        idx += 1;
    }
    if idx == start || val > u32::from(u16::MAX) {
        return None;
    }
    Some((val, idx))
}

/// Signal returned by `BasicLineReader`.
#[derive(Debug, PartialEq, Eq)]
pub enum BasicSignal {
    Line(String),
    CtrlC,
    Eof,
}

/// Simple cooked-mode interactive line reader used when the terminal does not
/// answer `ESC[6n]` (or `TERM=dumb` / non-TTY stdout).
#[derive(Default)]
pub struct BasicLineReader {
    /// Bytes read but not yet terminated by a newline.
    pending: Vec<u8>,
    /// Strip one well-formed CPR reply at the very start of the first line
    /// read after a runtime downgrade (a reply that arrived after crossterm's
    /// 2 s timeout). Disarmed once the first line has been read.
    strip_late_cpr: bool,
}

impl BasicLineReader {
    pub fn new(strip_late_cpr: bool) -> Self {
        Self {
            pending: Vec::new(),
            strip_late_cpr,
        }
    }

    /// Discard any buffered bytes that have not yet been returned as a line
    /// (e.g., when a pending SIGINT cancels the current line).
    pub fn discard_pending(&mut self) {
        self.pending.clear();
    }

    /// Print `prompt` and read one line from stdio.
    ///
    /// On Unix, fd 0 is waited on with `poll(2)` before each `read(2)`.
    /// `poll(2)` is never restarted by `SA_RESTART` (signal(7)), whereas the
    /// interactive SIGINT handler installed with `signal(2)` uses `SA_RESTART`,
    /// so a blocking `read(2)` would silently restart after Ctrl-C and never
    /// report `EINTR`. Because Ctrl-C in cooked mode also flushes the kernel
    /// tty input queue (unless `NOFLSH` is set), a `read(2)` issued right after
    /// `poll(2)` reported readiness could otherwise block in the kernel tty
    /// driver if Ctrl-C arrived in that window. Setting `O_NONBLOCK` only for
    /// the `read(2)` call (and restoring the original flags immediately via a
    /// drop guard) plus checking `was_interrupted()` around `poll` and `read`
    /// ensures Ctrl-C is never lost.
    pub fn read_line_stdio(&mut self, prompt: &str) -> io::Result<BasicSignal> {
        let mut stdout = io::stdout();
        #[cfg(unix)]
        {
            self.read_line_unix_with(
                &mut stdout,
                prompt,
                poll_stdin,
                |buf| read_nonblocking(0, buf),
                crate::executor::was_interrupted,
            )
        }
        #[cfg(not(unix))]
        {
            self.write_prompt(&mut stdout, prompt);
            self.read_line_from(&mut io::stdin(), &mut stdout, "")
        }
    }

    #[cfg(unix)]
    fn read_line_unix_with<W, P, R, I>(
        &mut self,
        writer: &mut W,
        prompt: &str,
        mut poll_fn: P,
        mut read_fn: R,
        mut was_interrupted: I,
    ) -> io::Result<BasicSignal>
    where
        W: Write,
        P: FnMut() -> io::Result<()>,
        R: FnMut(&mut [u8]) -> io::Result<usize>,
        I: FnMut() -> bool,
    {
        self.write_prompt(writer, prompt);
        loop {
            if was_interrupted() {
                return Ok(self.ctrl_c(writer));
            }
            if let Some(line) = self.take_pending_line() {
                return Ok(BasicSignal::Line(line));
            }
            match poll_fn() {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if was_interrupted() {
                        return Ok(self.ctrl_c(writer));
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
            if was_interrupted() {
                return Ok(self.ctrl_c(writer));
            }
            let mut chunk = [0u8; 512];
            match read_fn(&mut chunk) {
                Ok(0) => return Ok(self.eof()),
                Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    if was_interrupted() {
                        return Ok(self.ctrl_c(writer));
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn write_prompt<W: Write>(&self, writer: &mut W, prompt: &str) {
        let _ = writer.write_all(prompt.as_bytes());
        let _ = writer.flush();
    }

    /// Ctrl-C: discard the pending partial line, print a newline.
    fn ctrl_c<W: Write>(&mut self, writer: &mut W) -> BasicSignal {
        self.pending.clear();
        let _ = writer.write_all(b"\n");
        let _ = writer.flush();
        BasicSignal::CtrlC
    }

    /// EOF / Ctrl-D on an empty line: an unterminated partial line is never
    /// executed; it is discarded and the session ends.
    fn eof(&mut self) -> BasicSignal {
        self.pending.clear();
        BasicSignal::Eof
    }

    /// Generic reader used on non-Unix platforms (and by unit tests).
    #[cfg(any(not(unix), test))]
    pub fn read_line_from<R: Read, W: Write>(
        &mut self,
        reader: &mut R,
        writer: &mut W,
        prompt: &str,
    ) -> io::Result<BasicSignal> {
        self.write_prompt(writer, prompt);
        let mut chunk = [0u8; 512];
        loop {
            if let Some(line) = self.take_pending_line() {
                return Ok(BasicSignal::Line(line));
            }
            match reader.read(&mut chunk) {
                Ok(0) => return Ok(self.eof()),
                Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    return Ok(self.ctrl_c(writer));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Take one newline-terminated line from `pending`, if present. A line is
    /// only ever produced when it was explicitly terminated by `\n` or `\r`.
    fn take_pending_line(&mut self) -> Option<String> {
        let pos = self
            .pending
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')?;
        let mut line = self.pending[..pos].to_vec();
        let consume = if self.pending[pos] == b'\r' && self.pending.get(pos + 1) == Some(&b'\n') {
            pos + 2
        } else {
            pos + 1
        };
        self.pending.drain(..consume);
        if self.strip_late_cpr {
            self.strip_late_cpr = false;
            if let Some(n) = leading_cpr_len(&line) {
                line.drain(..n);
            }
        }
        Some(String::from_utf8_lossy(&line).into_owned())
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

#[cfg(unix)]
const F_GETFL: i32 = 3;
#[cfg(unix)]
const F_SETFL: i32 = 4;
#[cfg(all(unix, target_os = "linux"))]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(all(unix, not(target_os = "linux")))]
const O_NONBLOCK: i32 = 0x0004;

/// Restore file descriptor status flags when dropped.
#[cfg(unix)]
struct RestoreFdFlags {
    fd: i32,
    flags: i32,
}

#[cfg(unix)]
impl Drop for RestoreFdFlags {
    fn drop(&mut self) {
        // SAFETY: restoring previously read status flags on an open fd.
        unsafe {
            let _ = fcntl(self.fd, F_SETFL, self.flags);
        }
    }
}

/// Perform a single non-blocking `read(2)` on `fd`, restoring its original
/// `O_NONBLOCK` status flag before returning.
#[cfg(unix)]
fn read_nonblocking(fd: i32, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `F_GETFL` takes no variadic argument.
    let old_flags = unsafe { fcntl(fd, F_GETFL) };
    let _guard = if old_flags >= 0 && (old_flags & O_NONBLOCK) == 0 {
        // SAFETY: `F_SETFL` takes a single `c_int` flags argument.
        if unsafe { fcntl(fd, F_SETFL, old_flags | O_NONBLOCK) } == 0 {
            Some(RestoreFdFlags {
                fd,
                flags: old_flags,
            })
        } else {
            None
        }
    } else {
        None
    };
    // SAFETY: `buf` is a valid writable buffer of `buf.len()` bytes.
    let n = unsafe { read(fd, buf.as_mut_ptr().cast::<std::ffi::c_void>(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

#[cfg(unix)]
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[cfg(all(unix, target_os = "macos"))]
type Nfds = u32;
#[cfg(all(unix, not(target_os = "macos")))]
type Nfds = usize;

/// Block until fd 0 is readable, hung up, or a signal interrupts the wait.
#[cfg(unix)]
fn poll_stdin() -> io::Result<()> {
    const POLLIN: i16 = 0x0001;
    let mut pfd = PollFd {
        fd: 0,
        events: POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid stack-allocated `PollFd`; nfds = 1; timeout -1 = infinite.
    let rc = unsafe { poll(&mut pfd as *mut PollFd, 1 as Nfds, -1) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(reader: &mut BasicLineReader, input: &[u8]) -> Vec<BasicSignal> {
        let mut cur = io::Cursor::new(input.to_vec());
        let mut out = Vec::new();
        let mut res = Vec::new();
        loop {
            let sig = reader.read_line_from(&mut cur, &mut out, "").unwrap();
            let eof = sig == BasicSignal::Eof;
            res.push(sig);
            if eof {
                return res;
            }
        }
    }

    #[test]
    fn leading_cpr_only_matches_well_formed_reply_at_start() {
        assert_eq!(leading_cpr_len(b"\x1b[1;1Recho"), Some(6));
        assert_eq!(leading_cpr_len(b"\x1b[24;80R"), Some(8));
        assert_eq!(leading_cpr_len(b"\x1b[65535;65535R"), Some(14));
        for bad in [
            &b"x\x1b[1;1R"[..],
            b"\x1b[0;0R",
            b"\x1b[0;1R",
            b"\x1b[;1R",
            b"\x1b[1;2;3R",
            b"\x1b[65536;1R",
            b"\x1b[123456;1R",
            b"\x1b[?1;2c",
            b"\x1b[1;1r",
            b"\x1b[",
        ] {
            assert_eq!(leading_cpr_len(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn lines_split_on_lf_cr_and_crlf() {
        let mut r = BasicLineReader::new(false);
        assert_eq!(
            run(&mut r, b"a\nb\rc\r\nd"),
            vec![
                BasicSignal::Line("a".into()),
                BasicSignal::Line("b".into()),
                BasicSignal::Line("c".into()),
                BasicSignal::Eof,
            ]
        );
    }

    #[test]
    fn unterminated_partial_line_is_discarded_at_eof() {
        let mut r = BasicLineReader::new(false);
        assert_eq!(
            run(&mut r, b"echo ok\ntouch marker"),
            vec![BasicSignal::Line("echo ok".into()), BasicSignal::Eof]
        );
        assert!(r.pending.is_empty());
    }

    #[test]
    fn late_cpr_is_stripped_only_from_start_of_first_line() {
        let mut r = BasicLineReader::new(true);
        assert_eq!(
            run(&mut r, b"\x1b[1;1Recho one\necho '\x1b[1;1R'\nx\x1b[1;1R\n"),
            vec![
                BasicSignal::Line("echo one".into()),
                BasicSignal::Line("echo '\x1b[1;1R'".into()),
                BasicSignal::Line("x\x1b[1;1R".into()),
                BasicSignal::Eof,
            ]
        );
    }

    #[test]
    fn late_cpr_disarms_after_first_line_even_if_absent() {
        let mut r = BasicLineReader::new(true);
        assert_eq!(
            run(&mut r, b"echo first\n\x1b[1;1Recho second\n"),
            vec![
                BasicSignal::Line("echo first".into()),
                BasicSignal::Line("\x1b[1;1Recho second".into()),
                BasicSignal::Eof,
            ]
        );
    }

    #[test]
    fn not_armed_never_strips() {
        let mut r = BasicLineReader::new(false);
        assert_eq!(
            run(&mut r, b"\x1b[1;1Rx\n"),
            vec![BasicSignal::Line("\x1b[1;1Rx".into()), BasicSignal::Eof]
        );
    }

    #[test]
    fn cpr_error_detection() {
        assert!(is_cpr_error_message(
            "I/O error: The cursor position could not be read within a normal duration"
        ));
        assert!(!is_cpr_error_message("I/O error: something else"));
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_in_poll_to_read_window_returns_ctrl_c_and_clears_pending() {
        // Models the tty race where poll(2) reports readiness (e.g. after Ctrl-D
        // flushed a partial line), then Ctrl-C arrives before read(2), causing
        // the kernel line discipline to flush the tty queue and set SIGINT so
        // non-blocking read(2) returns WouldBlock.
        let mut r = BasicLineReader::new(false);
        r.pending.extend_from_slice(b"touch marker");
        let mut out = Vec::new();
        let interrupted = std::cell::Cell::new(false);
        let mut poll_calls = 0;
        let sig = r
            .read_line_unix_with(
                &mut out,
                "oxsh> ",
                || {
                    poll_calls += 1;
                    Ok(())
                },
                |_buf| {
                    // Ctrl-C lands right after poll returned ready and flushes
                    // the tty buffer before read(2) can copy any bytes.
                    interrupted.set(true);
                    Err(io::Error::from(io::ErrorKind::WouldBlock))
                },
                || interrupted.get(),
            )
            .unwrap();
        assert_eq!(sig, BasicSignal::CtrlC);
        assert_eq!(poll_calls, 1);
        assert!(r.pending.is_empty(), "pending partial line must be cleared");
        assert_eq!(out, b"oxsh> \n");
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_after_partial_read_returns_ctrl_c_without_blocking_in_poll() {
        // Models SIGINT arriving right after read(2) returned an unterminated
        // partial chunk and before the next poll(2) call.
        let mut r = BasicLineReader::new(false);
        let mut out = Vec::new();
        let interrupted = std::cell::Cell::new(false);
        let mut poll_calls = 0;
        let sig = r
            .read_line_unix_with(
                &mut out,
                "oxsh> ",
                || {
                    poll_calls += 1;
                    assert_eq!(poll_calls, 1, "must not re-enter poll after SIGINT");
                    Ok(())
                },
                |buf| {
                    let msg = b"touch marker";
                    buf[..msg.len()].copy_from_slice(msg);
                    interrupted.set(true);
                    Ok(msg.len())
                },
                || interrupted.get(),
            )
            .unwrap();
        assert_eq!(sig, BasicSignal::CtrlC);
        assert_eq!(poll_calls, 1);
        assert!(r.pending.is_empty(), "pending partial line must be cleared");
        assert_eq!(out, b"oxsh> \n");
    }

    #[cfg(unix)]
    #[test]
    fn read_nonblocking_returns_wouldblock_on_empty_pipe_and_restores_flags() {
        unsafe extern "C" {
            fn pipe(fds: *mut i32) -> i32;
            fn close(fd: i32) -> i32;
        }
        let mut fds = [-1i32; 2];
        assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
        let before = unsafe { fcntl(fds[0], F_GETFL) };
        assert!(before >= 0 && (before & O_NONBLOCK) == 0);

        let mut buf = [0u8; 16];
        let err = read_nonblocking(fds[0], &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);

        let after = unsafe { fcntl(fds[0], F_GETFL) };
        assert_eq!(after, before, "O_NONBLOCK must be restored after read");

        unsafe {
            close(fds[0]);
            close(fds[1]);
        }
    }
}
