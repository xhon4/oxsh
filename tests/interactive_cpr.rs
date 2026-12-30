//! PTY integration tests for issue #48: interactive `oxsh` must not exit when
//! the terminal does not answer `ESC[6n]` (Cursor Position Report).
//!
//! Every wait is a poll on observed output with a generous deadline; no fixed
//! sleep is used for correctness.
#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::io::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname_r(fd: i32, buf: *mut u8, buflen: usize) -> i32;
    fn setsid() -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

const O_RDWR: i32 = 0o2;
const O_NOCTTY: i32 = 0o400;
const TIOCSCTTY: u64 = 0x540E;
const LONG: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
enum CprMode {
    /// Never answer ESC[6n] (dumb terminal / serial / CI PTY).
    Silent,
    /// Answer every ESC[6n] immediately with ESC[1;1R (normal terminal).
    Answer,
    /// Answer the first ESC[6n] with a malformed reply (`ESC[0;0R`) plus garbage.
    Garbage,
    /// Answer the first ESC[6n] with a DA1 reply followed by a valid CPR.
    Da1ThenAnswer,
    /// Answer the first ESC[6n] with ESC[1;1R only after `delay` (late reply).
    Late(Duration),
}

struct PtySession {
    child: Child,
    master: File,
    output: Arc<Mutex<Vec<u8>>>,
    home: tempfile::TempDir,
}

