//! First-time setup: `oxsh --setup` (config + login-shell registration).
//!
//! Safety model (PR-I1, plan §2/§3, spec `pr-i1-spec.md`): `/etc/shells` is
//! shared by every account and a login shell that disappears locks its user
//! out, so registration is fail-closed:
//!
//! - only the canonical path of the running binary, and only when every
//!   element from `/` to the file is a real file/directory owned by root, not
//!   world-writable and not writable by the invoking user (see
//!   [`check_shell_path`]);
//! - the running program must be oxsh itself (named `oxsh*`): started through a
//!   loader (`ld.so ./oxsh`) or a wrapper, `current_exe()` is that program;
//! - paths with whitespace or control characters (a newline would inject a
//!   second `/etc/shells` line) are refused;
//! - any failure (no `/etc/shells`, sudo missing or denied, the line not there
//!   afterwards) is an error: [`run_setup`] returns a non-zero status and never
//!   prints "Setup complete!" or a `chsh` suggestion for it.
//!
//! Nothing here runs `chsh`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The system-wide list of valid login shells.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const SHELLS_FILE: &str = "/etc/shells";

/// What the path policy needs to know about one path element.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub struct Meta {
    pub uid: u32,
    pub mode: u32,
    /// A real directory (a symlink is neither a file nor a directory here).
    pub is_dir: bool,
    /// A real regular file.
    pub is_file: bool,
    /// The invoking user can write it (`access(W_OK)`).
    pub writable_by_me: bool,
}

/// Why a path may not be registered as a login shell.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub enum Refusal {
    NotAbsolute,
    NotCanonical,
    NotUtf8,
    BadChars,
    /// The running program is not oxsh (a dynamic loader, valgrind, qemu...).
    NotOxsh(String),
    Temp(PathBuf),
    Home(PathBuf),
    Stat(PathBuf, String),
    NotRegular(PathBuf),
    NotExecutable,
    NotRootOwned(PathBuf),
    WorldWritable(PathBuf),
    UserWritable(PathBuf),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotAbsolute => write!(f, "the path of the binary is not absolute"),
            Refusal::NotCanonical => write!(f, "the path contains '.' or '..' components"),
            Refusal::NotUtf8 => write!(f, "the path is not valid UTF-8"),
            Refusal::BadChars => write!(
                f,
                "the path contains whitespace or control characters (a newline would add a second line to /etc/shells)"
            ),
            Refusal::NotOxsh(name) => write!(
                f,
                "the running program is '{name}', not oxsh (was oxsh started through a loader such as ld.so, or a wrapper such as valgrind or qemu?)"
            ),
            Refusal::Temp(d) => write!(
                f,
                "it is inside a temporary directory ({}), which can be wiped on reboot and then nobody could log in",
                d.display()
            ),
            Refusal::Home(d) => write!(
                f,
                "it is inside your home directory ({}): you can modify or delete it (rm, cargo uninstall), and /etc/shells is shared by every account",
                d.display()
            ),
            Refusal::Stat(p, e) => write!(f, "cannot inspect {}: {e}", p.display()),
            Refusal::NotRegular(p) => write!(
                f,
                "{} is not a regular file or directory (a symlink?)",
                p.display()
            ),
            Refusal::NotExecutable => write!(f, "the file is not executable"),
            Refusal::NotRootOwned(p) => write!(f, "{} is not owned by root", p.display()),
            Refusal::WorldWritable(p) => write!(f, "{} is writable by every user", p.display()),
            Refusal::UserWritable(p) => write!(f, "{} can be modified by your user", p.display()),
        }
    }
}

/// The login-shell path policy (pure: all facts come through `stat`).
///
/// `path` must be the canonical path. See the module docs for the rules.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn check_shell_path(
    path: &Path,
    home: Option<&Path>,
    temp_dirs: &[PathBuf],
    stat: &dyn Fn(&Path) -> std::io::Result<Meta>,
) -> Result<(), Refusal> {
    if !path.is_absolute() {
        return Err(Refusal::NotAbsolute);
    }
    let text = path.to_str().ok_or(Refusal::NotUtf8)?;
    if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Refusal::BadChars);
    }
    // `Path::components` hides interior `.` and `//`, so look at the text.
    if text
        .split('/')
        .skip(1)
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        && text != "/"
    {
        return Err(Refusal::NotCanonical);
    }
    // The policy judges the running program: it must be oxsh itself. Started
    // as `ld-linux-x86-64.so.2 ./oxsh`, `current_exe()` is the loader, which
    // passes every ownership check and must never become somebody's shell.
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !name.starts_with("oxsh") {
        return Err(Refusal::NotOxsh(name.to_string()));
    }
    for t in temp_dirs {
        if path.starts_with(t) {
            return Err(Refusal::Temp(t.clone()));
        }
    }
    if let Some(h) = home
        && h != Path::new("/")
        && path.starts_with(h)
    {
        return Err(Refusal::Home(h.to_path_buf()));
    }

    check_ownership_chain(path, stat)
}

#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
/// Every element from `/` to `path` is a real file/directory owned by root,
/// not writable by everyone or by the invoking user; the last one is an
/// executable file.
pub(crate) fn check_ownership_chain(
    path: &Path,
    stat: &dyn Fn(&Path) -> std::io::Result<Meta>,
) -> Result<(), Refusal> {
    let comps: Vec<_> = path.components().collect();
    let mut cur = PathBuf::new();
    for (i, c) in comps.iter().enumerate() {
        cur.push(c);
        let m = stat(&cur).map_err(|e| Refusal::Stat(cur.clone(), e.to_string()))?;
        let last = i + 1 == comps.len();
        if last {
            if !m.is_file {
                return Err(Refusal::NotRegular(cur));
            }
            if m.mode & 0o111 == 0 {
                return Err(Refusal::NotExecutable);
            }
        } else if !m.is_dir {
            return Err(Refusal::NotRegular(cur));
        }
        if m.uid != 0 {
            return Err(Refusal::NotRootOwned(cur));
        }
        if m.mode & 0o002 != 0 {
            return Err(Refusal::WorldWritable(cur));
        }
        if m.writable_by_me {
            return Err(Refusal::UserWritable(cur));
        }
    }
    Ok(())
}

/// Why `--setup` stopped.
#[derive(Debug)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub enum SetupError {
    Root,
    BinaryGone(String),
    Refused(Refusal),
    ShellsMissing(PathBuf),
    ShellsUnreadable(PathBuf, String),
    SudoUnavailable(String),
    SudoDenied(String),
    NotVerified(PathBuf),
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetupError::Root => write!(
                f,
                "--setup must run as your normal user, not as root: it would write root's config and register the shell for the wrong account (nothing was changed)"
            ),
            SetupError::BinaryGone(e) => write!(
                f,
                "cannot find the running oxsh binary on disk ({e}); it was moved or deleted. Not registering it"
            ),
            SetupError::Refused(r) => {
                write!(f, "not registering this oxsh binary as a login shell: {r}")
            }
            SetupError::ShellsMissing(p) => write!(
                f,
                "{} does not exist; not registering (chsh would not accept oxsh without it)",
                p.display()
            ),
            SetupError::ShellsUnreadable(p, e) => {
                write!(f, "cannot read {}: {e}; not registering", p.display())
            }
            SetupError::SudoUnavailable(e) => write!(f, "cannot run sudo: {e}"),
            SetupError::SudoDenied(s) => write!(f, "sudo did not add oxsh to the shell list ({s})"),
            SetupError::NotVerified(p) => write!(
                f,
                "sudo reported success but the line is not in {}; treating it as a failure",
                p.display()
            ),
        }
    }
}

/// Result of a successful registration step.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub enum Registered {
    Added,
    AlreadyThere,
}

/// Everything the registration step reads from the machine (injectable, so
/// tests never touch the real `/etc/shells` or run the real `sudo`).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub struct Env<'a> {
    /// Canonical path of the running binary, or why there is none.
    pub binary: Result<PathBuf, String>,
    pub shells_file: &'a Path,
    pub sudo: &'a OsStr,
    pub home: Option<PathBuf>,
    pub temp_dirs: Vec<PathBuf>,
    pub stat: &'a dyn Fn(&Path) -> std::io::Result<Meta>,
}

/// `--setup` never runs as root.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn refuse_root(euid: u32) -> Result<(), SetupError> {
    if euid == 0 {
        Err(SetupError::Root)
    } else {
        Ok(())
    }
}

