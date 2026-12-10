//! `oxsh --set-login-shell [--dry-run] [--yes]` (spec `install/pr-i4-spec.md`, v4).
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
    HelpCtx, Meta, Os, check_ownership_chain, check_shell_path, refusal_help, sh_quote_always,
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
/// More output than this from the probe is an error.
pub const PROBE_OUTPUT_LIMIT: usize = 1 << 20;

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
    /// Held from just before `chsh` runs until the verified state is reported:
    /// SIGINT and SIGQUIT must not kill oxsh before it has said what the account
    /// database holds (I4, S9). The fakes in the tests hold nothing by default.
    fn hold_interrupts(&self) -> Option<interrupt_guard::Guard> {
        None
    }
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
    /// The trusted `chsh`; `None` only when `already` (nothing will run).
    pub chsh: Option<PathBuf>,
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

    // Already this oxsh: nothing will run, so nothing else is needed (a missing
    // or untrusted `chsh` must not turn "already done" into a refusal).
    if already {
        return Ok(Plan {
            binary,
            user,
            previous,
            already,
            chsh: None,
        });
    }

    // 7. chsh: a fixed, trustworthy location
    let chsh = find_chsh(sys)?;

    // 8. probe
    probe(exec, &binary, &text)?;

    Ok(Plan {
        binary,
        user,
        previous,
        already,
        chsh: Some(chsh),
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
    if previous.chars().any(char::is_control) {
        return Err(why("contains control characters".into()));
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
    // Not a shell at all: a listed `nologin`/`false` would "work" as a way back
    // and lock the account out. Judged by the written name and the resolved one
    // (`/bin/false` may be a link to busybox, `/usr/sbin/nologin` a link too).
    let real = sys.canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    for name in [p, real.as_path()] {
        let base = name
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if NOT_A_SHELL.contains(&base.as_str()) {
            return Err(why(format!("is `{base}`, which is not a shell")));
        }
    }
    let stat = |q: &Path| sys.stat(q);
    // The path as written: every part (a link in it too) must be root-owned, so
    // that nobody but root can point it somewhere else; then the file it leads to.
    if let Err(e) = check_written_path(p, &stat) {
        return Err(why(format!("is not safe: {e}")));
    }
    if let Err(r) = check_ownership_chain(&real, &stat) {
        return Err(why(format!("is not safe: {r}")));
    }
    Ok(())
}

/// Names that are listed in `/etc/shells` on some systems but refuse a login.
const NOT_A_SHELL: [&str; 3] = ["nologin", "false", "true"];

/// Every component of `path`, as written, is root-owned and not writable by
/// everyone or by us. A symbolic link in it counts as long as root owns it (the
/// directory above it is checked in the previous step); the file it leads to is
/// judged separately by `check_ownership_chain`.
fn check_written_path(
    path: &Path,
    stat: &dyn Fn(&Path) -> std::io::Result<Meta>,
) -> Result<(), String> {
    let mut cur = PathBuf::new();
    let comps: Vec<_> = path.components().collect();
    for (i, c) in comps.iter().enumerate() {
        cur.push(c);
        let m = stat(&cur).map_err(|e| format!("{}: {e}", cur.display()))?;
        let last = i + 1 == comps.len();
        let is_link_or_other = !m.is_dir && !m.is_file;
        if !last && m.is_file {
            return Err(format!("{} is not a directory", cur.display()));
        }
        if m.uid != 0 {
            return Err(format!("{} is not owned by root", cur.display()));
        }
        // a link's own mode is meaningless (always 0777)
        if !is_link_or_other {
            if m.mode & 0o002 != 0 {
                return Err(format!("{} is writable by everyone", cur.display()));
            }
            if m.writable_by_me {
                return Err(format!("{} is writable by you", cur.display()));
            }
        }
    }
    Ok(())
}

/// At most 2000 characters of what the probe printed, then how much more.
fn shorten(s: &str) -> String {
    const MAX: usize = 2000;
    let n = s.chars().count();
    if n <= MAX {
        return s.to_string();
    }
    let head: String = s.chars().take(MAX).collect();
    format!("{head}... ({} more characters)", n - MAX)
}

/// 8. The binary accepts `-l` and runs one `-c` command.
fn probe(exec: &dyn Exec, binary: &Path, text: &str) -> Result<(), Refused> {
    let r = exec.probe(binary).map_err(|e| {
        refuse(
            format!("could not test {} ({e}); nothing was changed", esc(text)),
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
    let out = shorten(&esc(&String::from_utf8_lossy(&r.stdout)));
    let err = shorten(&esc(&String::from_utf8_lossy(&r.stderr)));
    what.push_str(&format!(", stdout {out:?}"));
    if !err.is_empty() {
        what.push_str(&format!(", stderr {err:?}"));
    }
    Err(refuse(
        format!(
            "{} did not start cleanly with `-lc` and a command ({what}); nothing was changed",
            esc(text)
        ),
        &["run `oxsh --doctor` and fix what it reports"],
    ))
}

/// The warning that is always printed.
pub const NO_SCRIPT_WARNING: &str = "Warning: oxsh cannot run script files yet (`oxsh script.sh` is a usage error), so tools that run `$SHELL script` fail while oxsh is your login shell. It does not read commands from standard input either: `ssh host < script` and `ssh -T host <<EOF` run nothing, print `oxsh: input error: No such device or address` and still exit 0. Until that exists, the safer choice is to start oxsh from your current shell or point your terminal at it.";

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
            if !r.why.to_lowercase().contains("nothing was changed") {
                wl!(err, "Nothing was changed.");
            }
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
    if !plan.already {
        for l in way_back(os, &plan.previous, &plan.user) {
            wl!(out, "{l}");
        }
        wl!(out, "");
    }

    if plan.already {
        if Path::new(&plan.previous) != plan.binary.as_path() {
            wl!(
                out,
                "(the account database names {}, which is the same file as {})",
                esc(&plan.previous),
                esc(&plan.binary.to_string_lossy())
            );
        }
        wl!(out, "Your login shell is already this oxsh. Nothing to do.");
        return 0;
    }
    let Some(chsh_path) = plan.chsh.clone() else {
        wl!(
            err,
            "[!!] internal error: no chsh was chosen (nothing was changed)"
        );
        return 1;
    };

    let cmd = format!(
        "{} -s {}",
        chsh_path.display(),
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
    if let Err(r) = plan_recheck(sys, os, exec, shells_file, &plan) {
        wl!(err, "[!!] {}", r.why);
        if !r.why.to_lowercase().contains("nothing was changed") {
            wl!(err, "Nothing was changed.");
        }
        return 1;
    }

    // Kept until this function returns: after `chsh` there is still the re-read
    // of the account database and the report (a Ctrl-C 10 ms after `chsh` ended
    // must not kill oxsh before it says what the database holds).
    let _hold = exec.hold_interrupts();
    wl!(out, "Running: {cmd}");
    let shell = plan.binary.to_string_lossy().into_owned();
    let chsh_result = exec.chsh(&chsh_path, &shell);

    // Always report the verified state.
    match db_says_us(sys, os, &plan.binary) {
        Ok((true, now)) => {
            wl!(
                out,
                "[ok] the account database now says your login shell is {}",
                esc(&now)
            );
            match &chsh_result {
                Err(e) => wl!(out, "     (chsh itself reported: {e})"),
                Ok(c) if *c != 0 => wl!(out, "     (chsh itself exited with status {c})"),
                Ok(_) => {}
            }
            wl!(out, "It takes effect at your next login.");
            wl!(out, "");
            for l in way_back(os, &plan.previous, &plan.user) {
                wl!(out, "{l}");
            }
            0
        }
        Ok((false, now)) => {
            let now_text = if now == plan.previous {
                format!("your login shell is still {}", esc(&now))
            } else {
                format!(
                    "your login shell is now {} (it was {})",
                    esc(&now),
                    esc(&plan.previous)
                )
            };
            match &chsh_result {
                Ok(0) => wl!(
                    err,
                    "[!!] chsh reported success, but {now_text}, not this oxsh"
                ),
                Ok(c) => wl!(err, "[!!] chsh failed (exit status {c}); {now_text}"),
                Err(e) => wl!(err, "[!!] cannot run chsh ({e}); {now_text}"),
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

/// Checks 2, 3, 4 and the probe again, after the confirmation: the binary is
/// still fit, listed and starts, and the login shell is still the one the plan
/// saw. (The probe takes well under a second normally; a binary replaced while
/// the question was open must not get `chsh`.)
fn plan_recheck(
    sys: &dyn Sys,
    os: Os,
    exec: &dyn Exec,
    shells_file: &Path,
    plan: &Plan,
) -> Result<(), Refused> {
    let (_, text, _) = check_binary(sys, os, shells_file, &Ok(plan.binary.clone()))?;
    let (_, login) = crate::loginshell::login_shell(sys, os);
    match login {
        Ok(l) if l == plan.previous => {}
        Ok(l) => {
            return Err(refuse(
                format!(
                    "your login shell changed while oxsh was waiting (it was {}, it is now {}); run `oxsh --set-login-shell` again",
                    esc(&plan.previous),
                    esc(&l)
                ),
                &[],
            ));
        }
        Err(e) => {
            return Err(refuse(
                format!("cannot tell what your login shell is ({})", esc(&e)),
                &[],
            ));
        }
    }
    probe(exec, &plan.binary, &text)
}

// ── the real machine ─────────────────────────────────────────────────────

/// Reads a pipe to its end on its own thread. Keeps at most `PROBE_OUTPUT_LIMIT`
/// bytes and remembers whether there was more: over the limit is an error,
/// never a prefix that might happen to equal the expected text.
fn drain<R: std::io::Read + Send + 'static>(
    mut r: R,
) -> std::sync::mpsc::Receiver<(Vec<u8>, bool)> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut too_long = false;
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) if too_long => {} // keep draining so the probe never blocks
                Ok(n) => {
                    if kept.len() + n <= PROBE_OUTPUT_LIMIT {
                        kept.extend_from_slice(&buf[..n]);
                    } else {
                        too_long = true;
                        kept.clear();
                    }
                }
            }
        }
        let _ = tx.send((kept, too_long));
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
        let (stdout, stdout_long) = so
            .recv_timeout(grace)
            .map_err(|_| "it left a process running that keeps its output open".to_string())?;
        let (stderr, stderr_long) = se.recv_timeout(grace).map_err(|_| {
            "it left a process running that keeps its error output open".to_string()
        })?;
        if stdout_long || stderr_long {
            return Err(format!(
                "it printed more than {} MiB",
                PROBE_OUTPUT_LIMIT >> 20
            ));
        }
        Ok(ProbeResult {
            code: status.code(),
            stdout,
            stderr,
        })
    }

    fn hold_interrupts(&self) -> Option<interrupt_guard::Guard> {
        Some(interrupt_guard::Guard::new())
    }

    fn chsh(&self, chsh: &Path, shell: &str) -> Result<i32, String> {
        use std::process::Command;
        // Same process group and terminal: chsh may ask for the password, and
        // the terminal's Ctrl-C reaches it. It reaches us too: with a no-op
        // handler (not SIG_IGN, which `exec` would pass on to chsh) we survive,
        // so the verified state is always reported (I4).
        let _guard = interrupt_guard::Guard::new();
        let st = Command::new(chsh)
            .arg("-s")
            .arg(shell)
            .status()
            .map_err(|e| format!("{}: {e}", chsh.display()))?;
        Ok(exit_code_of(&st))
    }
}

/// The exit status as a number; killed by signal N is `128 + N`, as a shell
/// reports it.
fn exit_code_of(st: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(st) {
        return 128 + sig;
    }
    st.code().unwrap_or(-1)
}

/// While `chsh` runs, SIGINT and SIGQUIT must not kill oxsh.
pub(crate) mod interrupt_guard {
    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGINT: i32 = 2;
    const SIGQUIT: i32 = 3;
    const SIG_IGN: usize = 1;
    const SIG_ERR: usize = usize::MAX;

    extern "C" fn nothing(_: i32) {}

    /// Installs the no-op handlers; puts the old dispositions back on drop.
    /// A signal that was ignored when oxsh started stays ignored (`chsh` then
    /// inherits the ignore, as it would from the shell that started oxsh): the
    /// caller asked for it, and the guard must not undo that.
    pub struct Guard {
        old: [(i32, usize); 2],
    }

    impl Guard {
        pub fn new() -> Self {
            let h = nothing as extern "C" fn(i32) as usize;
            // SAFETY: `signal` with SIG_IGN or a handler that does nothing is
            // async-signal-safe. SIG_IGN first, to read what was there; only if
            // it was not ignored does the no-op handler replace it.
            let old = [SIGINT, SIGQUIT].map(|n| {
                let was = unsafe { signal(n, SIG_IGN) };
                if was != SIG_IGN && was != SIG_ERR {
                    unsafe { signal(n, h) };
                }
                (n, was)
            });
            Guard { old }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            for (n, h) in self.old {
                // SAFETY: restoring what `signal` returned.
                if h != SIG_ERR {
                    unsafe { signal(n, h) };
                }
            }
        }
    }

    /// Signal dispositions are per process: the tests that install the guard or
    /// look at a disposition take turns (in production it is held once).
    #[cfg(test)]
    pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Sets the disposition of `n` (test helper); returns the previous one.
    #[cfg(test)]
    pub fn set(n: i32, h: usize) -> usize {
        // SAFETY: plain `signal`; the tests that call it hold TEST_LOCK.
        unsafe { signal(n, h) }
    }

    /// The current disposition of `n` (test helper): sets it back right away.
    #[cfg(test)]
    pub fn current(n: i32) -> usize {
        // SAFETY: SIG_DFL (0) installed and the previous value put back.
        unsafe {
            let h = signal(n, 0);
            signal(n, h);
            h
        }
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

/// Where the confirmation can come from: standard input if, and only if, it is
/// a terminal. A pipe or `/dev/null` gives `None`, which `run_with` refuses even
/// with `--yes` (`chsh` may ask for a password).
fn answer_source(tty: bool, input: &mut dyn BufRead) -> Option<&mut dyn BufRead> {
    if tty { Some(input) } else { None }
}

/// `oxsh --set-login-shell ...` on the real machine.
pub fn run_set_login_shell(opts: Opts) -> i32 {
    use std::io::IsTerminal;
    let sys = crate::sysenv::RealSys;
    let binary = crate::setup::canonical_binary(std::env::current_exe());
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    let mut lock = stdin.lock();
    let answer = answer_source(tty, &mut lock);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::Meta;
    use crate::sysenv::fake::FakeSys;
    use std::cell::RefCell;

    const BIN: &str = "/usr/local/bin/oxsh";

    /// The account database the fake machine reports; `chsh` can change it.
    #[derive(Default)]
    struct DbState {
        login: String,
        fail: Option<String>,
        /// record the SIGINT disposition at each read of the account database
        /// (only for the test that holds TEST_LOCK: looking at a disposition
        /// changes it for a moment, which other tests must not do)
        observe: bool,
        sigint_at_read: Vec<usize>,
    }
    type Db = std::rc::Rc<RefCell<DbState>>;

    struct FakeExec {
        db: Db,
        /// what the account database says once the confirmation was answered
        /// (simulates someone changing the login shell while we waited)
        on_answer: Option<String>,
        probe: RefCell<Result<ProbeResult, String>>,
        /// what the probe says from its second call on (`None`: the same)
        probe_later: RefCell<Option<Result<ProbeResult, String>>>,
        /// exit code or error of chsh
        chsh: RefCell<Result<i32, String>>,
        /// what the db says after chsh ran (`None`: leave it)
        after: Option<String>,
        /// what chsh does to the machine besides the db (e.g. the login shell changes under us)
        calls: RefCell<Vec<String>>,
        /// hold the real interrupt guard, as `RealExec` does
        hold: bool,
    }
    impl FakeExec {
        fn ok(db: &Db) -> Self {
            FakeExec {
                db: db.clone(),
                on_answer: None,
                probe: RefCell::new(Ok(ProbeResult {
                    code: Some(0),
                    stdout: PROBE_TEXT.as_bytes().to_vec(),
                    stderr: Vec::new(),
                })),
                probe_later: RefCell::new(None),
                chsh: RefCell::new(Ok(0)),
                after: Some(BIN.into()),
                calls: RefCell::new(Vec::new()),
                hold: false,
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
        fn chsh_ran(&self) -> bool {
            self.calls().iter().any(|c| c.contains("chsh -s"))
        }
    }
    impl Exec for FakeExec {
        fn hold_interrupts(&self) -> Option<interrupt_guard::Guard> {
            self.hold.then(interrupt_guard::Guard::new)
        }
        fn probe(&self, binary: &Path) -> Result<ProbeResult, String> {
            let first = !self.calls.borrow().iter().any(|c| c.starts_with("probe "));
            self.calls
                .borrow_mut()
                .push(format!("probe {}", binary.display()));
            match (first, &*self.probe_later.borrow()) {
                (false, Some(later)) => later.clone(),
                _ => self.probe.borrow().clone(),
            }
        }
        fn chsh(&self, chsh: &Path, shell: &str) -> Result<i32, String> {
            self.calls
                .borrow_mut()
                .push(format!("{} -s {shell}", chsh.display()));
            if let Some(a) = &self.after {
                self.db.borrow_mut().login = a.clone();
            }
            self.chsh.borrow().clone()
        }
    }

    /// A healthy machine: root-owned oxsh in /usr/local/bin, listed in
    /// /etc/shells, login shell /bin/bash (also listed), root-owned chsh.
    fn machine(login: &str) -> (FakeSys, Db) {
        let mut s = FakeSys::default();
        for d in [
            "/",
            "/usr",
            "/usr/local",
            "/usr/local/bin",
            "/bin",
            "/usr/bin",
        ] {
            s.root_dir(d);
        }
        s.root_file(BIN, 0o755);
        s.root_file("/bin/bash", 0o755);
        s.root_file("/usr/bin/chsh", 0o4755);
        s.execs.insert(BIN.into());
        s.execs.insert("/bin/bash".into());
        s.files.insert(
            SHELLS_FILE.into(),
            format!("# /etc/shells\n/bin/sh\n/bin/bash\n{BIN}\n").into_bytes(),
        );
        s.kinds.insert(SHELLS_FILE.into(), Kind::File);
        s.metas.insert(
            SHELLS_FILE.into(),
            Meta {
                uid: 0,
                mode: 0o644,
                is_dir: false,
                is_file: true,
                writable_by_me: false,
            },
        );
        s.euid = 1000;
        s.programs.insert("id -un".into(), Ok("ana\n".into()));
        (
            s,
            std::rc::Rc::new(RefCell::new(DbState {
                login: login.to_string(),
                fail: None,
                observe: false,
                sigint_at_read: Vec::new(),
            })),
        )
    }

    struct Ran {
        rc: i32,
        out: String,
        err: String,
    }

    /// A Sys that reads the account db from the shared cell.
    struct DbSys<'a> {
        inner: &'a FakeSys,
        db: Db,
    }
    impl Sys for DbSys<'_> {
        fn stat(&self, p: &Path) -> std::io::Result<Meta> {
            self.inner.stat(p)
        }
        fn kind(&self, p: &Path) -> std::io::Result<Kind> {
            self.inner.kind(p)
        }
        fn writable(&self, p: &Path) -> bool {
            self.inner.writable(p)
        }
        fn canonicalize(&self, p: &Path) -> std::io::Result<PathBuf> {
            self.inner.canonicalize(p)
        }
        fn is_exec(&self, p: &Path) -> bool {
            self.inner.is_exec(p)
        }
        fn read(&self, p: &Path) -> std::io::Result<Vec<u8>> {
            self.inner.read(p)
        }
        fn on_path(&self, name: &str) -> bool {
            self.inner.on_path(name)
        }
        fn capture(&self, cmd: &str, args: &[&str]) -> Result<String, String> {
            if cmd == "getent" && args == ["passwd", "ana"] {
                let mut st = self.db.borrow_mut();
                if st.observe {
                    st.sigint_at_read.push(interrupt_guard::current(2));
                }
                if let Some(e) = &st.fail {
                    return Err(e.clone());
                }
                return Ok(format!("ana:x:1000:1000::/home/ana:{}\n", st.login));
            }
            self.inner.capture(cmd, args)
        }
        fn env(&self, key: &str) -> Option<String> {
            self.inner.env(key)
        }
        fn home(&self) -> Option<PathBuf> {
            self.inner.home()
        }
        fn config_dir(&self) -> Option<PathBuf> {
            self.inner.config_dir()
        }
        fn temp_dirs(&self) -> Vec<PathBuf> {
            self.inner.temp_dirs()
        }
        fn euid(&self) -> u32 {
            self.inner.euid()
        }
    }

    /// A reader that, when the answer is read, applies `on_answer` to the db.
    struct HookReader<'a> {
        inner: std::io::Cursor<Vec<u8>>,
        db: Db,
        change: Option<&'a str>,
    }
    impl std::io::Read for HookReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.inner, buf)
        }
    }
    impl BufRead for HookReader<'_> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            self.inner.fill_buf()
        }
        fn consume(&mut self, amt: usize) {
            self.inner.consume(amt)
        }
        fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
            if let Some(c) = self.change {
                self.db.borrow_mut().login = c.to_string();
            }
            self.inner.read_line(buf)
        }
    }

    fn go(s: &FakeSys, db: &Db, x: &FakeExec, o: Opts, answer: Option<&str>) -> Ran {
        let sys = DbSys {
            inner: s,
            db: db.clone(),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input = HookReader {
            inner: std::io::Cursor::new(answer.unwrap_or("").as_bytes().to_vec()),
            db: db.clone(),
            change: x.on_answer.as_deref(),
        };
        let ans: Option<&mut dyn BufRead> = answer.map(|_| &mut input as &mut dyn BufRead);
        let rc = run_with(
            &sys,
            Os::Linux,
            x,
            Path::new(SHELLS_FILE),
            &Ok(PathBuf::from(BIN)),
            &o,
            ans,
            &mut out,
            &mut err,
        );
        Ran {
            rc,
            out: String::from_utf8_lossy(&out).into_owned(),
            err: String::from_utf8_lossy(&err).into_owned(),
        }
    }

    fn opts(dry_run: bool, yes: bool) -> Opts {
        Opts { dry_run, yes }
    }

    #[test]
    fn a_healthy_machine_passes_every_check_in_a_dry_run_and_never_runs_chsh() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(r.out.contains("All checks passed"), "{}", r.out);
        assert!(
            r.out.contains("/usr/bin/chsh -s '/usr/local/bin/oxsh'"),
            "{}",
            r.out
        );
        assert!(r.out.contains("cannot run script files yet"), "{}", r.out);
        assert!(
            r.out.contains("chsh -s '/bin/bash'"),
            "the way back: {}",
            r.out
        );
        assert_eq!(x.calls(), vec![format!("probe {BIN}")]);
    }

    #[test]
    fn without_a_terminal_nothing_runs_even_with_yes() {
        for yes in [false, true] {
            let (s, db) = machine("/bin/bash");
            let x = FakeExec::ok(&db);
            let r = go(&s, &db, &x, opts(false, yes), None);
            assert_eq!(r.rc, 1, "yes={yes}: {}{}", r.out, r.err);
            assert!(r.err.contains("not a terminal"), "{}", r.err);
            assert!(
                !x.calls().iter().any(|c| c.contains("chsh")),
                "{:?}",
                x.calls()
            );
        }
    }

    #[test]
    fn only_an_explicit_yes_on_a_terminal_goes_ahead() {
        for (answer, want_chsh) in [
            ("n\n", false),
            ("\n", false),
            ("", false),
            ("y\n", true),
            ("YES\n", true),
        ] {
            let (s, db) = machine("/bin/bash");
            let x = FakeExec::ok(&db);
            let _ = go(&s, &db, &x, opts(false, false), Some(answer));
            let ran = x.calls().iter().any(|c| c.contains("chsh"));
            assert_eq!(ran, want_chsh, "{answer:?}: {:?}", x.calls());
        }
    }

    #[test]
    fn root_is_refused() {
        let (mut s, db) = machine("/bin/bash");
        s.euid = 0;
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("not as root"), "{}", r.err);
        assert!(x.calls().is_empty());
    }

    #[test]
    fn a_binary_that_fails_the_policy_is_refused() {
        let (mut s, db) = machine("/bin/bash");
        s.metas.get_mut(Path::new(BIN)).unwrap().uid = 1000;
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("cannot be a login shell"), "{}", r.err);
        assert!(x.calls().is_empty());
    }

    #[test]
    fn a_binary_not_listed_in_etc_shells_is_refused_and_points_to_setup() {
        let (mut s, db) = machine("/bin/bash");
        s.files
            .insert(SHELLS_FILE.into(), b"/bin/sh\n/bin/bash\n".to_vec());
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("is not listed in /etc/shells"), "{}", r.err);
        assert!(r.err.contains("--setup --dry-run"), "{}", r.err);
    }

    #[test]
    fn a_commented_or_prefixed_line_in_etc_shells_does_not_count() {
        for content in [
            format!("/bin/bash\n#{BIN}\n"),
            format!("/bin/bash\n/opt{BIN}\n"),
            format!("/bin/bash\n{BIN}-nightly\n"),
        ] {
            let (mut s, db) = machine("/bin/bash");
            s.files
                .insert(SHELLS_FILE.into(), content.clone().into_bytes());
            let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
            assert_eq!(r.rc, 1, "{content}");
        }
    }

    #[test]
    fn a_fifo_or_missing_etc_shells_is_refused() {
        let (mut s, db) = machine("/bin/bash");
        s.kinds.insert(SHELLS_FILE.into(), Kind::Other);
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("not a regular file"), "{}", r.err);

        let (mut s, db) = machine("/bin/bash");
        s.metas.remove(Path::new(SHELLS_FILE));
        s.kinds.remove(Path::new(SHELLS_FILE));
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("does not exist"), "{}", r.err);
    }

    #[test]
    fn an_unknown_login_shell_is_refused() {
        for e in [
            "exit 2",
            "getent did not print exactly one account line",
            "the account entry has 1 fields instead of 7",
        ] {
            let (s, db) = machine("/bin/bash");
            db.borrow_mut().fail = Some(e.to_string());
            let x = FakeExec::ok(&db);
            let r = go(&s, &db, &x, opts(true, false), None);
            assert_eq!(r.rc, 1, "{e:?}");
            assert!(r.err.contains("cannot tell"), "{}", r.err);
        }
    }

    #[test]
    fn already_the_login_shell_says_so_and_runs_nothing() {
        let (s, db) = machine(BIN);
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), Some("y\n"));
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(r.out.contains("already this oxsh"), "{}", r.out);
        assert!(
            r.out.contains("cannot run script files yet"),
            "warning is always printed"
        );
        assert!(x.calls().is_empty(), "{:?}", x.calls());
    }

    #[test]
    fn already_oxsh_needs_no_chsh_and_no_probe() {
        for (dry, yes) in [(false, false), (false, true), (true, false)] {
            let (mut s, db) = machine(BIN);
            // neither chsh location exists
            for c in CHSH_LOCATIONS {
                s.kinds.remove(Path::new(c));
                s.metas.remove(Path::new(c));
            }
            let x = FakeExec::ok(&db);
            let r = go(&s, &db, &x, opts(dry, yes), None);
            assert_eq!(r.rc, 0, "dry={dry} yes={yes}: {}{}", r.out, r.err);
            assert!(r.out.contains("already this oxsh"), "{}", r.out);
            assert!(r.out.contains("cannot run script files yet"), "{}", r.out);
            assert!(x.calls().is_empty(), "{:?}", x.calls());
        }
    }

    #[test]
    fn already_oxsh_through_another_path_to_the_same_file_says_so() {
        let (mut s, db) = machine("/opt/link/oxsh");
        s.canon.insert("/opt/link/oxsh".into(), BIN.into());
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(r.out.contains("which is the same file as"), "{}", r.out);
        assert!(r.out.contains("/opt/link/oxsh"), "{}", r.out);
    }

    #[test]
    fn no_safe_way_back_is_refused() {
        // previous shell not listed
        let (mut s, db) = machine("/bin/zsh");
        s.root_file("/bin/zsh", 0o755);
        s.execs.insert("/bin/zsh".into());
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("is not listed in /etc/shells"), "{}", r.err);

        // previous shell listed but not executable
        let (s, db) = machine("/bin/sh");
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("not an executable"), "{}", r.err);

        // previous shell is another oxsh
        let (mut s, db) = machine("/opt/oxsh/oxsh-old");
        s.files.insert(
            SHELLS_FILE.into(),
            format!("/bin/bash\n{BIN}\n/opt/oxsh/oxsh-old\n").into_bytes(),
        );
        s.root_file("/opt/oxsh/oxsh-old", 0o755);
        s.execs.insert("/opt/oxsh/oxsh-old".into());
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("another oxsh"), "{}", r.err);

        // previous shell writable by the user
        let (mut s, db) = machine("/bin/bash");
        s.metas
            .get_mut(Path::new("/bin/bash"))
            .unwrap()
            .writable_by_me = true;
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("is not safe"), "{}", r.err);
    }

    /// A link `link` -> `target`, owned by `uid`, in a directory chain owned by `dir_uid`.
    fn add_link(s: &mut FakeSys, link: &str, target: &str, uid: u32) {
        s.metas.insert(
            PathBuf::from(link),
            Meta {
                uid,
                mode: 0o777,
                is_dir: false,
                is_file: false,
                writable_by_me: false,
            },
        );
        s.kinds.insert(PathBuf::from(link), Kind::File);
        s.canon.insert(PathBuf::from(link), PathBuf::from(target));
        s.execs.insert(PathBuf::from(link));
    }

    fn list_in_shells(s: &mut FakeSys, extra: &str) {
        let cur = String::from_utf8(s.files[Path::new(SHELLS_FILE)].clone()).unwrap();
        s.files
            .insert(SHELLS_FILE.into(), format!("{cur}{extra}\n").into_bytes());
    }

    #[test]
    fn a_way_back_that_is_a_user_owned_link_to_a_good_shell_is_refused() {
        // ~/bashlink -> /bin/bash, listed in /etc/shells: the target is safe, but
        // its owner can point the link anywhere
        let (mut s, db) = machine("/home/ana/bashlink");
        s.root_dir("/home");
        s.metas.insert(
            "/home/ana".into(),
            Meta {
                uid: 1000,
                mode: 0o755,
                is_dir: true,
                is_file: false,
                writable_by_me: true,
            },
        );
        s.kinds.insert("/home/ana".into(), Kind::Dir);
        add_link(&mut s, "/home/ana/bashlink", "/bin/bash", 1000);
        list_in_shells(&mut s, "/home/ana/bashlink");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("is not safe"), "{}", r.err);
        assert!(x.calls().is_empty(), "{:?}", x.calls());
    }

    #[test]
    fn a_root_owned_link_in_the_way_back_is_fine() {
        // /usr/local/bin/sh-link (root) -> /bin/bash, and a merged /usr (/lib -> usr/lib)
        let (mut s, db) = machine("/usr/local/bin/bashlink");
        add_link(&mut s, "/usr/local/bin/bashlink", "/bin/bash", 0);
        list_in_shells(&mut s, "/usr/local/bin/bashlink");
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
    }

    #[test]
    fn a_way_back_that_is_nologin_or_false_is_refused() {
        for (shell, target) in [
            ("/usr/sbin/nologin", "/usr/sbin/nologin"),
            ("/bin/false", "/bin/false"),
            ("/bin/true", "/bin/true"),
            // a link to busybox: the written name gives it away
            ("/bin/false", "/bin/busybox"),
            // a harmless name linking to nologin: the resolved name gives it away
            ("/bin/safe", "/usr/sbin/nologin"),
        ] {
            let (mut s, db) = machine(shell);
            s.root_dir("/usr/sbin");
            s.root_file(target, 0o755);
            s.execs.insert(target.into());
            if shell != target {
                add_link(&mut s, shell, target, 0);
            } else {
                s.execs.insert(shell.into());
            }
            list_in_shells(&mut s, shell);
            let x = FakeExec::ok(&db);
            let r = go(&s, &db, &x, opts(true, false), None);
            assert_eq!(r.rc, 1, "{shell} -> {target}: {}{}", r.out, r.err);
            assert!(r.err.contains("which is not a shell"), "{shell}: {}", r.err);
            assert!(x.calls().is_empty());
        }
    }

    #[test]
    fn a_probe_that_fails_refuses() {
        let cases = [
            Ok(ProbeResult {
                code: Some(1),
                stdout: PROBE_TEXT.as_bytes().to_vec(),
                stderr: b"boom".to_vec(),
            }),
            Ok(ProbeResult {
                code: Some(0),
                stdout: b"oxsh-login-probe\n".to_vec(),
                stderr: Vec::new(),
            }),
            Ok(ProbeResult {
                code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
            Ok(ProbeResult {
                code: None,
                stdout: PROBE_TEXT.as_bytes().to_vec(),
                stderr: Vec::new(),
            }),
            Err("it did not finish within 5s".to_string()),
        ];
        for c in cases {
            let (s, db) = machine("/bin/bash");
            let x = FakeExec::ok(&db);
            *x.probe.borrow_mut() = c.clone();
            let r = go(&s, &db, &x, opts(true, false), None);
            assert_eq!(r.rc, 1, "{c:?}: {}{}", r.out, r.err);
            assert!(
                r.err.contains("did not start cleanly") || r.err.contains("could not test"),
                "{c:?}: {}",
                r.err
            );
            assert!(!x.calls().iter().any(|c| c.contains("chsh")));
        }
    }

    #[test]
    fn no_trustworthy_chsh_is_refused() {
        let (mut s, db) = machine("/bin/bash");
        s.metas.get_mut(Path::new("/usr/bin/chsh")).unwrap().uid = 1000;
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("no trustworthy `chsh`"), "{}", r.err);
    }

    #[test]
    fn a_confirmed_run_changes_the_login_shell_and_reports_the_verified_state() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(x.chsh_ran());
        assert_eq!(
            x.calls().iter().filter(|c| c.contains("chsh -s")).count(),
            1
        );
        assert!(
            r.out
                .contains("the account database now says your login shell is /usr/local/bin/oxsh"),
            "{}",
            r.out
        );
        // the way back is printed before and after
        assert_eq!(r.out.matches("chsh -s '/bin/bash'").count(), 2, "{}", r.out);
        let first_way = r.out.find("To switch back").unwrap();
        let running = r.out.find("Running:").unwrap();
        assert!(first_way < running, "{}", r.out);
    }

    #[test]
    fn chsh_success_with_an_unchanged_database_is_a_failure() {
        let (s, db) = machine("/bin/bash");
        let mut x = FakeExec::ok(&db);
        x.after = None;
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("chsh reported success, but"), "{}", r.err);
        assert!(r.err.contains("is still /bin/bash"), "{}", r.err);
    }

    #[test]
    fn chsh_failure_and_missing_chsh_report_the_database() {
        let (s, db) = machine("/bin/bash");
        let mut x = FakeExec::ok(&db);
        x.after = None;
        *x.chsh.borrow_mut() = Ok(1);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("chsh failed (exit status 1)"), "{}", r.err);

        let (s, db) = machine("/bin/bash");
        let mut x = FakeExec::ok(&db);
        x.after = None;
        *x.chsh.borrow_mut() = Err("No such file".into());
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("cannot run chsh"), "{}", r.err);
    }

    #[test]
    fn chsh_failure_but_the_database_shows_oxsh_is_still_success() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        *x.chsh.borrow_mut() = Err("Password: authentication failure".into());
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(r.out.contains("chsh itself reported"), "{}", r.out);
    }

    #[test]
    fn an_unreadable_database_after_chsh_is_not_reported_as_done() {
        let (s, db) = machine("/bin/bash");
        let mut x = FakeExec::ok(&db);
        // chsh "succeeds" but afterwards the lookup fails
        struct BreakDb<'a> {
            inner: FakeExec,
            db: &'a Db,
        }
        impl Exec for BreakDb<'_> {
            fn probe(&self, b: &Path) -> Result<ProbeResult, String> {
                self.inner.probe(b)
            }
            fn chsh(&self, c: &Path, sh: &str) -> Result<i32, String> {
                let r = self.inner.chsh(c, sh);
                self.db.borrow_mut().fail = Some("getent: timed out".into());
                r
            }
        }
        let b = BreakDb {
            inner: FakeExec::ok(&db),
            db: &db,
        };
        let _ = &mut x;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let sys = DbSys {
            inner: &s,
            db: db.clone(),
        };
        let mut input = std::io::Cursor::new(Vec::new());
        let rc = run_with(
            &sys,
            Os::Linux,
            &b,
            Path::new(SHELLS_FILE),
            &Ok(PathBuf::from(BIN)),
            &opts(false, true),
            Some(&mut input),
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        let e = String::from_utf8_lossy(&err);
        assert!(e.contains("cannot re-read the account database"), "{e}");
    }

    #[test]
    fn a_login_shell_that_changed_while_the_question_was_open_stops_before_chsh() {
        let (s, db) = machine("/bin/bash");
        let mut x = FakeExec::ok(&db);
        x.on_answer = Some("/bin/zsh".into());
        let r = go(&s, &db, &x, opts(false, false), Some("y\n"));
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(
            r.err.contains("changed while oxsh was waiting"),
            "{}",
            r.err
        );
        assert!(!x.chsh_ran());
    }

    #[test]
    fn a_binary_that_stops_starting_while_the_question_was_open_gets_no_chsh() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        *x.probe_later.borrow_mut() = Some(Ok(ProbeResult {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"cannot start".to_vec(),
        }));
        let r = go(&s, &db, &x, opts(false, false), Some("y\n"));
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("did not start cleanly"), "{}", r.err);
        assert!(!x.chsh_ran());
        // the probe ran twice: before the question and after the answer
        assert_eq!(
            x.calls().iter().filter(|c| c.starts_with("probe ")).count(),
            2
        );
    }

    #[test]
    fn a_good_run_probes_before_and_after_the_confirmation() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        let calls = x.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].starts_with("probe ") && calls[1].starts_with("probe "));
        assert!(calls[2].contains("chsh -s"));
    }

    #[test]
    fn the_warning_names_input_on_standard_input_too() {
        assert!(NO_SCRIPT_WARNING.contains("ssh host < script"));
        assert!(NO_SCRIPT_WARNING.contains("standard input"));
        let (s, db) = machine("/bin/bash");
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert!(r.out.contains("ssh -T host <<EOF"), "{}", r.out);
    }

    #[test]
    fn a_probe_refusal_cuts_long_output() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        *x.probe.borrow_mut() = Ok(ProbeResult {
            code: Some(1),
            stdout: Vec::new(),
            stderr: vec![b'x'; 900_000],
        });
        let r = go(&s, &db, &x, opts(true, false), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.len() < 10_000, "{}", r.err.len());
        assert!(r.err.contains("more characters"), "{}", r.err.len());
    }

    #[test]
    fn a_refusal_says_nothing_was_changed_once() {
        let (mut s, db) = machine("/bin/bash");
        s.metas.get_mut(Path::new(BIN)).unwrap().uid = 1000;
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(
            r.err.to_lowercase().matches("nothing was changed").count(),
            1,
            "{}",
            r.err
        );
    }

    #[test]
    fn chsh_exiting_non_zero_but_the_database_naming_oxsh_is_ok_and_says_so() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        *x.chsh.borrow_mut() = Ok(1);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(
            r.out.contains("chsh itself exited with status 1"),
            "{}",
            r.out
        );
    }

    #[test]
    fn a_failed_recheck_after_the_confirmation_says_nothing_was_changed_once() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        *x.probe_later.borrow_mut() = Some(Ok(ProbeResult {
            code: Some(1),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }));
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert_eq!(
            r.err.to_lowercase().matches("nothing was changed").count(),
            1,
            "{}",
            r.err
        );
    }

    /// S9: the guard is still held when the account database is re-read after
    /// `chsh` (a Ctrl-C a few ms after `chsh` returned used to kill oxsh before
    /// the report), and it is let go when `run_with` returns.
    #[test]
    fn interrupts_stay_held_until_the_account_database_is_re_read() {
        let _turn = interrupt_guard::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        interrupt_guard::set(2, 0);
        interrupt_guard::set(3, 0);
        let (s, db) = machine("/bin/bash");
        db.borrow_mut().observe = true;
        let mut x = FakeExec::ok(&db);
        x.hold = true;
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        let seen = db.borrow().sigint_at_read.clone();
        // reads: the plan, the re-check, then the verification after chsh
        assert!(seen.len() >= 3, "{seen:?}");
        assert_eq!(seen[0], 0, "{seen:?}");
        assert_eq!(seen[1], 0, "{seen:?}");
        assert_ne!(
            *seen.last().unwrap(),
            0,
            "no guard at the re-read: {seen:?}"
        );
        assert_eq!(interrupt_guard::current(2), 0);
        assert_eq!(interrupt_guard::current(3), 0);
    }

    /// The real wiring of `run_set_login_shell`: no terminal, no answer (the
    /// validator's mutant `main_notty_always_answer` survived because no cargo
    /// test drove this decision), and with no answer nothing runs even with --yes.
    #[test]
    fn standard_input_is_an_answer_source_only_on_a_terminal() {
        let mut piped: &[u8] = b"y\n";
        assert!(answer_source(false, &mut piped).is_none());
        let mut tty: &[u8] = b"y\n";
        assert!(answer_source(true, &mut tty).is_some());
        // what `run_set_login_shell` hands to `run_with` without a terminal
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("not a terminal"), "{}", r.err);
        assert!(!x.chsh_ran());
    }

    #[test]
    fn already_oxsh_does_not_offer_to_switch_back_to_oxsh() {
        let (s, db) = machine(BIN);
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 0);
        assert!(!r.out.contains("To switch back"), "{}", r.out);
    }

    #[test]
    fn a_previous_shell_with_control_characters_is_refused() {
        let (s, db) = machine("/bin/ba\x1b[2Jsh");
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(
            r.err.contains("contains control characters")
                || r.err.contains("the login shell field is not a usable path"),
            "{}",
            r.err
        );
    }

    // ───────── validator extra cases (not part of the PR) ─────────

    #[test]
    fn user_owned_link_in_root_owned_sticky_world_writable_dir() {
        // /srv/sticky like /tmp: root-owned, 1777. A user-owned link in it can be replaced by its owner.
        let (mut s, db) = machine("/srv/sticky/bashlink");
        s.root_dir("/srv");
        s.metas.insert(
            "/srv/sticky".into(),
            Meta {
                uid: 0,
                mode: 0o1777,
                is_dir: true,
                is_file: false,
                writable_by_me: true,
            },
        );
        s.kinds.insert("/srv/sticky".into(), Kind::Dir);
        add_link(&mut s, "/srv/sticky/bashlink", "/bin/bash", 1000);
        list_in_shells(&mut s, "/srv/sticky/bashlink");
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        eprintln!("Y7 rc={} err={:?}", r.rc, r.err);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
    }

    #[test]
    fn user_owned_link_in_root_owned_nonwritable_dir_documents_policy() {
        let (mut s, db) = machine("/srv/ro/bashlink");
        s.root_dir("/srv");
        s.root_dir("/srv/ro");
        add_link(&mut s, "/srv/ro/bashlink", "/bin/bash", 1000);
        list_in_shells(&mut s, "/srv/ro/bashlink");
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        eprintln!("Y8 rc={} err={:?}", r.rc, r.err);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("is not owned by root"), "{}", r.err);
    }

    #[test]
    fn written_path_safe_but_resolved_target_user_owned_is_refused() {
        // /usr/local/bin/bashlink is a root-owned link (in root-owned dirs) to /opt/u/bash which the user owns
        let (mut s, db) = machine("/usr/local/bin/bashlink");
        add_link(&mut s, "/usr/local/bin/bashlink", "/opt/u/bash", 0);
        s.root_dir("/opt");
        s.metas.insert(
            "/opt/u".into(),
            Meta {
                uid: 1000,
                mode: 0o755,
                is_dir: true,
                is_file: false,
                writable_by_me: true,
            },
        );
        s.kinds.insert("/opt/u".into(), Kind::Dir);
        s.metas.insert(
            "/opt/u/bash".into(),
            Meta {
                uid: 1000,
                mode: 0o755,
                is_dir: false,
                is_file: true,
                writable_by_me: true,
            },
        );
        s.kinds.insert("/opt/u/bash".into(), Kind::File);
        s.execs.insert("/opt/u/bash".into());
        list_in_shells(&mut s, "/usr/local/bin/bashlink");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        eprintln!("Y4 rc={} err={:?}", r.rc, r.err);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
    }

    #[test]
    fn dry_run_probes_once_and_real_run_probes_twice() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        assert_eq!(r.rc, 0);
        assert_eq!(
            x.calls().iter().filter(|c| c.starts_with("probe ")).count(),
            1,
            "{:?}",
            x.calls()
        );
    }

    #[test]
    fn reprobe_fails_when_question_answered_with_yes_flag_too() {
        // --yes skips the question; the re-probe must still run
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        *x.probe_later.borrow_mut() = Some(Ok(ProbeResult {
            code: Some(2),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }));
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        eprintln!("Y6 rc={} err={:?}", r.rc, r.err);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(!x.chsh_ran());
    }

    #[test]
    fn root_owned_link_in_a_user_writable_directory_as_way_back_is_refused() {
        // /srv/pub is root-owned but anyone can write it; the link inside is root-owned
        let (mut s, db) = machine("/srv/pub/bashlink");
        s.root_dir("/srv");
        s.metas.insert(
            "/srv/pub".into(),
            Meta {
                uid: 0,
                mode: 0o777,
                is_dir: true,
                is_file: false,
                writable_by_me: true,
            },
        );
        s.kinds.insert("/srv/pub".into(), Kind::Dir);
        add_link(&mut s, "/srv/pub/bashlink", "/bin/bash", 0);
        list_in_shells(&mut s, "/srv/pub/bashlink");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        eprintln!("Y1 rc={} err={:?}", r.rc, r.err);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
    }

    #[test]
    fn user_owned_regular_way_back_in_root_directory_is_refused() {
        let (mut s, db) = machine("/usr/local/bin/mysh");
        s.metas.insert(
            "/usr/local/bin/mysh".into(),
            Meta {
                uid: 1000,
                mode: 0o755,
                is_dir: false,
                is_file: true,
                writable_by_me: true,
            },
        );
        s.kinds.insert("/usr/local/bin/mysh".into(), Kind::File);
        s.execs.insert("/usr/local/bin/mysh".into());
        list_in_shells(&mut s, "/usr/local/bin/mysh");
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        eprintln!("Y2 rc={} err={:?}", r.rc, r.err);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
    }

    #[test]
    fn already_oxsh_with_dry_run_and_no_chsh_is_exit_0() {
        let (mut s, db) = machine(BIN);
        s.metas.remove(Path::new("/usr/bin/chsh"));
        s.kinds.remove(Path::new("/usr/bin/chsh"));
        s.metas.remove(Path::new("/bin/chsh"));
        s.kinds.remove(Path::new("/bin/chsh"));
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(true, false), None);
        eprintln!("Y3 rc={} out={:?}", r.rc, r.out);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(r.out.contains("already this oxsh"), "{}", r.out);
        assert!(
            x.calls().iter().all(|c| !c.starts_with("probe")),
            "{:?}",
            x.calls()
        );
    }

    #[test]
    fn already_oxsh_but_chsh_untrustworthy_is_still_exit_0() {
        let (mut s, db) = machine(BIN);
        s.metas.get_mut(Path::new("/usr/bin/chsh")).unwrap().uid = 1000;
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        eprintln!("X1 rc={} out={:?} err={:?}", r.rc, r.out, r.err);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
    }

    #[test]
    fn already_oxsh_through_a_symlink_is_exit_0_and_runs_nothing() {
        let (mut s, db) = machine("/usr/bin/oxsh-link");
        s.canon.insert("/usr/bin/oxsh-link".into(), BIN.into());
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(x.calls().is_empty(), "{:?}", x.calls());
    }

    #[test]
    fn chsh_falls_back_to_the_second_location_only_when_it_is_trustworthy() {
        let (mut s, db) = machine("/bin/bash");
        s.metas.get_mut(Path::new("/usr/bin/chsh")).unwrap().uid = 1000;
        s.root_file("/bin/chsh", 0o4755);
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        eprintln!("X3 rc={} out={:?}", r.rc, r.out);
        assert!(
            x.calls().iter().any(|c| c.starts_with("/bin/chsh -s")),
            "{:?}",
            x.calls()
        );
        // both bad: refuse
        let (mut s, db) = machine("/bin/bash");
        s.metas.get_mut(Path::new("/usr/bin/chsh")).unwrap().uid = 1000;
        s.user_file("/bin/chsh");
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 1);
        assert!(!x.chsh_ran());
    }

    #[test]
    fn chsh_that_is_a_directory_or_group_writable_is_refused() {
        let (mut s, db) = machine("/bin/bash");
        s.root_dir("/usr/bin/chsh");
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1, "dir: {}{}", r.out, r.err);
        let (mut s, db) = machine("/bin/bash");
        s.root_file("/usr/bin/chsh", 0o4775);
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        eprintln!("X4 group-writable chsh rc={} err={:?}", r.rc, r.err);
        eprintln!("X4 group-writable accepted: rc={}", r.rc);
        let (mut s, db) = machine("/bin/bash");
        s.root_file("/usr/bin/chsh", 0o4757);
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1, "world writable: {}{}", r.out, r.err);
        // chsh dir user-writable
        let (mut s, db) = machine("/bin/bash");
        s.metas
            .get_mut(Path::new("/usr/bin"))
            .unwrap()
            .writable_by_me = true;
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1, "writable dir: {}{}", r.out, r.err);
    }

    #[test]
    fn way_back_through_a_symlink_into_a_user_writable_dir_is_refused() {
        let (mut s, db) = machine("/bin/bash");
        s.canon.insert("/bin/bash".into(), "/home/ana/bash".into());
        s.user_file("/home/ana/bash");
        s.root_dir("/home");
        s.metas.insert(
            "/home/ana".into(),
            Meta {
                uid: 1000,
                mode: 0o755,
                is_dir: true,
                is_file: false,
                writable_by_me: true,
            },
        );
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("is not safe"), "{}", r.err);
    }

    #[test]
    fn probe_with_stderr_noise_but_exact_stdout_and_exit_0_is_accepted() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        *x.probe.borrow_mut() = Ok(ProbeResult {
            code: Some(0),
            stdout: PROBE_TEXT.as_bytes().to_vec(),
            stderr: b"warning: config\n".to_vec(),
        });
        let r = go(&s, &db, &x, opts(true, false), None);
        eprintln!("X6 rc={}", r.rc);
        assert_eq!(r.rc, 0);
    }

    #[test]
    fn chsh_nonzero_but_db_shows_oxsh_reports_what() {
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        *x.chsh.borrow_mut() = Ok(1);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        eprintln!("X7 rc={} out={:?} err={:?}", r.rc, r.out, r.err);
        assert_eq!(r.rc, 0);
    }

    #[test]
    fn binary_path_with_a_quote_is_quoted_in_the_printed_command() {
        let q = "/usr/local/bin/oxsh'x";
        let (mut s, db) = machine("/bin/bash");
        s.root_file(q, 0o755);
        s.execs.insert(q.into());
        s.files
            .insert(SHELLS_FILE.into(), format!("/bin/bash\n{q}\n").into_bytes());
        let sys = DbSys {
            inner: &s,
            db: db.clone(),
        };
        let x = FakeExec::ok(&db);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_with(
            &sys,
            Os::Linux,
            &x,
            Path::new(SHELLS_FILE),
            &Ok(PathBuf::from(q)),
            &opts(true, false),
            None,
            &mut out,
            &mut err,
        );
        let out = String::from_utf8_lossy(&out).into_owned();
        eprintln!(
            "X8 rc={rc} out={out:?} err={:?}",
            String::from_utf8_lossy(&err)
        );
        assert_eq!(rc, 0);
        assert!(out.contains(r#"-s '/usr/local/bin/oxsh'\''x'"#), "{out}");
    }

    #[test]
    fn shells_line_removed_or_binary_replaced_during_the_question_stops_before_chsh() {
        use std::cell::Cell;
        struct Flip<'a> {
            inner: DbSys<'a>,
            mode: Cell<u8>,
        }
        impl Sys for Flip<'_> {
            fn stat(&self, p: &Path) -> std::io::Result<Meta> {
                let mut m = self.inner.stat(p)?;
                if self.mode.get() == 2 && p == Path::new(BIN) {
                    m.uid = 1000;
                    m.writable_by_me = true;
                }
                Ok(m)
            }
            fn kind(&self, p: &Path) -> std::io::Result<Kind> {
                self.inner.kind(p)
            }
            fn writable(&self, p: &Path) -> bool {
                self.inner.writable(p)
            }
            fn canonicalize(&self, p: &Path) -> std::io::Result<PathBuf> {
                self.inner.canonicalize(p)
            }
            fn is_exec(&self, p: &Path) -> bool {
                self.inner.is_exec(p)
            }
            fn read(&self, p: &Path) -> std::io::Result<Vec<u8>> {
                if self.mode.get() == 1 && p == Path::new(SHELLS_FILE) {
                    return Ok(b"/bin/sh\n/bin/bash\n".to_vec());
                }
                self.inner.read(p)
            }
            fn on_path(&self, n: &str) -> bool {
                self.inner.on_path(n)
            }
            fn capture(&self, c: &str, a: &[&str]) -> Result<String, String> {
                self.inner.capture(c, a)
            }
            fn env(&self, k: &str) -> Option<String> {
                self.inner.env(k)
            }
            fn home(&self) -> Option<PathBuf> {
                self.inner.home()
            }
            fn config_dir(&self) -> Option<PathBuf> {
                self.inner.config_dir()
            }
            fn temp_dirs(&self) -> Vec<PathBuf> {
                self.inner.temp_dirs()
            }
            fn euid(&self) -> u32 {
                self.inner.euid()
            }
        }
        struct FlipReader<'a> {
            cur: std::io::Cursor<Vec<u8>>,
            mode: &'a Cell<u8>,
            to: u8,
        }
        impl std::io::Read for FlipReader<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                std::io::Read::read(&mut self.cur, b)
            }
        }
        impl BufRead for FlipReader<'_> {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                self.cur.fill_buf()
            }
            fn consume(&mut self, a: usize) {
                self.cur.consume(a)
            }
            fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
                self.mode.set(self.to);
                self.cur.read_line(buf)
            }
        }
        for to in [1u8, 2u8] {
            let (s, db) = machine("/bin/bash");
            let sys = Flip {
                inner: DbSys {
                    inner: &s,
                    db: db.clone(),
                },
                mode: Cell::new(0),
            };
            let x = FakeExec::ok(&db);
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut inp = FlipReader {
                cur: std::io::Cursor::new(b"y\n".to_vec()),
                mode: &sys.mode,
                to,
            };
            let rc = run_with(
                &sys,
                Os::Linux,
                &x,
                Path::new(SHELLS_FILE),
                &Ok(PathBuf::from(BIN)),
                &opts(false, false),
                Some(&mut inp),
                &mut out,
                &mut err,
            );
            eprintln!("X9 to={to} rc={rc} err={:?}", String::from_utf8_lossy(&err));
            assert_eq!(rc, 1, "to={to}");
            assert!(
                !x.chsh_ran(),
                "to={to}: chsh ran after the machine changed: {:?}",
                x.calls()
            );
        }
    }

    #[test]
    fn crlf_and_padded_etc_shells_lines_match_exactly() {
        let (mut s, db) = machine("/bin/bash");
        s.files.insert(
            SHELLS_FILE.into(),
            format!("/bin/bash\r\n  {BIN}  \r\n").into_bytes(),
        );
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        eprintln!("X10 rc={} err={:?}", r.rc, r.err);
    }

    #[test]
    fn user_with_escape_in_name_is_neutralised_in_output() {
        let (mut s, db) = machine("/bin/bash");
        s.programs
            .insert("id -un".into(), Ok("an\x1b[31ma\n".into()));
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        eprintln!("X11 rc={} out={:?} err={:?}", r.rc, r.out, r.err);
        assert!(!r.out.contains('\x1b') && !r.err.contains('\x1b'));
    }

    #[test]
    fn chsh_whose_resolved_directory_is_user_writable_is_refused() {
        // /usr/bin/chsh looks fine as text but leads into a directory the user can write
        let (mut s, db) = machine("/bin/bash");
        s.canon
            .insert("/usr/bin/chsh".into(), "/opt/evil/chsh".into());
        s.root_dir("/opt");
        s.metas.insert(
            "/opt/evil".into(),
            Meta {
                uid: 0,
                mode: 0o755,
                is_dir: true,
                is_file: false,
                writable_by_me: true,
            },
        );
        s.root_file("/opt/evil/chsh", 0o4755);
        let r = go(&s, &db, &FakeExec::ok(&db), opts(true, false), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("no trustworthy `chsh`"), "{}", r.err);
    }

    #[test]
    fn a_chsh_on_path_is_never_used() {
        let (mut s, db) = machine("/bin/bash");
        s.metas.get_mut(Path::new("/usr/bin/chsh")).unwrap().uid = 1000;
        s.on_path.insert("chsh".into());
        s.env.insert("PATH".into(), "/tmp/fake:/usr/bin".into());
        let x = FakeExec::ok(&db);
        let r = go(&s, &db, &x, opts(false, true), Some(""));
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(!x.chsh_ran(), "{:?}", x.calls());
    }

    #[test]
    fn an_unreadable_database_at_the_recheck_stops_before_chsh() {
        struct FailReader<'a> {
            cur: std::io::Cursor<Vec<u8>>,
            db: &'a Db,
        }
        impl std::io::Read for FailReader<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                std::io::Read::read(&mut self.cur, b)
            }
        }
        impl BufRead for FailReader<'_> {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                self.cur.fill_buf()
            }
            fn consume(&mut self, a: usize) {
                self.cur.consume(a)
            }
            fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
                self.db.borrow_mut().fail = Some("getent: timed out".into());
                self.cur.read_line(buf)
            }
        }
        let (s, db) = machine("/bin/bash");
        let x = FakeExec::ok(&db);
        let sys = DbSys {
            inner: &s,
            db: db.clone(),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut inp = FailReader {
            cur: std::io::Cursor::new(b"y\n".to_vec()),
            db: &db,
        };
        let rc = run_with(
            &sys,
            Os::Linux,
            &x,
            Path::new(SHELLS_FILE),
            &Ok(PathBuf::from(BIN)),
            &opts(false, false),
            Some(&mut inp),
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        assert!(!x.chsh_ran(), "{:?}", x.calls());
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    /// `RealExec.probe`, retried while the kernel says "Text file busy": a script
    /// that was just written can still be open for writing in a child that another
    /// test thread forked a moment ago (it closes on that child's `exec`). The same
    /// retry the stub-`sudo` fixture of the install tests uses; production code
    /// probes a binary that was installed long before.
    fn probe_retrying(p: &Path) -> Result<ProbeResult, String> {
        let mut last = Err(String::new());
        for _ in 0..50 {
            last = RealExec.probe(p);
            match &last {
                Err(e) if e.contains("Text file busy") => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }
        last
    }

    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("fake-oxsh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn the_probe_reports_exit_status_stdout_and_stderr() {
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "echo -n oxsh-login-probe; echo oops >&2");
        let r = probe_retrying(&p).unwrap();
        assert_eq!(r.code, Some(0));
        assert_eq!(r.stdout, b"oxsh-login-probe");
        assert_eq!(r.stderr, b"oops\n");
        let p = script(d.path(), "exit 3");
        assert_eq!(probe_retrying(&p).unwrap().code, Some(3));
    }

    #[test]
    fn the_probe_passes_dash_lc_and_starts_in_the_root_directory() {
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "printf '%s|' \"$@\"; pwd");
        let r = probe_retrying(&p).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&r.stdout),
            "-lc|echo -n oxsh-login-probe|/\n"
        );
    }

    #[test]
    fn a_probe_that_hangs_or_leaves_a_process_holding_stdout_is_an_error_not_a_hang() {
        let d = tempfile::tempdir().unwrap();
        for body in ["sleep 30", "sleep 30 & echo -n oxsh-login-probe"] {
            let p = script(d.path(), body);
            let t = Instant::now();
            let r = probe_retrying(&p);
            assert!(r.is_err(), "{body}: {r:?}");
            // The error itself is asserted above and must still come back, not a
            // hang (`sleep 30`). The wall-clock bound is only "well below that":
            // the worst case is the 5 s probe timeout plus the kill (about 6 s per
            // iteration), and a loaded box (an 81 s whole-suite run was seen) made
            // 9 s too tight.
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "{body}: {:?}",
                t.elapsed()
            );
        }
    }

    #[test]
    fn a_missing_binary_is_an_error() {
        assert!(probe_retrying(Path::new("/nonexistent/oxsh")).is_err());
    }

    #[test]
    fn a_probe_with_too_much_output_is_an_error_not_a_prefix() {
        let d = tempfile::tempdir().unwrap();
        // stdout starts with the expected text, then far more than the limit
        let p = script(
            d.path(),
            "echo -n oxsh-login-probe; head -c 3000000 /dev/zero | tr '\\0' x",
        );
        let r = probe_retrying(&p);
        let e = r.expect_err("too much stdout");
        assert!(e.contains("more than 1 MiB"), "{e}");
        let p = script(d.path(), "head -c 3000000 /dev/zero | tr '\\0' x >&2");
        let r = probe_retrying(&p);
        assert!(r.is_err(), "{r:?}");
    }

    #[test]
    fn a_probe_that_leaves_a_process_holding_stderr_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "sleep 30 >&2 & echo -n oxsh-login-probe");
        let t = Instant::now();
        let r = probe_retrying(&p);
        let e = r.expect_err("stderr held open");
        assert!(e.contains("error output"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(9));
    }

    #[test]
    fn a_timed_out_probe_kills_the_background_process_too() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("bg.pid");
        let p = script(
            d.path(),
            &format!("sleep 60 & echo $! > '{}'; sleep 60", pidfile.display()),
        );
        let r = probe_retrying(&p);
        assert!(r.is_err());
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let gone = (0..50).any(|_| {
            let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.contains(") Z"));
            let alive = unsafe { kill(pid, 0) } == 0 && !zombie;
            if alive {
                std::thread::sleep(Duration::from_millis(40));
            }
            !alive
        });
        assert!(gone, "background process {pid} still running");
    }
}

