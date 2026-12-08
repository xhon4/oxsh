//! Command-line parsing for `oxsh` (issue #38, debt B17).
//!
//! Pure: [`parse`] only looks at its argument list. It reads no file, writes
//! none, and starts nothing, so a decision to run first-time setup is made on
//! one structure before anything with a side effect happens (invariants I2, I5).
//!
//! Rules (the same convention as bash, dash and zsh unless noted):
//! - Options are recognised only before the first operand. With `-c`, the
//!   first operand is the script; everything after it is a positional
//!   argument and is never an option, whatever it looks like.
//! - `--` ends the options.
//! - `-c`, `-i` and `-l` may be clustered (`-lc`, `-cl`, `-ic`, `-lic`, ...)
//!   with the meaning of the separate letters; any other letter is an error.
//! - `--init`, `--init-force`, `--setup` and `--uninstall` write files
//!   (`~/.oxshrc`, `/etc/shells` and the binary through `sudo`), so they are
//!   accepted only as the whole command line. Combined with anything else they
//!   are an error and run nothing. The only additions allowed are the
//!   modifiers `--dry-run` (with `--setup` or `--uninstall`) and `--purge` /
//!   `--yes` (with `--uninstall`), each at most once, in any order.
//! - `--doctor` only reads, but follows the same rule: it is the sole argument.
//! - An unknown option, a missing `-c` script, or an operand is a usage error
//!   (exit status 2).

/// What the command line asks `oxsh` to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// No script: start the interactive shell.
    Interactive,
    /// `-c SCRIPT [ARG...]`: run `script`; `args` become `$1`, `$2`, ...
    Command {
        script: String,
        args: Vec<String>,
    },
    Version,
    Help,
    /// `--init`: write the default config if there is none.
    Init,
    /// `--init-force`: overwrite the config.
    InitForce,
    /// `--setup`: config plus `/etc/shells` registration.
    Setup,
    /// `--setup --dry-run`: print what `--setup` would do; change nothing.
    SetupDryRun,
    /// `--doctor`: read-only health check.
    Doctor,
    /// `--uninstall [--dry-run] [--purge] [--yes]`.
    Uninstall {
        dry_run: bool,
        purge: bool,
        yes: bool,
    },
    /// `--set-login-shell [--dry-run] [--yes]`.
    SetLoginShell {
        dry_run: bool,
        yes: bool,
    },
}

/// A usage error: the message for stderr (without the `oxsh: ` prefix).
#[derive(Debug, PartialEq, Eq)]
pub struct UsageError(pub String);

/// `-` followed by one or more of the letters `c`, `i`, `l` (nothing else).
/// Only these three: no cluster can ever contain `-` or a file-writing flag.
fn is_short_cluster(a: &str) -> bool {
    a.strip_prefix('-')
        .is_some_and(|l| !l.is_empty() && l.chars().all(|c| matches!(c, 'c' | 'i' | 'l')))
}

/// The flags that stand for an action by themselves.
const PRIMARY: [&str; 6] = [
    "--init",
    "--init-force",
    "--setup",
    "--doctor",
    "--uninstall",
    "--set-login-shell",
];
/// Flags that only modify a primary action.
const MODIFIERS: [&str; 3] = ["--dry-run", "--purge", "--yes"];

/// Which modifiers `primary` accepts.
fn allowed_modifiers(primary: &str) -> &'static [&'static str] {
    match primary {
        "--setup" => &["--dry-run"],
        "--uninstall" => &["--dry-run", "--purge", "--yes"],
        "--set-login-shell" => &["--dry-run", "--yes"],
        _ => &[],
    }
}