/// Canonical path of an executable (symlinks resolved), or a reason.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn canonical_binary(exe: std::io::Result<PathBuf>) -> Result<PathBuf, String> {
    let exe = exe.map_err(|e| e.to_string())?;
    exe.canonicalize()
        .map_err(|e| format!("{}: {e}", exe.display()))
}

fn contains_line(content: &[u8], line: &str) -> bool {
    String::from_utf8_lossy(content)
        .lines()
        .any(|l| l.trim() == line)
}

/// What registering the binary would do (decided without any side effect).
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub enum RegPlan {
    AlreadyThere,
    /// Append `payload` (the line, with a leading newline when the file does
    /// not end in one) to the shells file through `sudo tee -a`.
    Append {
        line: String,
        payload: String,
    },
}

/// Everything `--setup` checks before it would touch `/etc/shells`: the path
/// policy and the shells file. Read-only; `--setup --dry-run` prints this and
/// [`register_login_shell`] executes it, so the two cannot disagree.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn plan_registration(env: &Env<'_>) -> Result<RegPlan, SetupError> {
    let binary = env
        .binary
        .as_ref()
        .map_err(|e| SetupError::BinaryGone(e.clone()))?;
    check_shell_path(binary, env.home.as_deref(), &env.temp_dirs, env.stat)
        .map_err(SetupError::Refused)?;
    // check_shell_path guarantees valid UTF-8 without whitespace or control characters.
    let line = binary
        .to_str()
        .ok_or(SetupError::Refused(Refusal::NotUtf8))?;

    let content = match std::fs::read(env.shells_file) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(SetupError::ShellsMissing(env.shells_file.to_path_buf()));
        }
        Err(e) => {
            return Err(SetupError::ShellsUnreadable(
                env.shells_file.to_path_buf(),
                e.to_string(),
            ));
        }
    };
    if contains_line(&content, line) {
        return Ok(RegPlan::AlreadyThere);
    }

    // `tee -a` appends at the very end: without a final newline the path
    // would be glued to the last entry and corrupt it.
    let mut payload = String::new();
    if !content.is_empty() && !content.ends_with(b"\n") {
        payload.push('\n');
    }
    payload.push_str(line);
    payload.push('\n');
    Ok(RegPlan::Append {
        line: line.to_string(),
        payload,
    })
}

/// Register the binary in the shells file, through sudo, if (and only if) the
/// path policy allows it. Idempotent.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn register_login_shell(env: &Env<'_>) -> Result<Registered, SetupError> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let (line, payload) = match plan_registration(env)? {
        RegPlan::AlreadyThere => return Ok(Registered::AlreadyThere),
        RegPlan::Append { line, payload } => (line, payload),
    };

    let mut child = Command::new(env.sudo)
        .arg("tee")
        .arg("-a")
        .arg(env.shells_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| SetupError::SudoUnavailable(e.to_string()))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A failed write (sudo refused and exited) shows up in the exit status;
        // dropping `stdin` closes the pipe so `tee` can finish.
        let _ = stdin.write_all(payload.as_bytes());
    }
    let status = child
        .wait()
        .map_err(|e| SetupError::SudoUnavailable(e.to_string()))?;
    if !status.success() {
        return Err(SetupError::SudoDenied(status.to_string()));
    }

    // Trust, but verify: the line must really be there now.
    match std::fs::read(env.shells_file) {
        Ok(after) if contains_line(&after, &line) => Ok(Registered::Added),
        _ => Err(SetupError::NotVerified(env.shells_file.to_path_buf())),
    }
}

/// Single-quote `s` for a POSIX shell, only when it needs it.
fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c))
    {
        return s.to_string();
    }
    sh_quote_always(s)
}

/// Single-quote `s` for a POSIX shell, always (copy-paste commands).
pub(crate) fn sh_quote_always(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The platforms whose recovery and install advice differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub enum Os {
    Linux,
    MacOs,
}

impl Os {
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", test)),
        allow(dead_code)
    )]
    pub fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        }
    }

    /// The shell to fall back to when `$SHELL` says nothing usable.
    fn default_shell(self) -> &'static str {
        match self {
            Os::Linux => "/bin/bash",
            Os::MacOs => "/bin/zsh",
        }
    }
}

/// The shell to go back to: `$SHELL` when it is a sane absolute path that is
/// not oxsh itself, else the platform's stock shell.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub(crate) fn previous_shell(shell_env: Option<&str>, os: Os) -> String {
    match shell_env {
        Some(s)
            if s.starts_with('/')
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                && !Path::new(s)
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("oxsh")) =>
        {
            s.to_string()
        }
        _ => os.default_shell().to_string(),
    }
}

/// The "try first, then chsh, and how to get back" text.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
fn next_steps(binary: &Path, shell_env: Option<&str>, os: Os) -> String {
    let bin = sh_quote(&binary.to_string_lossy());
    let prev = sh_quote(&previous_shell(shell_env, os));
    let admin = match os {
        Os::Linux => {
            format!("  (or, as root: usermod -s {prev} YOUR_USER; or: su -s {prev} YOUR_USER)\n")
        }
        Os::MacOs => format!(
            "  (or, from an administrator account: sudo dscl . -create /Users/YOUR_USER UserShell {prev})\n"
        ),
    };
    format!(
        "\
Try oxsh before making it your login shell: run `oxsh` from your current shell,
or point a terminal profile at it. Nothing below is needed for that.

To make oxsh your login shell (optional, later):
  chsh -s {bin}

Before you do:
  - oxsh cannot run script files yet: `oxsh script.sh`, `oxsh -` and `#!/.../oxsh`
    are usage errors (exit status 2). Tools that run `$SHELL script` will fail;
    `oxsh -c '...'` and `oxsh -lc '...'` work.
  - Keep a second terminal (or an ssh session) logged in while you test a new
    login, so you can still fix things.

If login ever fails, switch back from another session or a rescue shell:
  chsh -s {prev}
{admin}"
    )
}

/// Directories oxsh can be installed to for a login shell, best first.
const INSTALL_DIRS: [&str; 2] = ["/usr/local/bin", "/opt/oxsh/bin"];

/// Everything the help text reads from the machine (injectable for tests).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub struct HelpCtx<'a> {
    /// Canonical path of the running binary, when it is known.
    pub binary: Option<&'a Path>,
    pub shells_file: &'a Path,
    pub os: Os,
    pub home: Option<&'a Path>,
    pub temp_dirs: &'a [PathBuf],
    /// `$PATH`, to find an oxsh that is already installed in a safe place.
    pub path_env: Option<&'a str>,
    pub stat: &'a dyn Fn(&Path) -> std::io::Result<Meta>,
}

#[derive(Debug, PartialEq, Eq)]
enum DirState {
    /// Exists, and root alone controls it and everything above it.
    Ready,
    /// Missing, but the nearest existing parent is controlled by root alone
    /// (`sudo mkdir -p` makes it).
    NeedsMkdir,
    /// Owned or writable by someone else than root (e.g. Intel Homebrew's
    /// `/usr/local`): a copy there would be refused too.
    Unsafe,
}