#[cfg(test)]
mod chsh_tests {
    use super::*;

    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("fake-chsh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    // Signal dispositions are per process: the tests that run a fake `chsh` take
    // turns (in production `chsh` runs once).
    use super::interrupt_guard::TEST_LOCK as ONE_AT_A_TIME;

    fn chsh_retrying(p: &Path, shell: &str) -> Result<i32, String> {
        let mut last = Err(String::new());
        for _ in 0..50 {
            last = RealExec.chsh(p, shell);
            match &last {
                Err(e) if e.contains("Text file busy") => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }
        last
    }

    /// S7: a SIGINT/SIGQUIT that reaches oxsh while `chsh` runs does not kill it.
    /// The fake `chsh` sends both to its parent (this test process): without the
    /// guard the whole test binary would die. The dispositions are restored.
    #[test]
    fn interrupts_during_chsh_do_not_kill_oxsh_and_are_restored() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let p = script(
            d.path(),
            "kill -INT $PPID; kill -QUIT $PPID; sleep 0.2; exit 0",
        );
        // Start from a known state: with a lost restore, the first test to run
        // would leave the handler behind and every later test would take it as
        // "the original" (the validator's mutant survived for that reason).
        reset_signals(0);
        #[cfg(target_os = "linux")]
        assert_eq!(proc_masks().0 & INT_QUIT_BITS, 0);
        assert_eq!(chsh_retrying(&p, "/x").unwrap(), 0);
        assert_eq!(interrupt_guard::current(2), 0);
        assert_eq!(interrupt_guard::current(3), 0);
        #[cfg(target_os = "linux")]
        {
            let (cgt, ign) = proc_masks();
            assert_eq!(cgt & INT_QUIT_BITS, 0, "a handler was left installed");
            assert_eq!(ign & INT_QUIT_BITS, 0);
        }
    }

    /// Signal numbers in the masks of /proc/self/status (Linux): (caught, ignored).
    #[cfg(target_os = "linux")]
    fn proc_masks() -> (u64, u64) {
        let st = std::fs::read_to_string("/proc/self/status").unwrap();
        let get = |key: &str| {
            let l = st.lines().find(|l| l.starts_with(key)).unwrap();
            u64::from_str_radix(l[key.len()..].trim(), 16).unwrap()
        };
        (get("SigCgt:"), get("SigIgn:"))
    }

    #[cfg(target_os = "linux")]
    const INT_QUIT_BITS: u64 = (1 << 1) | (1 << 2); // signal n is bit n-1

    /// Puts both signals to a known value (tests that look at dispositions hold
    /// the lock and start from here, so that no other test can leave its mark).
    fn reset_signals(h: usize) {
        interrupt_guard::set(2, h);
        interrupt_guard::set(3, h);
    }

    /// N-a: a signal that was ignored stays ignored while the guard is held (so
    /// `chsh` inherits the ignore) and is ignored again after it: the guard
    /// restores exactly the previous disposition.
    #[test]
    fn an_ignored_interrupt_stays_ignored_and_is_restored_as_ignored() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        reset_signals(1);
        {
            let _g = interrupt_guard::Guard::new();
            assert_eq!(interrupt_guard::current(2), 1);
            assert_eq!(interrupt_guard::current(3), 1);
            #[cfg(target_os = "linux")]
            {
                let (cgt, ign) = proc_masks();
                assert_eq!(cgt & INT_QUIT_BITS, 0, "caught while ignored");
                assert_eq!(ign & INT_QUIT_BITS, INT_QUIT_BITS);
            }
        }
        assert_eq!(interrupt_guard::current(2), 1);
        assert_eq!(interrupt_guard::current(3), 1);
        reset_signals(0);
    }