impl PtySession {
    fn start(mode: CprMode, term: &str) -> PtySession {
        let home = tempfile::tempdir().expect("temp HOME");
        // SAFETY: standard POSIX PTY setup; every return value is checked.
        let (master_fd, slave_path) = unsafe {
            let fd = posix_openpt(O_RDWR | O_NOCTTY);
            assert!(fd >= 0, "posix_openpt failed");
            assert_eq!(grantpt(fd), 0, "grantpt failed");
            assert_eq!(unlockpt(fd), 0, "unlockpt failed");
            let mut buf = [0u8; 128];
            assert_eq!(
                ptsname_r(fd, buf.as_mut_ptr(), buf.len()),
                0,
                "ptsname_r failed"
            );
            let len = buf.iter().position(|&b| b == 0).unwrap();
            (fd, String::from_utf8(buf[..len].to_vec()).unwrap())
        };
        let slave = File::options()
            .read(true)
            .write(true)
            .open(&slave_path)
            .expect("open pty slave");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_oxsh"));
        cmd.env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("TERM", term)
            .env("SHELL", "/bin/sh")
            .current_dir(home.path())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if setsid() < 0 || ioctl(0, TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn oxsh");

        // SAFETY: we own master_fd from here on.
        let master = unsafe { File::from_raw_fd(master_fd as RawFd) };
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut reader = master.try_clone().unwrap();
        let responder = master.try_clone().unwrap();
        let sink = Arc::clone(&output);

        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut seen_queries = 0usize;
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let queries = buf[..n].windows(4).filter(|w| w == b"\x1b[6n").count();
                for _ in 0..queries {
                    seen_queries += 1;
                    let mut w = responder.try_clone().unwrap();
                    match mode {
                        CprMode::Silent => {}
                        CprMode::Answer => {
                            let _ = w.write_all(b"\x1b[1;1R");
                        }
                        CprMode::Garbage => {
                            if seen_queries == 1 {
                                let _ = w.write_all(b"\x1b[0;0R\x1b[bad");
                            }
                        }
                        CprMode::Da1ThenAnswer => {
                            if seen_queries == 1 {
                                let _ = w.write_all(b"\x1b[?1;2c\x1b[1;1R");
                            } else {
                                let _ = w.write_all(b"\x1b[1;1R");
                            }
                        }
                        CprMode::Late(delay) => {
                            if seen_queries == 1 {
                                std::thread::spawn(move || {
                                    std::thread::sleep(delay);
                                    let _ = w.write_all(b"\x1b[1;1R");
                                });
                            }
                        }
                    }
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });

        PtySession {
            child,
            master,
            output,
            home,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to pty");
    }

    fn output_bytes(&self) -> Vec<u8> {
        self.output.lock().unwrap().clone()
    }

    fn output_text(&self) -> String {
        String::from_utf8_lossy(&self.output_bytes()).into_owned()
    }

    fn count(&self, needle: &[u8]) -> usize {
        self.output_bytes()
            .windows(needle.len())
            .filter(|w| *w == needle)
            .count()
    }

    /// Wait until `needle` occurs at least `times` times in the output.
    fn wait_for_count(&self, needle: &str, times: usize, timeout: Duration) {
        let start = Instant::now();
        loop {
            if self.output_text().matches(needle).count() >= times {
                return;
            }
            if start.elapsed() > timeout {
                panic!(
                    "timed out waiting for {times}x {needle:?}; output={:?}",
                    self.output_text()
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn wait_for(&self, needle: &str, timeout: Duration) {
        self.wait_for_count(needle, 1, timeout);
    }

    /// Wait until the reedline prompt has been drawn (it contains the cwd `~`).
    fn wait_for_reedline_prompt(&self) {
        self.wait_for("~ ", LONG);
    }

    fn wait_exit(&mut self, timeout: Duration) -> i32 {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status.code().unwrap_or(-1);
            }
            if start.elapsed() > timeout {
                panic!(
                    "timed out waiting for exit; output={:?}",
                    self.output_text()
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// Bytes the shell process has read so far (`/proc/<pid>/io` `rchar`).
    fn rchar(&self) -> u64 {
        let io = std::fs::read_to_string(format!("/proc/{}/io", self.child.id()))
            .expect("read /proc/<pid>/io");
        io.lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .expect("rchar line")
            .trim()
            .parse()
            .expect("rchar value")
    }

    /// Wait until the shell has read at least `min_bytes` more than at
    /// `baseline` and is blocked in `poll(2)` again (kernel wchan contains
    /// `poll`). A Ctrl-D-delivered partial line produces no output, so this
    /// observes that the reader has consumed it into its pending buffer, and
    /// that a following Ctrl-C will interrupt `poll`. Polls with a deadline.
    fn wait_until_stdin_consumed_and_polling(
        &self,
        baseline: u64,
        min_bytes: u64,
        timeout: Duration,
    ) {
        let start = Instant::now();
        loop {
            let rchar = self.rchar();
            let wchan = std::fs::read_to_string(format!("/proc/{}/wchan", self.child.id()))
                .unwrap_or_default();
            if rchar >= baseline + min_bytes && wchan.contains("poll") {
                return;
            }
            if start.elapsed() > timeout {
                panic!(
                    "timed out waiting for the shell to consume stdin (rchar {baseline} -> {rchar}, wchan {wchan:?}); output={:?}",
                    self.output_text()
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// True if some output line is exactly `text`. Command output lines are
    /// delimited by the tty's CRLF; a typed command line is echoed after the
    /// prompt (`oxsh> ...`), so an exact line match cannot be satisfied by the
    /// echo of what was typed.
    fn has_output_line(&self, text: &str) -> bool {
        self.output_text()
            .split('\n')
            .any(|line| line.trim_end_matches('\r') == text)
    }

    /// Wait until some output line is exactly `text` (see `has_output_line`).
    fn wait_for_output_line(&self, text: &str, timeout: Duration) {
        let start = Instant::now();
        loop {
            if self.has_output_line(text) {
                return;
            }
            if start.elapsed() > timeout {
                panic!(
                    "timed out waiting for output line {text:?}; output={:?}",
                    self.output_text()
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn marker(&self, name: &str) -> bool {
        self.home.path().join(name).exists()
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn non_answering_terminal_stays_alive_and_runs_commands() {
    let mut sh = PtySession::start(CprMode::Silent, "xterm-256color");
    sh.wait_for("oxsh> ", LONG);
    assert!(
        sh.child.try_wait().unwrap().is_none(),
        "oxsh exited prematurely on non-answering terminal"
    );
    assert!(
        sh.output_text().contains("switching to basic line editing"),
        "expected fallback notice: {:?}",
        sh.output_text()
    );

    sh.send(b"echo CPR\"_\"OK\n");
    sh.wait_for_output_line("CPR_OK", LONG);
    assert!(
        !sh.output_text().contains("input error"),
        "unexpected input error: {:?}",
        sh.output_text()
    );
    sh.send(b"exit 3\n");
    assert_eq!(sh.wait_exit(LONG), 3, "out={:?}", sh.output_text());
}

#[test]
fn term_dumb_uses_basic_reader_without_emitting_cpr_query() {
    let mut sh = PtySession::start(CprMode::Silent, "dumb");
    sh.wait_for("oxsh> ", LONG);
    sh.send(b"echo DUMB\"_\"OK\n");
    sh.wait_for_output_line("DUMB_OK", LONG);
    sh.send(b"exit 5\n");
    assert_eq!(sh.wait_exit(LONG), 5);
    assert_eq!(
        sh.count(b"\x1b[6n"),
        0,
        "TERM=dumb must not emit ESC[6n]: {:?}",
        sh.output_text()
    );
}

#[test]
fn ctrl_c_at_basic_prompt_discards_partial_line_and_sets_status_130() {
    for term in ["dumb", "xterm-256color"] {
        let mut sh = PtySession::start(CprMode::Silent, term);
        sh.wait_for("oxsh> ", LONG);
        sh.send(b"true\n");
        sh.wait_for_count("oxsh> ", 2, LONG);

        sh.send(b"touch marker_ctrlc");
        sh.wait_for("touch marker_ctrlc", LONG);
        sh.send(b"\x03");
        // A fresh prompt must appear after the cancelled line.
        sh.wait_for_count("oxsh> ", 3, LONG);
        sh.send(b"\n");
        sh.wait_for_count("oxsh> ", 4, LONG);
        sh.send(b"echo STATUS=$?\n");
        sh.wait_for_output_line("STATUS=130", LONG);
        sh.send(b"exit 0\n");
        assert_eq!(sh.wait_exit(LONG), 0, "TERM={term}");
        assert!(
            !sh.marker("marker_ctrlc"),
            "TERM={term}: line cancelled with Ctrl-C was executed: {:?}",
            sh.output_text()
        );
    }
}

#[test]
fn ctrl_d_partial_line_then_ctrl_c_discards_pending_bytes() {
    // Ctrl-D on a non-empty canonical line delivers the bytes without a
    // newline, so they sit in the reader's pending buffer. Ctrl-C must clear
    // them; otherwise the next Enter would execute the cancelled line.
    for term in ["dumb", "xterm-256color"] {
        let mut sh = PtySession::start(CprMode::Silent, term);
        sh.wait_for("oxsh> ", LONG);
        let partial = b"touch marker_m3a";
        sh.send(partial);
        sh.wait_for("touch marker_m3a", LONG);
        let baseline = sh.rchar();
        sh.send(b"\x04");
        sh.wait_until_stdin_consumed_and_polling(baseline, partial.len() as u64, LONG);
        sh.send(b"\x03");
        // A fresh prompt must appear after the cancelled line.
        sh.wait_for_count("oxsh> ", 2, LONG);
        sh.send(b"\n");
        sh.wait_for_count("oxsh> ", 3, LONG);
        sh.send(b"echo STATUS=$?\n");
        sh.wait_for_count("oxsh> ", 4, LONG);
        sh.send(b"exit 0\n");
        assert_eq!(sh.wait_exit(LONG), 0, "TERM={term}");
        assert!(
            !sh.marker("marker_m3a"),
            "TERM={term}: line cancelled with Ctrl-C after Ctrl-D was executed: {:?}",
            sh.output_text()
        );
        assert!(
            sh.has_output_line("STATUS=130"),
            "TERM={term}: Ctrl-C after Ctrl-D must set $? = 130: {:?}",
            sh.output_text()
        );
    }
}

#[test]
fn partial_line_followed_by_ctrl_d_is_never_executed() {
    let mut sh = PtySession::start(CprMode::Silent, "dumb");
    sh.wait_for("oxsh> ", LONG);
    sh.send(b"false\n");
    sh.wait_for_count("oxsh> ", 2, LONG);
    sh.send(b"touch marker_partial_eof");
    sh.wait_for("touch marker_partial_eof", LONG);
    // Ctrl-D on a non-empty canonical line delivers the bytes without a newline;
    // the next Ctrl-D (empty line) is EOF.
    sh.send(b"\x04");
    sh.send(b"\x04");
    let code = sh.wait_exit(LONG);
    assert_eq!(
        code,
        1,
        "EOF exits with last status; out={:?}",
        sh.output_text()
    );
    assert!(
        !sh.marker("marker_partial_eof"),
        "unterminated partial line executed on Ctrl-D: {:?}",
        sh.output_text()
    );
}

#[test]
fn late_cpr_reply_does_not_corrupt_first_command_and_later_literals_are_kept() {
    // The reply arrives 300 ms after crossterm's 2 s timeout.
    let mut sh = PtySession::start(CprMode::Late(Duration::from_millis(2300)), "xterm-256color");
    sh.wait_for("oxsh> ", LONG);
    // Give the late reply time to be delivered before typing (timing of the
    // stimulus only; correctness is checked on output).
    sh.wait_for("^[[1;1R", LONG);
    sh.send(b"echo LATE\"_\"OK\n");
    // `SEC""OND`: the echoed command line does not contain `SECOND`, so the
    // wait below can only be satisfied by the command's own output line.
    sh.wait_for_output_line("LATE_OK", LONG);
    sh.send(b"echo SEC\"\"OND\n");
    sh.wait_for_output_line("SECOND", LONG);
    sh.wait_for_count("oxsh> ", 3, LONG);
    sh.send(b"printf '%s' '\x1b[1;1R' | wc -c\n");
    sh.wait_for_output_line("6", LONG);
    sh.wait_for_count("oxsh> ", 4, LONG);
    sh.send(b"exit 0\n");
    assert_eq!(sh.wait_exit(LONG), 0);
    let out = sh.output_text();
    assert!(
        !out.contains("No such file"),
        "late reply corrupted a command: {out:?}"
    );
    assert!(
        sh.has_output_line("6"),
        "literal ESC[1;1R in a later command must be preserved (wc -c == 6): {out:?}"
    );
}

#[test]
fn literal_cpr_sequence_in_later_command_is_preserved_on_silent_terminal() {
    let mut sh = PtySession::start(CprMode::Silent, "xterm-256color");
    sh.wait_for("oxsh> ", LONG);
    // `FI""RST` / `SEC""OND`: the echoed command lines do not contain `FIRST`
    // or `SECOND`, so these waits can only be satisfied by command output.
    sh.send(b"echo FI\"\"RST\n");
    sh.wait_for_output_line("FIRST", LONG);
    sh.wait_for_count("oxsh> ", 2, LONG);
    sh.send(b"echo SEC\"\"OND\n");
    sh.wait_for_output_line("SECOND", LONG);
    sh.wait_for_count("oxsh> ", 3, LONG);
    sh.send(b"printf '%s' '\x1b[1;1R' | wc -c\n");
    sh.wait_for_output_line("6", LONG);
    sh.wait_for_count("oxsh> ", 4, LONG);
    // A later line that *starts* with a literal CPR. Late-CPR stripping only
    // removes a CPR at the start of a line, so if stripping never disarmed
    // after the first line, this prefix would be removed and the printf
    // would run and print M5_START. With disarming, the literal prefix is
    // kept and printf is not run. The typed text is M5%s + _START, so
    // the echo cannot produce the output line M5_START.
    sh.send(b"\x1b[1;1Rprintf 'M5%s\\n' _START\n");
    sh.wait_for_count("oxsh> ", 5, LONG);
    sh.send(b"exit 0\n");
    assert_eq!(sh.wait_exit(LONG), 0);
    assert!(
        sh.has_output_line("6"),
        "literal ESC[1;1R must be preserved (wc -c == 6): {:?}",
        sh.output_text()
    );
    assert!(
        !sh.has_output_line("M5_START"),
        "later line starting with literal ESC[1;1R must not be stripped: {:?}",
        sh.output_text()
    );
}

#[test]
fn garbage_cpr_reply_falls_back_cleanly() {
    let mut sh = PtySession::start(CprMode::Garbage, "xterm-256color");
    sh.wait_for("oxsh> ", LONG);
    sh.send(b"echo GARBAGE\"_\"OK\n");
    sh.wait_for_output_line("GARBAGE_OK", LONG);
    sh.send(b"exit 4\n");
    assert_eq!(sh.wait_exit(LONG), 4);
    let out = sh.output_text();
    assert!(!out.contains("panicked"), "panic on garbage reply: {out:?}");
    assert!(
        !out.contains("No such file"),
        "garbage reply executed: {out:?}"
    );
}

#[test]
fn da1_reply_before_cpr_does_not_corrupt_reedline_input() {
    let mut sh = PtySession::start(CprMode::Da1ThenAnswer, "xterm-256color");
    sh.wait_for_reedline_prompt();
    sh.send(b"echo CLEAN\"_\"OK\r");
    sh.wait_for_output_line("CLEAN_OK", LONG);
    sh.send(b"exit 0\r");
    assert_eq!(sh.wait_exit(LONG), 0);
    assert!(
        !sh.output_text().contains("[?1;2c"),
        "DA1 reply leaked into input: {:?}",
        sh.output_text()
    );
}

#[test]
fn answering_terminal_keeps_normal_reedline_behavior_and_exit_code() {
    let mut sh = PtySession::start(CprMode::Answer, "xterm-256color");
    sh.wait_for_reedline_prompt();
    assert_eq!(
        sh.count(b"\x1b[6n"),
        2,
        "answering terminal must see the same 2 startup queries as before: {:?}",
        sh.output_text()
    );
    sh.send(b"echo REED\"_\"OK\r");
    sh.wait_for_output_line("REED_OK", LONG);
    assert!(
        !sh.output_text().contains("basic line editing"),
        "answering terminal must stay in reedline"
    );
    sh.send(b"exit 7\r");
    assert_eq!(sh.wait_exit(LONG), 7);
}

#[test]
fn fallback_mode_persists_history() {
    let mut sh = PtySession::start(CprMode::Silent, "dumb");
    sh.wait_for("oxsh> ", LONG);
    sh.send(b"echo HIST\"_\"ONE\n");
    sh.wait_for_output_line("HIST_ONE", LONG);
    sh.send(b"exit 0\n");
    assert_eq!(sh.wait_exit(LONG), 0);
    let hist = std::fs::read_to_string(sh.home.path().join(".oxsh_history")).unwrap_or_default();
    assert!(
        hist.contains("echo HIST\"_\"ONE"),
        "history not saved: {hist:?}"
    );
}

#[test]
fn non_tty_stdin_without_ctty_exits_nonzero() {
    let home = tempfile::tempdir().expect("temp HOME");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oxsh"));
    cmd.env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("TERM", "xterm")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Detach from any controlling terminal so /dev/tty fails with ENXIO.
    unsafe {
        cmd.pre_exec(|| {
            if setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = cmd.output().expect("run oxsh");
    assert!(
        !output.status.success(),
        "non-tty input error must exit non-zero, got {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("oxsh: input error:"),
        "expected input error on stderr, got: {stderr:?}"
    );
}

#[test]
fn piped_script_on_stdin_is_not_treated_as_interactive_fallback() {
    // stdin is a pipe: must not print the basic prompt.
    let home = tempfile::tempdir().expect("temp HOME");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oxsh"));
    cmd.env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            if setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn");
    // Without a controlling terminal, oxsh exits 1 with an input error
    // (/dev/tty: ENXIO) without reading the pipe, so it may already have
    // closed its stdin before this write. That is the expected outcome, so
    // only BrokenPipe is tolerated; any other write error fails the test.
    let mut stdin = child.stdin.take().expect("piped stdin");
    match stdin.write_all(b"echo PIPED_OK\n") {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        Err(e) => panic!("unexpected error writing piped stdin: {e}"),
    }
    drop(stdin);
    let out = child.wait_with_output().expect("wait");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "piped stdin without a controlling terminal must exit 1, got {:?}; stdout={stdout:?} stderr={stderr:?}",
        out.status
    );
    assert!(
        stderr.contains("oxsh: input error:"),
        "expected input error on stderr, got: {stderr:?}"
    );
    assert!(
        !stdout.contains("oxsh> "),
        "piped stdin must not enter interactive fallback: {stdout:?}"
    );
    assert!(
        !stdout.contains("PIPED_OK"),
        "piped script must not run when oxsh cannot open its terminal: {stdout:?}"
    );
}

#[test]
fn typeahead_then_ctrl_c_in_fallback_mode_preserves_status_130() {
    // Regression test for PR #53 Round 5 Blocker B1: type-ahead of two lines
    // in one write followed immediately by Ctrl-C (\x03) across the microsecond
    // window between BasicLineReader returning line 1 and process_interactive_line
    // starting. The queued second line is flushed by the tty, and `$?` must be
    // 130 (never 0), while a subsequent line runs cleanly with `$? = 0`.
    fn run_case(term: &str, payload: &[u8], expect_no_f2: bool, spin_us: u64) {
        let mut sh = PtySession::start(CprMode::Silent, term);
        sh.wait_for("oxsh> ", LONG);
        // Give oxsh a moment to block in poll(2) before the type-ahead write.
        std::thread::sleep(Duration::from_millis(20));

        sh.send(payload);
        if spin_us > 0 {
            let deadline = Instant::now() + Duration::from_micros(spin_us);
            while Instant::now() < deadline {
                std::hint::spin_loop();
            }
        }
        sh.send(b"\x03");

        // Let the signal and any in-flight child settle, then wait for a clean
        // prompt so the echoed command and `oxsh> ` cannot interleave with
        // the output line under heavy CPU load.
        std::thread::sleep(Duration::from_millis(250));
        let wait_prompt = |sh: &PtySession| {
            let start = Instant::now();
            while !sh.output_text().ends_with("oxsh> ") {
                assert!(
                    start.elapsed() <= LONG,
                    "timed out waiting for prompt; output={:?}",
                    sh.output_text()
                );
                std::thread::sleep(Duration::from_millis(15));
            }
        };
        wait_prompt(&sh);

        sh.send(b"echo SA\"\"=$?\n");
        sh.wait_for_output_line("SA=130", LONG);
        wait_prompt(&sh);

        // Next line must not be spuriously cancelled.
        sh.send(b"echo AF\"\"TER=$?\n");
        sh.wait_for_output_line("AFTER=0", LONG);

        if expect_no_f2 {
            assert!(
                !sh.home.path().join("m_F2").exists(),
                "queued second line must not run after Ctrl-C (term={term}, spin={spin_us}us)"
            );
        }

        sh.send(b"exit 0\n");
        assert_eq!(sh.wait_exit(LONG), 0);
    }

    for spin_us in [0, 40, 60, 80, 120] {
        run_case("dumb", b"sleep 0.05\ntouch m_F2\n", true, spin_us);
        run_case("dumb", b"touch m_F1\ntouch m_F2\n", false, spin_us);
    }
    // Also exercise the runtime-downgraded silent xterm path in the hot window.
    run_case("xterm-256color", b"sleep 0.05\ntouch m_F2\n", true, 60);
}
