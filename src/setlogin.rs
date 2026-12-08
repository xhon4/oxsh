//! `oxsh --set-login-shell [--dry-run] [--yes]` (spec `install/pr-i4-spec.md`, v2).
//!
//! Makes oxsh the login shell of the current user, but only after every check
//! passed and the user confirmed, and only by running a `chsh` found at a fixed
//! system location. Nothing else in oxsh runs `chsh`.
//!
//! Invariants:
//! - A1: `chsh` runs only after checks 1-8 all passed, only after an explicit
//!   confirmation on a terminal (or `--yes` on a terminal), and only as
//!   `/usr/bin/chsh` or `/bin/chsh` that passes the ownership policy.
//! - A2: every check fails closed (unknown = refuse).
//! - A3: the way back is printed before any change, and again after.
//! - A4: success is reported only if the account database, re-read after chsh,
//!   shows this binary.

use crate::doctor::esc;
use crate::setup::{
    HelpCtx, Os, check_ownership_chain, check_shell_path, refusal_help, sh_quote_always,
};
use crate::sysenv::{Kind, Sys};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SHELLS_FILE: &str = "/etc/shells";
/// The only places `chsh` is looked for, in this order. Never `PATH`.
pub const CHSH_LOCATIONS: [&str; 2] = ["/usr/bin/chsh", "/bin/chsh"];
pub const PROBE_TEXT: &str = "oxsh-login-probe";
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opts {
    pub dry_run: bool,
    pub yes: bool,
}

/// What the probe of the binary as a login shell saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    /// `None` when the process was killed by a signal.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Starts things: the probe of the binary, and `chsh` itself.
pub trait Exec {
    /// Run `<binary> -lc 'echo -n oxsh-login-probe'` from `/`, bounded.
    fn probe(&self, binary: &Path) -> Result<ProbeResult, String>;
    /// Run `<chsh> -s <shell>` with the terminal inherited; its exit code.
    fn chsh(&self, chsh: &Path, shell: &str) -> Result<i32, String>;
}

#[derive(Debug)]
pub struct Refused {
    pub why: String,
    pub help: Vec<String>,
}

fn refuse(why: impl Into<String>, help: &[&str]) -> Refused {
    Refused {
        why: why.into(),
        help: help.iter().map(|s| s.to_string()).collect(),
    }
}

/// Everything the run needs, decided before anything changes.
#[derive(Debug)]
pub struct Plan {
    pub binary: PathBuf,
    pub user: String,
    /// The login shell in the account database now.
    pub previous: String,
    /// `previous` is this binary (same path or same file).
    pub already: bool,
    pub chsh: PathBuf,
}

/// A file's content split into trimmed lines, ignoring `#` comments.
fn listed_lines(content: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(content)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

/// Read `/etc/shells` (a FIFO would block: look first).
fn read_shells(sys: &dyn Sys, shells_file: &Path) -> Result<Vec<String>, Refused> {
    let sf = shells_file.display();
    match sys.stat(shells_file) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(refuse(
                format!("{sf} does not exist, so no shell can be a login shell"),
                &["ask an administrator to create it, then run `oxsh --setup --dry-run`"],
            ));
        }
        Err(e) => {
            return Err(refuse(
                format!("cannot inspect {sf}: {e}"),
                &["fix the problem above, then run `oxsh --set-login-shell` again"],
            ));
        }
    }
    if sys.kind(shells_file).is_ok_and(|k| k == Kind::Other) {
        return Err(refuse(
            format!("{sf} is not a regular file; oxsh will not read it"),
            &["fix /etc/shells, then run `oxsh --set-login-shell` again"],
        ));
    }
    if !sys.kind(shells_file).is_ok_and(|k| k == Kind::File) {
        return Err(refuse(
            format!("{sf} is not a regular file; oxsh will not read it"),
            &["fix /etc/shells, then run `oxsh --set-login-shell` again"],
        ));
    }
    let bytes = sys.read(shells_file).map_err(|e| {
        refuse(
            format!("cannot read {sf}: {e}"),
            &["fix its permissions, then run `oxsh --set-login-shell` again"],
        )
    })?;
    Ok(listed_lines(&bytes))
}

