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

/// Register the binary in the shells file, through sudo, if (and only if) the
/// path policy allows it. Idempotent.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn register_login_shell(env: &Env<'_>) -> Result<Registered, SetupError> {
    use std::io::Write;
    use std::process::{Command, Stdio};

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
        return Ok(Registered::AlreadyThere);
    }

    // `tee -a` appends at the very end: without a final newline the path
    // would be glued to the last entry and corrupt it.
    let mut payload = String::new();
    if !content.is_empty() && !content.ends_with(b"\n") {
        payload.push('\n');
    }
    payload.push_str(line);
    payload.push('\n');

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
        Ok(after) if contains_line(&after, line) => Ok(Registered::Added),
        _ => Err(SetupError::NotVerified(env.shells_file.to_path_buf())),
    }
}

/// Single-quote `s` for a POSIX shell.
fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The shell to go back to: `$SHELL` when it is a sane absolute path that is
/// not oxsh itself, else `/bin/bash`.
fn previous_shell(shell_env: Option<&str>) -> String {
    match shell_env {
        Some(s)
            if s.starts_with('/')
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                && Path::new(s).file_name() != Some(OsStr::new("oxsh")) =>
        {
            s.to_string()
        }
        _ => "/bin/bash".to_string(),
    }
}

/// The "try first, then chsh, and how to get back" text.
fn next_steps(binary: &Path, shell_env: Option<&str>) -> String {
    let bin = sh_quote(&binary.to_string_lossy());
    let prev = sh_quote(&previous_shell(shell_env));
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
  (or, as root: usermod -s {prev} YOUR_USER; or: su -s {prev} YOUR_USER)
"
    )
}

/// Help printed when registration is refused or fails.
fn refusal_help(binary: Option<&Path>) -> String {
    let install = match binary {
        Some(b) => format!(
            "  sudo install -m 755 {} /usr/local/bin/oxsh && /usr/local/bin/oxsh --setup\n",
            sh_quote(&b.to_string_lossy())
        ),
        None => "  sudo install -m 755 /path/to/oxsh /usr/local/bin/oxsh && /usr/local/bin/oxsh --setup\n".into(),
    };
    format!(
        "\
oxsh works without being a login shell: just run `oxsh` from your current shell.
To register it as a login shell, install the binary where only root can write
(check that /usr/local/bin is not owned by your user) and run --setup from there:
{install}"
    )
}

/// Full first-time setup: config, then platform registration. Returns the
/// process exit status (0 only if every step succeeded).
pub fn run_setup() -> i32 {
    println!("oxsh {} — first-time setup", env!("CARGO_PKG_VERSION"));
    println!();
    platform_setup()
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

    pub fn stat(p: &Path) -> std::io::Result<Meta> {
        let m = std::fs::symlink_metadata(p)?;
        let c = CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
        // SAFETY: `c` is a valid NUL-terminated string that outlives the call.
        let writable = unsafe { access(c.as_ptr(), W_OK) } == 0;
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
    let env = Env {
        binary: binary.clone(),
        shells_file: Path::new(SHELLS_FILE),
        sudo: OsStr::new("sudo"),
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
            let show = match e {
                SetupError::BinaryGone(_) => None,
                _ => binary.as_deref().ok(),
            };
            eprint!("{}", refusal_help(show));
        }
    }
    println!();

    if !ok {
        eprintln!("Setup incomplete: see the [!!] message(s) above. The exit status is non-zero.");
        return 1;
    }
    if let Ok(b) = &binary {
        print!("{}", next_steps(b, std::env::var("SHELL").ok().as_deref()));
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
            check(
                "/usr/local/bin",
                &[("/usr/local/bin", meta(0, 0o755, true))]
            ),
            Err(Refusal::NotRegular("/usr/local/bin".into()))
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
        let r = check_shell_path(&sh, None, &[], &sys::stat);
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
            register_login_shell(&Env {
                binary: bin,
                shells_file: &self.shells,
                sudo: self.sudo.as_os_str(),
                home: Some("/home/u".into()),
                temp_dirs: vec!["/tmp".into()],
                stat: &st,
            })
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
        let t = next_steps(Path::new("/usr/local/bin/oxsh"), Some("/usr/bin/zsh"));
        assert!(t.contains("chsh -s /usr/local/bin/oxsh"));
        assert!(t.contains("oxsh script.sh"));
        assert!(t.contains("usage errors"));
        assert!(t.contains("chsh -s /usr/bin/zsh"));
        assert!(t.contains("Try oxsh before"));
        // $SHELL being oxsh or odd falls back to bash.
        assert!(
            next_steps(
                Path::new("/usr/local/bin/oxsh"),
                Some("/usr/local/bin/oxsh")
            )
            .contains("chsh -s /bin/bash")
        );
        assert_eq!(previous_shell(Some("zsh")), "/bin/bash");
        assert_eq!(previous_shell(Some("/bin/z sh")), "/bin/bash");
        assert_eq!(previous_shell(None), "/bin/bash");
        assert_eq!(sh_quote("/a b/o'x"), "'/a b/o'\\''x'");
    }
}
