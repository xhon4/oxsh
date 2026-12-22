//! The zsh syntax oracle for `--import-zsh` (spec v2.0).
//!
//! Every leak found in rounds 7-10 had one shape: the zshrc already held a
//! zsh syntax error before the imported line, so zsh aborted sourcing and
//! never defined the later aliases, while oxsh's own (deliberately partial)
//! follower kept reading. Instead of rebuilding zsh's grammar, oxsh asks zsh
//! itself, in parse-only mode: `<zsh> -n -f -- <absolute path>`. Under `-n`
//! (NO_EXEC) zsh parses the file without running any command; `-f` (NO_RCS)
//! skips the startup files. The command is run directly (no shell), with
//! standard input from `/dev/null`, a minimal environment, its own process
//! group, a hard timeout and capped output.
//!
//! The oracle never decides that a file is fine when it could not check it:
//! every failure (no zsh, cannot start, timeout, unreadable output) is
//! reported as "not performed", and a non-zero exit without a readable error
//! line stops the translation at line 1 (fail closed).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Hard limit for the zsh run.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// Most bytes kept from zsh's standard output and standard error.
pub const OUTPUT_CAP: usize = 256 * 1024;
/// Environment variable naming the zsh to use (an absolute path, or a name
/// looked up on `PATH`). `--zsh PATH` takes precedence.
pub const ENV_ZSH: &str = "OXSH_IMPORT_ZSH";

/// What the command line and environment say about the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// `--no-zsh-check`.
    Disabled,
    /// `--zsh PATH`.
    Explicit(OsString),
    /// `OXSH_IMPORT_ZSH`.
    FromEnv(OsString),
    /// Look for `zsh` on `PATH`.
    Search,
}

/// The outcome of the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// zsh parsed the whole file without a syntax error (exit status 0). It
    /// may have printed diagnostics that do not stop it, such as a missing
    /// module; those are kept in `notes`.
    Clean { zsh: String, notes: Vec<String> },
    /// zsh reported an error on `line` (1-based): stop there.
    Error {
        line: usize,
        message: String,
        zsh: String,
        /// Set when the stop line was found by checking line prefixes,
        /// because zsh's reported line can be later than the start of the
        /// bad construct (spec v2.3). The text says how.
        refined: Option<String>,
    },
    /// zsh failed without a readable error line: stop at line 1.
    Unclear { why: String, zsh: String },
    /// The check was not performed; the built-in checks are the only guard.
    NotPerformed { why: String },
}

