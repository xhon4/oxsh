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

    /// Print `prompt` and read one line from stdio.
    ///
    /// On Unix, fd 0 is waited on with `poll(2)` before each `read(2)`.
    /// `poll(2)` is never restarted by `SA_RESTART` (signal(7)), whereas the
    /// interactive SIGINT handler installed with `signal(2)` uses `SA_RESTART`,
    /// so a blocking `read(2)` would silently restart after Ctrl-C and never
    /// report `EINTR`. A cooked-mode `read(2)` on a ready terminal returns the
    /// available bytes without blocking, so the window between `poll` and
    /// `read` cannot block.
    pub fn read_line_stdio(&mut self, prompt: &str) -> io::Result<BasicSignal> {
        let mut stdout = io::stdout();
        self.write_prompt(&mut stdout, prompt);

        #[cfg(unix)]
        {
            loop {
                if let Some(line) = self.take_pending_line() {
                    return Ok(BasicSignal::Line(line));
                }
                match poll_stdin() {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        if crate::executor::was_interrupted() {
                            return Ok(self.ctrl_c(&mut stdout));
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                let mut chunk = [0u8; 512];
                // SAFETY: `chunk` is a valid writable buffer of `chunk.len()` bytes.
                let n = unsafe {
                    read(
                        0,
                        chunk.as_mut_ptr().cast::<std::ffi::c_void>(),
                        chunk.len(),
                    )
                };
                if n == 0 {
                    return Ok(self.eof());
                }
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        if crate::executor::was_interrupted() {
                            return Ok(self.ctrl_c(&mut stdout));
                        }
                        continue;
                    }
                    return Err(e);
                }
                self.pending.extend_from_slice(&chunk[..n as usize]);
            }
        }
        #[cfg(not(unix))]
        {
            self.read_line_from(&mut io::stdin(), &mut stdout, "")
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
}