/// The command line contains one of the action flags as an option: the whole
/// line must be that action, optionally with its modifiers (each once, any
/// order). Anything else is a usage error and nothing runs.
fn flag_action(args: &[String]) -> Result<Action, UsageError> {
    let rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    let nothing = "(nothing was changed)";
    let Some(primary) = rest.iter().copied().find(|a| PRIMARY.contains(a)) else {
        // Only modifiers (and whatever else): there is nothing to modify.
        let m = rest
            .iter()
            .copied()
            .find(|a| MODIFIERS.contains(a))
            .unwrap_or("--dry-run");
        let needs = if m == "--dry-run" {
            "--setup, --uninstall or --set-login-shell"
        } else if m == "--yes" {
            "--uninstall or --set-login-shell"
        } else {
            "--uninstall"
        };
        return Err(UsageError(format!("{m} needs {needs} {nothing}")));
    };
    let allowed = allowed_modifiers(primary);
    let mut seen: Vec<&str> = Vec::new();
    let mut primary_seen = false;
    for a in rest.iter().copied() {
        if a == primary && !primary_seen {
            primary_seen = true;
            continue;
        }
        if MODIFIERS.contains(&a) && allowed.contains(&a) {
            if seen.contains(&a) {
                return Err(UsageError(format!("{a} given twice {nothing}")));
            }
            seen.push(a);
            continue;
        }
        if MODIFIERS.contains(&a) {
            return Err(UsageError(format!(
                "{a} cannot be used with {primary} {nothing}"
            )));
        }
        return Err(UsageError(format!(
            "{primary} must be the only argument {nothing}"
        )));
    }
    let has = |m: &str| seen.contains(&m);
    Ok(match primary {
        "--init" => Action::Init,
        "--init-force" => Action::InitForce,
        "--doctor" => Action::Doctor,
        "--setup" if has("--dry-run") => Action::SetupDryRun,
        "--setup" => Action::Setup,
        "--set-login-shell" => Action::SetLoginShell {
            dry_run: has("--dry-run"),
            yes: has("--yes"),
        },
        _ => Action::Uninstall {
            dry_run: has("--dry-run"),
            purge: has("--purge"),
            yes: has("--yes"),
        },
    })
}