/// How zsh prints a file name in its messages (`nicezputs`): `\`, newline
/// and tab as backslash escapes, other control bytes as `^X`, bytes that are
/// not part of a valid UTF-8 sequence as `\M-` plus the 7-bit form.
fn nice_bytes(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    let mut i = 0;
    while i < name.len() {
        let b = name[i];
        // a valid multi-byte UTF-8 sequence is printed as it is
        let len = match b {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        if len > 1 && i + len <= name.len() && std::str::from_utf8(&name[i..i + len]).is_ok() {
            out.extend_from_slice(&name[i..i + len]);
            i += len;
            continue;
        }
        let mut c = b;
        if c & 0x80 != 0 {
            out.extend_from_slice(b"\\M-");
            c &= 0x7f;
        }
        match c {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0..=31 => {
                out.push(b'^');
                out.push(c + 64);
            }
            127 => out.extend_from_slice(b"^?"),
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

/// One parsed diagnostic: the line it names and its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: usize,
    pub message: String,
}

/// Read zsh's standard error for the file `name` (as passed to zsh).
///
/// Each diagnostic is `<name>:<line>: <message>`. The name may itself hold
/// `:`, digits or escaped newlines, so the match is anchored on the name as
/// zsh prints it, never on splitting at `:`. Returns every diagnostic in
/// order (empty if there is no output), or `Err` with the first output line
/// that is not a diagnostic for this file.
pub fn parse_stderr(stderr: &[u8], name: &OsStr) -> Result<Vec<Diagnostic>, String> {
    use std::os::unix::ffi::OsStrExt;
    let mut found = Vec::new();
    if stderr.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(found);
    }
    let raw = name.as_bytes();
    let nice = nice_bytes(raw);
    let mut prefixes: Vec<Vec<u8>> = vec![nice.clone()];
    if nice != raw {
        prefixes.push(raw.to_vec());
    }
    let mut pos = 0;
    while pos < stderr.len() {
        let rest = &stderr[pos..];
        if rest.iter().all(|b| b.is_ascii_whitespace()) {
            break;
        }
        let mut matched = None;
        for p in &prefixes {
            if let Some(after) = rest.strip_prefix(p.as_slice())
                && let Some(after) = after.strip_prefix(b":")
            {
                let digits = after.iter().take_while(|b| b.is_ascii_digit()).count();
                if digits > 0
                    && digits <= 12
                    && after.get(digits) == Some(&b':')
                    && after.get(digits + 1) == Some(&b' ')
                {
                    let line: usize = std::str::from_utf8(&after[..digits])
                        .ok()
                        .and_then(|d| d.parse().ok())
                        .unwrap_or(0);
                    let msg_start = digits + 2;
                    let msg_end = after[msg_start..]
                        .iter()
                        .position(|b| *b == b'\n')
                        .map_or(after.len(), |k| k + msg_start);
                    matched = Some((line, after[msg_start..msg_end].to_vec(), p.len()));
                    break;
                }
            }
        }
        let Some((line, msg, plen)) = matched else {
            let end = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
            return Err(String::from_utf8_lossy(&rest[..end]).into_owned());
        };
        found.push(Diagnostic {
            line,
            message: String::from_utf8_lossy(&msg).into_owned(),
        });
        // advance past this message; the name may contain newlines, so skip
        // by the message end, not by lines
        let digits = {
            let after = &rest[plen + 1..];
            after.iter().take_while(|b| b.is_ascii_digit()).count()
        };
        pos += plen + 1 + digits + 2 + msg.len();
        if stderr.get(pos) == Some(&b'\n') {
            pos += 1;
        }
    }
    Ok(found)
}

/// A diagnostic that only says a loadable module is missing (`bindkey`,
/// `zstyle`, ... load `zsh/zle` while parsing). zsh carries on after it.
fn is_module_notice(message: &str) -> bool {
    message.starts_with("failed to load module")
}

/// Is `p` an executable regular file?
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Find the zsh to run. `path_env` is the `PATH` to search.
pub fn locate(choice: &Choice, path_env: Option<&OsStr>) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    let lookup = |name: &OsStr, what: &str| -> Result<PathBuf, String> {
        let n = Path::new(name);
        if n.components().count() > 1 || name.as_bytes().contains(&b'/') {
            let abs = std::path::absolute(n).map_err(|e| format!("{what}: {e}"))?;
            return if is_executable(&abs) {
                Ok(abs)
            } else {
                Err(format!(
                    "{what} {} is not an executable file",
                    abs.display()
                ))
            };
        }
        let Some(path) = path_env else {
            return Err(format!("{what}: PATH is not set"));
        };
        for dir in std::env::split_paths(path) {
            // never look in the current directory or a relative directory
            if !dir.is_absolute() {
                continue;
            }
            let cand = dir.join(n);
            if is_executable(&cand) {
                return Ok(cand);
            }
        }
        Err(format!(
            "{what} `{}` was not found on PATH",
            name.to_string_lossy()
        ))
    };
    match choice {
        Choice::Disabled => Err("disabled by --no-zsh-check".into()),
        Choice::Explicit(p) if p.is_empty() => Err("--zsh: the path is empty".into()),
        Choice::Explicit(p) => lookup(p, "--zsh"),
        Choice::FromEnv(p) if p.is_empty() => Err(format!("{ENV_ZSH} is empty")),
        Choice::FromEnv(p) => lookup(p, ENV_ZSH),
        Choice::Search => lookup(OsStr::new("zsh"), "zsh"),
    }
}

struct Run {
    code: Option<i32>,
    signal: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_cut: bool,
    stderr_cut: bool,
    timed_out: bool,
}

fn read_capped<R: std::io::Read>(mut r: R) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut cut = false;
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = OUTPUT_CAP.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
                if n > room {
                    cut = true; // keep draining so zsh never blocks on a full pipe
                }
            }
        }
    }
    (kept, cut)
}

/// A fresh private directory (mode 0700) that zsh uses as its current
/// directory and as the place for `=(...)` temporary files. It is removed
/// when dropped, also after an error or a timeout.
struct PrivateDir {
    path: PathBuf,
}

impl PrivateDir {
    fn create() -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        // an empty or relative TMPDIR gives a relative temp dir; zsh then
        // runs with that directory as its cwd and cannot open the relative
        // path of the copy (exit 127). Use /tmp in that case.
        let base = std::env::temp_dir();
        let base = if base.is_absolute() {
            base
        } else {
            PathBuf::from("/tmp")
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        for attempt in 0..16u32 {
            let path = base.join(format!(
                "oxsh-zsh-check-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            // create_dir fails if the name exists (including a symlink), so
            // an existing entry is never reused
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "cannot create a private temporary directory in {}: {e}",
                        base.display()
                    ));
                }
            }
        }
        Err("cannot create a private temporary directory: names taken".into())
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run_zsh(zsh: &Path, file: &Path, timeout: Duration, work: &Path) -> Result<Run, String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut child = Command::new(zsh)
        .arg("-n")
        .arg("-f")
        .arg("--")
        .arg(file)
        // `=(...)` makes zsh create a temporary file while parsing, even
        // under -n; it is created relative to the current directory, so the
        // cwd must be writable (a private directory), not `/`.
        .current_dir(work)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("TMPPREFIX", work.join("zsh"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", zsh.display()))?;
    let so = child.stdout.take().expect("stdout is piped");
    let se = child.stderr.take().expect("stderr is piped");
    let t_out = std::thread::spawn(move || read_capped(so));
    let t_err = std::thread::spawn(move || read_capped(se));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                timed_out = true;
                unsafe extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                // SAFETY: plain syscall; the child is not reaped yet, so its
                // pid (= its process group id) cannot belong to anybody else.
                unsafe {
                    kill(-(child.id() as i32), 9);
                }
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };
    let (stdout, stdout_cut) = t_out.join().unwrap_or((Vec::new(), true));
    let (stderr, stderr_cut) = t_err.join().unwrap_or((Vec::new(), true));
    use std::os::unix::process::ExitStatusExt;
    Ok(Run {
        code: status.and_then(|s| s.code()),
        signal: status.is_some_and(|s| s.signal().is_some()),
        stdout,
        stderr,
        stdout_cut,
        stderr_cut,
        timed_out,
    })
}