fn same_file(sys: &dyn Sys, a: &Path, b: &Path) -> bool {
    a == b
        || match (sys.canonicalize(a), sys.canonicalize(b)) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        }
}

fn base_is_oxsh(p: &str) -> bool {
    Path::new(p)
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("oxsh"))
}

/// The fixed-location `chsh` that passes the ownership policy.
fn find_chsh(sys: &dyn Sys) -> Result<PathBuf, Refused> {
    let stat = |p: &Path| sys.stat(p);
    let mut problems = Vec::new();
    for loc in CHSH_LOCATIONS {
        let p = Path::new(loc);
        if sys.kind(p).is_err() {
            problems.push(format!("{loc}: not found"));
            continue;
        }
        // judge the file the path leads to, and everything above it
        let real = match sys.canonicalize(p) {
            Ok(r) => r,
            Err(e) => {
                problems.push(format!("{loc}: {e}"));
                continue;
            }
        };
        match check_ownership_chain(&real, &stat) {
            Ok(()) => return Ok(p.to_path_buf()),
            Err(r) => problems.push(format!("{loc}: {r}")),
        }
    }
    Err(refuse(
        format!(
            "no trustworthy `chsh` at {} ({})",
            CHSH_LOCATIONS.join(" or "),
            problems.join("; ")
        ),
        &["oxsh only runs a `chsh` that root alone can modify, from those two fixed places"],
    ))
}

/// The binary must be usable as a login shell and listed in `/etc/shells`.
fn check_binary(
    sys: &dyn Sys,
    os: Os,
    shells_file: &Path,
    binary: &Result<PathBuf, String>,
) -> Result<(PathBuf, String, Vec<String>), Refused> {
    let binary = binary.as_ref().map_err(|e| {
        refuse(
            format!("cannot find the running oxsh binary on disk ({})", esc(e)),
            &["run the oxsh that is installed on disk"],
        )
    })?;
    let home = sys.home();
    let temps = sys.temp_dirs();
    let stat = |p: &Path| sys.stat(p);
    if let Err(r) = check_shell_path(binary, home.as_deref(), &temps, &stat) {
        let path_env = sys.env("PATH");
        let cx = HelpCtx {
            binary: Some(binary.as_path()),
            shells_file,
            os,
            home: home.as_deref(),
            temp_dirs: &temps,
            path_env: path_env.as_deref(),
            stat: &stat,
        };
        return Err(Refused {
            why: format!(
                "this binary cannot be a login shell: {} (nothing was changed)",
                esc(&r.to_string())
            ),
            help: refusal_help(&cx).lines().map(String::from).collect(),
        });
    }
    let text = binary.to_string_lossy().into_owned();
    let listed = read_shells(sys, shells_file)?;
    if !listed.iter().any(|l| l == &text) {
        return Err(refuse(
            format!(
                "{} is not listed in {} (chsh refuses a shell that is not listed); nothing was changed",
                esc(&text),
                shells_file.display()
            ),
            &[
                "register it first: `oxsh --setup --dry-run` shows what `--setup` would do",
                "then run `oxsh --set-login-shell` again",
            ],
        ));
    }
    Ok((binary.clone(), text, listed))
}

/// Decide everything, change nothing (the probe is read-only).
pub fn plan(
    sys: &dyn Sys,
    os: Os,
    exec: &dyn Exec,
    shells_file: &Path,
    binary: &Result<PathBuf, String>,
) -> Result<Plan, Refused> {
    // 1. not root
    if sys.euid() == 0 {
        return Err(refuse(
            "--set-login-shell must run as your normal user, not as root: it would change root's login shell (nothing was changed)",
            &["run it again as your normal user"],
        ));
    }
    // 2. + 3. the binary is fit, and /etc/shells lists it
    let (binary, text, listed) = check_binary(sys, os, shells_file, binary)?;

    // 4. current login shell, from the account database
    let (user, login) = crate::loginshell::login_shell(sys, os);
    let user = user.map_err(|e| {
        refuse(
            format!("cannot tell who you are ({}), so oxsh will not change a login shell (nothing was changed)", esc(&e)),
            &[],
        )
    })?;
    let previous = login.map_err(|e| {
        refuse(
            format!(
                "cannot tell what your login shell is ({}), so oxsh cannot print the way back (nothing was changed)",
                esc(&e)
            ),
            &["check by hand: `getent passwd \"$(id -un)\"` (macOS: `dscl . -read /Users/$USER UserShell`)"],
        )
    })?;

    // 5. already oxsh?
    let already = same_file(sys, Path::new(&previous), &binary);

    // 6. the way back exists (not needed when nothing will change)
    if !already {
        check_way_back(sys, &listed, &previous)?;
    }

    // chsh: a fixed, trustworthy location
    let chsh = find_chsh(sys)?;

    // 7. probe
    if !already {
        probe(exec, &binary, &text)?;
    }

    Ok(Plan {
        binary,
        user,
        previous,
        already,
        chsh,
    })
}

