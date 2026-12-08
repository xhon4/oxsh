//! The machine as `--doctor`, `--setup --dry-run` and `--uninstall` see it.
//!
//! Everything those commands read about the system goes through [`Sys`], so
//! tests can describe a machine (and stub `id`, `getent`, `sudo`...) without
//! touching the real one. [`RealSys`] is the only implementation that touches
//! the real system; it only ever reads.
//!
//! Programs are looked up on `PATH` and called with fixed arguments, never
//! through a shell. A program that hangs is killed after [`CAPTURE_TIMEOUT`].

use crate::setup::Meta;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a path is, symlinks followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A FIFO, socket, device...
    Other,
}

/// How long a read-only helper (`id`, `getent`, `dscl`, `rustc`) may run.
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

pub trait Sys {
    /// `lstat` plus "can I write it": the symlink itself, not its target.
    fn stat(&self, p: &Path) -> io::Result<Meta>;
    /// What the path is once symlinks are followed.
    fn kind(&self, p: &Path) -> io::Result<Kind>;
    /// `access(W_OK)` (follows symlinks).
    fn writable(&self, p: &Path) -> bool;
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf>;
    /// A regular file with an execute bit (symlinks followed).
    fn is_exec(&self, p: &Path) -> bool;
    fn read(&self, p: &Path) -> io::Result<Vec<u8>>;
    /// An executable regular file called `name` in a `PATH` directory.
    fn on_path(&self, name: &str) -> bool;
    /// Run `cmd args...` (looked up on `PATH`), return its stdout when it exits 0.
    fn capture(&self, cmd: &str, args: &[&str]) -> Result<String, String>;
    fn env(&self, key: &str) -> Option<String>;
    fn home(&self) -> Option<PathBuf>;
    fn config_dir(&self) -> Option<PathBuf>;
    fn temp_dirs(&self) -> Vec<PathBuf>;
    fn euid(&self) -> u32;
}

/// `true` for a regular file with an execute bit.
#[cfg(unix)]
pub fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
pub fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file())
}

/// Search `path_env` (colon separated; an empty entry is the current
/// directory) for an executable called `name`.
pub fn find_in_path(name: &str, path_env: &str) -> bool {
    if name.is_empty() || name.contains('/') {
        return false;
    }
    path_env.split(':').any(|dir| {
        let dir = if dir.is_empty() { "." } else { dir };
        is_executable(&Path::new(dir).join(name))
    })
}

/// Find `name` in the absolute, non-empty `PATH` entries only. An empty entry
/// means "the current directory" to `execvp`, and a relative one depends on
/// where oxsh was started: neither may decide which `id`/`getent`/`sudo` runs.
/// A name with a `/` is taken as it is (it must be absolute).
pub fn resolve_program(name: &str, path_env: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let p = Path::new(name);
        return (p.is_absolute() && is_executable(p)).then(|| p.to_path_buf());
    }
    path_env
        .split(':')
        .filter(|d| d.starts_with('/'))
        .map(|d| Path::new(d).join(name))
        .find(|p| is_executable(p))
}

/// The most stdout `capture_program` accepts. More is an ERROR, never a cut:
/// a safety decision must not be made on a prefix of an answer.
pub const CAPTURE_LIMIT: usize = 32 << 20;

/// How long, after the helper has exited, we wait for its stdout to reach EOF.
/// A helper that left a background process holding the pipe is an error.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// `sudo` for the real machine: found only in the absolute `PATH` entries,
/// like every other helper. When it is not there the returned path does not
/// exist, so running it fails with "cannot run sudo: No such file".
pub fn sudo_program() -> std::ffi::OsString {
    sudo_in(&std::env::var("PATH").unwrap_or_default())
}

fn sudo_in(path_env: &str) -> std::ffi::OsString {
    resolve_program("sudo", path_env)
        .map(PathBuf::into_os_string)
        .unwrap_or_else(|| "/nonexistent/sudo-not-on-an-absolute-PATH-entry".into())
}

