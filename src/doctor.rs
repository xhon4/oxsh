//! `oxsh --doctor`: a read-only health check of the install (spec
//! `pr-i3-spec.md`, F1..F21).
//!
//! It writes nothing, creates nothing and never runs `sudo`; it only reads the
//! binary's metadata, `/etc/shells`, the config, and asks `id`, `getent` /
//! `dscl` and `rustc --version`. Findings come in three levels: `[ok]`, `[..]`
//! (a note: information, never changes the exit status) and `[!!]` (a problem:
//! exit status 1). Exit status: 0 no problems, 1 problems found, 2 usage error
//! (the usage error is produced by `cli::parse`, not here).

use crate::config::Config;
use crate::setup::{HelpCtx, Os, check_shell_path, refusal_help};
use crate::sysenv::{Kind, Sys};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Note,
    Problem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub text: String,
    pub fix: Vec<String>,
}

fn f(level: Level, text: impl Into<String>, fix: &[String]) -> Finding {
    Finding {
        level,
        text: text.into(),
        fix: fix.to_vec(),
    }
}

/// Make anything that came from a file or the environment safe to print:
/// control characters (a terminal escape sequence, a newline that fakes a
/// second finding) and bidi overrides are shown as `\x..` / `\u{..}`.
/// Invisible or direction-changing format characters: bidi controls and
/// isolates, zero-width characters, word joiners, soft hyphen, BOM, Arabic and
/// shorthand format marks, interlinear annotation, musical format controls and
/// the deprecated language tags, and the line and paragraph separators U+2028 and U+2029. They can make text look different from what it
/// is, so the preview and the TOML show them as escapes.
pub(crate) fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{2029}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control()
            || ('\u{202a}'..='\u{202e}').contains(&c)
            || ('\u{2066}'..='\u{2069}').contains(&c)
            || is_invisible_format(c)
        {
            if (c as u32) < 0x100 {
                out.push_str(&format!("\\x{:02x}", c as u32));
            } else {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn show(p: &Path) -> String {
    esc(&p.to_string_lossy())
}

/// First word of a command line that names something to run, or `None` when
/// it cannot be told statically (variables, quotes, operators...).
fn command_word(value: &str) -> Option<&str> {
    let is_assignment = |w: &str| {
        w.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty()
                && !k.starts_with(|c: char| c.is_ascii_digit())
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let w = value.split_whitespace().find(|w| !is_assignment(w))?;
    const UNSURE: &[char] = &[
        ';', '&', '|', '<', '>', '(', ')', '{', '}', '$', '`', '"', '\'', '\\', '*', '?', '[', '!',
    ];
    if w.contains(UNSURE) {
        return None;
    }
    const KEYWORDS: &[&str] = &[
        "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
        "function", "time", "in",
    ];
    if KEYWORDS.contains(&w) {
        return None;
    }
    Some(w)
}

/// Is the command word `w` something the shell can run?
fn runnable(sys: &dyn Sys, w: &str, home: Option<&Path>, extra: &[PathBuf]) -> bool {
    if crate::builtins::BUILTIN_NAMES.contains(&w) || crate::structured::is_structured_command(w) {
        return true;
    }
    if let Some(rest) = w.strip_prefix("~/") {
        return home.is_some_and(|h| sys.is_exec(&h.join(rest)));
    }
    if w.contains('/') {
        return sys.is_exec(Path::new(w));
    }
    // directories the config's `path.prepend` puts in front of PATH at startup
    sys.on_path(w) || extra.iter().any(|d| sys.is_exec(&d.join(w)))
}

/// `~` / `~/x` with the given home, like the shell does for config paths.
fn expand_tilde(p: &str, home: &Path) -> PathBuf {
    if p == "~" {
        home.to_path_buf()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(p)
    }
}

fn base_is_oxsh(p: &str) -> bool {
    Path::new(p)
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("oxsh"))
}

/// `rustc 1.75.0 (hash date)` -> (1, 75). Strict: no leading zeros.
fn parse_rustc(out: &str) -> Option<(u32, u32)> {
    let v = out
        .trim()
        .strip_prefix("rustc ")?
        .split_whitespace()
        .next()?;
    parse_major_minor(v)
}

fn parse_major_minor(v: &str) -> Option<(u32, u32)> {
    let mut it = v.split(['.', '-']);
    let num = |s: Option<&str>| -> Option<u32> {
        let s = s?;
        if s.is_empty()
            || (s.len() > 1 && s.starts_with('0'))
            || !s.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        s.parse().ok()
    };
    Some((num(it.next())?, num(it.next())?))
}

/// Every check, in report order.
pub fn diagnose(sys: &dyn Sys, os: Os, binary: &Result<PathBuf, String>) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    let home = sys.home();
    let temps = sys.temp_dirs();
    let stat = |p: &Path| sys.stat(p);
    let shells_file = PathBuf::from("/etc/shells");

    // ── login shell (from the account database) ────────────────────────
    let (user, login) = crate::loginshell::login_shell(sys, os);

    // ── binary ──────────────────────────────────────────────────────────
    let mut policy: Option<Result<(), String>> = None;
    match binary {
        Err(e) => out.push(f(
            Level::Problem,
            format!("cannot find the running oxsh binary on disk: {}", esc(e)),
            &["run oxsh from the file that is installed on disk".to_string()],
        )),
        Ok(b) => {
            out.push(f(
                Level::Ok,
                format!("oxsh {} at {}", env!("CARGO_PKG_VERSION"), show(b)),
                &[],
            ));
            policy = Some(
                check_shell_path(b, home.as_deref(), &temps, &stat).map_err(|r| r.to_string()),
            );
        }
    }
    let binary_s: Option<String> = binary
        .as_ref()
        .ok()
        .map(|b| b.to_string_lossy().into_owned());

    // Is the login shell this very binary (same canonical file)?
    let login_is_us = match (&login, binary) {
        (Ok(l), Ok(b)) => {
            Path::new(l) == b.as_path() || sys.canonicalize(Path::new(l)).is_ok_and(|c| c == *b)
        }
        _ => false,
    };

    // ── /etc/shells ────────────────────────────────────────────────────
    // A FIFO or device there would block `read` forever: look before reading.
    let shells = if sys.kind(&shells_file).is_ok_and(|k| k == Kind::Other) {
        Err(std::io::Error::other("it is not a regular file"))
    } else {
        sys.read(&shells_file)
    };
    let mut registered = false;
    let mut policy_reported = false;
    match &shells {
        Err(e) => {
            let level = if login_is_us {
                Level::Problem
            } else {
                Level::Note
            };
            let why = if e.kind() == std::io::ErrorKind::NotFound {
                "does not exist".to_string()
            } else {
                format!("cannot be read ({e})")
            };
            out.push(f(
                level,
                format!("{} {why}", shells_file.display()),
                &["without it nothing can be registered as a login shell; oxsh works without being one: just run `oxsh` from your current shell".to_string()],
            ));
        }
        Ok(content) => {
            let text = String::from_utf8_lossy(content);
            let mut counts: Vec<(String, usize)> = Vec::new();
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with('#') || !t.starts_with('/') || !base_is_oxsh(t) {
                    continue;
                }
                match counts.iter_mut().find(|(p, _)| p == t) {
                    Some((_, n)) => *n += 1,
                    None => counts.push((t.to_string(), 1)),
                }
            }
            for (entry, n) in &counts {
                let ep = Path::new(entry);
                let is_us = binary_s.as_deref() == Some(entry.as_str());
                if is_us {
                    registered = true;
                    match policy.as_ref() {
                        Some(Err(why)) => {
                            policy_reported = true;
                            out.push(f(
                                Level::Problem,
                                format!(
                                    "{} is listed in {} but is not a safe login shell: {}",
                                    esc(entry),
                                    shells_file.display(),
                                    esc(why)
                                ),
                                &[format!(
                                    "remove the line {} from {} (as an administrator, with your editor), then use a root-owned copy: `oxsh --setup --dry-run` shows how",
                                    esc(entry),
                                    shells_file.display()
                                )],
                            ));
                        }
                        _ => out.push(f(
                            Level::Ok,
                            format!("{} lists {}", shells_file.display(), esc(entry)),
                            &[],
                        )),
                    }
                } else {
                    match sys.stat(ep) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => out.push(f(
                            Level::Problem,
                            format!(
                                "stale entry: {} lists {}, which does not exist",
                                shells_file.display(),
                                esc(entry)
                            ),
                            &[format!(
                                "anyone could `chsh` into a shell that is not there and lock themselves out; remove the line {} from {} (as an administrator, with your editor)",
                                esc(entry),
                                shells_file.display()
                            )],
                        )),
                        _ => match check_shell_path(ep, home.as_deref(), &temps, &stat) {
                            Err(r) => out.push(f(
                                Level::Problem,
                                format!(
                                    "unsafe entry: {} lists {}, which is not a safe login shell: {}",
                                    shells_file.display(),
                                    esc(entry),
                                    esc(&r.to_string())
                                ),
                                &[format!(
                                    "an old `oxsh --setup` may have registered it; remove the line {} from {} (as an administrator, with your editor)",
                                    esc(entry),
                                    shells_file.display()
                                )],
                            )),
                            Ok(()) => out.push(f(
                                Level::Note,
                                format!("{} also lists another oxsh: {}", shells_file.display(), esc(entry)),
                                &[],
                            )),
                        },
                    }
                }
                if *n > 1 {
                    out.push(f(
                        Level::Note,
                        format!("{} lists {} {n} times", shells_file.display(), esc(entry)),
                        &["harmless, but one line is enough: remove the extra ones (as an administrator, with your editor)".to_string()],
                    ));
                }
            }
            if !registered && binary.is_ok() {
                // Not listed: only a note, unless it is the login shell (below).
                let fix = match &policy {
                    Some(Ok(())) => vec![
                        "needed only for `chsh`: run `oxsh --setup` (use `oxsh --setup --dry-run` to see what it would do first)"
                            .to_string(),
                    ],
                    _ => vec![],
                };
                if !login_is_us {
                    out.push(f(
                        Level::Note,
                        format!("this oxsh is not listed in {}", shells_file.display()),
                        &fix,
                    ));
                }
            }
        }
    }

    // ── policy note for the binary ─────────────────────────────────────
    if let (Some(Err(why)), Ok(b)) = (&policy, binary) {
        if !policy_reported {
            let level = if login_is_us {
                Level::Problem
            } else {
                Level::Note
            };
            let path_env = sys.env("PATH");
            let temp = temps;
            let st = |p: &Path| sys.stat(p);
            let cx = HelpCtx {
                binary: Some(b.as_path()),
                shells_file: &shells_file,
                os,
                home: home.as_deref(),
                temp_dirs: &temp,
                path_env: path_env.as_deref(),
                stat: &st,
            };
            let fix: Vec<String> = refusal_help(&cx).lines().map(String::from).collect();
            out.push(f(
                level,
                format!(
                    "this binary cannot be a login shell: {}{}",
                    esc(why),
                    if login_is_us {
                        " (but it IS your login shell)"
                    } else {
                        ""
                    }
                ),
                &fix,
            ));
        }
    } else if matches!(policy, Some(Ok(()))) {
        out.push(f(
            Level::Ok,
            "this binary passes the login-shell safety policy",
            &[],
        ));
    }

    // ── login shell ────────────────────────────────────────────────────
    match (&user, &login) {
        (_, Err(e)) => out.push(f(
            Level::Note,
            format!("cannot tell what your login shell is: {}", esc(e)),
            &["check by hand with `getent passwd \"$(id -un)\"` (macOS: `dscl . -read /Users/$USER UserShell`)".to_string()],
        )),
        (_, Ok(l)) if login_is_us => {
            let mut problems = Vec::new();
            if shells.is_ok() && !registered {
                problems.push(format!(
                    "{} is your login shell but is not listed in {}: chsh, ftp and other services refuse such accounts",
                    esc(l),
                    shells_file.display()
                ));
            }
            if problems.is_empty() && !matches!(policy, Some(Err(_))) {
                out.push(f(Level::Ok, format!("your login shell is this oxsh ({})", esc(l)), &[]));
            }
            for p in problems {
                out.push(f(
                    Level::Problem,
                    p,
                    &[
                        "register it: `oxsh --setup`, or switch back first: `chsh -s /bin/bash` (macOS: `chsh -s /bin/zsh`)".to_string(),
                    ],
                ));
            }
            out.push(f(
                Level::Note,
                "oxsh cannot run script files yet: tools that run `$SHELL script` fail while oxsh is your login shell",
                &[],
            ));
        }
        (_, Ok(l)) => {
            let missing = sys.stat(Path::new(l)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            if missing {
                out.push(f(
                    Level::Problem,
                    format!("your login shell {} does not exist", esc(l)),
                    &["you may be locked out of new logins: ask an administrator to run `usermod -s /bin/bash YOUR_USER` (macOS: `sudo dscl . -create /Users/YOUR_USER UserShell /bin/zsh`)".to_string()],
                ));
            } else if base_is_oxsh(l) {
                out.push(f(
                    Level::Note,
                    format!("your login shell is another oxsh: {}", esc(l)),
                    &[],
                ));
            } else {
                out.push(f(Level::Ok, format!("your login shell is {}", esc(l)), &[]));
            }
        }
    }
    if let (Some(sh), Ok(l)) = (sys.env("SHELL"), &login)
        && &sh != l
    {
        out.push(f(
            Level::Note,
            format!("$SHELL is {} in this session; the login shell above comes from the account database", esc(&sh)),
            &[],
        ));
    }

    // ── config ─────────────────────────────────────────────────────────
    let mut cfg: Option<Config> = None;
    let mut aliases_source = String::new();
    if let Some(h) = &home {
        let oxshrc = h.join(".oxshrc");
        let legacy = if cfg!(windows) {
            None
        } else {
            sys.config_dir().map(|d| d.join("oxsh").join("config.toml"))
        };
        let legacy_kind = legacy.as_ref().and_then(|l| sys.kind(l).ok());
        // `exists()` is false for a link whose target is gone: the loader skips it.
        let dangling = sys.kind(&oxshrc).is_err() && sys.stat(&oxshrc).is_ok();
        let used: Option<PathBuf> = match sys.kind(&oxshrc) {
            Ok(_) => Some(oxshrc.clone()),
            Err(_) if legacy_kind.is_some() => legacy.clone(),
            Err(_) => None,
        };
        if dangling {
            out.push(f(
                Level::Problem,
                format!(
                    "{} is a symbolic link to something that does not exist: oxsh ignores it and uses its defaults",
                    show(&oxshrc)
                ),
                &[
                    "create the file it points to, or remove the link".to_string(),
                    "then `oxsh --init` writes the default config (it will not write through a dangling link)".to_string(),
                ],
            ));
        }
        match &used {
            None if dangling => {}
            None => out.push(f(
                Level::Note,
                format!(
                    "no config file ({} does not exist); the built-in defaults are used",
                    show(&oxshrc)
                ),
                &["`oxsh --init` writes the default config".to_string()],
            )),
            Some(p) => {
                let is_legacy = Some(p) == legacy.as_ref();
                match sys.kind(p) {
                    Ok(Kind::File) => match sys.read(p) {
                        Err(e) => out.push(f(
                            Level::Problem,
                            format!("cannot read the config {}: {}", show(p), esc(&e.to_string())),
                            &["fix its permissions; until then the built-in defaults are used".to_string()],
                        )),
                        // The loader reads the file as strict UTF-8; so does this.
                        Ok(bytes) => match String::from_utf8(bytes) {
                            Err(e) => {
                                out.push(f(
                                    Level::Problem,
                                    format!(
                                        "the config {} is not valid UTF-8 (byte {}): oxsh cannot read it and uses its defaults",
                                        show(p),
                                        e.utf8_error().valid_up_to()
                                    ),
                                    &[
                                        "re-save the file as UTF-8 (an editor's \"save with encoding\" option, or `iconv -f <old> -t UTF-8`)".to_string(),
                                        "or start over: `oxsh --init-force` (it saves the old file as <config>.bak.<UTC time> first)".to_string(),
                                    ],
                                ));
                            }
                            Ok(text) => match toml::from_str::<Config>(&text) {
                            Ok(c) => {
                                out.push(f(Level::Ok, format!("config {} parses", show(p)), &[]));
                                aliases_source = show(p);
                                cfg = Some(c);
                            }
                            Err(e) => out.push(f(
                                Level::Problem,
                                format!(
                                    "the config {} does not parse (oxsh falls back to its defaults): {}",
                                    show(p),
                                    esc(&e.to_string().replace('\n', " | "))
                                ),
                                &[
                                    "edit the file and fix the line named above".to_string(),
                                    "or start over: `oxsh --init-force` (it saves the old file as <config>.bak.<UTC time> first)".to_string(),
                                ],
                            )),
                            },
                        },
                    },
                    Ok(kind) => out.push(f(
                        Level::Problem,
                        format!(
                            "the config path {} is a {}, not a file (oxsh uses its defaults)",
                            show(p),
                            if kind == Kind::Dir { "directory" } else { "special file" }
                        ),
                        &["move it away, then run `oxsh --init`".to_string()],
                    )),
                    Err(_) => {}
                }
                if is_legacy {
                    out.push(f(
                        Level::Note,
                        format!("using the legacy config location {}", show(p)),
                        &[format!(
                            "to switch to {}: cp {} {}",
                            show(&oxshrc),
                            crate::setup::sh_quote_always(&esc(&p.to_string_lossy())),
                            crate::setup::sh_quote_always(&esc(&oxshrc.to_string_lossy()))
                        )],
                    ));
                }
            }
        }
        if let (Some(l), Some(_)) = (&legacy, legacy_kind)
            && sys.kind(&oxshrc).is_ok()
        {
            out.push(f(
                Level::Note,
                format!("{} exists but is ignored: {} takes precedence", show(l), show(&oxshrc)),
                &["merge what you need into ~/.oxshrc, then delete the old file (or keep it as a backup)".to_string()],
            ));
        }
    } else {
        out.push(f(
            Level::Problem,
            "no home directory is known (HOME is unset or unusable): the config and history cannot be located",
            &["set HOME to your home directory and run `oxsh --doctor` again".to_string()],
        ));
    }

    // ── history ────────────────────────────────────────────────────────
    if let Some(h) = &home {
        let c = cfg.clone().unwrap_or_default();
        let hist = expand_tilde(&c.history.file, h);
        let problem = |why: String, fix: &str| f(Level::Problem, why, &[fix.to_string()]);
        let msg = match sys.kind(&hist) {
            Ok(Kind::File) if sys.writable(&hist) => None,
            Ok(Kind::File) => Some(problem(
                format!(
                    "the history file {} is not writable: history will not be saved",
                    show(&hist)
                ),
                "fix its permissions, or set `history.file` in the config to a file you can write",
            )),
            Ok(k) => Some(problem(
                format!(
                    "the history path {} is a {}, not a file{}",
                    show(&hist),
                    if k == Kind::Dir {
                        "directory"
                    } else {
                        "special file"
                    },
                    if k == Kind::Other {
                        " (a FIFO would hang the shell at startup)"
                    } else {
                        ""
                    }
                ),
                "set `history.file` in the config to a regular file path, and move this away",
            )),
            Err(_) => {
                let parent = hist.parent().unwrap_or(Path::new("."));
                match sys.kind(parent) {
                    Ok(Kind::Dir) if sys.writable(parent) => None,
                    _ => Some(problem(
                        format!(
                            "the history file {} cannot be created: its directory is missing or not writable",
                            show(&hist)
                        ),
                        "create the directory, or set `history.file` in the config to a path you can write",
                    )),
                }
            }
        };
        match msg {
            None => out.push(f(
                Level::Ok,
                format!("history file {} is usable", show(&hist)),
                &[],
            )),
            Some(m) => out.push(m),
        }
    }

    // ── aliases and startup commands ───────────────────────────────────
    if let Some(c) = &cfg {
        // oxsh puts `path.prepend` (absolute after `~` expansion) in front of
        // PATH before it runs anything, so a program found there is fine.
        let prepended: Vec<PathBuf> = home
            .iter()
            .flat_map(|h| c.path.prepend.iter().map(move |d| expand_tilde(d, h)))
            .filter(|d| d.is_absolute())
            .collect();
        let mut names: Vec<&String> = c.aliases.keys().collect();
        names.sort();
        let mut missing = 0;
        for name in names {
            let value = &c.aliases[name];
            let Some(w) = command_word(value) else {
                continue;
            };
            // `grep = "grep --color=auto"` runs the real grep; a first word
            // that is another alias is checked under its own name.
            if w != name && c.aliases.contains_key(w) {
                continue;
            }
            if !runnable(sys, w, home.as_deref(), &prepended) {
                missing += 1;
                out.push(f(
                    Level::Problem,
                    format!(
                        "alias {} runs `{}`, which is not installed or not on PATH",
                        esc(name),
                        esc(w)
                    ),
                    &[format!(
                        "install {}, or remove/comment out the alias in {}",
                        esc(w),
                        aliases_source
                    )],
                ));
            }
        }
        for cmd in &c.on_startup {
            let Some(w) = command_word(cmd) else { continue };
            if !runnable(sys, w, home.as_deref(), &prepended) {
                missing += 1;
                out.push(f(
                    Level::Problem,
                    format!(
                        "on_startup runs `{}`, which is not installed or not on PATH",
                        esc(w)
                    ),
                    &[format!(
                        "install {}, or remove it from `on_startup` in {}",
                        esc(w),
                        aliases_source
                    )],
                ));
            }
        }
        if missing == 0 {
            out.push(f(
                Level::Ok,
                "every alias and startup command can be found",
                &[],
            ));
        }
    }

    // ── toolchain (only when it would matter for a rebuild) ────────────
    if let Ok(v) = sys.capture("rustc", &["--version"]) {
        let msrv = parse_major_minor(env!("CARGO_PKG_RUST_VERSION"));
        if let (Some(have), Some(need)) = (parse_rustc(&v), msrv)
            && have < need
        {
            out.push(f(
                Level::Note,
                format!(
                    "rustc {}.{} is older than the {}.{} that building oxsh needs",
                    have.0, have.1, need.0, need.1
                ),
                &[
                    "only matters when you rebuild or update oxsh: `rustup update stable`"
                        .to_string(),
                ],
            ));
        }
    }

    out
}

