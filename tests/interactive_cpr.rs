//! PTY integration tests for issue #48: interactive `oxsh` must not exit when
//! the terminal does not answer `ESC[6n]` (Cursor Position Report).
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

#[derive(Clone, Copy)]
enum CprMode {
    /// Never answer ESC[6n] (dumb terminal / serial / CI PTY).
    Silent,
    /// Answer every ESC[6n] immediately with ESC[1;1R (normal terminal).
    Answer,
    /// Answer ESC[6n] only after `delay` (arrives after the probe has timed out).
    Late(Duration),
    /// Send garbage bytes instead of a valid CPR reply.
    Garbage,
}

struct PtySession {
    child: Child,
    master: File,
    output: Arc<Mutex<Vec<u8>>>,
    _home: tempfile::TempDir,
}

impl PtySession {
    fn start(mode: CprMode, term: &str, timeout_ms: Option<&str>) -> PtySession {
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
        if let Some(ms) = timeout_ms {
            cmd.env("OXSH_CPR_TIMEOUT_MS", ms);
        }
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
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let queries = buf[..n].windows(4).filter(|w| w == b"\x1b[6n").count();
                if queries > 0 {
                    match mode {
                        CprMode::Silent => {}
                        CprMode::Answer => {
                            let mut w = responder.try_clone().unwrap();
                            for _ in 0..queries {
                                let _ = w.write_all(b"\x1b[1;1R");
                            }
                        }
                        CprMode::Garbage => {
                            let mut w = responder.try_clone().unwrap();
                            let _ = w.write_all(b"\x1b[0;0R\x1b[bad");
                        }
                        CprMode::Late(delay) => {
                            let mut w = responder.try_clone().unwrap();
                            std::thread::spawn(move || {
                                std::thread::sleep(delay);
                                let _ = w.write_all(b"\x1b[1;1R");
                            });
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
            _home: home,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to pty");
    }

    fn wait_for(&self, needle: &str, timeout: Duration) {
        let start = Instant::now();
        loop {
            {
                let out = self.output.lock().unwrap();
                if String::from_utf8_lossy(&out).contains(needle) {
                    return;
                }
            }
            if start.elapsed() > timeout {
                let out = self.output.lock().unwrap();
                let tail = String::from_utf8_lossy(&out).to_string();
                panic!("timed out waiting for {needle:?}; output={tail:?}");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> i32 {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status.code().unwrap_or(-1);
            }
            if start.elapsed() > timeout {
                let out = self.output.lock().unwrap();
                let tail = String::from_utf8_lossy(&out).to_string();
                panic!("timed out waiting for exit; output={tail:?}");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn output_text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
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
    let mut sh = PtySession::start(CprMode::Silent, "xterm-256color", Some("80"));
    sh.wait_for("oxsh> ", Duration::from_secs(3));
    assert!(
        sh.child.try_wait().unwrap().is_none(),
        "oxsh exited prematurely on non-answering terminal"
    );

    sh.send(b"echo CPR\"_\"OK\n");
    sh.wait_for("CPR_OK", Duration::from_secs(3));

    sh.send(b"exit 3\n");
    let code = sh.wait_exit(Duration::from_secs(3));
    assert_eq!(
        code,
        3,
        "exit 3 should exit with status 3; out={:?}",
        sh.output_text()
    );
    assert!(
        !sh.output_text().contains("input error"),
        "unexpected input error: {:?}",
        sh.output_text()
    );
}

#[test]
fn term_dumb_skips_cpr_probe_entirely() {
    let mut sh = PtySession::start(CprMode::Silent, "dumb", Some("500"));
    sh.wait_for("oxsh> ", Duration::from_secs(2));
    assert!(
        !sh.output_text().contains("\x1b[6n"),
        "TERM=dumb must not emit ESC[6n]: {:?}",
        sh.output_text()
    );

    sh.send(b"echo DUMB\"_\"OK\n");
    sh.wait_for("DUMB_OK", Duration::from_secs(3));
    sh.send(b"exit 5\n");
    assert_eq!(sh.wait_exit(Duration::from_secs(3)), 5);
}

#[test]
fn late_cpr_reply_is_absorbed_and_does_not_corrupt_command() {
    // Probe times out at 60 ms; terminal sends ESC[1;1R at 160 ms.
    let mut sh = PtySession::start(
        CprMode::Late(Duration::from_millis(160)),
        "xterm-256color",
        Some("60"),
    );
    sh.wait_for("oxsh> ", Duration::from_secs(3));
    // Wait until after the late CPR reply has arrived on the PTY.
    std::thread::sleep(Duration::from_millis(220));

    sh.send(b"echo LATE\"_\"OK\n");
    sh.wait_for("LATE_OK", Duration::from_secs(3));
    sh.send(b"exit 0\n");
    assert_eq!(sh.wait_exit(Duration::from_secs(3)), 0);
}

#[test]
fn garbage_cpr_reply_falls_back_cleanly() {
    let mut sh = PtySession::start(CprMode::Garbage, "xterm-256color", Some("80"));
    sh.wait_for("oxsh> ", Duration::from_secs(3));
    // Send a newline first to flush any garbage bytes buffered during the probe,
    // then run a clean command.
    sh.send(b"\necho GARBAGE\"_\"OK\n");
    sh.wait_for("GARBAGE_OK", Duration::from_secs(3));
    sh.send(b"exit 4\n");
    assert_eq!(sh.wait_exit(Duration::from_secs(3)), 4);
}

#[test]
fn answering_terminal_keeps_normal_reedline_behavior_and_exit_code() {
    let mut sh = PtySession::start(CprMode::Answer, "xterm-256color", Some("200"));
    std::thread::sleep(Duration::from_millis(150));
    sh.send(b"echo REED\"_\"OK\r");
    sh.wait_for("REED_OK", Duration::from_secs(5));
    sh.send(b"exit 7\r");
    assert_eq!(sh.wait_exit(Duration::from_secs(5)), 7);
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
