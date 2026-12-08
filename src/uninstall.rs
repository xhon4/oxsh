//! `oxsh --uninstall [--dry-run] [--purge] [--yes]` (spec `pr-i3-spec.md`, D-4..D-7, U1..U19).
//!
//! Fail-closed: every refusal happens before anything is changed, and the
//! steps run in a fixed order, each only if the previous one succeeded:
//!
//! 1. remove the exact line for this binary from `/etc/shells` (through
//!    `sudo`, by writing the new content next to the file and renaming it over
//!    the original, so the file is either the old one or the new one);
//! 2. delete the binary (through `sudo` when its directory is not yours);
//! 3. with `--purge`: copy the config, the legacy config and the history to
//!    `<path>.bak.<UTC time>`, then delete them.
//!
//! The login shell is read from the account database; if it is this binary
//! (or it cannot be determined) nothing is done. Nothing here runs `chsh`.

use crate::doctor::esc;
use crate::setup::{Os, previous_shell, sh_quote_always};
use crate::sysenv::{Kind, Sys};
use std::ffi::OsStr;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opts {
    pub dry_run: bool,
    pub purge: bool,
    pub yes: bool,
}

/// Runs a command with administrator rights.
pub trait Privileged {
    fn run(&self, argv: &[String], stdin: Option<&[u8]>) -> Result<(), String>;
}

/// `sudo ARGV...` (stdin piped when there is input; stdout discarded).
pub struct Sudo<'a>(pub &'a OsStr);

impl Privileged for Sudo<'_> {
    fn run(&self, argv: &[String], stdin: Option<&[u8]>) -> Result<(), String> {
        use std::process::{Command, Stdio};
        let mut child = Command::new(self.0)
            .args(argv)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run sudo: {e}"))?;
        if let (Some(data), Some(mut si)) = (stdin, child.stdin.take()) {
            // A refused sudo exits early: the exit status says so.
            let _ = si.write_all(data);
        }
        let st = child.wait().map_err(|e| format!("cannot run sudo: {e}"))?;
        if st.success() {
            Ok(())
        } else {
            Err(format!(
                "sudo {} failed ({st})",
                argv.first().map_or("", String::as_str)
            ))
        }
    }
}

/// A refusal: nothing was changed.
#[derive(Debug, PartialEq, Eq)]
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

#[derive(Debug, PartialEq, Eq)]
pub enum ShellsStep {
    /// No line for this binary (or no shells file): nothing to do.
    NotListed,
    /// Write `new` over the shells file; `removed` lines go away.
    /// `old` is what the plan was made from: the edit is refused if the file
    /// changed before the rename (nobody's concurrent edit is overwritten).
    Remove {
        old: Vec<u8>,
        new: Vec<u8>,
        removed: usize,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum BinStep {
    /// The directory is yours: plain `rm`.
    Direct,
    /// `sudo rm`.
    Sudo,
    /// Installed by cargo: not ours to delete; the dir is `$CARGO_HOME/bin`.
    Cargo(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub struct PurgeItem {
    pub path: PathBuf,
    pub what: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub binary: PathBuf,
    pub login_shell: String,
    pub shells: ShellsStep,
    pub bin: BinStep,
    /// Files `--purge` would back up and delete (empty without `--purge`).
    pub purge: Vec<PurgeItem>,
    /// Config/history files that exist and stay (without `--purge`).
    pub kept: Vec<PathBuf>,
    /// `--purge` was asked for but will not run, because the binary stays
    /// (cargo owns it): the plan says so, as the real run does.
    pub purge_skipped: bool,
    pub notes: Vec<String>,
}

/// `content` without every line that, trimmed, equals `line`; all other bytes
/// are kept exactly. Returns the new content and how many lines went away.
pub fn remove_line(content: &[u8], line: &str) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(content.len());
    let mut removed = 0;
    for seg in content.split_inclusive(|b| *b == b'\n') {
        if seg.trim_ascii() == line.as_bytes() {
            removed += 1;
        } else {
            out.extend_from_slice(seg);
        }
    }
    (out, removed)
}

/// A `/etc/shells` that would still list at least one absolute shell path.
fn lists_a_shell(content: &[u8]) -> bool {
    String::from_utf8_lossy(content).lines().any(|l| {
        let t = l.trim();
        t.starts_with('/') && !t.starts_with('#')
    })
}

fn plan_shells(sys: &dyn Sys, shells_file: &Path, line: &str) -> Result<ShellsStep, Refused> {
    let meta = match sys.stat(shells_file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ShellsStep::NotListed),
        Err(e) => {
            return Err(refuse(
                format!("cannot inspect {}: {e}", shells_file.display()),
                &["fix the problem above, then run `oxsh --uninstall` again"],
            ));
        }
    };
    // A FIFO (or device) would block `read` forever: look before reading.
    if sys.kind(shells_file).is_ok_and(|k| k == Kind::Other) {
        return Err(refuse(
            format!(
                "{} is not a regular file; oxsh will not read or replace it",
                shells_file.display()
            ),
            &["fix /etc/shells, then run `oxsh --uninstall` again"],
        ));
    }
    let content = sys.read(shells_file).map_err(|e| {
        refuse(
            format!("cannot read {}: {e}", shells_file.display()),
            &["fix its permissions, then run `oxsh --uninstall` again"],
        )
    })?;
    let (new, removed) = remove_line(&content, line);
    if removed == 0 {
        return Ok(ShellsStep::NotListed);
    }
    let by_hand = format!(
        "remove the line {} from {} by hand (as an administrator, with your editor), then run `oxsh --uninstall` again",
        esc(line),
        shells_file.display()
    );
    if !meta.is_file {
        return Err(refuse(
            format!(
                "{} is not a regular file (a symlink or generated file): oxsh will not replace it",
                shells_file.display()
            ),
            &[&by_hand],
        ));
    }
    if !lists_a_shell(&new) {
        return Err(refuse(
            format!(
                "removing oxsh would leave {} without any shell; oxsh will not write that",
                shells_file.display()
            ),
            &[&by_hand],
        ));
    }
    Ok(ShellsStep::Remove {
        old: content,
        new,
        removed,
    })
}

fn expand_tilde(p: &str, home: &Path) -> PathBuf {
    if p == "~" {
        home.to_path_buf()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(p)
    }
}

/// The back-out text: how to get another login shell before removing oxsh.
fn back_out(os: Os, shell_env: Option<&str>) -> Vec<String> {
    let prev = previous_shell(shell_env, os);
    let q = sh_quote_always(&prev);
    let mut v = vec![
        "Switch back first, from a session that stays open (keep a second terminal or an ssh session logged in):".to_string(),
        format!("  chsh -s {q}"),
    ];
    v.push(match os {
        Os::Linux => format!("  (or, as root: usermod -s {q} YOUR_USER; or: su -s {q} YOUR_USER)"),
        Os::MacOs => format!(
            "  (or, from an administrator account: sudo dscl . -create /Users/YOUR_USER UserShell {q})"
        ),
    });
    v.push("Log out and in, check `echo $SHELL`, then run `oxsh --uninstall` again.".to_string());
    v
}

/// Decide everything, change nothing.
pub fn plan(
    sys: &dyn Sys,
    os: Os,
    shells_file: &Path,
    binary: &Result<PathBuf, String>,
    opts: &Opts,
) -> Result<Plan, Refused> {
    if sys.euid() == 0 {
        return Err(refuse(
            "--uninstall must run as your normal user, not as root: it would look at root's account and files (nothing was changed)",
            &[
                "run it again as your normal user: oxsh --uninstall (it asks for sudo itself, only where needed)",
            ],
        ));
    }
    let binary = binary.as_ref().map_err(|e| {
        refuse(
            format!(
                "cannot find the running oxsh binary on disk ({}); it was moved or deleted",
                esc(e)
            ),
            &["run the oxsh that is installed on disk: /full/path/to/oxsh --uninstall"],
        )
    })?;
    let text = binary.to_str().filter(|t| {
        binary.is_absolute() && !t.chars().any(|c| c.is_control() || c.is_whitespace())
    });
    let Some(text) = text else {
        return Err(refuse(
            format!(
                "the path of the binary ({}) is not an absolute path without spaces or control characters; oxsh will not edit /etc/shells or delete files for it",
                esc(&binary.to_string_lossy())
            ),
            &["remove it by hand (and its /etc/shells line, if any)"],
        ));
    };
    let name = binary
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.starts_with("oxsh") {
        return Err(refuse(
            format!(
                "the running program is '{}', not oxsh (was oxsh started through a loader such as ld.so, or a wrapper such as valgrind or qemu?); nothing will be deleted",
                esc(&name)
            ),
            &["run the oxsh binary itself: /full/path/to/oxsh --uninstall"],
        ));
    }
    match sys.stat(binary) {
        Ok(m) if m.is_file => {}
        Ok(_) => {
            return Err(refuse(
                format!("{text} is not a regular file; oxsh will not delete it"),
                &[],
            ));
        }
        Err(e) => {
            return Err(refuse(format!("cannot inspect {text}: {e}"), &[]));
        }
    }

    // The login shell, from the account database.
    let (_user, login) = crate::loginshell::login_shell(sys, os);
    let login = login.map_err(|e| {
        refuse(
            format!("cannot tell what your login shell is ({}), so oxsh cannot be sure that removing it is safe", esc(&e)),
            &[
                "check by hand: `getent passwd \"$(id -un)\"` (macOS: `dscl . -read /Users/$USER UserShell`)",
                "if the last field is not this oxsh, run `oxsh --uninstall` again once the lookup works",
            ],
        )
    })?;
    let is_us = Path::new(&login) == binary.as_path()
        || sys
            .canonicalize(Path::new(&login))
            .is_ok_and(|c| c == *binary);
    if is_us {
        let mut help = back_out(os, sys.env("SHELL").as_deref());
        help.insert(0, String::new());
        return Err(Refused {
            why: format!(
                "oxsh is your login shell ({}); removing it could lock you out (nothing was changed)",
                esc(&login)
            ),
            help,
        });
    }

    // The binary is system-wide: no OTHER account may have it as login shell
    // either (deleting it would lock that account out of ssh/login/su).
    let accounts = crate::loginshell::all_shells(sys, os).map_err(|e| {
        refuse(
            format!(
                "cannot check whether another account uses this oxsh as its login shell ({}); removing it could lock that account out (nothing was changed)",
                esc(&e)
            ),
            &[
                "check by hand: `getent passwd | grep oxsh` (macOS: `dscl . -list /Users UserShell`)",
                "when no account lists this oxsh, run `oxsh --uninstall` again once the listing works",
            ],
        )
    })?;
    let users: Vec<&str> = accounts
        .iter()
        .filter(|(_, shell)| {
            !shell.is_empty()
                && (shell == text
                    || sys
                        .canonicalize(Path::new(shell))
                        .is_ok_and(|c| c == *binary))
        })
        .map(|(u, _)| u.as_str())
        .collect();
    if !users.is_empty() {
        let shown: Vec<String> = users.iter().take(10).map(|u| esc(u)).collect();
        let more = users.len().saturating_sub(10);
        let usermod = match os {
            Os::Linux => "as root: usermod -s /bin/bash NAME   (or `chsh -s /bin/bash NAME`)",
            Os::MacOs => "as an administrator: sudo dscl . -create /Users/NAME UserShell /bin/zsh",
        };
        return Err(Refused {
            why: format!(
                "{} account(s) use this oxsh as their login shell: {}{}; removing it would lock them out (nothing was changed)",
                users.len(),
                shown.join(", "),
                if more > 0 { format!(" and {more} more") } else { String::new() }
            ),
            help: vec![
                String::new(),
                "Give each of those accounts another shell first (the account can run `chsh -s <shell>`, or an administrator:)".to_string(),
                format!("  {usermod}"),
                "then run `oxsh --uninstall` again.".to_string(),
            ],
        });
    }

    let shells = plan_shells(sys, shells_file, text)?;

    // Who installed the binary decides how it can be removed.
    let home = sys.home();
    let cargo_bin = sys
        .env("CARGO_HOME")
        .filter(|c| !c.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".cargo")))
        .map(|d| d.join("bin"));
    let parent = binary.parent().unwrap_or(Path::new("/"));
    let in_cargo_bin = cargo_bin
        .as_ref()
        .is_some_and(|c| c.as_path() == parent || sys.canonicalize(c).is_ok_and(|cc| cc == parent));
    let bin = if in_cargo_bin {
        BinStep::Cargo(parent.to_path_buf())
    } else if sys.writable(parent) {
        BinStep::Direct
    } else {
        BinStep::Sudo
    };

