//! Cursor Position Report (`ESC[6n]`) capability probe and basic interactive
//! line-reader fallback (issue #48).
//!
//! `reedline` unconditionally queries `crossterm::cursor::position()` (`ESC[6n]`)
//! before drawing every prompt and on every repaint. Terminals that do not answer
//! `ESC[6n]` (dumb terminals, serial consoles, CI PTYs, some multiplexers, Emacs
//! shell) cause `reedline::read_line` to fail after 2 seconds.
//!
//! We probe CPR once at interactive startup with a bounded timeout. If the
//! terminal does not answer with a valid `ESC[row;colR`, `oxsh` falls back to
//! `BasicLineReader` (cooked-mode line input with a plain prompt) instead of
//! exiting.

use std::io::{self, IsTerminal, Read, Write};
use std::time::{Duration, Instant};

/// Default timeout for the startup `ESC[6n]` probe (ms).
/// Fast enough for dumb terminals / CI PTYs while accommodating high-latency SSH.
pub const DEFAULT_CPR_TIMEOUT_MS: u64 = 500;

/// Upper bound on `OXSH_CPR_TIMEOUT_MS` so a misconfigured value can never hang login.
pub const MAX_CPR_TIMEOUT_MS: u64 = 5_000;

/// Maximum bytes read during the startup probe before giving up (bounds memory/CPU
/// if a peer floods garbage bytes).
pub const MAX_PROBE_BYTES: usize = 4096;

/// Parsed `ESC[<row>;<col>R` match within a byte buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CprMatch {
    pub start: usize,
    pub end: usize,
    pub row: u16,
    pub col: u16,
}

/// Result of one non-blocking / timed read step during the CPR probe.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadChunk {
    Bytes(Vec<u8>),
    Timeout,
    Eof,
}

/// Outcome of the startup CPR capability probe.
#[derive(Debug, PartialEq, Eq)]
pub enum CprProbeOutcome {
    /// Terminal answered `ESC[6n]` with a valid `ESC[row;colR`; safe to use `reedline`.
    /// `pretyped` holds any non-CPR bytes typed ahead before the reply arrived.
    Supported { pretyped: Vec<u8> },
    /// Terminal did not answer (or `TERM=dumb` / non-TTY stdout / timeout = 0).
    /// Use `BasicLineReader` with any preserved `pending_input`.
    Unsupported {
        pending_input: Vec<u8>,
        probe_sent: bool,
    },
    /// Standard input is not a TTY; do not probe or fall back to interactive line mode.
    NotATty,
}

/// Parse `OXSH_CPR_TIMEOUT_MS` with safe clamping and fallback.
pub fn parse_timeout_ms(raw: Option<&str>) -> Duration {
    let Some(s) = raw else {
        return Duration::from_millis(DEFAULT_CPR_TIMEOUT_MS);
    };
    match s.trim().parse::<u64>() {
        Ok(ms) => Duration::from_millis(ms.min(MAX_CPR_TIMEOUT_MS)),
        Err(_) => Duration::from_millis(DEFAULT_CPR_TIMEOUT_MS),
    }
}

/// Find the first valid ECMA-48 Cursor Position Report (`ESC[<row>;<col>R`) in `buf`.
/// `row` and `col` must be 1-based `u16` values (1..=65535), 1..=5 ASCII digits each.
pub fn find_cpr_reply(buf: &[u8]) -> Option<CprMatch> {
    let mut i = 0;
    while i + 5 < buf.len() {
        if buf[i] == 0x1b
            && buf[i + 1] == b'['
            && let Some((end, row, col)) = parse_cpr_at(buf, i + 2)
        {
            return Some(CprMatch {
                start: i,
                end,
                row,
                col,
            });
        }
        i += 1;
    }
    None
}

fn parse_cpr_at(buf: &[u8], start: usize) -> Option<(usize, u16, u16)> {
    let (row, idx) = parse_u16_digits(buf, start)?;
    if row == 0 || idx >= buf.len() || buf[idx] != b';' {
        return None;
    }
    let (col, idx) = parse_u16_digits(buf, idx + 1)?;
    if col == 0 || idx >= buf.len() || buf[idx] != b'R' {
        return None;
    }
    Some((idx + 1, row, col))
}