fn dir_state(dir: &Path, stat: &dyn Fn(&Path) -> std::io::Result<Meta>) -> DirState {
    let mut cur = PathBuf::new();
    let mut missing = false;
    for c in dir.components() {
        cur.push(c);
        if missing {
            continue;
        }
        match stat(&cur) {
            Ok(m) => {
                if !m.is_dir || m.uid != 0 || m.mode & 0o002 != 0 || m.writable_by_me {
                    return DirState::Unsafe;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing = true,
            Err(_) => return DirState::Unsafe,
        }
    }
    if missing {
        DirState::NeedsMkdir
    } else {
        DirState::Ready
    }
}

/// An `oxsh` on `$PATH` (other than the running one) that `--setup` would accept.
fn safe_install_on_path(cx: &HelpCtx<'_>) -> Option<PathBuf> {
    for dir in cx.path_env?.split(':') {
        if !dir.starts_with('/') {
            continue;
        }
        let Ok(real) = Path::new(dir).join("oxsh").canonicalize() else {
            continue;
        };
        if Some(real.as_path()) == cx.binary {
            continue;
        }
        if check_shell_path(&real, cx.home, cx.temp_dirs, cx.stat).is_ok() {
            return Some(real);
        }
    }
    None
}

/// Help for a binary the policy refused: where to put it so it is accepted.
pub(crate) fn refusal_help(cx: &HelpCtx<'_>) -> String {
    let mut out = String::from(
        "oxsh works without being a login shell: just run `oxsh` from your current shell.\n\
         To register it as a login shell, the binary must live where only root can write.\n",
    );
    if let Some(found) = safe_install_on_path(cx) {
        let f = sh_quote(&found.to_string_lossy());
        out.push_str(&format!(
            "A root-owned oxsh is already installed; run its setup instead:\n  {f} --setup\n"
        ));
        return out;
    }
    let src = cx
        .binary
        .and_then(|b| b.to_str())
        .map_or_else(|| "/path/to/oxsh".to_string(), sh_quote);
    let example = match cx.os {
        Os::MacOs => " (Intel Homebrew owns /usr/local)",
        Os::Linux => "",
    };
    let mut skipped = None;
    for dir in INSTALL_DIRS {
        match dir_state(Path::new(dir), cx.stat) {
            DirState::Unsafe => {
                skipped.get_or_insert(dir);
            }
            state => {
                let dest = format!("{dir}/oxsh");
                if let Some(d) = skipped {
                    out.push_str(&format!(
                        "{d} cannot be used here: it, or a directory above it, is owned by your user or writable by you{example}, so a binary there would be refused too.\n"
                    ));
                }
                if cx.binary == Some(Path::new(&dest)) {
                    out.push_str(&format!(
                        "The binary is already in {dir}; fix the problem named above instead of copying it.\n"
                    ));
                    return out;
                }
                let mkdir = if state == DirState::NeedsMkdir {
                    format!("sudo mkdir -p {dir} && ")
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "Copy it to a root-owned directory and run --setup from there:\n  {mkdir}sudo install -m 0755 {src} {dest} && {dest} --setup\n"
                ));
                if dir != INSTALL_DIRS[0] {
                    out.push_str(&format!(
                        "({dir} is not on your PATH by default; chsh takes the full path, and you can add it to PATH if you like.)\n"
                    ));
                }
                return out;
            }
        }
    }
    out.push_str(
        "No root-owned directory for programs was found on this machine (/usr/local/bin and /opt/oxsh/bin are both writable by you or by someone else than root); ask whoever administers it for one.\n",
    );
    out
}

/// The exact command that finishes registration by hand, for a path that
/// already passed the policy.
fn manual_command(binary: &str, shells: &Path, content: Option<&[u8]>, with_sudo: bool) -> String {
    // `tee -a` appends at the very end: without a final newline the path would
    // be glued to the last entry.
    let fmt = match content {
        Some(c) if !c.is_empty() && !c.ends_with(b"\n") => "'\\n%s\\n'",
        _ => "'%s\\n'",
    };
    format!(
        "printf {fmt} {} | {}tee -a {}",
        sh_quote_always(binary),
        if with_sudo { "sudo " } else { "" },
        sh_quote(&shells.to_string_lossy())
    )
}

/// What to do next for each kind of failure (each has its own, accurate text).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn error_help(e: &SetupError, cx: &HelpCtx<'_>) -> String {
    let shells = sh_quote(&cx.shells_file.to_string_lossy());
    let manual = |why: &str| {
        let bin = cx
            .binary
            .and_then(|b| b.to_str())
            .unwrap_or("/path/to/oxsh");
        let content = std::fs::read(cx.shells_file).ok();
        format!(
            "oxsh passed the safety checks, so you can finish this step by hand:\n  {}\n\
             {why}\
             Then run `oxsh --setup` again (it only checks that the line is there), or go on with `chsh`.\n\
             oxsh works without being a login shell: just run `oxsh` from your current shell.\n",
            manual_command(bin, cx.shells_file, content.as_deref(), true),
        )
    };
    match e {
        SetupError::Root => "Run it again as your normal user: oxsh --setup\n".to_string(),
        SetupError::BinaryGone(_) => "Run oxsh from the file that is installed on disk (not from a moved or deleted copy), then run --setup again.\n".to_string(),
        SetupError::Refused(Refusal::NotOxsh(_)) => {
            // An installed oxsh if there is one, else a directory this machine
            // would accept (not a hardcoded /usr/local/bin: on Intel Homebrew
            // that directory is yours and would be refused too).
            let example = safe_install_on_path(cx)
                .map(|p| sh_quote(&p.to_string_lossy()))
                .or_else(|| {
                    INSTALL_DIRS
                        .iter()
                        .find(|d| dir_state(Path::new(d), cx.stat) != DirState::Unsafe)
                        .map(|d| format!("{d}/oxsh"))
                })
                .unwrap_or_else(|| "/full/path/to/oxsh".to_string());
            format!(
                "Run the oxsh binary itself, not through a loader or wrapper, for example:\n  {example} --setup\n(oxsh works without being a login shell: just run `oxsh` from your current shell.)\n"
            )
        }
        SetupError::Refused(_) => refusal_help(cx),
        SetupError::ShellsMissing(_) => format!(
            "This system has no {shells}. Its `chsh` probably does not need one, so there may be nothing to register; oxsh works without being a login shell.\n\
             If you create {shells} yourself, list every shell that must stay valid (for example /bin/sh) and the full path of oxsh, one per line. Do not create it with oxsh alone.\n"
        ),
        SetupError::ShellsUnreadable(..) => format!(
            "Check the file and its permissions (ls -l {shells}), fix them, and run `oxsh --setup` again.\n"
        ),
        SetupError::SudoUnavailable(_) => {
            let bin = cx.binary.and_then(|b| b.to_str()).unwrap_or("/path/to/oxsh");
            let content = std::fs::read(cx.shells_file).ok();
            format!(
                "oxsh passed the safety checks, but sudo cannot run here. Install sudo, or finish this step by hand as root (without sudo):\n  {}\n\
                 Then run `oxsh --setup` again (it only checks that the line is there), or go on with `chsh`.\n\
                 oxsh works without being a login shell: just run `oxsh` from your current shell.\n",
                manual_command(bin, cx.shells_file, content.as_deref(), false),
            )
        }
        SetupError::SudoDenied(_) => manual(
            "If sudo asked for a password and you cancelled, run it again; if your account may not use sudo, ask an administrator to run it.\n",
        ),
        SetupError::NotVerified(_) => manual(
            "If the line still does not appear, /etc/shells may be generated or read-only on this system; edit its source instead.\n",
        ),
    }
}