    // --purge deletes under $HOME: it must be an absolute path, not whatever
    // the current directory happens to make of a relative one.
    // (`Sys::home` canonicalises, which would silently turn a relative HOME
    // into wherever the current directory is: look at the variable itself.)
    let env_home = sys.env("HOME");
    if opts.purge
        && !(home.as_ref().is_some_and(|h| h.is_absolute())
            && env_home.as_deref().is_some_and(|h| h.starts_with('/')))
    {
        return Err(refuse(
            format!(
                "--purge needs HOME to be set to an absolute path (it is {}); it would not know which files are yours (nothing was changed)",
                env_home.as_deref().map_or("not set".to_string(), esc)
            ),
            &["set HOME to your home directory, or run --uninstall without --purge"],
        ));
    }

    // Config, legacy config, history: only the fixed default locations.
    let mut candidates: Vec<(PathBuf, &'static str)> = Vec::new();
    let mut notes = Vec::new();
    if let Some(h) = &home {
        candidates.push((h.join(".oxshrc"), "config"));
        if !cfg!(windows)
            && let Some(cd) = sys.config_dir()
        {
            candidates.push((cd.join("oxsh").join("config.toml"), "legacy config"));
        }
        candidates.push((h.join(".oxsh_history"), "history"));
        // A history file somewhere else is never a deletion target.
        let used = [
            h.join(".oxshrc"),
            sys.config_dir()
                .map(|d| d.join("oxsh").join("config.toml"))
                .unwrap_or_default(),
        ]
        .into_iter()
        .find(|p| sys.kind(p).is_ok_and(|k| k == Kind::File));
        if let Some(p) = used
            && let Ok(bytes) = sys.read(&p)
            && let Ok(cfg) =
                toml::from_str::<crate::config::Config>(&String::from_utf8_lossy(&bytes))
        {
            let hist = expand_tilde(&cfg.history.file, h);
            if hist != h.join(".oxsh_history") && sys.kind(&hist).is_ok() {
                notes.push(format!(
                    "the history file configured in {} is {}: it is never deleted by oxsh",
                    esc(&p.to_string_lossy()),
                    esc(&hist.to_string_lossy())
                ));
            }
        }
    }
    let mut purge = Vec::new();
    let mut kept = Vec::new();
    for (path, what) in candidates {
        match sys.stat(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(refuse(
                    format!("cannot inspect {}: {e}", esc(&path.to_string_lossy())),
                    &[],
                ));
            }
            Ok(m) => {
                let regular =
                    m.is_file || (!m.is_dir && sys.kind(&path).is_ok_and(|k| k == Kind::File));
                if opts.purge {
                    if !regular {
                        return Err(refuse(
                            format!(
                                "--purge: {} is not a regular file (or a symlink to one); oxsh will not delete it (nothing was changed)",
                                esc(&path.to_string_lossy())
                            ),
                            &["move it away, or run --uninstall without --purge"],
                        ));
                    }
                    purge.push(PurgeItem { path, what });
                } else {
                    kept.push(path);
                }
            }
        }
    }

    // The real run skips --purge when the binary stays: say the same here.
    let purge_skipped = opts.purge && matches!(bin, BinStep::Cargo(_));
    if purge_skipped {
        kept = purge.drain(..).map(|i| i.path).collect();
    }

    Ok(Plan {
        binary: binary.clone(),
        login_shell: login,
        shells,
        bin,
        purge,
        kept,
        purge_skipped,
        notes,
    })
}

fn q(p: &Path) -> String {
    sh_quote_always(&esc(&p.to_string_lossy()))
}