/// Parse `args` (`args[0]` is the program name).
pub fn parse(args: &[String]) -> Result<Action, UsageError> {
    let mut want_script = false;
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--" => {
                i += 1;
                break;
            }
            // `-c`, `-i`, `-l` and clusters of them (`-lc`, `-cl`, `-lic`):
            // the same as the letters given separately. `-i` and `-l` are
            // accepted and ignored, as before: terminals, `su`, `ssh` and
            // wrappers such as `$SHELL -lc '...'` pass them.
            _ if is_short_cluster(a) => want_script |= a.contains('c'),
            "--login" => {}
            "--version" | "-v" => return Ok(Action::Version),
            "--help" | "-h" => return Ok(Action::Help),
            "--init" | "--init-force" | "--setup" | "--doctor" | "--uninstall" | "--dry-run"
            | "--purge" | "--yes" | "--set-login-shell" => return flag_action(args),
            _ if a.starts_with('-') && a != "-" => {
                return Err(UsageError(format!("unknown option: {a}")));
            }
            _ => break, // first operand
        }
        i += 1;
    }
    match args.get(i) {
        Some(operand) if want_script => Ok(Action::Command {
            script: operand.clone(),
            args: args[i + 1..].to_vec(),
        }),
        None if want_script => Err(UsageError("-c: option requires an argument".into())),
        Some(operand) => Err(UsageError(format!(
            "{operand}: script files are not supported (use -c)"
        ))),
        None => Ok(Action::Interactive),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        std::iter::once("oxsh")
            .chain(a.iter().copied())
            .map(String::from)
            .collect()
    }

    fn cmd(script: &str, args: &[&str]) -> Result<Action, UsageError> {
        Ok(Action::Command {
            script: script.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
        })
    }

    fn err(m: &str) -> Result<Action, UsageError> {
        Err(UsageError(m.into()))
    }

    #[test]
    fn no_arguments_is_interactive() {
        assert_eq!(parse(&argv(&[])), Ok(Action::Interactive));
        assert_eq!(parse(&argv(&["-l"])), Ok(Action::Interactive));
        assert_eq!(parse(&argv(&["-i", "--login"])), Ok(Action::Interactive));
    }

    #[test]
    fn sole_flags() {
        assert_eq!(parse(&argv(&["--init"])), Ok(Action::Init));
        assert_eq!(parse(&argv(&["--init-force"])), Ok(Action::InitForce));
        assert_eq!(parse(&argv(&["--setup"])), Ok(Action::Setup));
        assert_eq!(parse(&argv(&["--version"])), Ok(Action::Version));
        assert_eq!(parse(&argv(&["-v"])), Ok(Action::Version));
        assert_eq!(parse(&argv(&["--help"])), Ok(Action::Help));
        assert_eq!(parse(&argv(&["-h"])), Ok(Action::Help));
    }

    #[test]
    fn script_arguments_are_never_options() {
        for flag in [
            "--init",
            "--init-force",
            "--setup",
            "--doctor",
            "--uninstall",
            "--set-login-shell",
            "--dry-run",
            "--purge",
            "--yes",
            "--version",
            "-v",
            "--help",
            "-h",
            "-c",
            "--",
            "-x",
            "-",
            "",
        ] {
            assert_eq!(parse(&argv(&["-c", "echo", flag])), cmd("echo", &[flag]));
            assert_eq!(
                parse(&argv(&["-c", "echo", "a", flag, "b"])),
                cmd("echo", &["a", flag, "b"])
            );
            assert_eq!(
                parse(&argv(&["-l", "-c", "echo", flag])),
                cmd("echo", &[flag])
            );
        }
    }

    #[test]
    fn flags_with_other_arguments_run_nothing() {
        for flag in ["--init", "--init-force", "--setup"] {
            let msg = format!("{flag} must be the only argument (nothing was changed)");
            assert_eq!(parse(&argv(&[flag, "x"])), err(&msg));
            assert_eq!(
                parse(&argv(&["x", flag])),
                err("x: script files are not supported (use -c)")
            );
            assert_eq!(parse(&argv(&["-c", flag])), err(&msg));
            assert_eq!(parse(&argv(&["-c", flag, "echo"])), err(&msg));
            assert_eq!(parse(&argv(&["-l", flag])), err(&msg));
            assert_eq!(parse(&argv(&[flag, "-c", "echo"])), err(&msg));
            assert_eq!(parse(&argv(&[flag, flag])), err(&msg));
            // After `--` a flag is an operand, not an option.
            assert!(parse(&argv(&["--", flag])).is_err());
            assert_eq!(parse(&argv(&["-c", "--", flag])), cmd(flag, &[]));
        }
    }

    #[test]
    fn double_dash_ends_options() {
        assert_eq!(
            parse(&argv(&["-c", "--", "echo", "--init"])),
            cmd("echo", &["--init"])
        );
        assert_eq!(
            parse(&argv(&["--", "-c"])),
            err("-c: script files are not supported (use -c)")
        );
        assert_eq!(parse(&argv(&["--"])), Ok(Action::Interactive));
        assert_eq!(
            parse(&argv(&["-c", "--"])),
            err("-c: option requires an argument")
        );
        // After the script, `--` is just $1.
        assert_eq!(
            parse(&argv(&["-c", "echo", "--", "x"])),
            cmd("echo", &["--", "x"])
        );
    }

    #[test]
    fn usage_errors() {
        assert_eq!(
            parse(&argv(&["-c"])),
            err("-c: option requires an argument")
        );
        assert_eq!(
            parse(&argv(&["-l", "-c"])),
            err("-c: option requires an argument")
        );
        assert_eq!(parse(&argv(&["--bogus"])), err("unknown option: --bogus"));
        assert_eq!(parse(&argv(&["-lx", "x"])), err("unknown option: -lx"));
        assert_eq!(parse(&argv(&["-cv", "x"])), err("unknown option: -cv"));
        assert_eq!(parse(&argv(&["-ec", "x"])), err("unknown option: -ec"));
        assert_eq!(parse(&argv(&["-cs", "x"])), err("unknown option: -cs"));
        assert_eq!(parse(&argv(&["-l-c", "x"])), err("unknown option: -l-c"));
        assert_eq!(parse(&argv(&["-c=x"])), err("unknown option: -c=x"));
        assert_eq!(parse(&argv(&["--lc", "x"])), err("unknown option: --lc"));
        assert_eq!(
            parse(&argv(&["-c", "-z", "echo"])),
            err("unknown option: -z")
        );
        assert_eq!(
            parse(&argv(&["foo"])),
            err("foo: script files are not supported (use -c)")
        );
        assert_eq!(
            parse(&argv(&["-"])),
            err("-: script files are not supported (use -c)")
        );
    }

    #[test]
    fn clusters_of_c_i_l_mean_the_separate_letters() {
        for cluster in [
            "-lc", "-cl", "-ic", "-ci", "-lic", "-ilc", "-cil", "-cc", "-ccl",
        ] {
            assert_eq!(
                parse(&argv(&[cluster, "echo"])),
                cmd("echo", &[]),
                "{cluster}"
            );
            assert_eq!(
                parse(&argv(&[cluster, "echo", "--init", "-lc"])),
                cmd("echo", &["--init", "-lc"]),
                "{cluster}"
            );
            // The same as separate flags, also between the cluster and the script.
            assert_eq!(
                parse(&argv(&[cluster, "--", "echo", "a"])),
                cmd("echo", &["a"])
            );
            assert_eq!(
                parse(&argv(&["-l", cluster, "-i", "echo"])),
                cmd("echo", &[])
            );
            assert_eq!(
                parse(&argv(&[cluster])),
                err("-c: option requires an argument")
            );
            // A file-writing flag next to a cluster is still an error.
            for flag in ["--init", "--init-force", "--setup"] {
                let msg = format!("{flag} must be the only argument (nothing was changed)");
                assert_eq!(
                    parse(&argv(&[cluster, flag])),
                    err(&msg),
                    "{cluster} {flag}"
                );
                assert_eq!(parse(&argv(&[flag, cluster, "echo"])), err(&msg));
            }
        }
        // Without a `c` there is no script: still interactive, as for `-l`.
        for cluster in ["-li", "-il", "-ii", "-ll", "-lil"] {
            assert_eq!(
                parse(&argv(&[cluster])),
                Ok(Action::Interactive),
                "{cluster}"
            );
            assert_eq!(
                parse(&argv(&[cluster, "x"])),
                err("x: script files are not supported (use -c)")
            );
        }
        // `-` alone and `--`-prefixed spellings are not clusters.
        assert_eq!(
            parse(&argv(&["-"])),
            err("-: script files are not supported (use -c)")
        );
        assert_eq!(parse(&argv(&["--cl"])), err("unknown option: --cl"));
    }

    #[test]
    fn empty_script_is_a_script() {
        assert_eq!(parse(&argv(&["-c", ""])), cmd("", &[]));
    }

    /// Exhaustive over every argument list up to length 4 drawn from a pool of
    /// flag-like strings: file-writing actions only come from a sole flag, and
    /// `-c SCRIPT` always keeps everything after the script as arguments.
    #[test]
    fn exhaustive_small_argv_invariants() {
        let pool = [
            "-c",
            "--",
            "--init",
            "--init-force",
            "--setup",
            "--doctor",
            "--uninstall",
            "--set-login-shell",
            "--dry-run",
            "--purge",
            "--yes",
            "--version",
            "-h",
            "-l",
            "-",
            "x",
            "",
            "-lc",
            "-ic",
            "-cx",
        ];
        let mut lists: Vec<Vec<&str>> = vec![vec![]];
        let mut frontier = lists.clone();
        for _ in 0..4 {
            let mut next = Vec::new();
            for l in &frontier {
                for p in pool {
                    let mut n = l.clone();
                    n.push(p);
                    next.push(n);
                }
            }
            lists.extend(next.iter().cloned());
            frontier = next;
        }
        assert_eq!(
            lists.len(),
            1 + 20 + 20usize.pow(2) + 20usize.pow(3) + 20usize.pow(4)
        );
        for l in &lists {
            let r = parse(&argv(l));
            if matches!(
                r,
                Ok(Action::Init | Action::InitForce | Action::Setup | Action::Doctor)
            ) {
                assert_eq!(l.len(), 1, "{l:?}");
                assert!(l[0].starts_with("--"), "{l:?}");
            }
            // An action with modifiers is exactly its flag plus allowed,
            // distinct modifiers: nothing else rides along.
            if matches!(
                r,
                Ok(Action::SetupDryRun | Action::Uninstall { .. } | Action::SetLoginShell { .. })
            ) {
                let mut sorted = l.clone();
                sorted.sort_unstable();
                sorted.dedup();
                assert_eq!(sorted.len(), l.len(), "duplicates in {l:?}");
                let primary = if matches!(r, Ok(Action::SetupDryRun)) {
                    "--setup"
                } else if matches!(r, Ok(Action::SetLoginShell { .. })) {
                    "--set-login-shell"
                } else {
                    "--uninstall"
                };
                assert_eq!(l.iter().filter(|a| **a == primary).count(), 1, "{l:?}");
                assert!(
                    l.iter()
                        .all(|a| *a == primary || allowed_modifiers(primary).contains(a)),
                    "{l:?}"
                );
            }
            if let Ok(Action::Command { script, args }) = &r {
                // The script is followed by exactly the rest of the list.
                let k = l.len() - args.len();
                assert_eq!(
                    &l[k..],
                    &args.iter().map(String::as_str).collect::<Vec<_>>()[..],
                    "{l:?}"
                );
                assert_eq!(l[k - 1], script, "{l:?}");
                // Everything before the script is an option, not an operand.
                assert!(
                    l[..k - 1]
                        .iter()
                        .all(|a| ["-c", "--", "-l", "-lc", "-ic"].contains(a)),
                    "{l:?}"
                );
                assert!(
                    l[..k - 1]
                        .iter()
                        .any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c')),
                    "{l:?}"
                );
            }
        }
    }

    // ── PR-I3: --doctor, --dry-run, --uninstall (spec P1..P10) ──────────

    fn uninstall(dry_run: bool, purge: bool, yes: bool) -> Result<Action, UsageError> {
        Ok(Action::Uninstall {
            dry_run,
            purge,
            yes,
        })
    }

    /// P1/P2: `--doctor` is the whole command line.
    #[test]
    fn doctor_is_the_sole_argument() {
        assert_eq!(parse(&argv(&["--doctor"])), Ok(Action::Doctor));
        let msg = "--doctor must be the only argument (nothing was changed)";
        for other in [
            vec!["--doctor", "x"],
            vec!["-l", "--doctor"],
            vec!["-c", "--doctor"],
            vec!["--doctor", "-c", "echo"],
            vec!["--doctor", "--doctor"],
            vec!["--doctor", "--setup"],
            vec!["--setup", "--doctor"],
            vec!["--doctor", "--init"],
        ] {
            let got = parse(&argv(&other));
            assert!(
                matches!(&got, Err(UsageError(m)) if m.contains("must be the only argument")),
                "{other:?}: {got:?}"
            );
        }
        assert_eq!(parse(&argv(&["--doctor", "x"])), err(msg));
        // --dry-run is not for --doctor
        assert_eq!(
            parse(&argv(&["--doctor", "--dry-run"])),
            err("--dry-run cannot be used with --doctor (nothing was changed)")
        );
    }

    /// P3/P10: after the script, or after `--`, the flags are data/operands.
    #[test]
    fn new_flags_are_data_after_the_script_and_unknown_when_misspelled() {
        for f in ["--doctor", "--uninstall", "--dry-run", "--purge", "--yes"] {
            assert_eq!(parse(&argv(&["-c", "echo", f])), cmd("echo", &[f]));
            assert_eq!(parse(&argv(&["-c", "--", f])), cmd(f, &[]));
            assert!(parse(&argv(&["--", f])).is_err());
        }
        assert_eq!(parse(&argv(&["--Doctor"])), err("unknown option: --Doctor"));
        assert_eq!(
            parse(&argv(&["--doctor=1"])),
            err("unknown option: --doctor=1")
        );
        assert_eq!(
            parse(&argv(&["--uninstall=1"])),
            err("unknown option: --uninstall=1")
        );
        assert_eq!(
            parse(&argv(&["--dry_run"])),
            err("unknown option: --dry_run")
        );
    }

    /// P4/P6/P7: `--setup --dry-run` in either order; nothing else.
    #[test]
    fn setup_accepts_only_dry_run() {
        assert_eq!(
            parse(&argv(&["--setup", "--dry-run"])),
            Ok(Action::SetupDryRun)
        );
        assert_eq!(
            parse(&argv(&["--dry-run", "--setup"])),
            Ok(Action::SetupDryRun)
        );
        assert_eq!(parse(&argv(&["--setup"])), Ok(Action::Setup));
        assert_eq!(
            parse(&argv(&["--setup", "--yes"])),
            err("--yes cannot be used with --setup (nothing was changed)")
        );
        assert_eq!(
            parse(&argv(&["--purge", "--setup"])),
            err("--purge cannot be used with --setup (nothing was changed)")
        );
        assert_eq!(
            parse(&argv(&["--setup", "--dry-run", "--dry-run"])),
            err("--dry-run given twice (nothing was changed)")
        );
        assert_eq!(
            parse(&argv(&["--setup", "--setup", "--dry-run"])),
            err("--setup must be the only argument (nothing was changed)")
        );
        for flag in ["--init", "--init-force"] {
            let m = format!("--dry-run cannot be used with {flag} (nothing was changed)");
            assert_eq!(parse(&argv(&[flag, "--dry-run"])), err(&m));
            assert_eq!(parse(&argv(&["--dry-run", flag])), err(&m));
        }
        assert_eq!(
            parse(&argv(&["--setup", "--dry-run", "x"])),
            err("--setup must be the only argument (nothing was changed)")
        );
        assert_eq!(
            parse(&argv(&["-l", "--setup", "--dry-run"])),
            err("--setup must be the only argument (nothing was changed)")
        );
    }

    #[test]
    fn set_login_shell_modifiers_reach_the_action() {
        for (args, dry_run, yes) in [
            (&["--set-login-shell"][..], false, false),
            (&["--set-login-shell", "--dry-run"], true, false),
            (&["--set-login-shell", "--yes"], false, true),
            (&["--yes", "--dry-run", "--set-login-shell"], true, true),
        ] {
            assert_eq!(
                parse(&argv(args)),
                Ok(Action::SetLoginShell { dry_run, yes }),
                "{args:?}"
            );
        }
    }

    /// P5: a modifier without its action is a usage error.
    #[test]
    fn modifiers_alone_are_usage_errors() {
        assert_eq!(
            parse(&argv(&["--dry-run"])),
            err("--dry-run needs --setup, --uninstall or --set-login-shell (nothing was changed)")
        );
        assert_eq!(
            parse(&argv(&["--purge"])),
            err("--purge needs --uninstall (nothing was changed)")
        );
        assert_eq!(
            parse(&argv(&["--yes"])),
            err("--yes needs --uninstall or --set-login-shell (nothing was changed)")
        );
        assert!(parse(&argv(&["--dry-run", "--purge"])).is_err());
        assert!(parse(&argv(&["--yes", "--purge", "--dry-run"])).is_err());
        assert!(parse(&argv(&["-c", "--dry-run"])).is_err());
    }

    /// P8/P9: every subset and order of the three modifiers.
    #[test]
    fn uninstall_modifiers_in_any_order() {
        assert_eq!(
            parse(&argv(&["--uninstall"])),
            uninstall(false, false, false)
        );
        let mods = ["--dry-run", "--purge", "--yes"];
        for mask in 0..8u8 {
            let chosen: Vec<&str> = (0..3)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| mods[i])
                .collect();
            let want = uninstall(mask & 1 != 0, mask & 2 != 0, mask & 4 != 0);
            // all orders of `chosen`, with --uninstall in every position
            let mut orders: Vec<Vec<&str>> = vec![vec![]];
            for _ in 0..chosen.len() {
                let mut next = vec![];
                for o in &orders {
                    for c in &chosen {
                        if !o.contains(c) {
                            let mut n = o.clone();
                            n.push(c);
                            next.push(n);
                        }
                    }
                }
                orders = next;
            }
            for o in orders {
                for pos in 0..=o.len() {
                    let mut l = o.clone();
                    l.insert(pos, "--uninstall");
                    assert_eq!(parse(&argv(&l)), want, "{l:?}");
                }
            }
        }
        assert_eq!(
            parse(&argv(&["--uninstall", "--yes", "--yes"])),
            err("--yes given twice (nothing was changed)")
        );
        for bad in [
            vec!["--uninstall", "-l"],
            vec!["-l", "--uninstall"],
            vec!["--uninstall", "x"],
            vec!["--uninstall", "--doctor"],
            vec!["--uninstall", "--setup"],
            vec!["--uninstall", "--init"],
            vec!["--uninstall", "-c", "echo"],
            vec!["--uninstall", "--yes", "--force"],
            vec!["--uninstall", "--uninstall"],
        ] {
            let got = parse(&argv(&bad));
            assert!(
                matches!(&got, Err(UsageError(m)) if m.contains("must be the only argument")),
                "{bad:?}: {got:?}"
            );
        }
    }
}