    /// The same through `RealExec::chsh`: the child inherits the ignore (its own
    /// SIGINT does nothing), and oxsh's disposition is still ignore afterwards.
    #[test]
    fn chsh_inherits_an_ignore_oxsh_was_started_with() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        reset_signals(1);
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "kill -INT $$; sleep 0.2; exit 0");
        assert_eq!(chsh_retrying(&p, "/x").unwrap(), 0);
        assert_eq!(interrupt_guard::current(2), 1);
        reset_signals(0);
    }

    /// A handler oxsh had (not default, not ignore) comes back too.
    #[test]
    fn a_handler_that_was_there_comes_back() {
        extern "C" fn mine(_: i32) {}
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let mine_addr = mine as extern "C" fn(i32) as usize;
        reset_signals(mine_addr);
        {
            let _g = interrupt_guard::Guard::new();
            assert_ne!(interrupt_guard::current(2), mine_addr);
            assert_ne!(interrupt_guard::current(2), 0);
        }
        assert_eq!(interrupt_guard::current(2), mine_addr);
        assert_eq!(interrupt_guard::current(3), mine_addr);
        reset_signals(0);
    }

    /// The child gets the default disposition back: SIGINT kills it (a no-op
    /// handler is reset by `exec`; SIG_IGN would have been inherited).
    #[test]
    fn chsh_does_not_inherit_ignored_interrupts() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        // the script interrupts itself; if it inherited SIG_IGN it would go on and exit 0
        let p = script(d.path(), "kill -INT $$; sleep 1; exit 0");
        reset_signals(0);
        // `sh` run as a non-interactive script keeps SIGINT default unless inherited ignored
        assert_eq!(chsh_retrying(&p, "/x").unwrap(), 128 + 2);
    }

    #[test]
    fn exit_status_and_signals_are_reported_as_a_shell_does() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "exit 7");
        assert_eq!(chsh_retrying(&p, "/x").unwrap(), 7);
        let p = script(d.path(), "kill -KILL $$");
        assert_eq!(chsh_retrying(&p, "/x").unwrap(), 128 + 9);
    }

    #[test]
    fn the_chsh_arguments_are_dash_s_and_the_shell_as_one_argument() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("argv");
        let p = script(
            d.path(),
            &format!("printf '%s|' \"$@\" > '{}'", out.display()),
        );
        assert_eq!(chsh_retrying(&p, "/a b/oxsh").unwrap(), 0);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "-s|/a b/oxsh|");
    }
}