/// The plan as text (the same in a dry run and before the confirmation).
pub fn describe(plan: &Plan, shells_file: &Path, opts: &Opts) -> Vec<String> {
    let mut v = vec![
        format!("Binary:       {}", esc(&plan.binary.to_string_lossy())),
        format!("Login shell:  {} (not this binary)", esc(&plan.login_shell)),
        String::new(),
        "This will, in this order, stopping at the first failure:".to_string(),
    ];
    let sf = shells_file.display();
    let backs_up = opts.purge && !plan.purge_skipped && !plan.purge.is_empty();
    let mut step = 0;
    let mut next = || {
        step += 1;
        step
    };
    if backs_up {
        // the copies come first: a failed copy stops everything while it is whole
        let n = next();
        for (i, it) in plan.purge.iter().enumerate() {
            v.push(format!(
                "  {} copy {} {} to {}.bak.<UTC time> (nothing is deleted yet)",
                if i == 0 {
                    format!("{n}.")
                } else {
                    " ".repeat(n.to_string().len() + 1)
                },
                it.what,
                q(&it.path),
                esc(&it.path.to_string_lossy())
            ));
        }
    }
    let n = next();
    match &plan.shells {
        ShellsStep::NotListed => v.push(format!(
            "  {n}. {sf}: no line for this binary, nothing to remove"
        )),
        ShellsStep::Remove { removed, .. } => {
            v.push(format!(
                "  {n}. remove {removed} line(s) equal to {} from {sf} (sudo: write {sf}.oxsh-new, chmod 0644, check it, rename it over {sf})",
                esc(&plan.binary.to_string_lossy())
            ));
        }
    }
    let n = next();
    match &plan.bin {
        BinStep::Direct => v.push(format!("  {n}. delete {}", q(&plan.binary))),
        BinStep::Sudo => v.push(format!(
            "  {n}. delete {} (sudo rm -- {})",
            q(&plan.binary),
            q(&plan.binary)
        )),
        BinStep::Cargo(d) => v.push(format!(
            "  {n}. NOT delete {}: it is in {}, where cargo installs programs; run `cargo uninstall oxsh` (the exit status will be 1)",
            q(&plan.binary),
            esc(&d.to_string_lossy())
        )),
    }
    if opts.purge && plan.purge_skipped {
        let n = next();
        v.push(format!("  {n}. --purge: will NOT run (the binary stays, so the uninstall is not complete); your config and history are not touched"));
        for k in &plan.kept {
            v.push(format!("     stays: {}", q(k)));
        }
    } else if opts.purge {
        let n = next();
        if plan.purge.is_empty() {
            v.push(format!(
                "  {n}. --purge: no config or history file found, nothing to delete"
            ));
        } else {
            v.push(format!(
                "  {n}. delete the originals, each ONLY if it is still identical to its copy (a file that changed since is kept and reported)"
            ));
        }
    } else {
        v.push("  (your config, legacy config and history are not touched; add --purge to remove them after a backup)".to_string());
        for k in &plan.kept {
            v.push(format!("     stays: {}", q(k)));
        }
    }
    for n in &plan.notes {
        v.push(format!("  note: {n}"));
    }
    v
}

/// Ask on a terminal; only `y` / `yes` (any case) go ahead.
pub fn confirm(input: &mut dyn BufRead, out: &mut dyn Write) -> bool {
    let _ = write!(out, "Proceed? [y/N] ");
    let _ = out.flush();
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(n) if n > 0 => {
            let a = line.trim();
            a.eq_ignore_ascii_case("y") || a.eq_ignore_ascii_case("yes")
        }
        _ => false,
    }
}

fn exec_shells(
    sys: &dyn Sys,
    privr: &dyn Privileged,
    shells_file: &Path,
    old: &[u8],
    new: &[u8],
) -> Result<(), String> {
    let target = shells_file.to_string_lossy().into_owned();
    let tmp = format!("{target}.oxsh-new");
    let cleanup = || {
        let _ = privr.run(&["rm".into(), "-f".into(), tmp.clone()], None);
    };
    let step = |argv: Vec<&str>, input: Option<&[u8]>| -> Result<(), String> {
        let argv: Vec<String> = argv.into_iter().map(String::from).collect();
        privr.run(&argv, input)
    };
    if let Err(e) = step(vec!["tee", &tmp], Some(new)) {
        cleanup();
        return Err(format!("could not write {tmp}: {e}"));
    }
    if let Err(e) = step(vec!["chmod", "0644", &tmp], None) {
        cleanup();
        return Err(format!("could not set the mode of {tmp}: {e}"));
    }
    match sys.read(Path::new(&tmp)) {
        Ok(back) if back == new => {}
        Ok(_) => {
            cleanup();
            return Err(format!(
                "{tmp} does not contain what was written; {target} was not touched"
            ));
        }
        Err(e) => {
            cleanup();
            return Err(format!(
                "cannot read back {tmp} ({e}); {target} was not touched"
            ));
        }
    }
    // Someone else may have edited the file since the plan was made (the
    // answer to "Proceed?" can take a while): never rename over their edit.
    match sys.read(shells_file) {
        Ok(now) if now == old => {}
        _ => {
            cleanup();
            return Err(format!(
                "{target} changed while oxsh was working; it was not touched. Run `oxsh --uninstall` again"
            ));
        }
    }
    if let Err(e) = step(vec!["mv", "-f", &tmp, &target], None) {
        cleanup();
        return Err(format!("could not replace {target}: {e}"));
    }
    match sys.read(shells_file) {
        Ok(after) if after == new => Ok(()),
        _ => Err(format!(
            "{target} does not have the expected content after the edit; check it by hand"
        )),
    }
}

fn exec_binary(
    sys: &dyn Sys,
    privr: &dyn Privileged,
    binary: &Path,
    step: &BinStep,
) -> Result<(), String> {
    match step {
        BinStep::Direct => std::fs::remove_file(binary)
            .map_err(|e| format!("cannot delete {}: {e}", binary.display()))?,
        BinStep::Sudo => privr.run(
            &[
                "rm".into(),
                "--".into(),
                binary.to_string_lossy().into_owned(),
            ],
            None,
        )?,
        BinStep::Cargo(_) => return Err("installed by cargo".into()),
    }
    match sys.stat(binary) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(format!(
            "{} is still there after the delete",
            binary.display()
        )),
    }
}

/// Copy every item to a `.bak.<time>` file. Done BEFORE anything is removed,
/// so a backup that fails stops the whole uninstall while it is still whole.
fn backup_purge(items: &[PurgeItem], out: &mut dyn Write) -> Result<Vec<PathBuf>, String> {
    let stamp = crate::config::now_stamp();
    let mut backups = Vec::new();
    for it in items {
        match crate::config::backup_existing(&it.path, &stamp) {
            Ok(b) => {
                let _ = writeln!(
                    out,
                    "[ok] backed up {} to {}",
                    esc(&it.path.to_string_lossy()),
                    esc(&b.to_string_lossy())
                );
                backups.push(b);
            }
            Err(e) => {
                return Err(format!(
                    "cannot back up {} ({e}); nothing was changed (backups already made are only copies)",
                    esc(&it.path.to_string_lossy())
                ));
            }
        }
    }
    Ok(backups)
}

/// Delete an item ONLY if its content right now equals its backup, byte for
/// byte. The time between the backup and this point can be long (a `sudo`
/// password prompt, the other steps), and another oxsh session appends to the
/// history while it runs: a file that changed is KEPT and reported, never
/// deleted, so no text exists only in a file that was removed.
fn delete_purge(
    items: &[PurgeItem],
    backups: &[PathBuf],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), String> {
    let mut kept = 0;
    for (it, bak) in items.iter().zip(backups) {
        let name = esc(&it.path.to_string_lossy());
        let now = match std::fs::read(&it.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = writeln!(out, "[ok] {name} ({}) is already gone", it.what);
                continue;
            }
            Err(e) => {
                kept += 1;
                let _ = writeln!(
                    err,
                    "[!!] cannot read {name} to compare it with its backup ({e}); kept it"
                );
                continue;
            }
        };
        match std::fs::read(bak) {
            Ok(b) if b == now => {}
            _ => {
                kept += 1;
                let _ = writeln!(
                    err,
                    "[!!] {name} ({}) changed after it was backed up (or its backup cannot be read): kept it, not deleted. The backup {} holds the older content.",
                    it.what,
                    esc(&bak.to_string_lossy())
                );
                continue;
            }
        }
        std::fs::remove_file(&it.path).map_err(|e| format!("cannot delete {name}: {e}"))?;
        let _ = writeln!(out, "[ok] deleted {name} ({})", it.what);
    }
    if kept > 0 {
        return Err(format!(
            "--purge is incomplete: {kept} file(s) were kept because they changed after their backup; look at them, then delete what you do not need"
        ));
    }
    Ok(())
}

macro_rules! wl {
    ($w:expr, $($a:tt)*) => {{ let _ = writeln!($w, $($a)*); }};
}