/// Run a read-only helper and return its COMPLETE stdout when it exits 0 in
/// time. Anything else is an `Err`: a failure, a timeout, output longer than
/// [`CAPTURE_LIMIT`], or a helper that leaves a process holding its stdout.
///
/// The helper starts in `/` and with `RUSTUP_AUTO_INSTALL=0`: a rustup shim
/// (`rustc --version`) otherwise reads `rust-toolchain.toml` from the current
/// directory and may download and install a toolchain, which a read-only check
/// must never cause. It runs in its own process group, which is killed when it
/// times out. stdout is drained by a thread while we wait, so a helper that
/// prints more than a pipe buffer neither stalls nor gets killed.
pub fn capture_program(cmd: &str, args: &[&str]) -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let path_env = std::env::var("PATH").unwrap_or_default();
    let program =
        resolve_program(cmd, &path_env).ok_or_else(|| format!("cannot run {cmd}: not found"))?;
    let mut command = Command::new(&program);
    command
        .args(args)
        .current_dir("/")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot run {cmd}: {e}"))?;
    let mut so = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = std::sync::mpsc::channel::<(Vec<u8>, bool)>();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut too_long = false;
        let mut buf = [0u8; 8192];
        loop {
            match so.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) if too_long => {} // keep draining so the helper never blocks
                Ok(n) => {
                    if kept.len() + n <= CAPTURE_LIMIT {
                        kept.extend_from_slice(&buf[..n]);
                    } else {
                        // remember it, and drop what we have: never a prefix
                        too_long = true;
                        kept.clear();
                    }
                }
            }
        }
        let _ = tx.send((kept, too_long));
    });
    let kill_group = |child: &mut std::process::Child| {
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            // SAFETY: plain syscall; the child is not reaped yet, so its pid
            // (= its process group id) cannot belong to anybody else.
            unsafe {
                kill(-(child.id() as i32), 9);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let deadline = std::time::Instant::now() + CAPTURE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                kill_group(&mut child);
                return Err(format!("{cmd} did not answer within {CAPTURE_TIMEOUT:?}"));
            }
            Err(e) => return Err(format!("{cmd}: {e}")),
        }
    };
    if !status.success() {
        return Err(format!("{cmd} failed ({status})"));
    }
    match rx.recv_timeout(DRAIN_GRACE) {
        Ok((_, true)) => Err(format!(
            "{cmd} printed more than {} MiB; the answer is not used",
            CAPTURE_LIMIT >> 20
        )),
        Ok((out, false)) => Ok(String::from_utf8_lossy(&out).into_owned()),
        Err(_) => Err(format!(
            "{cmd} left a process running that keeps its output open"
        )),
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn helpers_start_in_the_root_directory_with_no_rustup_auto_install() {
        let out =
            capture_program("/bin/sh", &["-c", "pwd; echo \"$RUSTUP_AUTO_INSTALL\""]).unwrap();
        assert_eq!(out, "/\n0\n");
    }

    #[test]
    fn a_helper_with_a_lot_of_output_is_neither_stalled_nor_killed() {
        let t = std::time::Instant::now();
        // 3 MB: well past a pipe buffer, well under the limit: returned whole
        let out =
            capture_program("/bin/sh", &["-c", "head -c 3000000 /dev/zero | tr '\\0' x"]).unwrap();
        assert_eq!(out.len(), 3_000_000);
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    }

    /// R2-B1: more than the limit is an error, never a prefix, whatever byte
    /// the cut would have fallen on.
    #[test]
    fn output_over_the_limit_is_an_error_not_a_prefix() {
        let n = CAPTURE_LIMIT + 1;
        for script in [
            // one byte over: the cut would be inside the last line
            format!("head -c {n} /dev/zero | tr '\\0' x"),
            // exactly at a line end: 64-byte lines, 1 extra full line over the limit
            format!(
                "yes 0123456789012345678901234567890123456789012345678901234567890123 | head -c {}",
                (CAPTURE_LIMIT / 65 + 1) * 65
            ),
        ] {
            let r = capture_program("/bin/sh", &["-c", &script]);
            let e = r.expect_err("a cut answer must not be returned");
            assert!(e.contains("more than"), "{e}");
        }
        // exactly the limit is still fine
        let ok = capture_program(
            "/bin/sh",
            &[
                "-c",
                &format!("head -c {CAPTURE_LIMIT} /dev/zero | tr '\\0' x"),
            ],
        );
        assert_eq!(ok.unwrap().len(), CAPTURE_LIMIT);
    }

    /// R2-N1: a helper that exits but leaves a process holding stdout.
    #[test]
    fn a_helper_that_leaves_a_background_process_is_an_error_not_a_hang() {
        let t = std::time::Instant::now();
        let r = capture_program("/bin/sh", &["-c", "echo hi; sleep 30 &"]);
        assert!(r.is_err(), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    }

    /// A hung helper is killed with its whole process group: the background
    /// process it started does not survive it.
    #[test]
    fn a_hung_helper_and_its_children_are_killed_after_the_timeout() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("child.pid");
        let script = format!("sleep 60 & echo $! > '{}'; sleep 60", pidfile.display());
        let t = std::time::Instant::now();
        let r = capture_program("/bin/sh", &["-c", &script]);
        assert!(r.is_err());
        assert!(t.elapsed() < Duration::from_secs(9), "{:?}", t.elapsed());
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // signal 0 only asks "does it exist"; give the kernel a moment to reap
        let gone = (0..50).any(|_| {
            // SAFETY: signal 0 sends nothing.
            let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|st| st.contains(") Z"));
            let alive = unsafe { kill(pid, 0) } == 0 && !zombie;
            if alive {
                std::thread::sleep(Duration::from_millis(40));
            }
            !alive
        });
        assert!(
            gone,
            "the helper's background process {pid} is still running"
        );
    }

    #[test]
    fn failing_and_missing_helpers_are_errors() {
        assert!(capture_program("/bin/sh", &["-c", "exit 3"]).is_err());
        assert!(capture_program("/nonexistent/prog", &[]).is_err());
        assert!(capture_program("relative/prog", &[]).is_err());
    }

    #[test]
    fn sudo_is_resolved_like_every_other_helper() {
        // never the bare name (which execvp would look up in "" or ".")
        assert!(Path::new(&sudo_program()).is_absolute());
        // an empty or relative PATH entry never leads to a `sudo`
        for p in ["", ":", ".", ":.:rel/bin", "./"] {
            assert_eq!(
                Path::new(&sudo_in(p)),
                Path::new("/nonexistent/sudo-not-on-an-absolute-PATH-entry"),
                "{p:?}"
            );
        }
    }

    #[test]
    fn programs_are_found_only_in_absolute_path_entries() {
        let d = tempfile::tempdir().unwrap();
        let tool = d.path().join("mytool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let abs = d.path().to_string_lossy().into_owned();
        assert_eq!(resolve_program("mytool", &abs), Some(tool.clone()));
        assert_eq!(resolve_program("mytool", &format!("::{abs}")), Some(tool));
        // an empty entry (the current directory) and a relative one are skipped
        for p in ["", ":", "relative/bin", ".", "bin:"] {
            assert_eq!(resolve_program("sh_not_here_xyz", p), None, "{p:?}");
        }
        // a relative entry that DOES lead to the tool from the current
        // directory (cwd -> up to / -> down to the tool) must not be searched
        let up = "../".repeat(std::env::current_dir().unwrap().components().count());
        let rel = format!("{up}{}", abs.trim_start_matches('/'));
        assert!(is_executable(&Path::new(&rel).join("mytool")), "{rel}");
        assert_eq!(resolve_program("mytool", &rel), None);
        assert_eq!(resolve_program("mytool", &format!("./{rel}:")), None);
        assert_eq!(resolve_program("", &abs), None);
        assert_eq!(resolve_program("../x", &abs), None);
    }
}

