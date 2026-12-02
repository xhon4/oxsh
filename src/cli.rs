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
//! - `--init`, `--init-force` and `--setup` write files (`~/.oxshrc`, and
//!   `/etc/shells` through `sudo`), so they are accepted only as the sole
//!   argument. Combined with anything else they are an error and run nothing.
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
            "--init" | "--init-force" | "--setup" => {
                // These write files: only ever the whole command line.
                if args.len() != 2 {
                    return Err(UsageError(format!(
                        "{a} must be the only argument (nothing was changed)"
                    )));
                }
                return Ok(match a {
                    "--init" => Action::Init,
                    "--init-force" => Action::InitForce,
                    _ => Action::Setup,
                });
            }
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
            1 + 14 + 14usize.pow(2) + 14usize.pow(3) + 14usize.pow(4)
        );
        for l in &lists {
            let r = parse(&argv(l));
            if matches!(r, Ok(Action::Init | Action::InitForce | Action::Setup)) {
                assert_eq!(l.len(), 1, "{l:?}");
                assert!(l[0].starts_with("--"), "{l:?}");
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
}