/// The whole command, with every dependency injected.
#[allow(clippy::too_many_arguments)]
pub fn run_with(
    sys: &dyn Sys,
    os: Os,
    privr: &dyn Privileged,
    shells_file: &Path,
    binary: &Result<PathBuf, String>,
    opts: &Opts,
    answer: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    wl!(
        out,
        "oxsh {} — uninstall{}",
        env!("CARGO_PKG_VERSION"),
        if opts.dry_run {
            " (dry run: nothing will be changed)"
        } else {
            ""
        }
    );
    wl!(out, "");
    let plan = match plan(sys, os, shells_file, binary, opts) {
        Ok(p) => p,
        Err(r) => {
            wl!(err, "[!!] {}", r.why);
            for h in &r.help {
                wl!(err, "{h}");
            }
            if !opts.dry_run {
                wl!(err, "");
            }
            wl!(err, "Nothing was changed.");
            return 1;
        }
    };
    for l in describe(&plan, shells_file, opts) {
        wl!(out, "{l}");
    }
    wl!(out, "");
    let would_fail = matches!(plan.bin, BinStep::Cargo(_));
    if opts.dry_run {
        wl!(out, "(dry run: nothing was changed, sudo was not called)");
        if would_fail {
            wl!(
                err,
                "A real run would leave the binary in place (installed by cargo) and exit with status 1."
            );
        }
        return i32::from(would_fail);
    }
    if !opts.yes {
        match answer {
            None => {
                wl!(
                    err,
                    "[!!] not a terminal and no --yes: oxsh will not delete anything without a confirmation (nothing was changed)"
                );
                wl!(
                    err,
                    "Run it from a terminal, or add --yes (see --dry-run first)."
                );
                return 1;
            }
            Some(input) => {
                if !confirm(input, out) {
                    wl!(out, "Cancelled; nothing was changed.");
                    return 1;
                }
            }
        }
    }

    // 0. --purge: the copies first, while nothing has been removed yet
    let backed_up = opts.purge && !plan.purge.is_empty();
    let mut backups = Vec::new();
    if backed_up {
        match backup_purge(&plan.purge, out) {
            Ok(b) => backups = b,
            Err(e) => {
                wl!(err, "[!!] {e}");
                return 1;
            }
        }
    }
    let copies_note = |err: &mut dyn Write| {
        if backed_up {
            wl!(
                err,
                "The *.bak.* files made by --purge are only copies; your originals are in place. Delete the copies if you do not need them."
            );
        }
    };

    // 1. /etc/shells
    if let ShellsStep::Remove { old, new, .. } = &plan.shells {
        match exec_shells(sys, privr, shells_file, old, new) {
            Ok(()) => wl!(
                out,
                "[ok] removed {} from {}",
                esc(&plan.binary.to_string_lossy()),
                shells_file.display()
            ),
            Err(e) => {
                wl!(err, "[!!] {e}");
                wl!(
                    err,
                    "{} is as it was; the binary and your files were not touched.",
                    shells_file.display()
                );
                wl!(
                    err,
                    "To finish by hand, remove the line {} from {} (as an administrator).",
                    esc(&plan.binary.to_string_lossy()),
                    shells_file.display()
                );
                copies_note(err);
                return 1;
            }
        }
    } else {
        wl!(
            out,
            "[ok] {} had no line for this binary",
            shells_file.display()
        );
    }

    // 2. the binary
    let mut complete = true;
    match &plan.bin {
        BinStep::Cargo(d) => {
            complete = false;
            wl!(
                err,
                "[!!] not deleting {}: it is in {}, where cargo installs programs",
                q(&plan.binary),
                esc(&d.to_string_lossy())
            );
            wl!(err, "Run: cargo uninstall oxsh");
        }
        step => match exec_binary(sys, privr, &plan.binary, step) {
            Ok(()) => wl!(out, "[ok] deleted {}", q(&plan.binary)),
            Err(e) => {
                wl!(err, "[!!] {e}");
                wl!(err, "Delete it by hand: sudo rm -- {}", q(&plan.binary));
                wl!(err, "Your config and history were not touched.");
                copies_note(err);
                return 1;
            }
        },
    }

    // 3. data
    if opts.purge {
        if complete {
            if let Err(e) = delete_purge(&plan.purge, &backups, out, err) {
                wl!(err, "[!!] {e}");
                return 1;
            }
            wl!(
                out,
                "The backups (*.bak.*) are yours to delete when you no longer need them."
            );
        } else {
            wl!(
                err,
                "[!!] --purge skipped: the uninstall is not complete; your config and history were not touched."
            );
        }
    }

    wl!(out, "");
    if complete {
        wl!(out, "oxsh is uninstalled.");
    } else {
        wl!(
            err,
            "The uninstall is not complete (see above); exit status 1."
        );
    }
    i32::from(!complete)
}