/// The real machine (read-only).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct RealSys;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Sys for RealSys {
    fn stat(&self, p: &Path) -> io::Result<Meta> {
        crate::setup::sys_stat(p)
    }
    fn kind(&self, p: &Path) -> io::Result<Kind> {
        let m = std::fs::metadata(p)?;
        Ok(if m.is_file() {
            Kind::File
        } else if m.is_dir() {
            Kind::Dir
        } else {
            Kind::Other
        })
    }
    fn writable(&self, p: &Path) -> bool {
        crate::setup::sys_writable(p)
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        p.canonicalize()
    }
    fn read(&self, p: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(p)
    }
    fn is_exec(&self, p: &Path) -> bool {
        is_executable(p)
    }
    fn on_path(&self, name: &str) -> bool {
        find_in_path(name, &std::env::var("PATH").unwrap_or_default())
    }
    fn capture(&self, cmd: &str, args: &[&str]) -> Result<String, String> {
        capture_program(cmd, args)
    }
    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
    fn home(&self) -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.canonicalize().unwrap_or(h))
    }
    fn config_dir(&self) -> Option<PathBuf> {
        dirs::config_dir()
    }
    fn temp_dirs(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = ["/tmp", "/var/tmp", "/dev/shm"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let t = std::env::temp_dir();
        if let Ok(c) = t.canonicalize() {
            v.push(c);
        }
        v.push(t);
        v
    }
    fn euid(&self) -> u32 {
        crate::setup::sys_euid()
    }
}