/// 6. The current login shell is a working shell we can name to switch back to.
fn check_way_back(sys: &dyn Sys, listed: &[String], previous: &str) -> Result<(), Refused> {
    let p = Path::new(previous);
    let why = |w: String| {
        refuse(
            format!(
                "your current login shell {} {w}, so oxsh cannot promise a working shell to switch back to (nothing was changed)",
                esc(previous)
            ),
            &[
                "fix that first (an administrator can set a normal shell such as /bin/bash), then run `oxsh --set-login-shell` again",
            ],
        )
    };
    if !p.is_absolute() {
        return Err(why("is not an absolute path".into()));
    }
    if base_is_oxsh(previous) {
        return Err(why("is another oxsh".into()));
    }
    if !listed.iter().any(|l| l == previous) {
        return Err(why(format!("is not listed in {SHELLS_FILE}")));
    }
    if !sys.is_exec(p) {
        return Err(why("is not an executable regular file".into()));
    }
    let stat = |q: &Path| sys.stat(q);
    let real = sys.canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if let Err(r) = check_ownership_chain(&real, &stat) {
        return Err(why(format!("is not safe: {r}")));
    }
    Ok(())
}

/// 7. The binary starts with `-l` and runs one `-c` command.
fn probe(exec: &dyn Exec, binary: &Path, text: &str) -> Result<(), Refused> {
    let r = exec.probe(binary).map_err(|e| {
        refuse(
            format!(
                "could not test {} as a login shell ({e}); nothing was changed",
                esc(text)
            ),
            &[],
        )
    })?;
    if r.code == Some(0) && r.stdout == PROBE_TEXT.as_bytes() {
        return Ok(());
    }
    let mut what = match r.code {
        Some(c) => format!("exit status {c}"),
        None => "killed by a signal".to_string(),
    };
    let out = esc(&String::from_utf8_lossy(&r.stdout));
    let err = esc(&String::from_utf8_lossy(&r.stderr));
    what.push_str(&format!(", stdout {out:?}"));
    if !err.is_empty() {
        what.push_str(&format!(", stderr {err:?}"));
    }
    Err(refuse(
        format!(
            "{} did not start cleanly as a login shell with a command ({what}); nothing was changed",
            esc(text)
        ),
        &["run `oxsh --doctor` and fix what it reports"],
    ))
}

/// The warning that is always printed.
pub const NO_SCRIPT_WARNING: &str = "Warning: oxsh cannot run script files yet (`oxsh script.sh` is a usage error), so tools that run `$SHELL script` fail while oxsh is your login shell. Until that exists, the safer choice is to start oxsh from your current shell or point your terminal at it.";

/// How to get the previous shell back.
pub fn way_back(os: Os, previous: &str, user: &str) -> Vec<String> {
    let q = sh_quote_always(&esc(previous));
    let u = esc(user);
    let mut v = vec![
        format!(
            "To switch back to your previous login shell ({}), from a session that stays open:",
            esc(previous)
        ),
        format!("  chsh -s {q}"),
    ];
    v.push(match os {
        Os::Linux => format!("  (or, as root: usermod -s {q} {u}; or: su -s {q} {u})"),
        Os::MacOs => format!(
            "  (or, from an administrator account: sudo dscl . -create /Users/{u} UserShell {q})"
        ),
    });
    v
}