/// Most prefix checks (`zsh -n -f` on line prefixes) for one error.
const MAX_PREFIX_CHECKS: usize = 4096;

/// End offsets of the lines of `bytes`: `ends[k - 1]` is the offset just
/// after line `k` (including its newline). A last line without a newline
/// counts too.
fn line_ends(bytes: &[u8]) -> Vec<usize> {
    let mut ends: Vec<usize> = bytes
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .map(|(i, _)| i + 1)
        .collect();
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        ends.push(bytes.len());
    }
    ends
}

/// Is the line blank or a comment (only whitespace, or whitespace then `#`)?
fn blank_or_comment(line: &[u8]) -> bool {
    let t = line.trim_ascii_start();
    t.is_empty() || t.starts_with(b"#")
}

/// Result of one prefix check.
enum Prefix {
    Clean,
    NotClean,
    Failed(String),
}

fn check_prefix(zsh: &Path, checked: &Path, work: &Path, bytes: &[u8], left: Duration) -> Prefix {
    if std::fs::write(checked, bytes).is_err() {
        return Prefix::Failed("cannot write the prefix for the zsh syntax check".into());
    }
    let run = match run_zsh(zsh, checked, left, work) {
        Ok(r) => r,
        Err(why) => return Prefix::Failed(why),
    };
    if run.timed_out {
        return Prefix::Failed("a prefix check did not finish in time".into());
    }
    if run.signal {
        return Prefix::Failed("zsh was killed by a signal during a prefix check".into());
    }
    if run.stdout_cut || run.stderr_cut {
        return Prefix::Failed("a prefix check wrote too much output".into());
    }
    match run.code {
        Some(0) => Prefix::Clean,
        Some(126) | Some(127) | None => Prefix::Failed("zsh could not check a prefix".into()),
        Some(_) => Prefix::NotClean,
    }
}

/// Spec v2.4: zsh can report a parse error on a line later than the start of
/// the bad construct, even past the end of the file. Search backwards from
/// the line before the reported error for the largest `k` whose first `k`
/// lines parse cleanly as a complete file (`zsh -n -f` exit 0): lines 1..=k
/// are then kept. Lines that are blank or comments are not checked (see
/// `boundary`: the line before them decides). The search first looks at the
/// candidates just below the reported line one by one, then doubles the
/// step, so a bad construct that starts far above costs logarithmically many
/// checks; once a clean prefix is found, the gap above it is searched the
/// same way. If the budget or the cap runs out, the largest clean prefix
/// found so far is used (line 1 if none): everything kept is proven clean.
#[allow(clippy::too_many_arguments)]
fn refine_error(
    line: usize,
    message: String,
    zsh: &Path,
    zsh_s: &str,
    parsed: &[u8],
    work: &Path,
    checked: &Path,
    deadline: Instant,
) -> Outcome {
    refine_error_with_cap(
        line,
        message,
        zsh,
        zsh_s,
        parsed,
        work,
        checked,
        deadline,
        MAX_PREFIX_CHECKS,
    )
}

