//! Interactive Ctrl-C regression tests, driven through a pseudo-terminal.
//!
//! The terminal's line discipline turns a `^C` byte into SIGINT for the whole
//! foreground process group, which includes the shell itself. These tests make
//! the PTY slave oxsh's controlling terminal (setsid + TIOCSCTTY) so that path
//! is exercised for real. Linux-only: the ioctl request number is platform
//! specific and CI for other platforms does not exist yet (#27).
#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname_r(fd: i32, buf: *mut u8, len: usize) -> i32;
    fn setsid() -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

const O_RDWR: i32 = 0o2;
const O_NOCTTY: i32 = 0o400;
const TIOCSCTTY: u64 = 0x540E;

struct Session {
    child: Child,
    master: File,
    output: Arc<Mutex<Vec<u8>>>,
    home: tempfile::TempDir,
}

impl Session {
    fn start() -> Session {
        let home = tempfile::tempdir().expect("temp HOME");
        // SAFETY: plain libc PTY calls; every return value is checked.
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
            .env("TERM", "xterm")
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
        let (mut reader, mut responder) =
            (master.try_clone().unwrap(), master.try_clone().unwrap());
        let sink = Arc::clone(&output);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                // Behave like a terminal: answer cursor-position queries, which
                // reedline issues before drawing every prompt.
                let queries = buf[..n].windows(4).filter(|w| w == b"\x1b[6n").count();
                for _ in 0..queries {
                    let _ = responder.write_all(b"\x1b[1;1R");
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Session {
            child,
            master,
            output,
            home,
        }
    }

    fn dir(&self) -> &std::path::Path {
        self.home.path()
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to pty");
    }

    /// Wait until `needle` appears in the output; return how long it took.
    fn wait_for(&mut self, needle: &str, timeout: Duration) -> Duration {
        let start = Instant::now();
        loop {
            if String::from_utf8_lossy(&self.output.lock().unwrap()).contains(needle) {
                return start.elapsed();
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("oxsh exited ({status}) while waiting for {needle:?}");
            }
            if start.elapsed() >= timeout {
                let out = String::from_utf8_lossy(&self.output.lock().unwrap()).to_string();
                let tail: String = out
                    .chars()
                    .rev()
                    .take(600)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                panic!("timed out waiting for {needle:?}; output tail: {tail:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Run a command whose output contains `marker` while the typed (echoed)
    /// line does not, because the marker is assembled from quoted parts.
    fn run_marked(&mut self, cmd: &str, marker: &str) -> Duration {
        self.send(format!("{cmd}\r").as_bytes());
        self.wait_for(marker, Duration::from_secs(10))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn ctrl_c_stops_foreground_command_but_not_the_shell() {
    let mut sh = Session::start();
    sh.run_marked("echo READY\"_\"1", "READY_1");

    sh.send(b"sleep 5\r");
    std::thread::sleep(Duration::from_millis(500));
    sh.send(b"\x03");

    // The shell must survive, `sleep` must be gone well before its 5 s, and
    // the status of a SIGINT-killed command is 128 + 2.
    let took = sh.run_marked("echo STATUS\"_\"$?", "STATUS_130");
    assert!(
        took < Duration::from_secs(3),
        "sleep was not interrupted ({took:?})"
    );
    assert!(
        sh.child.try_wait().unwrap().is_none(),
        "oxsh died on Ctrl-C"
    );
}

#[test]
fn ctrl_c_at_empty_prompt_keeps_the_shell() {
    let mut sh = Session::start();
    sh.run_marked("echo READY\"_\"1", "READY_1");
    sh.send(b"\x03");
    // Give reedline time to redraw the prompt: input typed while it is between
    // two read_line calls can be swallowed (seen on main too, unrelated to signals).
    std::thread::sleep(Duration::from_millis(500));
    sh.run_marked("echo ALIVE\"_\"1", "ALIVE_1");
}

#[test]
fn ctrl_c_abandons_loops_and_the_rest_of_the_line() {
    let mut sh = Session::start();
    sh.run_marked("echo READY\"_\"1", "READY_1");

    sh.send(b"while true; do sleep 1; done\r");
    std::thread::sleep(Duration::from_millis(500));
    sh.send(b"\x03");
    let took = sh.run_marked("echo LOOP\"_\"$?", "LOOP_130");
    assert!(
        took < Duration::from_secs(3),
        "while loop kept running ({took:?})"
    );

    sh.send(b"sleep 5; echo SHOULD\"_\"NOT\"_\"RUN\r");
    std::thread::sleep(Duration::from_millis(500));
    sh.send(b"\x03");
    sh.run_marked("echo AFTER\"_\"1", "AFTER_1");
    let out = String::from_utf8_lossy(&sh.output.lock().unwrap()).to_string();
    assert!(
        !out.contains("SHOULD_NOT_RUN"),
        "commands after ^C on the same line still ran"
    );
}

/// Ctrl-C while a command substitution runs must abort the whole command:
/// the outer command never runs with the truncated expansion, and `$?` is
/// 130. Covers the main path, a pure assignment and a loop body.
#[test]
fn ctrl_c_during_command_substitution_aborts_the_command() {
    let mut sh = Session::start();
    sh.run_marked("echo READY\"_\"2", "READY_2");

    sh.send(b"/bin/echo RAN\"_\"[$(sleep 3)]\r");
    std::thread::sleep(Duration::from_millis(500));
    sh.send(b"\x03");
    sh.run_marked("echo SUBST\"_\"$?", "SUBST_130");

    sh.send(b"X=\"$(sleep 3)\"\r");
    std::thread::sleep(Duration::from_millis(500));
    sh.send(b"\x03");
    sh.run_marked("echo ASSIGN\"_\"$?", "ASSIGN_130");

    sh.send(b"for i in 1 2; do /bin/echo BODY\"_\"RAN$(sleep 3); done\r");
    std::thread::sleep(Duration::from_millis(500));
    sh.send(b"\x03");
    sh.run_marked("echo BODY\"_\"$?", "BODY_130");

    let out = String::from_utf8_lossy(&sh.output.lock().unwrap()).to_string();
    assert!(
        !out.contains("RAN_["),
        "outer command ran after ^C interrupted its $(...)"
    );
    assert!(
        !out.contains("BODY_RAN"),
        "loop body command ran after ^C interrupted its $(...)"
    );
}

/// Interrupt one `$(...)` of a line, then check what the rest of the line did.
fn interrupt(sh: &mut Session, line: &str) {
    sh.send(format!("{line}\r").as_bytes());
    std::thread::sleep(Duration::from_millis(500));
    sh.send(b"\x03");
}

/// Ctrl-C during a substitution abandons the whole line (spec decisions 6 and
/// 12, invariant I4): assignments are not committed, an env-prefixed command
/// and later substitutions never run, and alias bodies abort the same way.
#[test]
fn ctrl_c_in_a_substitution_commits_nothing() {
    let mut sh = Session::start();
    sh.run_marked("X=old; echo READY\"_\"3", "READY_3");

    // `X=$(slow)` keeps the old value (intentional difference: bash commits "").
    interrupt(&mut sh, "X=$(sleep 5)");
    sh.run_marked("echo KEPT\"_\"[$X]\"_\"$?", "KEPT_[old]_130");

    // An env-prefix whose value is interrupted does not run its command.
    interrupt(&mut sh, "Y=$(sleep 5) touch prefixed");
    sh.run_marked("test -e prefixed; echo PREFIX\"_\"$?", "PREFIX_1");

    // Substitutions after the interrupted one do not run.
    interrupt(&mut sh, "/bin/echo $(sleep 5) $(touch later)");
    sh.run_marked("test -e later; echo LATER\"_\"$?", "LATER_1");

    // Nor does the rest of the line after an interrupted alias body.
    sh.run_marked(
        "alias slow='/bin/echo $(sleep 5)'; echo ALIAS\"_\"SET",
        "ALIAS_SET",
    );
    interrupt(&mut sh, "slow; touch after_alias");
    sh.run_marked("test -e after_alias; echo ALIASED\"_\"$?", "ALIASED_1");
}

/// The fixture of `tests/corpus` (`basic-v1`, plus `zz` for `basic-v1+zz`),
/// created in the session's directory before anything is typed.
fn pty_fixture(dir: &std::path::Path, kind: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    for (f, c) in [
        ("a.txt", "DATA\n"),
        ("b.txt", ""),
        ("b.log", "x\n"),
        (".hidden", ""),
    ] {
        std::fs::write(dir.join(f), c).unwrap();
    }
    if kind == "basic-v1+zz" {
        std::fs::write(dir.join("zz"), "#!/bin/sh\nsleep 3\n").unwrap();
        std::fs::set_permissions(dir.join("zz"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Run one PTY corpus case; return its problems.
fn run_pty_case(c: &serde_json::Value) -> Vec<String> {
    let mut sh = Session::start();
    pty_fixture(sh.dir(), c["fixture"].as_str().unwrap_or("basic-v1"));
    sh.run_marked("echo READY\"_\"P", "READY_P");
    let steps = c["steps"].as_array().cloned().unwrap_or_default();
    // The last `type` step is the refuter's status probe; it is replaced by a
    // marked one so the typed echo cannot match.
    let probe_at = steps
        .iter()
        .rposition(|s| s[0] == "type" && s[1].as_str().is_some_and(|t| t.contains("MARK")));
    for (i, st) in steps.iter().enumerate() {
        if Some(i) == probe_at {
            break;
        }
        match st[0].as_str() {
            Some("type") => sh.send(format!("{}\r", st[1].as_str().unwrap_or("")).as_bytes()),
            Some("wait") => {
                std::thread::sleep(Duration::from_secs_f64(st[1].as_f64().unwrap_or(0.5)))
            }
            Some("ctrl_c") => sh.send(b"\x03"),
            other => panic!("{}: unknown step {other:?}", c["id"]),
        }
    }
    sh.run_marked("/bin/echo MA\"\"RK st=$? X=[$X] END", "MARK st=");
    sh.wait_for(" END", Duration::from_secs(5));
    let out = String::from_utf8_lossy(&sh.output.lock().unwrap()).to_string();
    let line: String = out
        .rsplit("MARK st=")
        .next()
        .unwrap_or("")
        .chars()
        .take_while(|c| *c != '\r' && *c != '\n')
        .collect();
    let e = &c["expect"];
    let mut bad = Vec::new();
    if let Some(want) = e["after_status"].as_i64()
        && !line.starts_with(&format!("{want} "))
    {
        bad.push(format!("status line {line:?}, want {want}"));
    }
    for s in e["after_stdout_contains"].as_array().into_iter().flatten() {
        let s = s.as_str().unwrap_or("");
        if !line.contains(s) {
            bad.push(format!("status line {line:?} lacks {s:?}"));
        }
    }
    for f in e["files_absent"].as_array().into_iter().flatten() {
        let f = f.as_str().unwrap_or("");
        if sh.dir().join(f).exists() {
            bad.push(format!("unexpected file {f}"));
        }
    }
    if let Some(m) = e["file_equals"].as_object() {
        for (f, want) in m {
            let got = std::fs::read_to_string(sh.dir().join(f)).ok();
            if got.as_deref() != want.as_str() {
                bad.push(format!("{f}={got:?} != {want}"));
            }
        }
    }
    let known = [
        "after_status",
        "after_stdout_contains",
        "files_absent",
        "file_equals",
    ];
    if let Some(m) = e.as_object() {
        for k in m.keys().filter(|k| !known.contains(&k.as_str())) {
            bad.push(format!("unsupported expect key {k}"));
        }
    }
    bad
}

/// Ctrl-C cases from `tests/corpus/pty/*.jsonl` (the refuter's PR-A round-1
/// cases): ^C during a `$(...)` commits nothing on the line (D12, I4).
#[test]
fn pty_corpus() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus/pty");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    let mut failures = Vec::new();
    let mut n = 0;
    for f in &files {
        for line in std::fs::read_to_string(f).unwrap().lines() {
            if line.trim().is_empty() {
                continue;
            }
            let c: serde_json::Value = serde_json::from_str(line).unwrap();
            n += 1;
            let p = run_pty_case(&c);
            if !p.is_empty() {
                failures.push(format!("{}: {}", c["id"], p.join("; ")));
            }
        }
    }
    eprintln!("pty corpus: {n} cases, {} failed", failures.len());
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