macro_rules! wl {
    ($w:expr, $($a:tt)*) => {{ let _ = writeln!($w, $($a)*); }};
}

/// Ask on a terminal; only `y` / `yes` (any case) go ahead.
fn confirm(input: &mut dyn BufRead, out: &mut dyn Write) -> bool {
    crate::uninstall::confirm(input, out)
}

/// Re-read the login shell from the account database and tell whether it is
/// this binary.
fn db_says_us(sys: &dyn Sys, os: Os, binary: &Path) -> Result<(bool, String), String> {
    let (_, login) = crate::loginshell::login_shell(sys, os);
    let login = login?;
    Ok((same_file(sys, Path::new(&login), binary), login))
}

/// The whole command, with every dependency injected.
#[allow(clippy::too_many_arguments)]
pub fn run_with(
    sys: &dyn Sys,
    os: Os,
    exec: &dyn Exec,
    shells_file: &Path,
    binary: &Result<PathBuf, String>,
    opts: &Opts,
    answer: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    wl!(
        out,
        "oxsh {} — set login shell{}",
        env!("CARGO_PKG_VERSION"),
        if opts.dry_run {
            " (dry run: nothing will be changed)"
        } else {
            ""
        }
    );
    wl!(out, "");
    let plan = match plan(sys, os, exec, shells_file, binary) {
        Ok(p) => p,
        Err(r) => {
            wl!(err, "[!!] {}", r.why);
            for h in &r.help {
                wl!(err, "{h}");
            }
            wl!(err, "");
            wl!(err, "{NO_SCRIPT_WARNING}");
            wl!(err, "Nothing was changed.");
            return 1;
        }
    };
    wl!(
        out,
        "Binary:        {}",
        esc(&plan.binary.to_string_lossy())
    );
    wl!(
        out,
        "Login shell:   {} (account {})",
        esc(&plan.previous),
        esc(&plan.user)
    );
    wl!(out, "");
    wl!(out, "{NO_SCRIPT_WARNING}");
    wl!(out, "");
    for l in way_back(os, &plan.previous, &plan.user) {
        wl!(out, "{l}");
    }
    wl!(out, "");

    if plan.already {
        wl!(out, "Your login shell is already this oxsh. Nothing to do.");
        return 0;
    }

    let cmd = format!(
        "{} -s {}",
        plan.chsh.display(),
        sh_quote_always(&esc(&plan.binary.to_string_lossy()))
    );
    if opts.dry_run {
        wl!(out, "All checks passed. A real run would ask, then run:");
        wl!(out, "  {cmd}");
        wl!(out, "(dry run: nothing was changed, chsh was not run)");
        return 0;
    }

    // chsh reads a password from the terminal: without one it cannot work.
    let Some(input) = answer else {
        wl!(
            err,
            "[!!] not a terminal: chsh needs a terminal (it may ask for your password), so oxsh will not run it (nothing was changed)"
        );
        wl!(
            err,
            "Run it from a terminal. To see the checks only: `oxsh --set-login-shell --dry-run`."
        );
        return 1;
    };
    if !opts.yes && !confirm(input, out) {
        wl!(out, "Cancelled; nothing was changed.");
        return 1;
    }

    // The answer can take a while: check again right before chsh.
    if let Err(r) = plan_recheck(sys, os, shells_file, &plan) {
        wl!(err, "[!!] {}", r.why);
        wl!(err, "Nothing was changed.");
        return 1;
    }

    wl!(out, "Running: {cmd}");
    let shell = plan.binary.to_string_lossy().into_owned();
    let chsh_result = exec.chsh(&plan.chsh, &shell);

    // Always report the verified state.
    match db_says_us(sys, os, &plan.binary) {
        Ok((true, _)) => {
            wl!(
                out,
                "[ok] the account database now says your login shell is {}",
                esc(&shell)
            );
            if let Err(e) = &chsh_result {
                wl!(out, "     (chsh itself reported: {e})");
            }
            wl!(out, "It takes effect at your next login.");
            wl!(out, "");
            for l in way_back(os, &plan.previous, &plan.user) {
                wl!(out, "{l}");
            }
            0
        }
        Ok((false, now)) => {
            match &chsh_result {
                Ok(0) => wl!(
                    err,
                    "[!!] chsh reported success, but the account database still says your login shell is {}",
                    &esc(&now)
                ),
                Ok(c) => wl!(
                    err,
                    "[!!] chsh failed (exit status {c}); your login shell is still {}",
                    &esc(&now)
                ),
                Err(e) => wl!(
                    err,
                    "[!!] cannot run chsh ({e}); your login shell is still {}",
                    &esc(&now)
                ),
            }
            wl!(err, "To do it by hand: {cmd}");
            1
        }
        Err(e) => {
            wl!(
                err,
                "[!!] cannot re-read the account database after chsh ({e}); oxsh cannot tell whether your login shell changed"
            );
            wl!(
                err,
                "Check by hand: `getent passwd \"$(id -un)\"` (macOS: `dscl . -read /Users/$USER UserShell`)"
            );
            1
        }
    }
}