#[allow(clippy::too_many_arguments)]
fn refine_error_with_cap(
    line: usize,
    message: String,
    zsh: &Path,
    zsh_s: &str,
    parsed: &[u8],
    work: &Path,
    checked: &Path,
    deadline: Instant,
    max_checks: usize,
) -> Outcome {
    let ends = line_ends(parsed);
    let n = ends.len();
    let start = |k: usize| if k == 0 { 0 } else { ends[k - 1] };
    let content = |k: usize| k >= 1 && !blank_or_comment(&parsed[start(k - 1)..ends[k - 1]]);
    // last line that is not blank or a comment
    let last_content = (1..=n).rev().find(|&k| content(k)).unwrap_or(0);
    // candidates: prefixes of 1..hi lines
    let hi = line.saturating_sub(1).min(n);
    // the boundary at or below k: skip blank and comment lines, whose prefix
    // says nothing new (a comment line does not end an open construct, and
    // a prefix that ends in a comment is judged by the lines before it)
    let boundary = |k: usize| -> usize {
        let mut b = k;
        while b >= 1 && !content(b) {
            b -= 1;
        }
        b
    };
    let mut checks = 0usize;
    let mut limited: Option<String> = None;
    let mut clean: std::collections::HashMap<usize, bool> = std::collections::HashMap::new();
    let mut best = 0usize; // largest boundary proven clean
    // is the prefix of the first `b` lines clean? None: cannot check
    let mut is_clean =
        |b: usize, checks: &mut usize, limited: &mut Option<String>| -> Option<bool> {
            if b == 0 {
                return Some(true);
            }
            if let Some(&c) = clean.get(&b) {
                return Some(c);
            }
            if *checks >= max_checks {
                *limited = Some(format!(
                    "more than {max_checks} prefix checks would be needed"
                ));
                return None;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                *limited = Some("the time budget ran out".into());
                return None;
            }
            *checks += 1;
            match check_prefix(zsh, checked, work, &parsed[..ends[b - 1]], left) {
                Prefix::Clean => {
                    clean.insert(b, true);
                    Some(true)
                }
                Prefix::NotClean => {
                    clean.insert(b, false);
                    Some(false)
                }
                Prefix::Failed(why) => {
                    *limited = Some(why);
                    None
                }
            }
        };
    // Search the boundaries in 0..=top for the largest clean one. `lo` is
    // the largest boundary known clean (0 is clean: the empty prefix), and
    // everything above `top` is known or assumed not clean.
    let mut complete = true;
    let mut top = boundary(hi);
    let mut lo = 0usize;
    'search: loop {
        if top <= lo {
            break;
        }
        // 1. look down from `top`, doubling the step, until a clean
        // boundary is found
        let mut step = 1usize;
        let mut probe = top;
        let found = loop {
            match is_clean(probe, &mut checks, &mut limited) {
                Some(true) => break probe,
                Some(false) => {}
                None => {
                    complete = false;
                    break 'search;
                }
            }
            if probe <= lo {
                break lo;
            }
            probe = boundary(probe.saturating_sub(step)).max(lo);
            step = step.saturating_mul(2);
        };
        lo = lo.max(found);
        best = best.max(found);
        // 2. the largest clean boundary is in found..=top. Move `top` down
        // to the boundary just below the lowest probe known not clean, and
        // look up from `found`, doubling the step, while prefixes are clean.
        let upper = boundary(top.saturating_sub(1));
        // (boundaries between `upper` and `top` do not exist or are blank)
        if upper <= found {
            break;
        }
        step = 1;
        let mut q = found;
        loop {
            let next = {
                let mut x = (q + step).min(upper);
                // move x up to a boundary (content line) if it is not one
                while x < upper && !content(x) {
                    x += 1;
                }
                x
            };
            if next <= q {
                break;
            }
            match is_clean(next, &mut checks, &mut limited) {
                Some(true) => {
                    q = next;
                    best = best.max(q);
                    lo = lo.max(q);
                    if q >= upper {
                        break 'search;
                    }
                }
                Some(false) => {
                    // the largest clean boundary is below `next`
                    top = boundary(next.saturating_sub(1));
                    break;
                }
                None => {
                    complete = false;
                    break 'search;
                }
            }
            step = step.saturating_mul(2);
        }
        if top <= lo {
            break;
        }
    }
    let k_good = best;
    let stop = (k_good + 1).min(line);
    let past_content = line > last_content;
    if complete && stop == line && !past_content {
        return Outcome::Error {
            line,
            message,
            zsh: zsh_s.to_string(),
            refined: None,
        };
    }
    let mut refined = if past_content {
        format!(
            "zsh reports it on line {line}, past the last line with a command, so a construct is not terminated; the first {k_good} line(s) parse cleanly, so the translation stops at line {stop}"
        )
    } else if stop < line {
        format!(
            "zsh reports it on line {line}, but only the first {k_good} line(s) parse cleanly as complete input, so the bad construct starts earlier and the translation stops at line {stop}"
        )
    } else {
        format!("zsh reports it on line {line}; the translation stops at line {stop}")
    };
    if !complete {
        let why = limited.unwrap_or_else(|| "the prefix checks stopped".into());
        refined.push_str(&format!(
            "; the search for where the bad construct starts stopped early ({why}), so it stops at the last prefix proven clean"
        ));
    }
    Outcome::Error {
        line: stop,
        message,
        zsh: zsh_s.to_string(),
        refined: Some(refined),
    }
}

/// Run the syntax check on `file` (the zshrc that was read).
/// `parsed` is the content of `file` that oxsh read and translates.
pub fn check(choice: &Choice, file: &Path, parsed: &[u8], path_env: Option<&OsStr>) -> Outcome {
    check_with_timeout(choice, file, parsed, path_env, TIMEOUT)
}