fn parse_u16_digits(buf: &[u8], start: usize) -> Option<(u16, usize)> {
    let mut idx = start;
    let mut val: u32 = 0;
    let mut digits = 0usize;
    while idx < buf.len() && buf[idx].is_ascii_digit() {
        digits += 1;
        if digits > 5 {
            return None;
        }
        val = val * 10 + u32::from(buf[idx] - b'0');
        idx += 1;
    }
    if digits == 0 || val > u32::from(u16::MAX) {
        return None;
    }
    Some((val as u16, idx))
}

/// Remove the first valid `ESC[<row>;<col>R` sequence from `buf`, if present.
/// Used to absorb a single late CPR reply after a probe timeout.
pub fn strip_one_cpr_reply(buf: &[u8]) -> Option<Vec<u8>> {
    let m = find_cpr_reply(buf)?;
    let mut out = Vec::with_capacity(buf.len() - (m.end - m.start));
    out.extend_from_slice(&buf[..m.start]);
    out.extend_from_slice(&buf[m.end..]);
    Some(out)
}

/// Returns true if an `io::Error` from `reedline::read_line` is crossterm's
/// cursor-position timeout error.
pub fn is_cpr_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Other
        && err
            .to_string()
            .to_ascii_lowercase()
            .contains("cursor position")
}