/// Checks 2, 3 and 4 again, after the confirmation: the binary is still fit
/// and listed, and the login shell is still the one the plan saw.
fn plan_recheck(sys: &dyn Sys, os: Os, shells_file: &Path, plan: &Plan) -> Result<(), Refused> {
    check_binary(sys, os, shells_file, &Ok(plan.binary.clone()))?;
    let (_, login) = crate::loginshell::login_shell(sys, os);
    match login {
        Ok(l) if l == plan.previous => Ok(()),
        Ok(l) => Err(refuse(
            format!(
                "your login shell changed while oxsh was waiting (it was {}, it is now {}); run `oxsh --set-login-shell` again",
                esc(&plan.previous),
                esc(&l)
            ),
            &[],
        )),
        Err(e) => Err(refuse(
            format!("cannot tell what your login shell is ({})", esc(&e)),
            &[],
        )),
    }
}

// ── the real machine ─────────────────────────────────────────────────────

fn drain<R: std::io::Read + Send + 'static>(mut r: R) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = (1usize << 20).saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
        let _ = tx.send(kept);
    });
    rx
}

pub struct RealExec;

impl Exec for RealExec {
    fn probe(&self, binary: &Path) -> Result<ProbeResult, String> {
        use std::process::{Command, Stdio};
        let mut command = Command::new(binary);
        command
            .args(["-lc", &format!("echo -n {PROBE_TEXT}")])
            .current_dir("/")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", binary.display()))?;
        let so = drain(child.stdout.take().expect("piped"));
        let se = drain(child.stderr.take().expect("piped"));
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(None) => {
                    kill_group(&mut child);
                    return Err(format!("it did not finish within {PROBE_TIMEOUT:?}"));
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        let grace = Duration::from_secs(2);
        let stdout = so
            .recv_timeout(grace)
            .map_err(|_| "it left a process running that keeps its output open".to_string())?;
        let stderr = se.recv_timeout(grace).unwrap_or_default();
        Ok(ProbeResult {
            code: status.code(),
            stdout,
            stderr,
        })
    }

    fn chsh(&self, chsh: &Path, shell: &str) -> Result<i32, String> {
        use std::process::Command;
        // Same process group and terminal: chsh may ask for the password, and
        // the terminal's Ctrl-C reaches it.
        let st = Command::new(chsh)
            .arg("-s")
            .arg(shell)
            .status()
            .map_err(|e| format!("{}: {e}", chsh.display()))?;
        Ok(st.code().unwrap_or(-1))
    }
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: plain syscall; the child is not reaped yet.
        unsafe {
            kill(-(child.id() as i32), 9);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// `oxsh --set-login-shell ...` on the real machine.
pub fn run_set_login_shell(opts: Opts) -> i32 {
    use std::io::IsTerminal;
    let sys = crate::sysenv::RealSys;
    let binary = crate::setup::canonical_binary(std::env::current_exe());
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    let mut lock = stdin.lock();
    let answer: Option<&mut dyn BufRead> = if tty { Some(&mut lock) } else { None };
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    run_with(
        &sys,
        Os::current(),
        &RealExec,
        Path::new(SHELLS_FILE),
        &binary,
        &opts,
        answer,
        &mut out,
        &mut err,
    )
}
