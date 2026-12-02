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

/// Run a read-only helper and return its stdout when it exits 0 in time.
pub fn capture_program(cmd: &str, args: &[&str]) -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {cmd}: {e}"))?;
    let deadline = std::time::Instant::now() + CAPTURE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{cmd} did not answer within {CAPTURE_TIMEOUT:?}"));
            }
            Err(e) => return Err(format!("{cmd}: {e}")),
        }
    };
    if !status.success() {
        return Err(format!("{cmd} failed ({status})"));
    }
    let mut out = Vec::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.by_ref().take(1 << 20).read_to_end(&mut out);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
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