/// Drive the CPR probe against an abstract timed chunk reader (used by both the
/// Unix `poll(2)` probe and deterministic unit tests).
pub fn probe_cpr_with_reader<F>(timeout: Duration, mut read_chunk: F) -> CprProbeOutcome
where
    F: FnMut(Duration) -> io::Result<ReadChunk>,
{
    let deadline = Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::new();

    while buf.len() < MAX_PROBE_BYTES {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        match read_chunk(remaining) {
            Ok(ReadChunk::Bytes(chunk)) => {
                if chunk.is_empty() {
                    break;
                }
                let space = MAX_PROBE_BYTES - buf.len();
                let take = chunk.len().min(space);
                buf.extend_from_slice(&chunk[..take]);
                if let Some(m) = find_cpr_reply(&buf) {
                    let mut pretyped = Vec::with_capacity(buf.len() - (m.end - m.start));
                    pretyped.extend_from_slice(&buf[..m.start]);
                    pretyped.extend_from_slice(&buf[m.end..]);
                    return CprProbeOutcome::Supported { pretyped };
                }
            }
            Ok(ReadChunk::Timeout) | Ok(ReadChunk::Eof) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    CprProbeOutcome::Unsupported {
        pending_input: buf,
        probe_sent: true,
    }
}

/// Probe whether the current stdio terminal answers `ESC[6n]`.
#[cfg(unix)]
pub fn probe_cpr_stdio() -> CprProbeOutcome {
    if !io::stdin().is_terminal() {
        return CprProbeOutcome::NotATty;
    }
    if !io::stdout().is_terminal() {
        return CprProbeOutcome::Unsupported {
            pending_input: Vec::new(),
            probe_sent: false,
        };
    }
    if std::env::var("TERM")
        .map(|t| t.trim().eq_ignore_ascii_case("dumb"))
        .unwrap_or(false)
    {
        return CprProbeOutcome::Unsupported {
            pending_input: Vec::new(),
            probe_sent: false,
        };
    }

    let timeout = parse_timeout_ms(std::env::var("OXSH_CPR_TIMEOUT_MS").ok().as_deref());
    if timeout.is_zero() {
        return CprProbeOutcome::Unsupported {
            pending_input: Vec::new(),
            probe_sent: false,
        };
    }

    let _raw_guard = match RawModeGuard::enter() {
        Ok(g) => g,
        Err(_) => {
            return CprProbeOutcome::Unsupported {
                pending_input: Vec::new(),
                probe_sent: false,
            };
        }
    };

    {
        let mut stdout = io::stdout();
        if stdout.write_all(b"\x1b[6n").is_err() || stdout.flush().is_err() {
            return CprProbeOutcome::Unsupported {
                pending_input: Vec::new(),
                probe_sent: false,
            };
        }
    }

    probe_cpr_with_reader(timeout, poll_read_stdin)
}

#[cfg(not(unix))]
pub fn probe_cpr_stdio() -> CprProbeOutcome {
    if !io::stdin().is_terminal() {
        return CprProbeOutcome::NotATty;
    }
    CprProbeOutcome::Supported {
        pretyped: Vec::new(),
    }
}

#[cfg(unix)]
struct RawModeGuard;

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

#[cfg(unix)]
fn poll_read_stdin(timeout: Duration) -> io::Result<ReadChunk> {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    #[cfg(target_os = "macos")]
    type Nfds = u32;
    #[cfg(not(target_os = "macos"))]
    type Nfds = usize;

    const STDIN_FD: i32 = 0;
    const POLLIN: i16 = 0x0001;
    const POLLERR: i16 = 0x0008;
    const POLLHUP: i16 = 0x0010;
    const POLLNVAL: i16 = 0x0020;

    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
        fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    }

    let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
    let mut pfd = PollFd {
        fd: STDIN_FD,
        events: POLLIN,
        revents: 0,
    };

    // SAFETY: pfd is a valid stack-allocated PollFd for nfds = 1.
    let rc = unsafe { poll(&mut pfd as *mut PollFd, 1 as Nfds, timeout_ms) };
    if rc == 0 {
        return Ok(ReadChunk::Timeout);
    }
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if (pfd.revents & POLLIN) != 0 {
        let mut buf = [0u8; 256];
        // SAFETY: buf is a valid writable stack buffer of length 256.
        let n = unsafe {
            read(
                STDIN_FD,
                buf.as_mut_ptr().cast::<std::ffi::c_void>(),
                buf.len(),
            )
        };
        if n == 0 {
            return Ok(ReadChunk::Eof);
        }
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok(ReadChunk::Bytes(buf[..n as usize].to_vec()));
    }
    if (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) != 0 {
        return Ok(ReadChunk::Eof);
    }
    Ok(ReadChunk::Timeout)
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
pub struct BasicLineReader {
    pending: Vec<u8>,
    awaiting_late_cpr: bool,
}

impl BasicLineReader {
    pub fn new(pending: Vec<u8>, awaiting_late_cpr: bool) -> Self {
        Self {
            pending,
            awaiting_late_cpr,
        }
    }

    /// Print `prompt` and read one line from stdio.
    pub fn read_line_stdio(&mut self, prompt: &str) -> io::Result<BasicSignal> {
        let mut stdin = io::stdin();
        let mut stdout = io::stdout();
        self.read_line_from(&mut stdin, &mut stdout, prompt)
    }

    /// Print `prompt` to `writer` and read one line from `reader`.
    /// Uses raw `Read::read` rather than `BufRead::read_line` so `EINTR` from
    /// Ctrl-C (SIGINT) returns `BasicSignal::CtrlC` instead of restarting silently.
    pub fn read_line_from<R: Read, W: Write>(
        &mut self,
        reader: &mut R,
        writer: &mut W,
        prompt: &str,
    ) -> io::Result<BasicSignal> {
        let _ = writer.write_all(prompt.as_bytes());
        let _ = writer.flush();

        let mut chunk = [0u8; 256];
        loop {
            if let Some(raw_line) = self.take_pending_line() {
                return Ok(BasicSignal::Line(self.decode_line(raw_line)));
            }

            match reader.read(&mut chunk) {
                Ok(0) => {
                    if !self.pending.is_empty() {
                        let raw_line = std::mem::take(&mut self.pending);
                        return Ok(BasicSignal::Line(self.decode_line(raw_line)));
                    }
                    return Ok(BasicSignal::Eof);
                }
                Ok(n) => {
                    self.pending.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    self.pending.clear();
                    let _ = writer.write_all(b"\n");
                    let _ = writer.flush();
                    return Ok(BasicSignal::CtrlC);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn take_pending_line(&mut self) -> Option<Vec<u8>> {
        let pos = self
            .pending
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')?;
        let line = self.pending[..pos].to_vec();
        let consume = if self.pending[pos] == b'\r' && self.pending.get(pos + 1) == Some(&b'\n') {
            pos + 2
        } else {
            pos + 1
        };
        self.pending.drain(..consume);
        Some(line)
    }

    fn decode_line(&mut self, raw: Vec<u8>) -> String {
        let bytes = if self.awaiting_late_cpr {
            if let Some(stripped) = strip_one_cpr_reply(&raw) {
                self.awaiting_late_cpr = false;
                stripped
            } else {
                raw
            }
        } else {
            raw
        };
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Split bytes typed ahead during the startup CPR probe into complete lines
/// (terminated by `\r`, `\n`, or `\r\n`) and any trailing partial printable text
/// to seed into `reedline`'s initial input buffer.
pub fn split_pretyped(bytes: &[u8]) -> (Vec<String>, String) {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' || bytes[i] == b'\r' {
            lines.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
    let partial: String = String::from_utf8_lossy(&bytes[start..])
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    (lines, partial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn find_cpr_valid_replies() {
        assert_eq!(
            find_cpr_reply(b"\x1b[1;1R"),
            Some(CprMatch {
                start: 0,
                end: 6,
                row: 1,
                col: 1,
            })
        );
        assert_eq!(
            find_cpr_reply(b"\x1b[24;80R"),
            Some(CprMatch {
                start: 0,
                end: 8,
                row: 24,
                col: 80,
            })
        );
        assert_eq!(
            find_cpr_reply(b"\x1b[65535;65535R"),
            Some(CprMatch {
                start: 0,
                end: 14,
                row: 65535,
                col: 65535,
            })
        );
        // Embedded after typed bytes or malformed CSI prefix
        assert_eq!(
            find_cpr_reply(b"abc\x1b[\x1b[3;7Rxyz"),
            Some(CprMatch {
                start: 5,
                end: 11,
                row: 3,
                col: 7,
            })
        );
    }

    #[test]
    fn find_cpr_rejects_invalid_and_garbage() {
        for bad in [
            &b""[..],
            b"\x1b[",
            b"\x1b[12;",
            b"\x1b[12;34",
            b"\x1b[0;1R",
            b"\x1b[1;0R",
            b"\x1b[0;0R",
            b"\x1b[;1R",
            b"\x1b[1;R",
            b"\x1b[1;2;3R",
            b"\x1b[65536;1R",
            b"\x1b[999999999999;1R",
            b"\x1b[?1;1R",
            b"\x1b[1;1r",
            b"\xff\xfe\x00\x1b[foo",
        ] {
            assert_eq!(find_cpr_reply(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn strip_one_cpr_handles_late_replies() {
        // Leading late reply
        assert_eq!(
            strip_one_cpr_reply(b"\x1b[12;1Recho ok"),
            Some(b"echo ok".to_vec())
        );
        // Embedded late reply
        assert_eq!(
            strip_one_cpr_reply(b"ec\x1b[1;5Rho ok"),
            Some(b"echo ok".to_vec())
        );
        // Strips only ONE reply
        assert_eq!(
            strip_one_cpr_reply(b"\x1b[1;1R\x1b[2;2R"),
            Some(b"\x1b[2;2R".to_vec())
        );
        // Literal ASCII escape text is untouched
        assert_eq!(strip_one_cpr_reply(b"printf '\\x1b[1;1R'"), None);
    }

    #[test]
    fn probe_split_valid_reply_succeeds() {
        let mut chunks: VecDeque<io::Result<ReadChunk>> = VecDeque::from([
            Ok(ReadChunk::Bytes(b"\x1b[".to_vec())),
            Ok(ReadChunk::Bytes(b"12;".to_vec())),
            Ok(ReadChunk::Bytes(b"34R".to_vec())),
        ]);
        let outcome = probe_cpr_with_reader(Duration::from_millis(200), |_| {
            chunks.pop_front().unwrap_or(Ok(ReadChunk::Timeout))
        });
        assert_eq!(
            outcome,
            CprProbeOutcome::Supported {
                pretyped: Vec::new()
            }
        );
    }

    #[test]
    fn probe_timeout_with_no_reply_returns_unsupported() {
        let outcome = probe_cpr_with_reader(Duration::from_millis(50), |_| Ok(ReadChunk::Timeout));
        assert_eq!(
            outcome,
            CprProbeOutcome::Unsupported {
                pending_input: Vec::new(),
                probe_sent: true,
            }
        );
    }

    #[test]
    fn probe_partial_and_garbage_preserve_pending_bytes() {
        let mut chunks: VecDeque<io::Result<ReadChunk>> = VecDeque::from([
            Ok(ReadChunk::Bytes(b"\x1b[12;".to_vec())),
            Ok(ReadChunk::Bytes(b"echo hi\r".to_vec())),
            Ok(ReadChunk::Timeout),
        ]);
        let outcome = probe_cpr_with_reader(Duration::from_millis(200), |_| {
            chunks.pop_front().unwrap_or(Ok(ReadChunk::Timeout))
        });
        assert_eq!(
            outcome,
            CprProbeOutcome::Unsupported {
                pending_input: b"\x1b[12;echo hi\r".to_vec(),
                probe_sent: true,
            }
        );
    }

    #[test]
    fn probe_eof_stops_immediately() {
        let mut calls = 0usize;
        let outcome = probe_cpr_with_reader(Duration::from_secs(5), |_| {
            calls += 1;
            Ok(ReadChunk::Eof)
        });
        assert_eq!(calls, 1);
        assert_eq!(
            outcome,
            CprProbeOutcome::Unsupported {
                pending_input: Vec::new(),
                probe_sent: true,
            }
        );
    }

    #[test]
    fn probe_garbage_flood_is_bounded() {
        let outcome = probe_cpr_with_reader(Duration::from_secs(5), |_| {
            Ok(ReadChunk::Bytes(vec![b'x'; 1024]))
        });
        match outcome {
            CprProbeOutcome::Unsupported {
                pending_input,
                probe_sent,
            } => {
                assert!(probe_sent);
                assert_eq!(pending_input.len(), MAX_PROBE_BYTES);
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[test]
    fn probe_garbage_then_valid_cpr_succeeds() {
        let mut chunks: VecDeque<io::Result<ReadChunk>> = VecDeque::from([
            Ok(ReadChunk::Bytes(b"noise\xff\x1b[0;0R".to_vec())),
            Ok(ReadChunk::Bytes(b"\x1b[4;9R".to_vec())),
        ]);
        let outcome = probe_cpr_with_reader(Duration::from_millis(200), |_| {
            chunks.pop_front().unwrap_or(Ok(ReadChunk::Timeout))
        });
        assert_eq!(
            outcome,
            CprProbeOutcome::Supported {
                pretyped: b"noise\xff\x1b[0;0R".to_vec()
            }
        );
    }

    #[test]
    fn parse_timeout_env_clamps_and_defaults() {
        assert_eq!(
            parse_timeout_ms(None),
            Duration::from_millis(DEFAULT_CPR_TIMEOUT_MS)
        );
        assert_eq!(parse_timeout_ms(Some("0")), Duration::from_millis(0));
        assert_eq!(parse_timeout_ms(Some("75")), Duration::from_millis(75));
        assert_eq!(
            parse_timeout_ms(Some("999999")),
            Duration::from_millis(MAX_CPR_TIMEOUT_MS)
        );
        assert_eq!(
            parse_timeout_ms(Some("not-a-number")),
            Duration::from_millis(DEFAULT_CPR_TIMEOUT_MS)
        );
        assert_eq!(
            parse_timeout_ms(Some("-5")),
            Duration::from_millis(DEFAULT_CPR_TIMEOUT_MS)
        );
    }

    #[test]
    fn basic_line_reader_handles_pending_late_cpr_crlf_and_eof() {
        let mut reader = BasicLineReader::new(b"echo first\r".to_vec(), true);
        let mut input = io::Cursor::new(b"\x1b[10;1Recho second\r\necho third".to_vec());
        let mut out = Vec::new();

        // First line came from pending (no late CPR yet; flag stays true)
        assert_eq!(
            reader
                .read_line_from(&mut input, &mut out, "oxsh> ")
                .unwrap(),
            BasicSignal::Line("echo first".to_string())
        );
        // Second line carries the late CPR reply, which is stripped cleanly
        assert_eq!(
            reader
                .read_line_from(&mut input, &mut out, "oxsh> ")
                .unwrap(),
            BasicSignal::Line("echo second".to_string())
        );
        // Third line has no trailing newline before EOF
        assert_eq!(
            reader
                .read_line_from(&mut input, &mut out, "oxsh> ")
                .unwrap(),
            BasicSignal::Line("echo third".to_string())
        );
        // Next read sees EOF
        assert_eq!(
            reader
                .read_line_from(&mut input, &mut out, "oxsh> ")
                .unwrap(),
            BasicSignal::Eof
        );
    }

    #[test]
    fn basic_line_reader_handles_eintr_as_ctrl_c() {
        struct EintrReader;
        impl Read for EintrReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::Interrupted, "SIGINT"))
            }
        }
        let mut reader = BasicLineReader::new(b"partial".to_vec(), false);
        let mut out = Vec::new();
        assert_eq!(
            reader
                .read_line_from(&mut EintrReader, &mut out, "oxsh> ")
                .unwrap(),
            BasicSignal::CtrlC
        );
        assert!(reader.pending.is_empty());
        assert_eq!(out, b"oxsh> \n");
    }
    #[test]
    fn split_pretyped_preserves_lines_and_printable_partial() {
        let (lines, partial) = split_pretyped(b"echo one\recho two\r\nec");
        assert_eq!(lines, vec!["echo one", "echo two"]);
        assert_eq!(partial, "ec");

        let (lines2, partial2) = split_pretyped(b"\x1b[Dabc");
        assert!(lines2.is_empty());
        assert_eq!(partial2, "[Dabc");
    }
}