/// Render the findings (and the footer) as text.
pub fn render(findings: &[Finding]) -> String {
    let mut s = String::from("oxsh --doctor (read-only: nothing is changed)\n\n");
    for x in findings {
        let tag = match x.level {
            Level::Ok => "[ok]",
            Level::Note => "[..]",
            Level::Problem => "[!!]",
        };
        s.push_str(&format!("{tag} {}\n", x.text));
        for h in &x.fix {
            if !h.is_empty() {
                s.push_str(&format!("     fix: {h}\n"));
            }
        }
    }
    let n = findings
        .iter()
        .filter(|x| x.level == Level::Problem)
        .count();
    s.push('\n');
    if n == 0 {
        s.push_str("No problems found.\n");
    } else {
        s.push_str(&format!("{n} problem(s) found (marked [!!] above).\n"));
    }
    s.push_str("Exit status: 0 = no problems, 1 = problems found, 2 = usage error.\n");
    s
}

pub fn exit_code(findings: &[Finding]) -> i32 {
    i32::from(findings.iter().any(|x| x.level == Level::Problem))
}

/// `oxsh --doctor`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn run_doctor() -> i32 {
    use std::io::Write;
    let sys = crate::sysenv::RealSys;
    let binary = crate::setup::canonical_binary(std::env::current_exe());
    let findings = diagnose(&sys, Os::current(), &binary);
    // One write, errors ignored: a closed pipe must not panic (I3).
    let _ = std::io::stdout().write_all(render(&findings).as_bytes());
    exit_code(&findings)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::sysenv::fake::FakeSys;

    const HOME: &str = "/home/ana";
    const CARGO_BIN: &str = "/home/ana/.cargo/bin/oxsh";
    const SYS_BIN: &str = "/usr/local/bin/oxsh";

    /// A stock machine: user `ana`, login shell bash, /etc/shells with the
    /// distribution's lines, `ls` and `grep` installed, nothing of oxsh yet.
    #[allow(clippy::field_reassign_with_default)]
    fn machine() -> FakeSys {
        let mut s = FakeSys::default();
        s.home = Some(HOME.into());
        s.config_dir = Some("/home/ana/.config".into());
        s.temps = vec!["/tmp".into()];
        s.euid = 1000;
        s.programs.insert("id -un".into(), Ok("ana\n".into()));
        s.programs.insert(
            "getent passwd ana".into(),
            Ok("ana:x:1000:1000:Ana:/home/ana:/bin/bash\n".into()),
        );
        for d in ["/", "/usr", "/usr/local", "/usr/local/bin", "/bin", "/etc"] {
            s.root_dir(d);
        }
        s.root_file("/bin/bash", 0o755);
        s.root_file("/bin/sh", 0o755);
        s.files
            .insert("/etc/shells".into(), b"/bin/sh\n/bin/bash\n".to_vec());
        s.kinds.insert(HOME.into(), Kind::Dir);
        s.writable.insert(HOME.into());
        for t in ["ls", "grep", "cat"] {
            s.on_path.insert(t.into());
        }
        s
    }

    fn with_config(s: &mut FakeSys, text: &str) {
        s.files
            .insert("/home/ana/.oxshrc".into(), text.as_bytes().to_vec());
        s.kinds.insert("/home/ana/.oxshrc".into(), Kind::File);
    }

    fn run(s: &FakeSys, bin: &str) -> Vec<Finding> {
        diagnose(s, Os::Linux, &Ok(PathBuf::from(bin)))
    }

    fn has(f: &[Finding], level: Level, needle: &str) -> bool {
        f.iter()
            .any(|x| x.level == level && x.text.contains(needle))
    }

    fn problems(f: &[Finding]) -> Vec<&str> {
        f.iter()
            .filter(|x| x.level == Level::Problem)
            .map(|x| x.text.as_str())
            .collect()
    }

    /// A fully installed, registered, healthy oxsh.
    fn healthy() -> FakeSys {
        let mut s = machine();
        s.root_file(SYS_BIN, 0o755);
        s.files.insert(
            "/etc/shells".into(),
            b"/bin/sh\n/bin/bash\n/usr/local/bin/oxsh\n".to_vec(),
        );
        with_config(&mut s, "");
        s
    }

    // D1 / D14
    #[test]
    fn a_cargo_installed_oxsh_on_a_stock_machine_is_healthy_with_notes() {
        let mut s = machine();
        s.user_file(CARGO_BIN);
        s.files.insert("/home/ana/.oxshrc".into(), Vec::new());
        s.kinds.insert("/home/ana/.oxshrc".into(), Kind::File);
        let f = run(&s, CARGO_BIN);
        assert!(problems(&f).is_empty(), "{f:#?}");
        assert_eq!(exit_code(&f), 0);
        assert!(has(&f, Level::Note, "not listed in /etc/shells"), "{f:#?}");
        assert!(has(&f, Level::Note, "cannot be a login shell"), "{f:#?}");
        assert!(has(&f, Level::Ok, "your login shell is /bin/bash"));
    }

    #[test]
    fn a_registered_root_owned_oxsh_is_healthy_and_the_exit_status_is_zero() {
        let s = healthy();
        let f = run(&s, SYS_BIN);
        assert!(problems(&f).is_empty(), "{f:#?}");
        assert!(has(&f, Level::Ok, "lists /usr/local/bin/oxsh"));
        assert!(has(&f, Level::Ok, "passes the login-shell safety policy"));
        let text = render(&f);
        assert!(text.contains("No problems found."), "{text}");
        assert!(text.contains("0 = no problems, 1 = problems found, 2 = usage error"));
        assert_eq!(exit_code(&f), 0);
    }

    // D2
    #[test]
    fn an_alias_to_a_missing_tool_is_a_problem_naming_alias_word_and_file() {
        let mut s = healthy();
        with_config(
            &mut s,
            "[aliases]\nll = \"eza -l\"\ncat = \"bat\"\nls = \"ls -a\"\n",
        );
        let f = run(&s, SYS_BIN);
        let p = problems(&f);
        assert_eq!(p.len(), 2, "{f:#?}");
        assert!(
            p[0].contains("alias cat") && p[0].contains("`bat`"),
            "{p:?}"
        );
        assert!(p[1].contains("alias ll") && p[1].contains("`eza`"), "{p:?}");
        let hint = f.iter().find(|x| x.text.contains("alias ll")).unwrap();
        assert!(hint.fix[0].contains("/home/ana/.oxshrc"), "{hint:?}");
        assert_eq!(exit_code(&f), 1);
    }

    // D3
    #[test]
    fn alias_targets_that_can_be_run_are_not_reported() {
        let mut s = healthy();
        s.execs.insert("/opt/tool/bin/x".into());
        s.on_path.insert("fd".into());
        s.on_path.insert("ps".into());
        with_config(
            &mut s,
            r#"
[aliases]
a = "cd /tmp"
b = "grep -r foo"
c = "/opt/tool/bin/x --flag"
d = "FOO=1 BAR=2 fd"
ls = "ls -a"
e = "ls"
f = "echo $HOME | wc -l"
g = "'quoted' cmd"
h = ""
i = "ps | head"
j = "ls; missing_tool"
"#,
        );
        let f = run(&s, SYS_BIN);
        assert!(problems(&f).is_empty(), "{f:#?}");
        assert!(has(
            &f,
            Level::Ok,
            "every alias and startup command can be found"
        ));
    }

    #[test]
    fn a_missing_absolute_path_or_startup_command_is_a_problem() {
        let mut s = healthy();
        with_config(
            &mut s,
            "on_startup = [\"fastfetch\"]\n[aliases]\nx = \"/nope/tool\"\ny = \"~/bin/mine\"\n",
        );
        let f = run(&s, SYS_BIN);
        let p = problems(&f);
        assert_eq!(p.len(), 3, "{f:#?}");
        assert!(
            p.iter()
                .any(|t| t.contains("on_startup") && t.contains("fastfetch"))
        );
        assert!(p.iter().any(|t| t.contains("`/nope/tool`")));
        assert!(p.iter().any(|t| t.contains("`~/bin/mine`")));
    }

    // D4
    #[test]
    fn the_shipped_default_config_has_no_problem_on_a_machine_with_ls_and_grep() {
        let mut s = healthy();
        with_config(&mut s, include_str!("defaults/config_linux.toml"));
        let f = run(&s, SYS_BIN);
        assert!(problems(&f).is_empty(), "{f:#?}");
    }

    // D5
    #[test]
    fn a_broken_config_is_a_problem_with_the_parse_error_and_two_ways_out() {
        let mut s = healthy();
        with_config(&mut s, "this is = = not toml\n[aliases\n");
        let f = run(&s, SYS_BIN);
        let p = f
            .iter()
            .find(|x| x.level == Level::Problem)
            .expect("a problem");
        assert!(p.text.contains("does not parse"), "{p:?}");
        assert!(
            p.text.contains("line 1") || p.text.contains("expected"),
            "{p:?}"
        );
        assert!(p.fix.iter().any(|h| h.contains("--init-force")), "{p:?}");
        assert!(!p.text.contains('\n'), "one line: {:?}", p.text);
        assert_eq!(exit_code(&f), 1);
    }

    #[test]
    fn a_config_that_is_a_directory_or_unreadable_is_reported() {
        let mut s = healthy();
        s.files.remove(Path::new("/home/ana/.oxshrc"));
        s.kinds.insert("/home/ana/.oxshrc".into(), Kind::Dir);
        let f = run(&s, SYS_BIN);
        assert!(
            has(&f, Level::Problem, "is a directory, not a file"),
            "{f:#?}"
        );
    }

    // D6
    #[test]
    fn legacy_config_cases() {
        // legacy only: used, with the copy command
        let mut s = healthy();
        s.files.remove(Path::new("/home/ana/.oxshrc"));
        s.kinds.remove(Path::new("/home/ana/.oxshrc"));
        let legacy = "/home/ana/.config/oxsh/config.toml";
        s.files.insert(legacy.into(), b"".to_vec());
        s.kinds.insert(legacy.into(), Kind::File);
        let f = run(&s, SYS_BIN);
        let l = f
            .iter()
            .find(|x| x.text.contains("legacy config location"))
            .expect("{f:#?}");
        assert_eq!(l.level, Level::Note);
        assert!(
            l.fix[0].contains("cp ") && l.fix[0].contains(legacy),
            "{l:?}"
        );
        assert!(!l.fix[0].contains("move"), "{l:?}");
        assert!(problems(&f).is_empty(), "{f:#?}");
        // both: the old one is ignored
        with_config(&mut s, "");
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Note, "exists but is ignored"), "{f:#?}");
        assert!(problems(&f).is_empty(), "{f:#?}");
    }

    // D7
    #[test]
    fn history_problems() {
        // missing directory
        let mut s = healthy();
        with_config(&mut s, "[history]\nfile = \"/nodir/h\"\n");
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Problem, "cannot be created"), "{f:#?}");
        // a directory
        let mut s = healthy();
        s.kinds.insert("/home/ana/.oxsh_history".into(), Kind::Dir);
        let f = run(&s, SYS_BIN);
        assert!(
            has(&f, Level::Problem, "is a directory, not a file"),
            "{f:#?}"
        );
        // a FIFO
        let mut s = healthy();
        s.kinds
            .insert("/home/ana/.oxsh_history".into(), Kind::Other);
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Problem, "special file"), "{f:#?}");
        // read-only home
        let mut s = healthy();
        s.writable.clear();
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Problem, "cannot be created"), "{f:#?}");
        // existing but not writable
        let mut s = healthy();
        s.kinds.insert("/home/ana/.oxsh_history".into(), Kind::File);
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Problem, "not writable"), "{f:#?}");
    }

    // D8
    #[test]
    fn etc_shells_cases() {
        // missing: a note when we are not the login shell
        let mut s = machine();
        s.user_file(CARGO_BIN);
        s.files.remove(Path::new("/etc/shells"));
        let f = run(&s, CARGO_BIN);
        assert!(has(&f, Level::Note, "does not exist"), "{f:#?}");
        // exact line with trailing blanks and CRLF still counts
        let mut s = healthy();
        s.files.insert(
            "/etc/shells".into(),
            b"/bin/sh\r\n/usr/local/bin/oxsh  \r\n".to_vec(),
        );
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Ok, "lists /usr/local/bin/oxsh"), "{f:#?}");
        // comments and non-oxsh junk are ignored
        let mut s = healthy();
        s.files.insert(
            "/etc/shells".into(),
            b"# /opt/oxsh-old\n/bin/sh\nnot a path oxsh\n/usr/local/bin/oxsh\n".to_vec(),
        );
        assert!(problems(&run(&s, SYS_BIN)).is_empty());
        // a stale line
        let mut s = healthy();
        s.files.insert(
            "/etc/shells".into(),
            b"/bin/sh\n/usr/local/bin/oxsh\n/old/place/oxsh\n".to_vec(),
        );
        let f = run(&s, SYS_BIN);
        let st = f
            .iter()
            .find(|x| x.text.contains("stale entry"))
            .expect("stale");
        assert_eq!(st.level, Level::Problem);
        assert!(st.text.contains("/old/place/oxsh"));
        assert!(
            st.fix[0].contains("remove the line /old/place/oxsh"),
            "{st:?}"
        );
        // a user-writable (unsafe) entry
        let mut s = healthy();
        s.user_file("/home/ana/bin/oxsh");
        s.files.insert(
            "/etc/shells".into(),
            b"/usr/local/bin/oxsh\n/home/ana/bin/oxsh\n".to_vec(),
        );
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Problem, "unsafe entry"), "{f:#?}");
        // a duplicate: a note
        let mut s = healthy();
        s.files.insert(
            "/etc/shells".into(),
            b"/usr/local/bin/oxsh\n/usr/local/bin/oxsh\n".to_vec(),
        );
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Note, "2 times"), "{f:#?}");
        assert!(problems(&f).is_empty(), "{f:#?}");
        // another valid oxsh: a note
        let mut s = healthy();
        s.root_file("/opt/oxsh/bin/oxsh", 0o755);
        for d in ["/opt", "/opt/oxsh", "/opt/oxsh/bin"] {
            s.root_dir(d);
        }
        s.files.insert(
            "/etc/shells".into(),
            b"/usr/local/bin/oxsh\n/opt/oxsh/bin/oxsh\n".to_vec(),
        );
        let f = run(&s, SYS_BIN);
        assert!(has(&f, Level::Note, "also lists another oxsh"), "{f:#?}");
        assert!(problems(&f).is_empty());
    }

    #[test]
    fn a_registered_binary_that_fails_the_policy_is_a_problem_not_an_ok() {
        let mut s = machine();
        s.user_file(CARGO_BIN);
        s.files.insert(
            "/etc/shells".into(),
            format!("/bin/sh\n{CARGO_BIN}\n").into_bytes(),
        );
        let f = run(&s, CARGO_BIN);
        assert!(
            has(
                &f,
                Level::Problem,
                "is listed in /etc/shells but is not a safe login shell"
            ),
            "{f:#?}"
        );
        assert!(!has(&f, Level::Ok, "lists "), "{f:#?}");
    }

    // D9 / D10
    fn login(s: &mut FakeSys, line: &str) {
        s.programs
            .insert("getent passwd ana".into(), Ok(line.into()));
    }

    #[test]
    fn login_shell_cases() {
        // oxsh itself, registered, clean
        let mut s = healthy();
        login(&mut s, "ana:x:1:1::/home/ana:/usr/local/bin/oxsh\n");
        let f = run(&s, SYS_BIN);
        assert!(
            has(&f, Level::Ok, "your login shell is this oxsh"),
            "{f:#?}"
        );
        assert!(
            has(&f, Level::Note, "cannot run script files yet"),
            "{f:#?}"
        );
        assert!(problems(&f).is_empty(), "{f:#?}");
        // oxsh but not registered
        let mut s = healthy();
        s.files.insert("/etc/shells".into(), b"/bin/sh\n".to_vec());
        login(&mut s, "ana:x:1:1::/home/ana:/usr/local/bin/oxsh\n");
        let f = run(&s, SYS_BIN);
        assert!(
            has(&f, Level::Problem, "is your login shell but is not listed"),
            "{f:#?}"
        );
        // a symlink to this binary counts as this binary
        let mut s = healthy();
        s.canon.insert("/usr/bin/oxsh".into(), SYS_BIN.into());
        login(&mut s, "ana:x:1:1::/home/ana:/usr/bin/oxsh\n");
        let f = run(&s, SYS_BIN);
        assert!(
            has(&f, Level::Ok, "your login shell is this oxsh"),
            "{f:#?}"
        );
        // a login shell that does not exist
        let mut s = healthy();
        login(&mut s, "ana:x:1:1::/home/ana:/bin/gone\n");
        let f = run(&s, SYS_BIN);
        let p = f
            .iter()
            .find(|x| x.text.contains("does not exist"))
            .expect("{f:#?}");
        assert_eq!(p.level, Level::Problem);
        assert!(p.fix[0].contains("usermod -s /bin/bash"), "{p:?}");
        // another oxsh
        let mut s = healthy();
        s.root_file("/opt/oxsh/bin/oxsh", 0o755);
        login(&mut s, "ana:x:1:1::/home/ana:/opt/oxsh/bin/oxsh\n");
        let f = run(&s, SYS_BIN);
        assert!(
            has(&f, Level::Note, "your login shell is another oxsh"),
            "{f:#?}"
        );
        // an empty shell field means /bin/sh
        let mut s = healthy();
        login(&mut s, "ana:x:1:1::/home/ana:\n");
        assert!(has(
            &run(&s, SYS_BIN),
            Level::Ok,
            "your login shell is /bin/sh"
        ));
    }

    #[test]
    fn an_unknown_login_shell_is_a_note_never_a_guess() {
        for answer in [
            Err("cannot run getent: not found".to_string()),
            Err("getent failed (exit status: 2)".to_string()),
            Ok(String::new()),
            Ok("garbage\n".to_string()),
            Ok("a:b:c:d:e:f\n".to_string()),
            Ok("a:x:1:1::/h:relative/shell\n".to_string()),
            Ok("a:x:1:1::/h:/bin/b ash\n".to_string()),
        ] {
            let mut s = healthy();
            s.programs
                .insert("getent passwd ana".into(), answer.clone());
            let f = run(&s, SYS_BIN);
            assert!(
                has(&f, Level::Note, "cannot tell what your login shell is"),
                "{answer:?}: {f:#?}"
            );
        }
    }

    #[test]
    fn the_shell_variable_is_never_used_for_the_decision() {
        let mut s = healthy();
        s.env.insert("SHELL".into(), "/usr/local/bin/oxsh".into());
        let f = run(&s, SYS_BIN);
        assert!(
            has(&f, Level::Ok, "your login shell is /bin/bash"),
            "{f:#?}"
        );
        assert!(
            has(
                &f,
                Level::Note,
                "$SHELL is /usr/local/bin/oxsh in this session"
            ),
            "{f:#?}"
        );
        assert!(problems(&f).is_empty());
        s.env.insert("SHELL".into(), "/bin/bash".into());
        assert!(!run(&s, SYS_BIN).iter().any(|x| x.text.contains("$SHELL")));
    }

    // D11
    #[test]
    fn an_old_rustc_is_a_note_only_when_older_than_the_msrv() {
        let msrv = env!("CARGO_PKG_RUST_VERSION");
        let (maj, min) = parse_major_minor(msrv).unwrap();
        let say = |v: String| {
            let mut s = healthy();
            s.programs.insert("rustc --version".into(), Ok(v));
            run(&s, SYS_BIN)
        };
        let older = say(format!("rustc {maj}.{}.9 (abc 2026-01-01)\n", min - 1));
        assert!(has(&older, Level::Note, "older than"), "{older:#?}");
        assert_eq!(exit_code(&older), 0);
        for v in [
            format!("rustc {maj}.{min}.0 (abc 2026-01-01)\n"),
            format!("rustc {maj}.{}.2 (abc)\n", min + 1),
            format!("rustc {maj}.{}.0-nightly (abc)\n", min + 1),
            "rustc banana\n".to_string(),
            String::new(),
            format!("rustc {maj}.0{min}.0\n"),
        ] {
            let f = say(v.clone());
            assert!(
                !f.iter().any(|x| x.text.contains("older than")),
                "{v:?}: {f:#?}"
            );
        }
        // no rustc at all
        let f = run(&healthy(), SYS_BIN);
        assert!(!f.iter().any(|x| x.text.contains("older than")));
    }

    // D16
    #[test]
    fn no_home_is_a_problem_not_a_panic() {
        let mut s = healthy();
        s.home = None;
        let f = run(&s, SYS_BIN);
        assert!(
            has(&f, Level::Problem, "no home directory is known"),
            "{f:#?}"
        );
        assert_eq!(exit_code(&f), 1);
    }

    #[test]
    fn a_missing_binary_is_a_problem() {
        let s = healthy();
        let f = diagnose(&s, Os::Linux, &Err("no such file".into()));
        assert!(
            has(&f, Level::Problem, "cannot find the running oxsh binary"),
            "{f:#?}"
        );
    }

    // D17
    #[test]
    fn nothing_from_a_file_can_inject_a_terminal_sequence_or_a_fake_line() {
        assert_eq!(esc("a\x1b[31mb"), "a\\x1b[31mb");
        assert_eq!(esc("x\ny\r"), "x\\x0ay\\x0d");
        assert_eq!(esc("a\u{202e}b"), "a\\u{202e}b");
        assert_eq!(esc("plain ü"), "plain ü");
        let mut s = healthy();
        with_config(
            &mut s,
            "[aliases]\n\"na\\u001bme\" = \"ev\\u001b[31mil\"\nok = \"x\\ny\"\n",
        );
        s.files.insert(
            "/etc/shells".into(),
            b"/usr/local/bin/oxsh\n/old/\x1b[2Joxsh\n".to_vec(),
        );
        let text = render(&run(&s, SYS_BIN));
        assert!(!text.contains('\x1b'), "{text:?}");
        for line in text.lines() {
            let t = line.trim_start();
            assert!(
                t.starts_with("[ok]")
                    || t.starts_with("[..]")
                    || t.starts_with("[!!]")
                    || t.starts_with("fix:")
                    || t.is_empty()
                    || t.starts_with("oxsh --doctor")
                    || t.starts_with("No problems")
                    || t.contains("problem(s)")
                    || t.starts_with("Exit status"),
                "a line that is none of ours: {line:?}"
            );
        }
    }

    #[test]
    fn command_words() {
        assert_eq!(command_word("ls -la"), Some("ls"));
        assert_eq!(command_word("A=1 B=2 ls"), Some("ls"));
        assert_eq!(command_word("  git   status"), Some("git"));
        assert_eq!(command_word(""), None);
        assert_eq!(command_word("A=1"), None);
        for unsure in [
            "$EDITOR x",
            "\"a b\" c",
            "a|b",
            "(x)",
            "if x",
            "{ x; }",
            "!x",
            "~/x/*",
        ] {
            assert_eq!(
                command_word(unsure).filter(|w| w.contains(['$', '"', '|', '(', '{', '!', '*'])),
                None,
                "{unsure}"
            );
        }
        assert_eq!(command_word("if true; then x; fi"), None);
    }

    /// Advocate note: `/etc/shells` as a FIFO must be reported, not read.
    #[test]
    fn a_special_file_at_etc_shells_is_reported_without_a_read() {
        let mut s = healthy();
        // if it were read, this content would make the doctor say "lists"
        s.files
            .insert("/etc/shells".into(), b"/bin/sh\n/bin/bash\n".to_vec());
        s.kinds.insert("/etc/shells".into(), Kind::Other);
        let f = run(&s, "/usr/local/bin/oxsh");
        assert!(
            f.iter().any(|x| x.text.contains("/etc/shells")
                && x.text.contains("cannot be read (it is not a regular file)")),
            "{f:?}"
        );
        assert!(!f.iter().any(|x| x.text.contains("lists")), "{f:?}");
    }
}