/// For [`crate::sysenv::RealSys`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn sys_stat(p: &Path) -> std::io::Result<Meta> {
    sys::stat(p)
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn sys_writable(p: &Path) -> bool {
    sys::writable(p)
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn sys_euid() -> u32 {
    sys::euid()
}

/// Full first-time setup: config, then platform registration. Returns the
/// process exit status (0 only if every step succeeded).
pub fn run_setup() -> i32 {
    println!("oxsh {} — first-time setup", env!("CARGO_PKG_VERSION"));
    println!();
    platform_setup()
}

/// `oxsh --setup --dry-run`: what [`run_setup`] would do, printed; nothing is
/// written and `sudo` is never called. The exit status is the one the real run
/// would have (1 when a step would be refused or fail).
pub fn run_setup_dry_run() -> i32 {
    say!(
        "oxsh {} — first-time setup (dry run: nothing will be changed)",
        env!("CARGO_PKG_VERSION")
    );
    say!();
    platform_setup_dry_run()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    use super::Meta;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    unsafe extern "C" {
        fn geteuid() -> u32;
        fn access(path: *const std::ffi::c_char, mode: i32) -> i32;
    }
    const W_OK: i32 = 2;

    pub fn euid() -> u32 {
        // SAFETY: no arguments, no side effects.
        unsafe { geteuid() }
    }

    /// `access(path, W_OK)` (symlinks followed; `false` on a NUL in the path).
    pub fn writable(p: &Path) -> bool {
        let Ok(c) = CString::new(p.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c` is a valid NUL-terminated string that outlives the call.
        unsafe { access(c.as_ptr(), W_OK) == 0 }
    }

    pub fn stat(p: &Path) -> std::io::Result<Meta> {
        let m = std::fs::symlink_metadata(p)?;
        if p.as_os_str().as_bytes().contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "NUL in path",
            ));
        }
        let writable = writable(p);
        let ft = m.file_type();
        Ok(Meta {
            uid: m.uid(),
            mode: m.mode(),
            is_dir: ft.is_dir(),
            is_file: ft.is_file(),
            writable_by_me: writable,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_setup() -> i32 {
    // Root check first: nothing may be written for the wrong account.
    if let Err(e) = refuse_root(sys::euid()) {
        eprintln!("[!!] {e}");
        return 1;
    }

    // Step 1: config (independent of the shell registration).
    let config = crate::config::init_config(false);
    let mut ok = config.exit_code() == 0;
    println!();

    // Step 2: register in /etc/shells.
    let binary = canonical_binary(std::env::current_exe());
    let mut temp_dirs: Vec<PathBuf> = ["/tmp", "/var/tmp", "/dev/shm"]
        .iter()
        .map(PathBuf::from)
        .collect();
    let t = std::env::temp_dir();
    if let Ok(c) = t.canonicalize() {
        temp_dirs.push(c);
    }
    temp_dirs.push(t);
    let home = dirs::home_dir().map(|h| h.canonicalize().unwrap_or(h));
    let sudo_path = crate::sysenv::sudo_program();
    let env = Env {
        binary: binary.clone(),
        shells_file: Path::new(SHELLS_FILE),
        sudo: &sudo_path,
        home,
        temp_dirs,
        stat: &sys::stat,
    };
    if env.binary.is_ok() {
        println!("[..] Checking where oxsh is installed and whether {SHELLS_FILE} lists it...");
    }
    let registered = register_login_shell(&env);
    match &registered {
        Ok(Registered::AlreadyThere) => println!("[ok] oxsh already in {SHELLS_FILE}"),
        Ok(Registered::Added) => println!(
            "[ok] Added {} to {SHELLS_FILE}",
            binary.as_deref().unwrap_or(Path::new("oxsh")).display()
        ),
        Err(e) => {
            ok = false;
            eprintln!("[!!] {e}");
            eprintln!();
            let path_env = std::env::var("PATH").ok();
            let cx = HelpCtx {
                binary: binary.as_deref().ok(),
                shells_file: env.shells_file,
                os: Os::current(),
                home: env.home.as_deref(),
                temp_dirs: &env.temp_dirs,
                path_env: path_env.as_deref(),
                stat: env.stat,
            };
            eprint!("{}", error_help(e, &cx));
        }
    }
    println!();

    if !ok {
        eprintln!("Setup did not finish: see the [!!] message(s) above.");
        return 1;
    }
    if let Ok(b) = &binary {
        print!(
            "{}",
            next_steps(b, std::env::var("SHELL").ok().as_deref(), Os::current())
        );
        println!();
    }
    println!("Setup complete!");
    if let crate::config::ConfigOutcome::Written(p)
    | crate::config::ConfigOutcome::AlreadyExists(p) = config
    {
        println!("Edit {} to customize your shell.", p.display());
    }
    0
}

/// The read-only twin of [`platform_setup`]: the same checks in the same
/// order (shared plan functions), printed instead of executed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_setup_dry_run() -> i32 {
    use crate::config::InitPlan;
    if let Err(e) = refuse_root(sys::euid()) {
        sayerr!("[!!] {e}");
        sayerr!();
        sayerr!("(dry run: nothing was changed)");
        return 1;
    }

    // Step 1: config.
    let mut ok = true;
    match crate::config::plan_init_default() {
        InitPlan::Write { path, create_dir } => {
            if let Some(d) = create_dir {
                say!("[dry-run] would create the directory {}", d.display());
            }
            say!(
                "[dry-run] would write the default config to {}",
                path.display()
            );
        }
        InitPlan::KeepExisting(p) => {
            say!("[ok] config already exists: {} (left alone)", p.display());
        }
        InitPlan::Legacy { legacy, migrate } => {
            say!(
                "[ok] config already exists (legacy location): {} (left alone)",
                legacy.display()
            );
            say!(
                "     no new ~/.oxshrc would be written: it would hide it. To switch to the new location, copy it:"
            );
            say!("       {migrate}");
        }
        InitPlan::Blocked(why) => {
            ok = false;
            sayerr!("[!!] {why}");
        }
    }
    say!();

    // Step 2: registration plan.
    let binary = canonical_binary(std::env::current_exe());
    let sysenv = crate::sysenv::RealSys;
    let temp_dirs = crate::sysenv::Sys::temp_dirs(&sysenv);
    let home = crate::sysenv::Sys::home(&sysenv);
    let sudo_path = crate::sysenv::sudo_program();
    let env = Env {
        binary: binary.clone(),
        shells_file: Path::new(SHELLS_FILE),
        sudo: &sudo_path,
        home,
        temp_dirs,
        stat: &sys::stat,
    };
    if env.binary.is_ok() {
        say!("[..] Checking where oxsh is installed and whether {SHELLS_FILE} lists it...");
    }
    match plan_registration(&env) {
        Ok(RegPlan::AlreadyThere) => say!("[ok] oxsh already in {SHELLS_FILE} (nothing to do)"),
        Ok(RegPlan::Append { line, payload }) => {
            let content = std::fs::read(SHELLS_FILE).ok();
            say!("[dry-run] would add {line} to {SHELLS_FILE} by running, with sudo:");
            say!(
                "  {}",
                manual_command(&line, env.shells_file, content.as_deref(), true)
            );
            say!(
                "  (that is: sudo tee -a {SHELLS_FILE}, appending {} byte(s))",
                payload.len()
            );
        }
        Err(e) => {
            ok = false;
            sayerr!("[!!] {e}");
            sayerr!();
            let path_env = std::env::var("PATH").ok();
            let cx = HelpCtx {
                binary: binary.as_deref().ok(),
                shells_file: env.shells_file,
                os: Os::current(),
                home: env.home.as_deref(),
                temp_dirs: &env.temp_dirs,
                path_env: path_env.as_deref(),
                stat: env.stat,
            };
            sayerr_raw!("{}", error_help(&e, &cx));
        }
    }
    say!();
    say!(
        "`oxsh --setup` never runs `chsh`; only `oxsh --set-login-shell` does, after its checks and a confirmation."
    );
    say!("(dry run: nothing was changed, sudo was not called)");
    if ok {
        0
    } else {
        sayerr!(
            "A real `oxsh --setup` would stop at the [!!] message(s) above and exit with status 1."
        );
        1
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_setup_dry_run() -> i32 {
    eprintln!("[!!] --setup --dry-run is not supported on this platform.");
    1
}

#[cfg(windows)]
fn platform_setup() -> i32 {
    let config = crate::config::init_config(false);
    println!();
    let binary = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("oxsh.exe"));
    let bin_dir = binary.parent().unwrap_or(&binary);

    println!("[..] Checking PATH...");
    if let Ok(path) = std::env::var("PATH") {
        let bin_str = bin_dir.to_string_lossy();
        if path.split(';').any(|p| p == bin_str.as_ref()) {
            println!("[ok] {} already in PATH", bin_str);
            return config.exit_code();
        }
    }
    println!("To add oxsh to your PATH permanently, run in PowerShell (as admin):");
    println!(
        "  [Environment]::SetEnvironmentVariable('PATH', $env:PATH + ';{}', 'User')",
        bin_dir.display()
    );
    config.exit_code()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform_setup() -> i32 {
    let config = crate::config::init_config(false);
    eprintln!(
        "[!!] Login-shell registration is not supported on this platform; only the config step ran."
    );
    config.exit_code().max(1)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    fn meta(uid: u32, mode: u32, dir: bool) -> Meta {
        Meta {
            uid,
            mode,
            is_dir: dir,
            is_file: !dir,
            writable_by_me: false,
        }
    }

    /// A stat that says: every ancestor of `bin` is a root-owned 0755 dir and
    /// `bin` a root-owned 0755 file, except for the overrides.
    fn tree(bin: &str, overrides: &[(&str, Meta)]) -> impl Fn(&Path) -> std::io::Result<Meta> {
        let mut m: HashMap<PathBuf, Meta> = HashMap::new();
        let mut cur = PathBuf::new();
        let comps: Vec<_> = Path::new(bin).components().collect();
        for (i, c) in comps.iter().enumerate() {
            cur.push(c);
            m.insert(cur.clone(), meta(0, 0o755, i + 1 != comps.len()));
        }
        for (p, v) in overrides {
            m.insert(PathBuf::from(p), v.clone());
        }
        move |p: &Path| {
            m.get(p)
                .cloned()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
        }
    }

    fn check(bin: &str, overrides: &[(&str, Meta)]) -> Result<(), Refusal> {
        check_shell_path(
            Path::new(bin),
            Some(Path::new("/home/u")),
            &[PathBuf::from("/tmp"), PathBuf::from("/var/tmp")],
            &tree(bin, overrides),
        )
    }

    #[test]
    fn a_root_owned_system_path_is_accepted() {
        assert_eq!(check("/usr/local/bin/oxsh", &[]), Ok(()));
        assert_eq!(check("/opt/oxsh/bin/oxsh", &[]), Ok(()));
    }

    #[test]
    fn relative_paths_are_refused() {
        for p in ["oxsh", "./oxsh", "bin/oxsh", ""] {
            assert_eq!(check(p, &[]), Err(Refusal::NotAbsolute), "{p:?}");
        }
    }

    #[test]
    fn whitespace_and_control_characters_are_refused() {
        for p in [
            "/opt/my shell/oxsh",
            "/opt/x\n/bin/evil",
            "/opt/x\r/oxsh",
            "/opt/x\t/oxsh",
            "/opt/x\u{1b}[0m/oxsh",
            "/opt/x\u{0}y/oxsh",
        ] {
            assert_eq!(check(p, &[]), Err(Refusal::BadChars), "{p:?}");
        }
    }

    #[test]
    fn non_utf8_paths_are_refused() {
        use std::os::unix::ffi::OsStrExt;
        let p = Path::new(OsStr::from_bytes(b"/opt/\xff/oxsh"));
        let r = check_shell_path(p, None, &[], &tree("/opt/x/oxsh", &[]));
        assert_eq!(r, Err(Refusal::NotUtf8));
    }

    #[test]
    fn dot_components_are_refused() {
        assert_eq!(
            check("/usr/local/../local/bin/oxsh", &[]),
            Err(Refusal::NotCanonical)
        );
        assert_eq!(
            check("/usr/./local/bin/oxsh", &[]),
            Err(Refusal::NotCanonical)
        );
        assert_eq!(
            check("/usr//local/bin/oxsh", &[]),
            Err(Refusal::NotCanonical)
        );
        assert_eq!(
            check("/usr/local/bin/oxsh/", &[]),
            Err(Refusal::NotCanonical)
        );
    }

    #[test]
    fn temp_and_home_paths_are_refused_with_the_matching_reason() {
        assert_eq!(check("/tmp/x/oxsh", &[]), Err(Refusal::Temp("/tmp".into())));
        assert_eq!(
            check("/var/tmp/oxsh", &[]),
            Err(Refusal::Temp("/var/tmp".into()))
        );
        assert_eq!(
            check("/home/u/.cargo/bin/oxsh", &[]),
            Err(Refusal::Home("/home/u".into()))
        );
        // A neighbour of the home directory is not "inside" it.
        assert_eq!(check("/home/ubuntu-share/oxsh", &[]), Ok(()));
    }

    #[test]
    fn a_path_a_user_can_modify_is_refused() {
        let mut user_dir = meta(0, 0o755, true);
        user_dir.writable_by_me = true;
        assert_eq!(
            check("/usr/local/bin/oxsh", &[("/usr/local", user_dir.clone())]),
            Err(Refusal::UserWritable("/usr/local".into()))
        );
        let mut user_file = meta(0, 0o755, false);
        user_file.writable_by_me = true;
        assert_eq!(
            check("/usr/local/bin/oxsh", &[("/usr/local/bin/oxsh", user_file)]),
            Err(Refusal::UserWritable("/usr/local/bin/oxsh".into()))
        );
    }

    #[test]
    fn world_writable_and_non_root_owned_nodes_are_refused() {
        assert_eq!(
            check(
                "/usr/local/bin/oxsh",
                &[("/usr/local/bin", meta(0, 0o777, true))]
            ),
            Err(Refusal::WorldWritable("/usr/local/bin".into()))
        );
        assert_eq!(
            check(
                "/usr/local/bin/oxsh",
                &[("/usr/local/bin", meta(0, 0o1777, true))]
            ),
            Err(Refusal::WorldWritable("/usr/local/bin".into()))
        );
        assert_eq!(
            check(
                "/usr/local/bin/oxsh",
                &[("/usr/local/bin/oxsh", meta(1000, 0o755, false))]
            ),
            Err(Refusal::NotRootOwned("/usr/local/bin/oxsh".into()))
        );
        assert_eq!(
            check("/opt/oxsh", &[("/opt", meta(1000, 0o755, true))]),
            Err(Refusal::NotRootOwned("/opt".into()))
        );
    }

    #[test]
    fn a_group_writable_dir_the_user_is_not_in_is_accepted() {
        // Debian: /usr/local is root:staff 2775.
        assert_eq!(
            check(
                "/usr/local/bin/oxsh",
                &[("/usr/local", meta(0, 0o2775, true))]
            ),
            Ok(())
        );
    }

    #[test]
    fn symlinks_directories_and_non_executables_are_refused() {
        let link = Meta {
            uid: 0,
            mode: 0o777,
            is_dir: false,
            is_file: false,
            writable_by_me: false,
        };
        assert_eq!(
            check(
                "/usr/local/bin/oxsh",
                &[("/usr/local/bin/oxsh", link.clone())]
            ),
            Err(Refusal::NotRegular("/usr/local/bin/oxsh".into()))
        );
        assert_eq!(
            check("/usr/local/bin/oxsh", &[("/usr/local/bin", link)]),
            Err(Refusal::NotRegular("/usr/local/bin".into()))
        );
        assert_eq!(
            check(
                "/usr/local/bin/oxsh",
                &[("/usr/local/bin/oxsh", meta(0, 0o644, false))]
            ),
            Err(Refusal::NotExecutable)
        );
        assert_eq!(
            check("/opt/oxsh", &[("/opt/oxsh", meta(0, 0o755, true))]),
            Err(Refusal::NotRegular("/opt/oxsh".into()))
        );
    }

    #[test]
    fn a_missing_file_is_refused() {
        let r = check_shell_path(Path::new("/usr/local/bin/oxsh"), None, &[], &|_p: &Path| {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        assert!(matches!(r, Err(Refusal::Stat(..))), "{r:?}");
    }

    #[test]
    fn the_real_stat_refuses_a_binary_in_a_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("oxsh");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = bin.canonicalize().unwrap();
        // No textual hints: only the metadata walk can refuse it.
        let r = check_shell_path(&bin, None, &[], &sys::stat);
        assert!(
            matches!(
                r,
                Err(Refusal::NotRootOwned(_)
                    | Refusal::WorldWritable(_)
                    | Refusal::UserWritable(_))
            ),
            "{r:?}"
        );
    }

    #[test]
    fn the_real_stat_accepts_a_root_owned_system_binary() {
        // Exercises the production metadata/access(2) path on a path that is
        // root-owned from `/` down (skipped as root, where everything is writable).
        use std::os::unix::fs::MetadataExt;
        // Also skipped inside a user namespace (the bwrap jail), where the
        // host's root shows up as `nobody` and every system path is "not root-owned".
        let root_is_root = std::fs::metadata("/").is_ok_and(|m| m.uid() == 0);
        if sys::euid() == 0 || !root_is_root {
            return;
        }
        let Ok(sh) = Path::new("/bin/sh").canonicalize() else {
            return;
        };
        // The ownership walk only: the file is not named oxsh.
        let r = check_ownership_chain(&sh, &sys::stat);
        assert_eq!(r, Ok(()), "{}", sh.display());
    }

    // ── registration, with a stub sudo and a private shells file ──

    struct Fixture {
        dir: tempfile::TempDir,
        shells: PathBuf,
        sudo: PathBuf,
        log: PathBuf,
    }

    /// `sudo_body` is the part after the logging line; `$@` is `tee -a FILE`.
    fn fixture(shells: Option<&[u8]>, sudo_body: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let shells_path = dir.path().join("shells");
        if let Some(c) = shells {
            std::fs::write(&shells_path, c).unwrap();
        }
        let log = dir.path().join("sudo.log");
        let sudo = dir.path().join("sudo");
        std::fs::write(
            &sudo,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\n{sudo_body}\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fixture {
            dir,
            shells: shells_path,
            sudo,
            log,
        }
    }

    impl Fixture {
        fn run(&self, binary: Result<&str, &str>) -> Result<Registered, SetupError> {
            let bin = binary.map(PathBuf::from).map_err(String::from);
            let path = bin
                .clone()
                .unwrap_or_else(|_| PathBuf::from("/usr/local/bin/oxsh"));
            let st = tree(path.to_str().unwrap(), &[]);
            // The stub was written a moment ago. If another test thread forks
            // while its write handle is open, exec fails once with ETXTBSY
            // ("Text file busy", nothing was executed): retry, boundedly.
            let mut attempt = 0;
            loop {
                let r = register_login_shell(&Env {
                    binary: bin.clone(),
                    shells_file: &self.shells,
                    sudo: self.sudo.as_os_str(),
                    home: Some("/home/u".into()),
                    temp_dirs: vec!["/tmp".into()],
                    stat: &st,
                });
                match &r {
                    Err(SetupError::SudoUnavailable(m)) if m.contains("busy") && attempt < 50 => {
                        attempt += 1;
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    _ => return r,
                }
            }
        }
        fn shells(&self) -> String {
            std::fs::read_to_string(&self.shells).unwrap()
        }
        fn sudo_calls(&self) -> String {
            std::fs::read_to_string(&self.log).unwrap_or_default()
        }
        #[allow(dead_code)]
        fn keep(&self) -> &Path {
            self.dir.path()
        }
    }

    const TEE: &str = "exec \"$@\" >/dev/null";

    #[test]
    fn registration_appends_the_line_through_sudo() {
        let f = fixture(Some(b"/bin/sh\n/bin/bash\n"), TEE);
        assert_eq!(f.run(Ok("/usr/local/bin/oxsh")).unwrap(), Registered::Added);
        assert_eq!(f.shells(), "/bin/sh\n/bin/bash\n/usr/local/bin/oxsh\n");
        assert_eq!(f.sudo_calls(), format!("tee -a {}\n", f.shells.display()));
    }

    #[test]
    fn a_missing_final_newline_does_not_corrupt_the_last_entry() {
        let f = fixture(Some(b"/bin/sh\n/usr/bin/tmux"), TEE);
        assert_eq!(f.run(Ok("/usr/local/bin/oxsh")).unwrap(), Registered::Added);
        assert_eq!(f.shells(), "/bin/sh\n/usr/bin/tmux\n/usr/local/bin/oxsh\n");
    }

    #[test]
    fn an_existing_line_is_not_added_again_and_sudo_is_not_called() {
        let f = fixture(Some(b"/bin/sh\n  /usr/local/bin/oxsh  \n"), TEE);
        assert_eq!(
            f.run(Ok("/usr/local/bin/oxsh")).unwrap(),
            Registered::AlreadyThere
        );
        assert_eq!(f.sudo_calls(), "");
        // ... and running it twice stays idempotent.
        let f = fixture(Some(b"/bin/sh\n"), TEE);
        assert_eq!(f.run(Ok("/usr/local/bin/oxsh")).unwrap(), Registered::Added);
        assert_eq!(
            f.run(Ok("/usr/local/bin/oxsh")).unwrap(),
            Registered::AlreadyThere
        );
        assert_eq!(f.shells(), "/bin/sh\n/usr/local/bin/oxsh\n");
    }

    #[test]
    fn an_existing_line_does_not_excuse_an_unsafe_path() {
        let f = fixture(Some(b"/bin/sh\n/home/u/.cargo/bin/oxsh\n"), TEE);
        let r = f.run(Ok("/home/u/.cargo/bin/oxsh"));
        assert!(
            matches!(r, Err(SetupError::Refused(Refusal::Home(_)))),
            "{r:?}"
        );
        assert_eq!(f.sudo_calls(), "");
    }

    #[test]
    fn paths_that_could_inject_lines_never_reach_sudo() {
        for bad in [
            "/opt/x\n/bin/evil/oxsh",
            "/opt/my shell/oxsh",
            "/tmp/oxsh",
            "oxsh",
            "./oxsh",
        ] {
            let f = fixture(Some(b"/bin/sh\n"), TEE);
            let r = f.run(Ok(bad));
            assert!(matches!(r, Err(SetupError::Refused(_))), "{bad:?}: {r:?}");
            assert_eq!(f.shells(), "/bin/sh\n", "{bad:?}");
            assert_eq!(f.sudo_calls(), "", "{bad:?}");
        }
    }

    #[test]
    fn a_deleted_binary_is_refused() {
        let f = fixture(Some(b"/bin/sh\n"), TEE);
        let r = f.run(Err("/x/oxsh (deleted): No such file or directory"));
        assert!(matches!(r, Err(SetupError::BinaryGone(_))), "{r:?}");
        assert_eq!(f.sudo_calls(), "");
    }

    #[test]
    fn a_missing_or_unreadable_shells_file_is_an_error_not_a_silent_skip() {
        let f = fixture(None, TEE);
        assert!(matches!(
            f.run(Ok("/usr/local/bin/oxsh")),
            Err(SetupError::ShellsMissing(_))
        ));
        assert_eq!(f.sudo_calls(), "");
        let f = fixture(None, TEE);
        std::fs::create_dir(&f.shells).unwrap(); // reading a directory fails
        assert!(matches!(
            f.run(Ok("/usr/local/bin/oxsh")),
            Err(SetupError::ShellsUnreadable(..))
        ));
        assert_eq!(f.sudo_calls(), "");
    }

    #[test]
    fn sudo_denied_is_an_error_and_changes_nothing() {
        let f = fixture(Some(b"/bin/sh\n"), "exit 1");
        let r = f.run(Ok("/usr/local/bin/oxsh"));
        assert!(matches!(r, Err(SetupError::SudoDenied(_))), "{r:?}");
        assert_eq!(f.shells(), "/bin/sh\n");
    }

    #[test]
    fn a_missing_sudo_is_an_error() {
        let mut f = fixture(Some(b"/bin/sh\n"), TEE);
        f.sudo = f.dir.path().join("no-such-sudo");
        let r = f.run(Ok("/usr/local/bin/oxsh"));
        assert!(matches!(r, Err(SetupError::SudoUnavailable(_))), "{r:?}");
    }

    #[test]
    fn sudo_claiming_success_without_writing_is_caught() {
        let f = fixture(Some(b"/bin/sh\n"), "cat >/dev/null; exit 0");
        let r = f.run(Ok("/usr/local/bin/oxsh"));
        assert!(matches!(r, Err(SetupError::NotVerified(_))), "{r:?}");
        assert_eq!(f.shells(), "/bin/sh\n");
    }

    #[test]
    fn setup_refuses_to_run_as_root() {
        assert!(matches!(refuse_root(0), Err(SetupError::Root)));
        assert!(refuse_root(1000).is_ok());
    }

    #[test]
    fn symlinked_binaries_resolve_to_their_target() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("oxsh"), "x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(real.join("oxsh"), &link).unwrap();
        assert_eq!(
            canonical_binary(Ok(link.clone())).unwrap(),
            real.join("oxsh").canonicalize().unwrap()
        );
        // dangling: the target was deleted
        std::fs::remove_file(real.join("oxsh")).unwrap();
        assert!(canonical_binary(Ok(link)).is_err());
        assert!(canonical_binary(Err(std::io::Error::from(std::io::ErrorKind::NotFound))).is_err());
    }

    #[test]
    fn a_symlink_node_is_never_accepted_even_if_it_points_somewhere_safe() {
        // A root-owned symlink /usr/local/bin/oxsh -> ~/.cargo/bin/oxsh: the
        // canonical path is the target (refused as Home); the symlink itself,
        // if it were passed, is not a regular file.
        let link = Meta {
            uid: 0,
            mode: 0o777,
            is_dir: false,
            is_file: false,
            writable_by_me: false,
        };
        assert!(matches!(
            check("/usr/local/bin/oxsh", &[("/usr/local/bin/oxsh", link)]),
            Err(Refusal::NotRegular(_))
        ));
        assert_eq!(
            check("/home/u/.cargo/bin/oxsh", &[]),
            Err(Refusal::Home("/home/u".into()))
        );
    }

    #[test]
    fn next_steps_text_warns_about_scripts_and_explains_recovery() {
        let t = next_steps(
            Path::new("/usr/local/bin/oxsh"),
            Some("/usr/bin/zsh"),
            Os::Linux,
        );
        assert!(t.contains("chsh -s /usr/local/bin/oxsh"));
        assert!(t.contains("oxsh script.sh"));
        assert!(t.contains("usage errors"));
        assert!(t.contains("chsh -s /usr/bin/zsh"));
        assert!(t.contains("Try oxsh before"));
        // $SHELL being oxsh or odd falls back to the platform's stock shell.
        assert!(
            next_steps(
                Path::new("/usr/local/bin/oxsh"),
                Some("/usr/local/bin/oxsh"),
                Os::Linux
            )
            .contains("chsh -s /bin/bash")
        );
        assert_eq!(previous_shell(Some("zsh"), Os::Linux), "/bin/bash");
        assert_eq!(previous_shell(Some("/bin/z sh"), Os::Linux), "/bin/bash");
        assert_eq!(previous_shell(None, Os::Linux), "/bin/bash");
        assert_eq!(sh_quote("/a b/o'x"), "'/a b/o'\\''x'");
    }

    #[test]
    fn recovery_text_is_correct_for_the_platform() {
        let bin = Path::new("/usr/local/bin/oxsh");
        let linux = next_steps(bin, None, Os::Linux);
        assert!(linux.contains("chsh -s /bin/bash"), "{linux}");
        assert!(linux.contains("usermod -s /bin/bash"), "{linux}");
        assert!(!linux.contains("dscl"), "{linux}");

        let mac = next_steps(bin, None, Os::MacOs);
        assert!(mac.contains("chsh -s /bin/zsh"), "{mac}");
        assert!(
            mac.contains("dscl . -create /Users/YOUR_USER UserShell /bin/zsh"),
            "{mac}"
        );
        assert!(!mac.contains("usermod") && !mac.contains("su -s"), "{mac}");
        // A sane $SHELL still wins on macOS; oxsh itself never does.
        assert!(
            next_steps(bin, Some("/opt/homebrew/bin/fish"), Os::MacOs)
                .contains("chsh -s /opt/homebrew/bin/fish")
        );
        assert_eq!(
            previous_shell(Some("/usr/local/bin/oxsh"), Os::MacOs),
            "/bin/zsh"
        );
    }

    #[test]
    fn a_program_that_is_not_oxsh_is_refused_with_an_accurate_message() {
        for p in [
            "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
            "/lib64/ld-linux-x86-64.so.2",
            "/usr/lib/ld.so.1",
            "/usr/bin/valgrind",
            "/usr/bin/qemu-x86_64",
            "/usr/local/bin/bash",
            "/",
        ] {
            let r = check(p, &[]);
            assert!(matches!(r, Err(Refusal::NotOxsh(_))), "{p}: {r:?}");
        }
        let msg = check("/lib64/ld-linux-x86-64.so.2", &[])
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("ld-linux-x86-64.so.2") && msg.contains("not oxsh"),
            "{msg}"
        );
        // oxsh itself, versioned names and a .exe suffix are fine.
        for p in [
            "/usr/local/bin/oxsh",
            "/opt/oxsh/oxsh-0.3.0",
            "/opt/oxsh/oxsh.exe",
        ] {
            assert_eq!(check(p, &[]), Ok(()), "{p}");
        }
        // ... and it never reaches sudo.
        let f = fixture(Some(b"/bin/sh\n"), TEE);
        let r = f.run(Ok("/usr/lib/ld.so.1"));
        assert!(
            matches!(r, Err(SetupError::Refused(Refusal::NotOxsh(_)))),
            "{r:?}"
        );
        assert_eq!(f.sudo_calls(), "");
        assert_eq!(f.shells(), "/bin/sh\n");
    }

    // ── help text: every error kind has its own next step ──

    fn help_for(
        e: &SetupError,
        f: &Fixture,
        binary: &str,
        os: Os,
        path_env: Option<&str>,
    ) -> String {
        let st = tree(binary, &[]);
        let temp: Vec<PathBuf> = vec!["/nonexistent-tmp".into()];
        let cx = HelpCtx {
            binary: Some(Path::new(binary)),
            shells_file: &f.shells,
            os,
            home: Some(Path::new("/home/u")),
            temp_dirs: &temp,
            path_env,
            stat: &st,
        };
        error_help(e, &cx)
    }

    fn manual_line(f: &Fixture, binary: &str) -> String {
        format!(
            "printf '%s\\n' '{binary}' | sudo tee -a {}",
            f.shells.display()
        )
    }

    #[test]
    fn sudo_failures_on_a_safe_path_print_the_exact_manual_command() {
        // missing sudo, denied sudo, sudo "succeeding" without a write
        let cases: [(&str, bool); 3] = [
            ("exit 1", false),                 // denied
            ("cat >/dev/null; exit 0", false), // not verified
            ("exit 0", true),                  // unavailable (sudo path replaced below)
        ];
        for (body, missing) in cases {
            let mut f = fixture(Some(b"/bin/sh\n"), body);
            if missing {
                f.sudo = f.dir.path().join("no-such-sudo");
            }
            let e = f.run(Ok("/usr/local/bin/oxsh")).unwrap_err();
            let h = help_for(&e, &f, "/usr/local/bin/oxsh", Os::Linux, None);
            let line = manual_line(&f, "/usr/local/bin/oxsh");
            if missing {
                // no sudo: the same line without it, for a root shell
                let root_line = line.replace("| sudo tee", "| tee");
                assert!(h.contains(&root_line), "{e:?}\n{h}");
            } else {
                assert!(h.contains(&line), "{e:?}\n{h}");
            }
            // The wrong advice for this situation must not appear.
            assert!(!h.contains("install -m"), "{h}");
            assert!(!h.contains("/usr/local/bin/oxsh --setup &&"), "{h}");
            assert!(h.contains("oxsh --setup"), "{h}");
        }
    }

    #[test]
    fn the_manual_command_is_shell_quoted_and_survives_a_missing_final_newline() {
        let f = fixture(Some(b"/bin/sh\n/usr/bin/tmux"), "exit 1");
        let weird = "/opt/it's$(x)/oxsh";
        let c = manual_command(
            weird,
            &f.shells,
            std::fs::read(&f.shells).ok().as_deref(),
            true,
        );
        assert!(
            c.starts_with("printf '\\n%s\\n' '/opt/it'\\''s$(x)/oxsh' | sudo tee -a "),
            "{c}"
        );
        // Run it for real through /bin/sh against a private file: the file gets
        // exactly one new line and nothing is executed.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shells");
        std::fs::write(&file, "/bin/sh\n/usr/bin/tmux").unwrap();
        let cmd = manual_command(weird, &file, std::fs::read(&file).ok().as_deref(), false);
        let st = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd)
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(st.success());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "/bin/sh\n/usr/bin/tmux\n/opt/it's$(x)/oxsh\n"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        // With a final newline the plain form is used.
        let c = manual_command("/usr/local/bin/oxsh", &file, Some(b"x\n"), true);
        assert!(
            c.starts_with("printf '%s\\n' '/usr/local/bin/oxsh' | sudo tee -a "),
            "{c}"
        );
    }

    #[test]
    fn every_error_kind_gets_its_own_next_step() {
        let f = fixture(Some(b"/bin/sh\n"), TEE);
        let bin = "/usr/local/bin/oxsh";
        let mk = |e: SetupError| help_for(&e, &f, bin, Os::Linux, None);

        let missing = mk(SetupError::ShellsMissing(f.shells.clone()));
        assert!(
            missing.contains("no ") && missing.contains("Do not create it with oxsh alone"),
            "{missing}"
        );
        assert!(!missing.contains("tee -a"), "{missing}");
        assert!(!missing.contains("install -m"), "{missing}");

        let unreadable = mk(SetupError::ShellsUnreadable(
            f.shells.clone(),
            "denied".into(),
        ));
        assert!(unreadable.contains("ls -l"), "{unreadable}");
        assert!(!unreadable.contains("install -m"), "{unreadable}");

        let gone = mk(SetupError::BinaryGone("x".into()));
        assert!(gone.contains("moved or deleted"), "{gone}");
        assert!(!gone.contains("tee -a"), "{gone}");

        let root = mk(SetupError::Root);
        assert!(root.contains("normal user"), "{root}");

        let denied = mk(SetupError::SudoDenied("exit status: 1".into()));
        assert!(denied.contains("administrator"), "{denied}");
        let unavailable = mk(SetupError::SudoUnavailable("not found".into()));
        assert!(
            unavailable.contains("Install sudo") && unavailable.contains("as root"),
            "{unavailable}"
        );
        let nv = mk(SetupError::NotVerified(f.shells.clone()));
        assert!(nv.contains("generated or read-only"), "{nv}");

        let loader = mk(SetupError::Refused(Refusal::NotOxsh("ld.so".into())));
        assert!(loader.contains("not through a loader"), "{loader}");
        assert!(
            !loader.contains("install -m"),
            "a loader must never be installed as oxsh: {loader}"
        );

        // All of them are different texts.
        let all = [
            &missing,
            &unreadable,
            &gone,
            &root,
            &denied,
            &unavailable,
            &nv,
            &loader,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn a_refused_path_gets_an_install_command_for_a_directory_that_would_be_accepted() {
        let f = fixture(Some(b"/bin/sh\n"), TEE);
        let e = SetupError::Refused(Refusal::Home("/home/u".into()));
        // Normal Linux: /usr/local/bin is root-owned and /opt/oxsh does not exist.
        let user_bin = "/home/u/.cargo/bin/oxsh";
        let root_dir = |p: &str| {
            p == "/"
                || p == "/usr"
                || p == "/usr/local"
                || p == "/usr/local/bin"
                || p == "/opt"
                || p == "/opt/oxsh"
                || p == "/opt/oxsh/bin"
        };
        let stat_ok = move |p: &Path| -> std::io::Result<Meta> {
            if root_dir(&p.to_string_lossy()) {
                Ok(meta(0, 0o755, true))
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            }
        };
        let temp: Vec<PathBuf> = vec![];
        let cx = HelpCtx {
            binary: Some(Path::new(user_bin)),
            shells_file: &f.shells,
            os: Os::Linux,
            home: Some(Path::new("/home/u")),
            temp_dirs: &temp,
            path_env: None,
            stat: &stat_ok,
        };
        let h = error_help(&e, &cx);
        assert!(
            h.contains("sudo install -m 0755 /home/u/.cargo/bin/oxsh /usr/local/bin/oxsh && /usr/local/bin/oxsh --setup"),
            "{h}"
        );
        assert!(!h.contains("mkdir"), "{h}");

        // Intel Homebrew: /usr/local is owned by the user -> a copy to
        // /usr/local/bin would be refused again, so say so and use /opt/oxsh/bin.
        let stat_brew = move |p: &Path| -> std::io::Result<Meta> {
            let s = p.to_string_lossy();
            match s.as_ref() {
                "/" | "/opt" => Ok(meta(0, 0o755, true)),
                "/usr" => Ok(meta(0, 0o755, true)),
                "/usr/local" | "/usr/local/bin" => {
                    let mut m = meta(501, 0o755, true);
                    m.writable_by_me = true;
                    Ok(m)
                }
                _ => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            }
        };
        let cx = HelpCtx {
            binary: Some(Path::new("/opt/homebrew/bin/oxsh")),
            os: Os::MacOs,
            stat: &stat_brew,
            ..cx
        };
        let h = error_help(
            &SetupError::Refused(Refusal::UserWritable("/opt/homebrew".into())),
            &cx,
        );
        assert!(h.contains("/usr/local/bin cannot be used here"), "{h}");
        assert!(
            h.contains("sudo mkdir -p /opt/oxsh/bin && sudo install -m 0755 /opt/homebrew/bin/oxsh /opt/oxsh/bin/oxsh && /opt/oxsh/bin/oxsh --setup"),
            "{h}"
        );
        assert!(
            !h.contains("install -m 0755 /opt/homebrew/bin/oxsh /usr/local/bin"),
            "{h}"
        );

        // Nothing usable at all: no command to loop on.
        let stat_none = |p: &Path| -> std::io::Result<Meta> {
            let mut m = meta(501, 0o755, true);
            m.writable_by_me = true;
            let _ = p;
            Ok(m)
        };
        let cx = HelpCtx {
            stat: &stat_none,
            ..cx
        };
        let h = error_help(&e, &cx);
        assert!(h.contains("ask whoever administers"), "{h}");
        assert!(!h.contains("sudo install"), "{h}");
    }

    #[test]
    fn a_refused_path_that_is_already_in_a_safe_directory_is_not_told_to_copy_onto_itself() {
        let f = fixture(Some(b"/bin/sh\n"), TEE);
        let stat_ok = |p: &Path| -> std::io::Result<Meta> {
            match p.to_string_lossy().as_ref() {
                "/" | "/usr" | "/usr/local" | "/usr/local/bin" => Ok(meta(0, 0o755, true)),
                _ => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            }
        };
        let temp: Vec<PathBuf> = vec![];
        let cx = HelpCtx {
            binary: Some(Path::new("/usr/local/bin/oxsh")),
            shells_file: &f.shells,
            os: Os::Linux,
            home: None,
            temp_dirs: &temp,
            path_env: None,
            stat: &stat_ok,
        };
        let h = error_help(&SetupError::Refused(Refusal::NotExecutable), &cx);
        assert!(h.contains("already in /usr/local/bin"), "{h}");
        assert!(!h.contains("sudo install"), "{h}");
    }

    #[test]
    fn an_oxsh_that_is_already_installed_safely_on_path_is_pointed_out() {
        let f = fixture(Some(b"/bin/sh\n"), TEE);
        let d = tempfile::tempdir().unwrap();
        let bin_dir = d.path().join("bin");
        std::fs::create_dir(&bin_dir).unwrap();
        let installed = bin_dir.join("oxsh");
        std::fs::write(&installed, "x").unwrap();
        let real = installed.canonicalize().unwrap();
        // Injected stat: the whole tree looks root-owned and read-only.
        let st = |p: &Path| -> std::io::Result<Meta> {
            let is_dir = std::fs::symlink_metadata(p)?.is_dir();
            Ok(meta(0, 0o755, is_dir))
        };
        let temp: Vec<PathBuf> = vec!["/nonexistent-tmp".into()];
        let path_env = format!("relative/dir:{}:/usr/bin", bin_dir.display());
        let cx = HelpCtx {
            binary: Some(Path::new("/home/u/.cargo/bin/oxsh")),
            shells_file: &f.shells,
            os: Os::Linux,
            home: Some(Path::new("/home/u")),
            temp_dirs: &temp,
            path_env: Some(&path_env),
            stat: &st,
        };
        let h = error_help(&SetupError::Refused(Refusal::Home("/home/u".into())), &cx);
        assert!(
            h.contains(&format!("{} --setup", sh_quote(&real.to_string_lossy()))),
            "{h}"
        );
        assert!(!h.contains("sudo install"), "{h}");
    }

    // ── plan == real (I3, S2/S3/S6) ──────────────────────────────────
    fn plan_env<'a>(
        shells: &'a Path,
        stat: &'a dyn Fn(&Path) -> std::io::Result<Meta>,
        bin: &str,
    ) -> Env<'a> {
        Env {
            binary: Ok(PathBuf::from(bin)),
            shells_file: shells,
            sudo: OsStr::new("/nonexistent/sudo"),
            home: Some("/home/u".into()),
            temp_dirs: vec!["/tmp".into()],
            stat,
        }
    }

    #[test]
    fn the_plan_names_the_exact_bytes_and_changes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let shells = d.path().join("shells");
        let st = tree("/usr/local/bin/oxsh", &[]);
        for (content, payload) in [
            ("/bin/sh\n", "/usr/local/bin/oxsh\n"),
            ("/bin/sh", "\n/usr/local/bin/oxsh\n"),
            ("", "/usr/local/bin/oxsh\n"),
        ] {
            std::fs::write(&shells, content).unwrap();
            let env = plan_env(&shells, &st, "/usr/local/bin/oxsh");
            match plan_registration(&env) {
                Ok(RegPlan::Append { line, payload: got }) => {
                    assert_eq!(
                        (line.as_str(), got.as_str()),
                        ("/usr/local/bin/oxsh", payload)
                    );
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&shells).unwrap(), content);
        }
        // already there (also with trailing blanks and CRLF): nothing to do
        std::fs::write(&shells, "/bin/sh\r\n/usr/local/bin/oxsh  \r\n").unwrap();
        assert!(matches!(
            plan_registration(&plan_env(&shells, &st, "/usr/local/bin/oxsh")),
            Ok(RegPlan::AlreadyThere)
        ));
    }

    #[test]
    fn the_plan_refuses_exactly_what_the_real_run_refuses() {
        let d = tempfile::tempdir().unwrap();
        let shells = d.path().join("shells");
        let st = tree("/usr/local/bin/oxsh", &[]);
        let overrides = [("/home/u/bin", meta(1000, 0o755, true))];
        let user_owned = tree("/home/u/bin/oxsh", &overrides);
        // missing shells file, a directory as shells file, a user-owned binary
        type StatFn<'a> = &'a dyn Fn(&Path) -> std::io::Result<Meta>;
        let cases: Vec<(StatFn<'_>, &str, bool)> = vec![
            (&st, "/usr/local/bin/oxsh", false),
            (&user_owned, "/home/u/bin/oxsh", true),
        ];
        for (stat, bin, shells_exist) in cases {
            if shells_exist {
                std::fs::write(&shells, "/bin/sh\n").unwrap();
            } else {
                let _ = std::fs::remove_file(&shells);
            }
            let env = plan_env(&shells, stat, bin);
            let planned = plan_registration(&env).map(|_| ());
            let real = register_login_shell(&env).map(|_| ());
            assert!(planned.is_err(), "{bin}");
            // the real run never got as far as sudo: same error, no SudoUnavailable
            assert_eq!(format!("{planned:?}"), format!("{real:?}"), "{bin}");
        }
        let _ = std::fs::remove_file(&shells);
        std::fs::create_dir(&shells).unwrap();
        let env = plan_env(&shells, &st, "/usr/local/bin/oxsh");
        let planned = plan_registration(&env).map(|_| ());
        assert!(
            matches!(planned, Err(SetupError::ShellsUnreadable(..))),
            "{planned:?}"
        );
        assert_eq!(
            format!("{planned:?}"),
            format!("{:?}", register_login_shell(&env).map(|_| ()))
        );
    }
}