pub fn check_with_timeout(
    choice: &Choice,
    file: &Path,
    parsed: &[u8],
    path_env: Option<&OsStr>,
    timeout: Duration,
) -> Outcome {
    if *choice == Choice::Disabled {
        return Outcome::NotPerformed {
            why: "disabled by --no-zsh-check".into(),
        };
    }
    let zsh = match locate(choice, path_env) {
        Ok(z) => z,
        Err(why) => return Outcome::NotPerformed { why },
    };
    let zsh_s = zsh.display().to_string();
    // an absolute path never starts with `-` and does not depend on zsh's cwd
    let abs = match std::path::absolute(file) {
        Ok(a) => a,
        Err(e) => {
            return Outcome::NotPerformed {
                why: format!("cannot make the path of {} absolute: {e}", file.display()),
            };
        }
    };
    let work = match PrivateDir::create() {
        Ok(w) => w,
        Err(why) => return Outcome::NotPerformed { why },
    };
    // zsh checks a copy of the input under a fixed ASCII name inside the
    // private directory. Under LC_ALL=C zsh prints a non-ASCII byte of a
    // file name as `\M-...`, so a diagnostic for a file such as `uni-é`
    // would not be recognised and the import would fail closed, losing the
    // aliases before the error. The copy holds the bytes that are on disk
    // now; if they differ from what oxsh parsed (`parsed`), the file changed
    // in between and the check is not used.
    let checked = work.path.join("input.zsh");
    let copy = std::fs::read(&abs).and_then(|now| {
        use std::os::unix::fs::OpenOptionsExt;
        if now != parsed {
            return Err(std::io::Error::other("the file changed after oxsh read it"));
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&checked)?;
        std::io::Write::write_all(&mut f, &now)
    });
    if let Err(e) = copy {
        return Outcome::NotPerformed {
            why: format!(
                "cannot copy {} for the zsh syntax check: {e}",
                abs.display()
            ),
        };
    }
    // the prefix checks of spec v2.3 share the time budget of the check
    let deadline = Instant::now() + timeout;
    let run = match run_zsh(&zsh, &checked, timeout, &work.path) {
        Ok(r) => r,
        Err(why) => return Outcome::NotPerformed { why },
    };
    if run.timed_out {
        return Outcome::NotPerformed {
            why: format!(
                "{zsh_s} -n -f did not finish within {} s",
                timeout.as_secs_f32()
            ),
        };
    }
    // a crash (not our own timeout kill, handled above) is not "no error"
    // and not a reason to trust the weaker built-in checks alone: fail closed
    if run.signal {
        return Outcome::Unclear {
            why: format!(
                "{zsh_s} -n -f was killed by a signal; use --no-zsh-check to import with the weaker built-in checks only"
            ),
            zsh: zsh_s,
        };
    }
    if run.stderr_cut || run.stdout_cut {
        return Outcome::NotPerformed {
            why: format!(
                "{zsh_s} -n -f wrote more than {} KiB of output",
                OUTPUT_CAP / 1024
            ),
        };
    }
    let code = run.code.unwrap_or(-1);
    if code == 127 || code == 126 {
        // zsh could not open the file, or the program is not runnable
        let first = String::from_utf8_lossy(&run.stderr)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        return Outcome::NotPerformed {
            why: format!("{zsh_s} -n -f exited with status {code}: {first}"),
        };
    }
    let stdout_blank = run.stdout.iter().all(u8::is_ascii_whitespace);
    match parse_stderr(&run.stderr, checked.as_os_str()) {
        // exit 0: zsh found no syntax error, whatever it printed (a missing
        // module, for example). Never a stop.
        Ok(diags) if code == 0 && stdout_blank => Outcome::Clean {
            zsh: zsh_s,
            notes: diags.into_iter().map(|d| d.message).collect(),
        },
        Ok(_) if code == 0 => Outcome::NotPerformed {
            why: format!("{zsh_s} -n -f wrote unexpected output"),
        },
        // non-zero: a syntax error if a diagnostic for this file says so;
        // module notices are skipped, they did not cause the exit
        Ok(diags) => match diags.iter().find(|d| !is_module_notice(&d.message)) {
            Some(d) => refine_error(
                d.line.max(1),
                d.message.clone(),
                &zsh,
                &zsh_s,
                parsed,
                &work.path,
                &checked,
                deadline,
            ),
            // non-zero without a syntax diagnostic: fail closed
            None => Outcome::Unclear {
                why: format!("{zsh_s} -n -f exited with status {code} without a syntax error line"),
                zsh: zsh_s,
            },
        },
        Err(_) if code == 0 => Outcome::NotPerformed {
            why: format!(
                "{zsh_s} -n -f wrote output that is not a zsh diagnostic: {}",
                parse_stderr(&run.stderr, checked.as_os_str()).unwrap_err()
            ),
        },
        Err(other) => Outcome::Unclear {
            why: format!(
                "{zsh_s} -n -f exited with status {code}; its output is not a diagnostic with a line number for this file: {other}"
            ),
            zsh: zsh_s,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    fn p(stderr: &str, name: &str) -> Result<Option<Diagnostic>, String> {
        parse_stderr(stderr.as_bytes(), OsStr::new(name)).map(|v| v.into_iter().next())
    }

    #[test]
    fn reads_the_line_number_and_message_of_the_first_error() {
        let d = p("/h/.zshrc:12: parse error near `}'\n", "/h/.zshrc")
            .unwrap()
            .unwrap();
        assert_eq!(d.line, 12);
        assert_eq!(d.message, "parse error near `}'");
        // several diagnostics: the first one counts
        let d = p(
            "./c.zsh:6: parse error near `&'\n./c.zsh:6: parse error\n./c.zsh:2: x\n",
            "./c.zsh",
        )
        .unwrap()
        .unwrap();
        assert_eq!((d.line, d.message.as_str()), (6, "parse error near `&'"));
        // errors that are not called "parse error"
        for (text, line, msg) in [
            ("./c.zsh:1: bad substitution\n", 1, "bad substitution"),
            (
                "./c.zsh:3: bad math expression: operand expected at `&\\n'\n",
                3,
                "bad math expression: operand expected at `&\\n'",
            ),
            ("./c.zsh:2: unmatched \"\n", 2, "unmatched \""),
            (
                "./c.zsh:1: error in flags near position 5 in '${(j)\\n}'\n",
                1,
                "error in flags near position 5 in '${(j)\\n}'",
            ),
        ] {
            let d = p(text, "./c.zsh").unwrap().unwrap();
            assert_eq!((d.line, d.message.as_str()), (line, msg), "{text:?}");
        }
        // no output: no error
        assert_eq!(p("", "./c.zsh"), Ok(None));
        assert_eq!(p("\n", "./c.zsh"), Ok(None));
    }

    #[test]
    fn file_names_with_colons_digits_and_spaces_do_not_confuse_the_line_number() {
        for name in [
            "d/a:b:3: c.zsh",
            "d/:1: x",
            "d/9:9: 9:9: ",
            "/h/sp ace/z:shrc",
            "d/quote'q",
            "d/bt`q",
        ] {
            let text = format!("{name}:17: parse error near `}}'\n");
            let d = p(&text, name).unwrap().unwrap();
            assert_eq!(d.line, 17, "{name:?}");
            // a name that is a prefix of another name is not a match either
            let other = format!("{name}x:4: parse error\n");
            assert!(p(&other, name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn file_names_with_newlines_and_control_bytes_are_matched_as_zsh_prints_them() {
        // zsh prints a newline in the name as `\n`, a tab as `\t`, other
        // control bytes as `^X`, a backslash doubled, invalid bytes as `\M-`
        let cases: [(&[u8], &str); 6] = [
            (
                b"d/new\nline:1: x.zsh",
                "d/new\\nline:1: x.zsh:2: parse error near `}'\n",
            ),
            (b"d/tab\there", "d/tab\\there:3: parse error near `}'\n"),
            (b"d/cr\rhere", "d/cr^Mhere:4: parse error near `}'\n"),
            (b"d/esc\x1bhere", "d/esc^[here:5: parse error near `}'\n"),
            (
                b"d/back\\slash",
                "d/back\\\\slash:6: parse error near `}'\n",
            ),
            (
                b"d/\xff-latin1",
                "d/\\M-^?-latin1:7: parse error near `}'\n",
            ),
        ];
        for (i, (name, text)) in cases.iter().enumerate() {
            let d = parse_stderr(text.as_bytes(), OsStr::from_bytes(name))
                .unwrap()
                .remove(0);
            assert_eq!(d.line, i + 2, "{:?}", String::from_utf8_lossy(name));
        }
        // a malicious name cannot smuggle its own `:1: ` into the result
        let d = parse_stderr(
            b"/tmp/x\\n/tmp/x:1: forged:8: parse error near `}'\n",
            OsStr::from_bytes(b"/tmp/x\n/tmp/x:1: forged"),
        )
        .unwrap()
        .remove(0);
        assert_eq!(d.line, 8);
        // UTF-8 in the name is printed as it is
        let d = parse_stderr(
            "d/uni-\u{e9}:2: bad substitution\n".as_bytes(),
            OsStr::new("d/uni-\u{e9}"),
        )
        .unwrap()
        .remove(0);
        assert_eq!(d.line, 2);
    }

    #[test]
    fn garbage_output_is_not_taken_for_a_diagnostic() {
        for text in [
            "hello\n",
            "Segmentation fault\n",
            "./other.zsh:1: parse error\n",
            "./c.zsh: parse error\n",
            "./c.zsh:x: parse error\n",
            "./c.zsh:1:parse error\n",
            "./c.zsh:99999999999999999999: parse error\n",
            "./c.zsh:1: parse error\ngarbage after\n",
            "zsh:1: command not found: zsh\n",
        ] {
            assert!(p(text, "./c.zsh").is_err(), "{text:?}");
        }
        // not UTF-8
        assert!(parse_stderr(b"\xff\xfe\n", OsStr::new("./c.zsh")).is_err());
    }

    fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "oxsh-zshoracle-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn fake_zsh_failures_are_reported_never_taken_as_no_error() {
        let d = tmp("fake");
        let rc = d.join("rc");
        std::fs::write(&rc, "alias a=b\n").unwrap();
        let run = |z: PathBuf| {
            check_with_timeout(
                &Choice::Explicit(z.into_os_string()),
                &rc,
                b"alias a=b\n",
                None,
                Duration::from_millis(700),
            )
        };
        // hangs: timeout, not performed
        let z = fake(&d, "hang", "sleep 30");
        let t0 = Instant::now();
        assert!(matches!(run(z), Outcome::NotPerformed { why } if why.contains("did not finish")));
        assert!(t0.elapsed() < Duration::from_secs(10));
        // hangs with a child holding the pipes
        let z = fake(&d, "hang2", "sleep 30 & sleep 30");
        assert!(matches!(run(z), Outcome::NotPerformed { .. }));
        // garbage, exit 0: not performed
        let z = fake(&d, "garbage0", "echo garbage");
        assert!(matches!(run(z), Outcome::NotPerformed { .. }));
        // garbage, exit 1: fail closed
        let z = fake(&d, "garbage1", "echo garbage; exit 1");
        assert!(matches!(run(z), Outcome::Unclear { .. }));
        // exit 1 without output: fail closed
        let z = fake(&d, "silent1", "exit 1");
        assert!(matches!(run(z), Outcome::Unclear { .. }));
        // exit 0, silent: clean
        let z = fake(&d, "clean", "exit 0");
        assert!(matches!(run(z), Outcome::Clean { .. }));
        // a diagnostic for this file
        let z = fake(
            &d,
            "err",
            "printf '%s\\n' \"$4:1: parse error near x\" >&2; exit 1",
        );
        assert!(matches!(run(z), Outcome::Error { line: 1, .. }));
        // floods output: capped, not performed
        let z = fake(
            &d,
            "flood",
            "i=0; while [ $i -lt 20000 ]; do echo 0123456789012345678901234567890123456789 >&2; i=$((i+1)); done",
        );
        assert!(matches!(run(z), Outcome::NotPerformed { why } if why.contains("more than")));
        // arguments: -n -f -- and the absolute path, nothing else
        let z = fake(
            &d,
            "args",
            // v2.2: the path is the copy `<private dir>/input.zsh`
            "[ \"$1\" = -n ] && [ \"$2\" = -f ] && [ \"$3\" = -- ] && case \"$4\" in /*/oxsh-zsh-check-*/input.zsh) true;; *) false;; esac && [ $# = 4 ] || { echo bad args >&2; exit 3; }",
        );
        assert!(matches!(run(z), Outcome::Clean { .. }));
        // cannot open the file (exit 127): not performed
        let z = fake(
            &d,
            "noopen",
            "echo \"zsh: can't open input file\" >&2; exit 127",
        );
        assert!(matches!(run(z), Outcome::NotPerformed { .. }));
        // missing binary
        assert!(matches!(
            run(d.join("does-not-exist")),
            Outcome::NotPerformed { .. }
        ));
        // disabled
        assert_eq!(
            check(&Choice::Disabled, &rc, b"alias a=b\n", None),
            Outcome::NotPerformed {
                why: "disabled by --no-zsh-check".into()
            }
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn zsh_is_looked_up_only_in_absolute_path_directories() {
        let d = tmp("path");
        let z = fake(&d, "zsh", "exit 0");
        let found = locate(&Choice::Search, Some(d.as_os_str())).unwrap();
        assert_eq!(found, z);
        assert!(locate(&Choice::Search, Some(OsStr::new(".:relative"))).is_err());
        assert!(locate(&Choice::Search, None).is_err());
        assert!(locate(&Choice::FromEnv("zsh".into()), Some(d.as_os_str())).is_ok());
        assert!(locate(&Choice::Explicit("".into()), None).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod exit_status_tests {
    use super::*;

    fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn a_diagnostic_with_exit_zero_is_not_a_syntax_error() {
        let d = std::env::temp_dir().join(format!("oxsh-zshoracle-exit0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let rc = d.join("rc");
        std::fs::write(&rc, "alias before=1\nbindkey -e\nalias after=1\n").unwrap();
        let run = |z: PathBuf| {
            check(
                &Choice::Explicit(z.into_os_string()),
                &rc,
                b"alias before=1\nbindkey -e\nalias after=1\n",
                None,
            )
        };
        let module = "failed to load module zsh/zle: cannot open shared object file";
        // advocate r11 B1: diagnostic, exit 0
        let z = fake(
            &d,
            "module0",
            &format!("printf '%s\\n' \"$4:2: {module}\" >&2; exit 0"),
        );
        assert_eq!(
            run(z),
            Outcome::Clean {
                zsh: d.join("module0").display().to_string(),
                notes: vec![module.to_string()],
            }
        );
        // the same diagnostic before a real error, exit 1: the real error's line
        let z = fake(
            &d,
            "module1",
            &format!(
                // like zsh, a prefix that ends before the error (fewer than 3 lines) parses cleanly
                "if [ \"$(wc -l < \"$4\")\" -lt 3 ]; then exit 0; fi\nprintf '%s\\n' \"$4:2: {module}\" >&2; printf '%s\\n' \"$4:3: parse error near brace\" >&2; exit 1"
            ),
        );
        assert!(matches!(run(z), Outcome::Error { line: 3, .. }));
        // exit 1 with only a module notice: fail closed, never taken as no error
        let z = fake(
            &d,
            "moduleonly1",
            &format!("printf '%s\\n' \"$4:2: {module}\" >&2; exit 1"),
        );
        assert!(matches!(run(z), Outcome::Unclear { .. }));
        // exit 0 with output that is not a diagnostic: not performed
        let z = fake(&d, "garbage0", "echo nonsense >&2; exit 0");
        assert!(matches!(run(z), Outcome::NotPerformed { .. }));
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod private_dir_tests {
    use super::*;

    #[test]
    fn the_private_directory_is_0700_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let path;
        {
            let d = PrivateDir::create().unwrap();
            path = d.path.clone();
            let m = std::fs::metadata(&path).unwrap();
            assert!(m.is_dir());
            assert_eq!(m.permissions().mode() & 0o777, 0o700);
            std::fs::write(path.join("zshXXXX"), "x").unwrap();
        }
        assert!(!path.exists(), "{} was not removed", path.display());
    }

    #[test]
    fn the_private_directory_is_removed_after_a_timeout_and_zsh_runs_in_it() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("oxsh-zshoracle-pd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let rc = d.join("rc");
        std::fs::write(&rc, "alias a=b\n").unwrap();
        // the fake zsh records its cwd, TMPPREFIX and environment
        let log = d.join("log");
        let z = d.join("rec-zsh");
        std::fs::write(
            &z,
            format!(
                "#!/bin/sh\n{{ pwd; echo \"TMPPREFIX=$TMPPREFIX\"; env | cut -d= -f1 | sort | tr '\\n' ' '; echo; }} > '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&z, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = check(
            &Choice::Explicit(z.into_os_string()),
            &rc,
            b"alias a=b\n",
            None,
        );
        assert!(matches!(out, Outcome::Clean { .. }), "{out:?}");
        let text = std::fs::read_to_string(&log).unwrap();
        let mut lines = text.lines();
        let cwd = lines.next().unwrap().to_string();
        let tmpprefix = lines.next().unwrap().to_string();
        let vars = lines.next().unwrap().to_string();
        assert!(cwd.contains("oxsh-zsh-check-"), "{cwd}");
        assert_eq!(tmpprefix, format!("TMPPREFIX={cwd}/zsh"));
        assert!(
            !std::path::Path::new(&cwd).exists(),
            "cwd {cwd} not removed"
        );
        for v in vars.split_whitespace() {
            assert!(
                ["PATH", "LC_ALL", "TMPPREFIX", "PWD", "OLDPWD", "SHLVL", "_"].contains(&v),
                "unexpected variable {v} in {vars}"
            );
        }
        // timeout: the directory is removed too
        let hang = d.join("hang-zsh");
        std::fs::write(
            &hang,
            format!("#!/bin/sh\npwd > '{}'\nsleep 30\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = check_with_timeout(
            &Choice::Explicit(hang.into_os_string()),
            &rc,
            b"alias a=b\n",
            None,
            Duration::from_millis(500),
        );
        assert!(matches!(out, Outcome::NotPerformed { .. }), "{out:?}");
        let cwd = std::fs::read_to_string(&log).unwrap().trim().to_string();
        assert!(cwd.contains("oxsh-zsh-check-"), "{cwd}");
        assert!(
            !std::path::Path::new(&cwd).exists(),
            "cwd {cwd} not removed"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("oxsh-zshoracle-copy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn a_file_changed_between_the_read_and_the_copy_is_not_checked() {
        let d = tmp("race");
        let rc = d.join("rc");
        std::fs::write(&rc, "alias a=b\n").unwrap();
        let z = fake(&d, "ok-zsh", "exit 0");
        // the bytes oxsh parsed are what is on disk: checked
        let out = check(
            &Choice::Explicit(z.clone().into_os_string()),
            &rc,
            b"alias a=b\n",
            None,
        );
        assert!(matches!(out, Outcome::Clean { .. }), "{out:?}");
        // the file changed after oxsh read it: the check is not performed
        std::fs::write(&rc, "alias a=c\n").unwrap();
        let out = check(
            &Choice::Explicit(z.into_os_string()),
            &rc,
            b"alias a=b\n",
            None,
        );
        assert!(
            matches!(&out, Outcome::NotPerformed { why } if why.contains("changed after oxsh read it")),
            "{out:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_copy_is_mode_0600() {
        let d = tmp("mode");
        let rc = d.join("rc");
        std::fs::write(&rc, "alias a=b\n").unwrap();
        let log = d.join("mode");
        let z = fake(
            &d,
            "mode-zsh",
            &format!("stat -c %a \"$4\" > '{}'; exit 0", log.display()),
        );
        let out = check(
            &Choice::Explicit(z.into_os_string()),
            &rc,
            b"alias a=b\n",
            None,
        );
        assert!(matches!(out, Outcome::Clean { .. }), "{out:?}");
        assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), "600");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn prefix_check_cap_stops_early_and_keeps_proven_clean() {
        let d = tmp("cap");
        let checked = d.join("input.zsh");
        // Fake zsh: clean only on <= 2 lines, fails on >= 3 lines.
        let z = fake(
            &d,
            "cap-zsh",
            r#"n=$(wc -l < "$4"); [ "$n" -le 2 ] && exit 0; exit 1"#,
        );
        let parsed = b"alias a1=1\nalias a2=2\nbad3\nbad4\nbad5\nbad6\nbad7\nbad8\n";
        let out = refine_error_with_cap(
            9,
            "parse error".into(),
            &z,
            "cap-zsh",
            parsed,
            &d,
            &checked,
            Instant::now() + Duration::from_secs(5),
            2,
        );
        match out {
            Outcome::Error {
                line,
                refined: Some(r),
                ..
            } => {
                assert!(line <= 3, "stop must not exceed clean prefix: line={line}");
                assert!(
                    r.contains("more than 2 prefix checks would be needed"),
                    "{r}"
                );
            }
            other => panic!("expected capped Error, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