/// `oxsh --uninstall ...` on the real machine.
pub fn run_uninstall(opts: Opts) -> i32 {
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
        &Sudo(&crate::sysenv::sudo_program()),
        Path::new("/etc/shells"),
        &binary,
        &opts,
        answer,
        &mut out,
        &mut err,
    )
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::sysenv::fake::FakeSys;
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;

    /// Runs the "privileged" command directly, as the test's own user, on
    /// temp files; can be told to fail one program, or to write other bytes.
    struct Direct {
        fail: &'static str,
        tamper: bool,
        log: RefCell<Vec<String>>,
        /// Runs when `tee` is called: "the user typed in another session while
        /// the sudo password prompt was open".
        hook: Option<Box<dyn Fn()>>,
    }
    impl Direct {
        fn ok() -> Self {
            Direct {
                fail: "",
                tamper: false,
                log: RefCell::new(Vec::new()),
                hook: None,
            }
        }
        fn with_hook(f: impl Fn() + 'static) -> Self {
            Direct {
                hook: Some(Box::new(f)),
                ..Direct::ok()
            }
        }
        fn failing(p: &'static str) -> Self {
            Direct {
                fail: p,
                ..Direct::ok()
            }
        }
        fn calls(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
    }
    impl Privileged for Direct {
        fn run(&self, argv: &[String], stdin: Option<&[u8]>) -> Result<(), String> {
            use std::process::{Command, Stdio};
            self.log.borrow_mut().push(argv.join(" "));
            if argv[0] == "tee"
                && let Some(h) = &self.hook
            {
                h();
            }
            if argv[0] == self.fail {
                return Err(format!("{} denied", argv[0]));
            }
            let data: Option<&[u8]> = if self.tamper && argv[0] == "tee" {
                Some(b"tampered\n")
            } else {
                stdin
            };
            let mut c = Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(if data.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())?;
            if let (Some(d), Some(mut si)) = (data, c.stdin.take()) {
                let _ = si.write_all(d);
            }
            let st = c.wait().map_err(|e| e.to_string())?;
            if st.success() {
                Ok(())
            } else {
                Err(format!("{} failed", argv[0]))
            }
        }
    }

    struct T {
        _dir: tempfile::TempDir,
        root: PathBuf,
        bin: PathBuf,
        home: PathBuf,
        shells: PathBuf,
        sys: FakeSys,
    }

    const SHELLS: &str = "# /etc/shells\n/bin/sh\n/bin/bash\n";

    #[allow(clippy::field_reassign_with_default)]
    fn t() -> T {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join("bin").join("oxsh");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, b"\x7fELF fake").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".config")).unwrap();
        let shells = root.join("shells");
        std::fs::write(&shells, format!("{SHELLS}{}\n", bin.display())).unwrap();
        let mut sys = FakeSys::default();
        sys.real_fs = true;
        sys.home = Some(home.clone());
        sys.config_dir = Some(home.join(".config"));
        sys.euid = 1000;
        sys.env
            .insert("HOME".into(), home.to_string_lossy().into_owned());
        sys.programs.insert("id -un".into(), Ok("ana\n".into()));
        sys.programs.insert(
            "getent passwd ana".into(),
            Ok("ana:x:1000:1000::/home/ana:/bin/bash\n".into()),
        );
        sys.programs.insert(
            "getent passwd".into(),
            Ok("root:x:0:0:root:/root:/bin/bash\nana:x:1000:1000::/home/ana:/bin/bash\n".into()),
        );
        T {
            _dir: dir,
            root,
            bin,
            home,
            shells,
            sys,
        }
    }

    fn opts(purge: bool) -> Opts {
        Opts {
            dry_run: false,
            purge,
            yes: true,
        }
    }

    struct Ran {
        rc: i32,
        out: String,
        err: String,
    }

    fn go(t: &T, o: Opts, privr: &dyn Privileged, answer: Option<&str>) -> Ran {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input = std::io::Cursor::new(answer.unwrap_or("").as_bytes().to_vec());
        let ans: Option<&mut dyn BufRead> = answer.map(|_| &mut input as &mut dyn BufRead);
        let rc = run_with(
            &t.sys,
            Os::Linux,
            privr,
            &t.shells,
            &Ok(t.bin.clone()),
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

    fn shells_text(t: &T) -> String {
        std::fs::read_to_string(&t.shells).unwrap()
    }

    fn has_backup(t: &T) -> bool {
        std::fs::read_dir(&t.home)
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().contains(".bak."))
    }

    fn tmp_left(t: &T) -> bool {
        t.root.join("shells.oxsh-new").exists()
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    // U8
    #[test]
    fn remove_line_drops_only_the_exact_line_and_keeps_every_other_byte() {
        let c = b"# c\n/bin/sh\n/usr/local/bin/oxsh\n/usr/local/bin/oxsh-nightly\n/opt/usr/local/bin/oxsh\n  /usr/local/bin/oxsh \t\r\n/bin/zsh";
        let (new, n) = remove_line(c, "/usr/local/bin/oxsh");
        assert_eq!(n, 2);
        assert_eq!(
            new,
            b"# c\n/bin/sh\n/usr/local/bin/oxsh-nightly\n/opt/usr/local/bin/oxsh\n/bin/zsh"
                .to_vec()
        );
        // no final newline on the removed line itself
        let (new, n) = remove_line(b"/bin/sh\n/usr/local/bin/oxsh", "/usr/local/bin/oxsh");
        assert_eq!((new.as_slice(), n), (&b"/bin/sh\n"[..], 1));
        // nothing to remove: identical bytes, including invalid UTF-8
        let raw = b"/bin/sh\n\xff\xfe\n";
        assert_eq!(remove_line(raw, "/x/oxsh"), (raw.to_vec(), 0));
        // a comment that mentions the path stays
        let (new, n) = remove_line(b"# /usr/local/bin/oxsh\n", "/usr/local/bin/oxsh");
        assert_eq!((new.as_slice(), n), (&b"# /usr/local/bin/oxsh\n"[..], 0));
    }

    #[test]
    fn the_happy_path_edits_the_shells_file_deletes_the_binary_and_keeps_the_data() {
        let t = t();
        write(&t.home.join(".oxshrc"), "x = 1\n");
        write(&t.home.join(".oxsh_history"), "ls\n");
        let p = Direct::ok();
        let r = go(&t, opts(false), &p, None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert_eq!(shells_text(&t), SHELLS);
        assert!(!t.bin.exists());
        assert_eq!(
            std::fs::read_to_string(t.home.join(".oxshrc")).unwrap(),
            "x = 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(t.home.join(".oxsh_history")).unwrap(),
            "ls\n"
        );
        assert!(!tmp_left(&t));
        // the shells file went through tee/chmod/mv only; the binary is the user's: no sudo rm
        let calls = p.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(
            calls[0].starts_with("tee ")
                && calls[1].starts_with("chmod 0644 ")
                && calls[2].starts_with("mv -f ")
        );
        assert!(r.out.contains("oxsh is uninstalled."), "{}", r.out);
        // U18: the files that stay are listed, and the text says how to remove them
        assert!(
            r.out.contains("stays:") && r.out.contains("--purge"),
            "{}",
            r.out
        );
    }

    #[test]
    fn a_binary_that_is_not_registered_just_goes() {
        let t = t();
        std::fs::write(&t.shells, SHELLS).unwrap();
        let p = Direct::ok();
        let r = go(&t, opts(false), &p, None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(
            p.calls().is_empty(),
            "no privileged command is needed: {:?}",
            p.calls()
        );
        assert!(!t.bin.exists());
        assert_eq!(shells_text(&t), SHELLS);
        // a machine without /etc/shells at all
        let t2 = self::t();
        std::fs::remove_file(&t2.shells).unwrap();
        let r = go(&t2, opts(false), &Direct::ok(), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
    }

    // U9
    #[test]
    fn a_shells_file_that_cannot_be_replaced_safely_is_refused_before_any_sudo() {
        // a symlink
        let t = t();
        let real = t.root.join("real-shells");
        std::fs::rename(&t.shells, &real).unwrap();
        std::os::unix::fs::symlink(&real, &t.shells).unwrap();
        let before = std::fs::read(&real).unwrap();
        let p = Direct::ok();
        let r = go(&t, opts(false), &p, None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("not a regular file"), "{}", r.err);
        assert!(r.err.contains("Nothing was changed"));
        assert!(p.calls().is_empty());
        assert!(t.bin.exists());
        assert_eq!(std::fs::read(&real).unwrap(), before);
        // a directory
        let t = self::t();
        std::fs::remove_file(&t.shells).unwrap();
        std::fs::create_dir(&t.shells).unwrap();
        let r = go(&t, opts(false), &Direct::ok(), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(t.bin.exists());
        // removing the line would leave no shell
        let t = self::t();
        std::fs::write(&t.shells, format!("{}\n", t.bin.display())).unwrap();
        let p = Direct::ok();
        let r = go(&t, opts(false), &p, None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("without any shell"), "{}", r.err);
        assert!(p.calls().is_empty() && t.bin.exists());
    }

    // U10 / U12
    #[test]
    fn every_failure_while_editing_the_shells_file_leaves_everything_as_it_was() {
        for fail in ["tee", "chmod", "mv"] {
            let t = t();
            write(&t.home.join(".oxshrc"), "x = 1\n");
            let before = shells_text(&t);
            let p = Direct::failing(fail);
            let r = go(&t, opts(true), &p, None);
            assert_eq!(r.rc, 1, "{fail}: {}{}", r.out, r.err);
            assert!(
                r.err.contains(&format!("{fail} denied")),
                "{fail}: {}",
                r.err
            );
            assert_eq!(shells_text(&t), before, "{fail}");
            assert!(!tmp_left(&t), "{fail}: the temporary file is removed");
            assert!(t.bin.exists(), "{fail}: the binary stays (U12)");
            assert!(
                t.home.join(".oxshrc").exists(),
                "{fail}: --purge does not run (U12)"
            );
            // the copies are made first; the originals are untouched
            assert!(
                has_backup(&t),
                "{fail}: copies were made before anything changed"
            );
            assert!(r.err.contains("only copies"), "{fail}: {}", r.err);
            assert!(r.err.contains("To finish by hand"), "{fail}");
        }
    }

    #[test]
    fn a_temporary_file_with_other_content_is_never_moved_over_the_shells_file() {
        let t = t();
        let before = shells_text(&t);
        let p = Direct {
            tamper: true,
            ..Direct::ok()
        };
        let r = go(&t, opts(false), &p, None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(
            r.err.contains("does not contain what was written"),
            "{}",
            r.err
        );
        assert_eq!(shells_text(&t), before);
        assert!(!tmp_left(&t));
        assert!(
            !p.calls().iter().any(|c| c.starts_with("mv ")),
            "{:?}",
            p.calls()
        );
        assert!(t.bin.exists());
    }

    #[test]
    fn a_shells_file_edited_by_someone_else_in_the_meantime_is_not_overwritten() {
        struct Concurrent<'a>(&'a Path);
        impl Privileged for Concurrent<'_> {
            fn run(&self, argv: &[String], stdin: Option<&[u8]>) -> Result<(), String> {
                if argv[0] == "chmod" {
                    // the administrator adds a shell between our tee and our mv
                    let mut c = std::fs::read(self.0).unwrap();
                    c.extend_from_slice(b"/bin/fish\n");
                    std::fs::write(self.0, c).unwrap();
                }
                Direct::ok().run(argv, stdin)
            }
        }
        let t = t();
        let r = go(&t, opts(false), &Concurrent(&t.shells), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(
            r.err.contains("changed while oxsh was working"),
            "{}",
            r.err
        );
        assert!(
            shells_text(&t).ends_with("/bin/fish\n"),
            "their edit is kept"
        );
        assert!(
            shells_text(&t).contains("oxsh"),
            "and nothing of ours was applied"
        );
        assert!(!tmp_left(&t));
        assert!(t.bin.exists());
    }

    // U11
    #[test]
    fn a_shells_file_that_is_not_what_was_written_after_the_move_is_reported() {
        struct Sabotage<'a>(&'a Path);
        impl Privileged for Sabotage<'_> {
            fn run(&self, argv: &[String], stdin: Option<&[u8]>) -> Result<(), String> {
                if argv[0] == "mv" {
                    // pretend the rename succeeded but someone else wrote the file
                    std::fs::write(self.0, "/bin/other\n").unwrap();
                    return Ok(());
                }
                Direct::ok().run(argv, stdin)
            }
        }
        let t = t();
        let r = go(&t, opts(false), &Sabotage(&t.shells), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(
            r.err.contains("does not have the expected content"),
            "{}",
            r.err
        );
        assert!(
            t.bin.exists(),
            "the binary stays when the verification fails"
        );
    }

    // U13
    #[test]
    fn a_denied_binary_removal_stops_before_purge_and_tells_how_to_finish() {
        let mut t = t();
        t.sys
            .not_writable
            .insert(t.bin.parent().unwrap().to_path_buf());
        write(&t.home.join(".oxshrc"), "x = 1\n");
        let p = Direct::failing("rm");
        let r = go(&t, opts(true), &p, None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(
            p.calls().iter().any(|c| c.starts_with("rm -- ")),
            "{:?}",
            p.calls()
        );
        assert!(t.bin.exists());
        assert!(r.err.contains("sudo rm -- "), "{}", r.err);
        assert!(t.home.join(".oxshrc").exists());
        assert!(has_backup(&t));
        assert!(r.err.contains("only copies"), "{}", r.err);
        // the shells line is already gone (step 1 finished); say so by exit status only
        assert_eq!(shells_text(&t), SHELLS);
    }

    #[test]
    fn a_protected_directory_uses_sudo_rm_with_double_dash() {
        let mut t = t();
        t.sys
            .not_writable
            .insert(t.bin.parent().unwrap().to_path_buf());
        let p = Direct::ok();
        let r = go(&t, opts(false), &p, None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(
            p.calls().contains(&format!("rm -- {}", t.bin.display())),
            "{:?}",
            p.calls()
        );
        assert!(!t.bin.exists());
    }

    // U14
    #[test]
    fn a_cargo_installed_binary_is_not_deleted_and_the_status_is_one() {
        let mut t = t();
        let cargo_bin = t.home.join(".cargo").join("bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let b = cargo_bin.join("oxsh");
        std::fs::rename(&t.bin, &b).unwrap();
        std::fs::write(&t.shells, SHELLS).unwrap();
        t.bin = b;
        write(&t.home.join(".oxshrc"), "x = 1\n");
        let r = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(t.bin.exists());
        assert!(r.err.contains("cargo uninstall oxsh"), "{}", r.err);
        assert!(r.err.contains("--purge skipped"), "{}", r.err);
        assert!(t.home.join(".oxshrc").exists());
        // CARGO_HOME elsewhere
        let mut t = self::t();
        let ch = t.root.join("ch");
        std::fs::create_dir_all(ch.join("bin")).unwrap();
        let b = ch.join("bin").join("oxsh");
        std::fs::rename(&t.bin, &b).unwrap();
        t.bin = b;
        t.sys
            .env
            .insert("CARGO_HOME".into(), ch.to_string_lossy().into_owned());
        let r = go(&t, opts(false), &Direct::ok(), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(t.bin.exists());
        // a dry run says the same and exits the same
        let r = go(
            &t,
            Opts {
                dry_run: true,
                purge: false,
                yes: false,
            },
            &Direct::ok(),
            None,
        );
        assert_eq!(r.rc, 1);
        assert!(r.out.contains("NOT delete"), "{}", r.out);
    }

    // U1 / U2 / U19
    #[test]
    fn root_a_loader_and_odd_paths_are_refused_with_nothing_changed() {
        let mut t = t();
        t.sys.euid = 0;
        let p = Direct::ok();
        let r = go(&t, opts(false), &p, None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("not as root"), "{}", r.err);
        assert!(t.bin.exists() && p.calls().is_empty());
        t.sys.euid = 1000;

        for name in ["ld-linux-x86-64.so.2", "valgrind", "qemu-x86_64", "bash"] {
            let mut t2 = self::t();
            let other = t2.root.join("bin").join(name);
            std::fs::write(&other, b"loader").unwrap();
            t2.bin = other.clone();
            let r = go(&t2, opts(false), &Direct::ok(), None);
            assert_eq!(r.rc, 1, "{name}: {}{}", r.out, r.err);
            assert!(r.err.contains("not oxsh"), "{name}: {}", r.err);
            assert!(other.exists(), "{name}");
        }
        for odd in [
            "/tmp/a b/oxsh",
            "/tmp/a\nb/oxsh",
            "relative/oxsh",
            "/tmp/\x1b[2Joxsh",
        ] {
            let (mut o, mut e) = (Vec::new(), Vec::new());
            let rc = run_with(
                &t.sys,
                Os::Linux,
                &Direct::ok(),
                &t.shells,
                &Ok(PathBuf::from(odd)),
                &opts(false),
                None,
                &mut o,
                &mut e,
            );
            let e = String::from_utf8_lossy(&e);
            assert_eq!(rc, 1, "{odd:?}");
            assert!(e.contains("absolute path without spaces"), "{odd:?}: {e}");
            assert!(!e.contains('\x1b') && !e.contains("a\nb"), "{odd:?}: {e:?}");
        }
        // no binary at all
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let rc = run_with(
            &t.sys,
            Os::Linux,
            &Direct::ok(),
            &t.shells,
            &Err("gone".into()),
            &opts(false),
            None,
            &mut o,
            &mut e,
        );
        assert_eq!(rc, 1);
        assert!(String::from_utf8_lossy(&e).contains("cannot find the running oxsh binary"));
    }

    // U3
    #[test]
    fn the_login_shell_is_never_removed_and_the_back_out_comes_first() {
        let mut t = t();
        t.sys.programs.insert(
            "getent passwd ana".into(),
            Ok(format!("ana:x:1:1::/home/ana:{}\n", t.bin.display())),
        );
        let p = Direct::ok();
        let r = go(&t, opts(true), &p, None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("is your login shell"), "{}", r.err);
        let why = r.err.find("is your login shell").unwrap();
        let chsh = r.err.find("chsh -s").expect("the chsh back-out is printed");
        assert!(why < chsh, "{}", r.err);
        assert!(r.err.contains("Nothing was changed"));
        assert!(t.bin.exists() && p.calls().is_empty());
        assert!(shells_text(&t).contains("oxsh"));
        // a symlink to the binary is the same shell
        let link = t.root.join("link-oxsh");
        std::os::unix::fs::symlink(&t.bin, &link).unwrap();
        t.sys.programs.insert(
            "getent passwd ana".into(),
            Ok(format!("ana:x:1:1::/home/ana:{}\n", link.display())),
        );
        let r = go(&t, opts(false), &Direct::ok(), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("is your login shell"), "{}", r.err);
        assert!(t.bin.exists());
        // a dry run refuses too, with the same status
        let r = go(
            &t,
            Opts {
                dry_run: true,
                purge: false,
                yes: false,
            },
            &Direct::ok(),
            None,
        );
        assert_eq!(r.rc, 1);
    }

    // U4
    #[test]
    fn an_unknown_login_shell_means_nothing_is_removed() {
        for answer in [
            Err("cannot run getent: not found".to_string()),
            Err("getent failed".to_string()),
            Ok(String::new()),
            Ok("junk\n".to_string()),
        ] {
            let mut t = t();
            t.sys
                .programs
                .insert("getent passwd ana".into(), answer.clone());
            let p = Direct::ok();
            let r = go(&t, opts(false), &p, None);
            assert_eq!(r.rc, 1, "{answer:?}");
            assert!(
                r.err.contains("cannot tell what your login shell is"),
                "{}",
                r.err
            );
            assert!(t.bin.exists() && p.calls().is_empty());
        }
        let mut t = t();
        t.sys.programs.remove("id -un");
        let r = go(&t, opts(false), &Direct::ok(), None);
        assert_eq!(r.rc, 1);
        assert!(t.bin.exists());
    }

    // U5
    #[test]
    fn without_yes_only_an_explicit_yes_on_a_terminal_goes_ahead() {
        // not a terminal: refused
        let t = t();
        let o = Opts {
            dry_run: false,
            purge: false,
            yes: false,
        };
        let p = Direct::ok();
        let r = go(&t, o, &p, None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("not a terminal and no --yes"), "{}", r.err);
        assert!(t.bin.exists() && p.calls().is_empty());
        for no in ["n\n", "\n", "", "yy\n", "yes please\n", "ye\n", "no\n"] {
            let t = self::t();
            let r = go(&t, o, &Direct::ok(), Some(no));
            assert_eq!(r.rc, 1, "{no:?}");
            assert!(t.bin.exists(), "{no:?}");
            assert!(shells_text(&t).contains("oxsh"), "{no:?}");
        }
        for yes in ["y\n", "Y\n", "yes\n", "YES\n", " yes \n", "y"] {
            let t = self::t();
            let r = go(&t, o, &Direct::ok(), Some(yes));
            assert_eq!(r.rc, 0, "{yes:?}: {}{}", r.out, r.err);
            assert!(!t.bin.exists(), "{yes:?}");
        }
    }

    // U6
    #[test]
    fn a_dry_run_changes_nothing_and_calls_nothing_privileged() {
        let t = t();
        write(&t.home.join(".oxshrc"), "x = 1\n");
        let before = shells_text(&t);
        let p = Direct::ok();
        let r = go(
            &t,
            Opts {
                dry_run: true,
                purge: true,
                yes: false,
            },
            &p,
            None,
        );
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(p.calls().is_empty());
        assert_eq!(shells_text(&t), before);
        assert!(t.bin.exists() && t.home.join(".oxshrc").exists());
        assert!(
            !std::fs::read_dir(&t.home).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".bak."))
        );
        assert!(
            r.out.contains("dry run") && r.out.contains("copy config"),
            "{}",
            r.out
        );
        // the numbering says what the run does: the copies come first
        let copy = r.out.find("1. copy config").expect(&r.out);
        let shells = r.out.find("2. remove 1 line").expect(&r.out);
        let bin = r.out.find("3. delete ").expect(&r.out);
        let del = r.out.find("4. delete the originals").expect(&r.out);
        assert!(copy < shells && shells < bin && bin < del, "{}", r.out);
        assert!(r.out.contains("ONLY if it is still identical"), "{}", r.out);
        // the plan it printed is the plan a real run executes
        let r2 = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(r2.rc, 0, "{}{}", r2.out, r2.err);
        assert!(!t.bin.exists() && !t.home.join(".oxshrc").exists());
        // and a dry run that would be refused is refused too (1)
        let t = self::t();
        std::fs::remove_file(&t.shells).unwrap();
        std::fs::create_dir(&t.shells).unwrap();
        let r = go(
            &t,
            Opts {
                dry_run: true,
                purge: false,
                yes: false,
            },
            &Direct::ok(),
            None,
        );
        assert_eq!(
            r.rc, 1,
            "an unreadable shells file refuses, also in a dry run: {}{}",
            r.out, r.err
        );
        assert!(r.err.contains("cannot read"), "{}", r.err);
    }

    // U15 / U18
    #[test]
    fn purge_backs_up_then_deletes_exactly_the_three_default_files() {
        let t = t();
        let legacy = t.home.join(".config").join("oxsh").join("config.toml");
        write(&t.home.join(".oxshrc"), "a = 1\n");
        write(&legacy, "b = 2\n");
        write(&t.home.join(".oxsh_history"), "ls\nrm x\n");
        write(&t.home.join("keep.txt"), "mine");
        let r = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        for (orig, bytes) in [
            (t.home.join(".oxshrc"), "a = 1\n"),
            (legacy.clone(), "b = 2\n"),
            (t.home.join(".oxsh_history"), "ls\nrm x\n"),
        ] {
            assert!(!orig.exists(), "{orig:?}");
            let dir = orig.parent().unwrap();
            let name = orig.file_name().unwrap().to_string_lossy().into_owned();
            let baks: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(&format!("{name}.bak."))
                })
                .collect();
            assert_eq!(baks.len(), 1, "{orig:?}");
            assert_eq!(std::fs::read_to_string(baks[0].path()).unwrap(), bytes);
            assert_eq!(
                baks[0].metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            std::fs::read_to_string(t.home.join("keep.txt")).unwrap(),
            "mine"
        );
        assert!(
            r.out.contains("backed up") && r.out.contains("deleted"),
            "{}",
            r.out
        );
    }

    #[test]
    fn a_history_file_configured_elsewhere_is_never_deleted() {
        let t = t();
        let elsewhere = t.root.join("data").join("hist");
        write(&elsewhere, "secret\n");
        write(
            &t.home.join(".oxshrc"),
            &format!("[history]\nfile = \"{}\"\n", elsewhere.display()),
        );
        let r = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "secret\n");
        assert!(r.out.contains("is never deleted by oxsh"), "{}", r.out);
    }

    // U16
    #[test]
    fn a_backup_that_cannot_be_made_means_no_data_is_deleted() {
        if crate::setup::sys_euid() == 0 {
            return; // root ignores directory modes; the uid0 run covers the rest
        }
        let t = t();
        write(&t.home.join(".oxshrc"), "a = 1\n");
        write(&t.home.join(".oxsh_history"), "h\n");
        // the config can be backed up (next to it) only if the directory is writable
        std::fs::set_permissions(&t.home, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = go(&t, opts(true), &Direct::ok(), None);
        std::fs::set_permissions(&t.home, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("nothing was changed"), "{}", r.err);
        // nothing else was touched either: the order is copies, shells, binary, delete
        assert!(t.bin.exists());
        assert!(shells_text(&t).contains("oxsh"));
        assert!(!r.err.contains("nothing was deleted"));
        assert_eq!(
            std::fs::read_to_string(t.home.join(".oxshrc")).unwrap(),
            "a = 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(t.home.join(".oxsh_history")).unwrap(),
            "h\n"
        );
    }

    // U17
    #[test]
    fn purge_removes_a_symlinked_config_but_not_its_target_and_refuses_directories() {
        let t = t();
        let target = t.root.join("dotfiles").join("oxshrc");
        write(&target, "a = 1\n");
        std::os::unix::fs::symlink(&target, t.home.join(".oxshrc")).unwrap();
        let r = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(
            std::fs::symlink_metadata(t.home.join(".oxshrc")).is_err(),
            "the link is gone"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "a = 1\n",
            "the target stays"
        );

        let t = self::t();
        std::fs::create_dir(t.home.join(".oxshrc")).unwrap();
        write(&t.home.join(".oxsh_history"), "h\n");
        let p = Direct::ok();
        let r = go(&t, opts(true), &p, None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("not a regular file"), "{}", r.err);
        assert!(
            t.bin.exists() && p.calls().is_empty(),
            "refused before anything ran"
        );
        assert!(t.home.join(".oxsh_history").exists());

        // a dangling link is not a regular file either
        let t = self::t();
        std::os::unix::fs::symlink(t.root.join("nowhere"), t.home.join(".oxshrc")).unwrap();
        let r = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(t.bin.exists());
    }

    #[test]
    fn the_plan_text_quotes_paths_and_escapes_control_characters() {
        let t = t();
        let r = go(
            &t,
            Opts {
                dry_run: true,
                purge: false,
                yes: false,
            },
            &Direct::ok(),
            None,
        );
        assert!(
            r.out.contains(&format!("'{}'", t.bin.display())),
            "{}",
            r.out
        );
        assert!(!r.out.contains('\x1b'));
    }

    // B1: any account, not only the invoker
    fn accounts(t: &mut T, db: &str) {
        t.sys.programs.insert("getent passwd".into(), Ok(db.into()));
    }

    #[test]
    fn another_account_whose_login_shell_is_this_binary_blocks_the_uninstall() {
        let mut t = t();
        let link = t.root.join("link-oxsh");
        std::os::unix::fs::symlink(&t.bin, &link).unwrap();
        for shell in [t.bin.display().to_string(), link.display().to_string()] {
            accounts(
                &mut t,
                &format!(
                    "root:x:0:0::/root:/bin/bash\nana:x:1000:1000::/home/ana:/bin/bash\nbob:x:1001:1001::/home/bob:{shell}\n"
                ),
            );
            for o in [
                opts(true),
                Opts {
                    dry_run: true,
                    purge: false,
                    yes: false,
                },
            ] {
                let p = Direct::ok();
                let before = shells_text(&t);
                let r = go(&t, o, &p, None);
                assert_eq!(r.rc, 1, "{shell}: {}{}", r.out, r.err);
                assert!(r.err.contains("bob"), "{shell}: {}", r.err);
                assert!(r.err.contains("lock them out"), "{}", r.err);
                assert!(r.err.contains("Nothing was changed"));
                assert!(t.bin.exists() && p.calls().is_empty());
                assert_eq!(shells_text(&t), before);
            }
        }
        // many accounts: the list is capped
        let mut db = String::from("ana:x:1000:1000::/home/ana:/bin/bash\n");
        for i in 0..25 {
            db.push_str(&format!("u{i}:x:{}:1::/h:{}\n", 2000 + i, t.bin.display()));
        }
        accounts(&mut t, &db);
        let r = go(&t, opts(false), &Direct::ok(), None);
        assert_eq!(r.rc, 1);
        assert!(
            r.err.contains("25 account(s)") && r.err.contains("and 15 more"),
            "{}",
            r.err
        );
        assert!(!r.err.contains("u24"), "{}", r.err);
    }

    #[test]
    fn accounts_with_other_shells_do_not_block_and_an_unreadable_list_does() {
        let mut t = t();
        let bin = t.bin.display().to_string();
        accounts(
            &mut t,
            &format!(
                "ana:x:1000:1000::/home/ana:/bin/bash\nbob:x:1001:1::/h:{}-other\nnologin:x:2:2::/:/usr/sbin/nologin\nempty:x:3:3::/:\n",
                bin
            ),
        );
        let r = go(&t, opts(false), &Direct::ok(), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);

        // fail closed: no listing, an empty one, a garbled line
        for bad in [
            Err("getent failed".to_string()),
            Ok(String::new()),
            Ok("ana:x:1000:1000::/home/ana:/bin/bash\nthis is not a passwd line\n".to_string()),
        ] {
            let mut t = super::tests::t();
            t.sys.programs.insert("getent passwd".into(), bad.clone());
            let p = Direct::ok();
            let r = go(&t, opts(false), &p, None);
            assert_eq!(r.rc, 1, "{bad:?}");
            assert!(
                r.err.contains("cannot check whether another account"),
                "{}",
                r.err
            );
            assert!(r.err.contains("Nothing was changed"));
            assert!(t.bin.exists() && p.calls().is_empty(), "{bad:?}");
        }
    }

    // nits
    #[test]
    fn purge_with_a_cargo_binary_is_planned_as_skipped_and_the_real_run_agrees() {
        let mut t = t();
        t.sys
            .env
            .insert("CARGO_HOME".into(), t.root.to_string_lossy().into());
        write(&t.home.join(".oxshrc"), "a = 1\n");
        let dry = go(
            &t,
            Opts {
                dry_run: true,
                purge: true,
                yes: false,
            },
            &Direct::ok(),
            None,
        );
        assert_eq!(dry.rc, 1, "{}{}", dry.out, dry.err);
        assert!(dry.out.contains("will NOT run"), "{}", dry.out);
        assert!(!dry.out.contains("copy to"), "{}", dry.out);
        let real = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(real.rc, dry.rc);
        assert!(real.err.contains("--purge skipped"), "{}", real.err);
        assert!(t.home.join(".oxshrc").exists() && !has_backup(&t));
    }

    #[test]
    fn purge_needs_an_absolute_home() {
        // (HOME in the environment, what `Sys::home` makes of it)
        for (env, home) in [
            (Some("relative/home"), Some(PathBuf::from("relative/home"))),
            // the real `Sys::home` canonicalises, so the relative name looks absolute
            (Some("home"), None),
            (None, None),
        ] {
            let mut t = t();
            write(&t.home.join(".oxshrc"), "a = 1\n");
            let abs = t.sys.home.clone();
            t.sys.home = home.clone().or(abs);
            t.sys.env.remove("HOME");
            if let Some(e) = env {
                t.sys.env.insert("HOME".into(), e.into());
            }
            let p = Direct::ok();
            let r = go(&t, opts(true), &p, None);
            assert_eq!(r.rc, 1, "{home:?}: {}{}", r.out, r.err);
            assert!(r.err.contains("--purge needs HOME"), "{}", r.err);
            assert!(t.bin.exists() && p.calls().is_empty());
            // without --purge the home is not used for deleting anything
            let r = go(&t, opts(false), &Direct::ok(), None);
            assert_eq!(r.rc, 0, "{home:?}: {}{}", r.out, r.err);
        }
    }

    #[test]
    fn a_fifo_at_the_shells_path_is_refused_without_a_read() {
        let t = t();
        std::fs::remove_file(&t.shells).unwrap();
        let ok = std::process::Command::new("mkfifo").arg(&t.shells).status();
        if !ok.is_ok_and(|s| s.success()) {
            return;
        }
        let p = Direct::ok();
        // a read would hang: a watchdog opens the FIFO for writing after a
        // while, which lets the stuck read end, and the test then fails
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let fifo = t.shells.clone();
        let watchdog = std::thread::spawn(move || {
            if done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_err()
            {
                let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
                return true;
            }
            false
        });
        let r = go(&t, opts(false), &p, None);
        let _ = done_tx.send(());
        assert!(
            !watchdog.join().unwrap(),
            "uninstall blocked reading a FIFO"
        );
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("not a regular file"), "{}", r.err);
        assert!(t.bin.exists() && p.calls().is_empty());
    }

    /// R2-B2: the window between the backup and the delete spans the sudo steps.
    /// Invariant: a file is deleted only if its content right now equals its backup.
    #[test]
    fn a_file_edited_after_its_backup_is_kept_not_deleted() {
        let t = t();
        let (rc, hist) = (t.home.join(".oxshrc"), t.home.join(".oxsh_history"));
        write(&rc, "alias a = 1\n");
        write(&hist, "cmd1\ncmd2\n");
        let (rc2, hist2) = (rc.clone(), hist.clone());
        let p = Direct::with_hook(move || {
            // typed in another oxsh session / edited while sudo waited
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&hist2)
                .unwrap();
            f.write_all(b"cmd3-typed-while-sudo-waited\n").unwrap();
            let mut f = std::fs::OpenOptions::new().append(true).open(&rc2).unwrap();
            f.write_all(b"precious_new_alias\n").unwrap();
        });
        let r = go(&t, opts(true), &p, None);
        assert_eq!(
            r.rc, 1,
            "an incomplete purge is not a success: {}{}",
            r.out, r.err
        );
        // both changed files are still there with their new content
        assert!(
            std::fs::read_to_string(&hist)
                .unwrap()
                .contains("cmd3-typed-while-sudo-waited")
        );
        assert!(
            std::fs::read_to_string(&rc)
                .unwrap()
                .contains("precious_new_alias")
        );
        assert!(
            r.err.contains("changed after it was backed up"),
            "{}",
            r.err
        );
        assert!(r.err.contains("--purge is incomplete"), "{}", r.err);
        // the backups hold the older content and are named in the report
        assert!(r.err.contains(".bak."), "{}", r.err);
        // the rest of the uninstall did happen
        assert!(!t.bin.exists());
    }

    #[test]
    fn only_the_changed_file_is_kept_and_a_file_gone_meanwhile_is_fine() {
        let t = t();
        let (rc, hist) = (t.home.join(".oxshrc"), t.home.join(".oxsh_history"));
        write(&rc, "a = 1\n");
        write(&hist, "h\n");
        let (rc2, hist2) = (rc.clone(), hist.clone());
        let p = Direct::with_hook(move || {
            std::fs::remove_file(&rc2).unwrap(); // the user removed it themselves
            std::fs::write(&hist2, "h\nnew\n").unwrap();
        });
        let r = go(&t, opts(true), &p, None);
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(r.out.contains("is already gone"), "{}", r.out);
        assert_eq!(std::fs::read_to_string(&hist).unwrap(), "h\nnew\n");
        // an unchanged file is deleted as before
        let t = self::t();
        write(&t.home.join(".oxshrc"), "a = 1\n");
        let r = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(r.rc, 0, "{}{}", r.out, r.err);
        assert!(!t.home.join(".oxshrc").exists());
    }

    #[test]
    fn the_relative_home_message_shows_what_the_user_set() {
        let mut t = t();
        write(&t.home.join(".oxshrc"), "a = 1\n");
        // `Sys::home` would have canonicalised "home" to an absolute path
        t.sys.env.insert("HOME".into(), "home".into());
        let r = go(&t, opts(true), &Direct::ok(), None);
        assert_eq!(r.rc, 1);
        assert!(r.err.contains("(it is home)"), "{}", r.err);
    }

    /// If the original cannot be read to compare it, it is kept, not deleted.
    #[test]
    fn an_original_that_cannot_be_compared_is_kept() {
        if crate::setup::sys_euid() == 0 {
            return; // root reads mode-000 files
        }
        let t = t();
        let hist = t.home.join(".oxsh_history");
        write(&hist, "h\n");
        let h2 = hist.clone();
        let p = Direct::with_hook(move || {
            std::fs::set_permissions(&h2, std::fs::Permissions::from_mode(0o000)).unwrap();
        });
        let r = go(&t, opts(true), &p, None);
        std::fs::set_permissions(&hist, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(r.rc, 1, "{}{}", r.out, r.err);
        assert!(hist.exists(), "{}", r.err);
        assert!(r.err.contains("cannot read"), "{}", r.err);
    }
}