/// A described machine for tests.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Default)]
    pub struct FakeSys {
        pub metas: BTreeMap<PathBuf, Meta>,
        pub kinds: BTreeMap<PathBuf, Kind>,
        pub writable: BTreeSet<PathBuf>,
        /// With `real_fs`: paths that are reported as not writable.
        pub not_writable: BTreeSet<PathBuf>,
        pub canon: BTreeMap<PathBuf, PathBuf>,
        pub files: BTreeMap<PathBuf, Vec<u8>>,
        pub on_path: BTreeSet<String>,
        pub execs: BTreeSet<PathBuf>,
        /// `cmd` -> answer (the full argv joined by a space is tried first).
        pub programs: BTreeMap<String, Result<String, String>>,
        pub env: BTreeMap<String, String>,
        pub home: Option<PathBuf>,
        pub config_dir: Option<PathBuf>,
        pub temps: Vec<PathBuf>,
        pub euid: u32,
        pub calls: RefCell<Vec<String>>,
        /// File-system questions go to the real file system (for tests that
        /// use a temporary directory); everything else stays described.
        pub real_fs: bool,
    }

    impl FakeSys {
        /// A directory chain owned by root, every element not writable by me.
        pub fn root_dir(&mut self, p: &str) {
            self.metas.insert(
                PathBuf::from(p),
                Meta {
                    uid: 0,
                    mode: 0o755,
                    is_dir: true,
                    is_file: false,
                    writable_by_me: false,
                },
            );
            self.kinds.insert(PathBuf::from(p), Kind::Dir);
        }
        pub fn root_file(&mut self, p: &str, mode: u32) {
            self.metas.insert(
                PathBuf::from(p),
                Meta {
                    uid: 0,
                    mode,
                    is_dir: false,
                    is_file: true,
                    writable_by_me: false,
                },
            );
            self.kinds.insert(PathBuf::from(p), Kind::File);
            self.canon.insert(PathBuf::from(p), PathBuf::from(p));
        }
        pub fn user_file(&mut self, p: &str) {
            self.metas.insert(
                PathBuf::from(p),
                Meta {
                    uid: 1000,
                    mode: 0o755,
                    is_dir: false,
                    is_file: true,
                    writable_by_me: true,
                },
            );
            self.kinds.insert(PathBuf::from(p), Kind::File);
            self.canon.insert(PathBuf::from(p), PathBuf::from(p));
        }
    }

    impl Sys for FakeSys {
        fn stat(&self, p: &Path) -> io::Result<Meta> {
            if self.real_fs {
                return crate::setup::sys_stat(p);
            }
            self.metas
                .get(p)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
        fn kind(&self, p: &Path) -> io::Result<Kind> {
            if self.real_fs {
                return RealSys.kind(p);
            }
            self.kinds
                .get(p)
                .copied()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
        fn writable(&self, p: &Path) -> bool {
            if self.real_fs {
                return !self.not_writable.contains(p) && crate::setup::sys_writable(p);
            }
            self.writable.contains(p)
        }
        fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
            if self.real_fs {
                return p.canonicalize();
            }
            self.canon
                .get(p)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
        fn read(&self, p: &Path) -> io::Result<Vec<u8>> {
            if self.real_fs {
                return std::fs::read(p);
            }
            self.files
                .get(p)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
        fn is_exec(&self, p: &Path) -> bool {
            if self.real_fs {
                return is_executable(p);
            }
            self.execs.contains(p)
        }
        fn on_path(&self, name: &str) -> bool {
            self.on_path.contains(name)
        }
        fn capture(&self, cmd: &str, args: &[&str]) -> Result<String, String> {
            let full = format!("{cmd} {}", args.join(" "));
            self.calls.borrow_mut().push(full.clone());
            self.programs
                .get(&full)
                .or_else(|| self.programs.get(cmd))
                .cloned()
                .unwrap_or_else(|| Err(format!("cannot run {cmd}: not found")))
        }
        fn env(&self, key: &str) -> Option<String> {
            self.env.get(key).cloned()
        }
        fn home(&self) -> Option<PathBuf> {
            self.home.clone()
        }
        fn config_dir(&self) -> Option<PathBuf> {
            self.config_dir.clone()
        }
        fn temp_dirs(&self) -> Vec<PathBuf> {
            self.temps.clone()
        }
        fn euid(&self) -> u32 {
            self.euid
        }
    }
}
