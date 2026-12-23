//! Integration smoke tests — validate that the binary builds and the
//! `assert_cmd` harness works end-to-end. Behavioral integration tests
//! (chains, pipelines, redirects) build on top of this in later phases.

use assert_cmd::Command;
use predicates::prelude::*;

fn oxsh() -> Command {
    Command::cargo_bin("oxsh").expect("binary `oxsh` should build")
}

#[test]
fn prints_version() {
    oxsh()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("oxsh"));
}

#[test]
fn dash_c_runs_a_command() {
    oxsh()
        .args(["-c", "echo hello"])
        .assert()
        .success()
        .stdout(predicate::str::contains("hello"));
}

#[test]
fn dash_c_reports_exit_code_of_false_builtin() {
    oxsh().args(["-c", "false"]).assert().code(1);
}

// ── Wave 1 regressions ──

#[test]
fn empty_while_condition_errors_instead_of_looping() {
    // `while  do ... done` (no condition) must fail fast, not spin to the cap.
    oxsh()
        .args(["-c", "while  do echo x done"])
        .env("OXSH_MAX_ITERATIONS", "5") // safety net if the guard regressed
        .assert()
        .failure()
        .stdout(predicate::str::contains("x").not())
        .stderr(predicate::str::contains("empty condition"));
}

#[test]
fn structured_stage_reports_missing_redirect_file() {
    // A structured stage reading a missing file must error, not silently feed
    // empty input downstream.
    oxsh()
        .args(["-c", "to-table < /nonexistent/oxsh-test-file | cat"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("/nonexistent/oxsh-test-file"));
}

#[test]
fn for_loop_without_semicolons_works() {
    // Documents the currently-working control-flow syntax.
    oxsh()
        .args(["-c", "for i in 1 2 3 do echo $i done"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1").and(predicate::str::contains("3")));
}

// ── Semicolon control-flow syntax ──
// split_chain_ops must not shred the ';' inside `; do`/`; then`/`; done`.

#[test]
fn semicolon_for_loop_syntax_works() {
    oxsh()
        .args(["-c", "for i in 1 2 3; do echo $i; done"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("1")
                .and(predicate::str::contains("2"))
                .and(predicate::str::contains("3")),
        );
}

#[test]
fn semicolon_if_then_runs_then_branch() {
    oxsh()
        .args(["-c", "if true; then echo yes; fi"])
        .assert()
        .success()
        .stdout(predicate::str::contains("yes"));
}

#[test]
fn semicolon_if_else_runs_else_branch() {
    oxsh()
        .args(["-c", "if false; then echo a; else echo b; fi"])
        .assert()
        .success()
        .stdout(predicate::str::contains("b").and(predicate::str::contains("a").not()));
}

#[test]
#[ignore = "Known limitation (spec §12.2): main's form without `;` is accepted only when \
            `done`/`fi` is the last word of the line, so a chain after it needs `; done`."]
fn control_flow_followed_by_chain_operator() {
    oxsh()
        .args(["-c", "for i in 1 do echo $i done && echo ok"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ok"));
}

/// Spec v5 §12: a statement is a command of the line; the chain after it runs.
#[test]
fn control_flow_statement_followed_by_chain() {
    oxsh()
        .args(["-c", "for i in 1; do echo $i; done && echo ok; if false; then echo n; fi || echo no"])
        .assert()
        .success()
        .stdout("1\nok\n");
}

// ── Wave 3 regressions ──

#[test]
fn explain_does_not_execute_external_commands() {
    // `?? cmd` must resolve the command, not run it.
    oxsh()
        .args(["-c", "?? ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("for usage"));
}

#[test]
fn explain_identifies_builtins() {
    oxsh()
        .args(["-c", "?? echo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("builtin"));
}

#[test]
fn trailing_pipe_exits_cleanly() {
    // Empty trailing stage must not hang or leave the upstream child unwaited.
    // The builtin `echo` with a pipe is a D5 error since PR-A (#10, #11), so
    // the intent (no hang, upstream child waited) is kept with /bin/echo.
    oxsh().args(["-c", "/bin/echo hi |"]).assert().success();
}

#[test]
fn builtin_with_pipe_or_redirect_is_an_explicit_error() {
    // D5: the builtin does not run and nothing is written (I5).
    let dir = tempfile::tempdir().unwrap();
    oxsh()
        .current_dir(dir.path())
        .args(["-c", "echo hi > out.txt"])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("not supported for builtins"));
    assert!(!dir.path().join("out.txt").exists());
}

/// B1 (review round 1): a D5 refusal rejects the whole line before anything
/// on it runs, like a syntax error, so later commands never run in the state
/// the refused builtin would have set (cwd, variables, exit).
#[test]
fn builtin_refusal_rejects_the_whole_line() {
    for script in [
        "cd sub > /dev/null; rm -v a.txt",
        "cd sub 2> /dev/null; rm -v a.txt",
        "export K=1 > /dev/null; /bin/rm a.txt",
        "exit 1 > /dev/null; /bin/rm a.txt",
        "/bin/rm a.txt; cd sub | cat",
        "/bin/rm a.txt && X=1 cd sub > /dev/null",
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "DATA\n").unwrap();
        std::fs::write(dir.path().join("sub/a.txt"), "SUB\n").unwrap();
        oxsh()
            .current_dir(dir.path())
            .args(["-c", script])
            .assert()
            .code(1)
            .stdout("")
            .stderr(predicate::str::contains("nothing on the line was run"));
        assert!(dir.path().join("a.txt").exists(), "{script}");
        assert!(dir.path().join("sub/a.txt").exists(), "{script}");
    }
}

/// A command word that becomes a builtin only by expansion is refused when
/// it is reached, and the rest of the line does not run.
#[test]
fn builtin_refusal_by_expansion_stops_the_line() {
    let dir = tempfile::tempdir().unwrap();
    oxsh()
        .current_dir(dir.path())
        .args(["-c", "X=echo; $X hi > o.txt; /bin/touch AFTER"])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("the rest of the line was not run"));
    assert!(!dir.path().join("o.txt").exists());
    assert!(!dir.path().join("AFTER").exists());
}

/// R2-B1 (review round 2): a control-flow statement is checked whole before
/// any of it runs. A refused condition is never taken as false, so `else`
/// does not run; a refused loop body ends the loop instead of spinning.
#[test]
fn builtin_refusal_rejects_the_whole_statement() {
    for script in [
        "if cd sub > /dev/null; then /bin/pwd; else /bin/rm -f a.txt; fi",
        "if cd sub 2> /dev/null; then /bin/pwd; else /bin/rm -f a.txt; fi",
        "if true > /dev/null; then /bin/echo THEN; else /bin/rm -f a.txt; fi",
        "if /bin/false; then /bin/true; else cd sub > /dev/null; /bin/rm -f a.txt; fi",
        "while cd sub > /dev/null; do /bin/rm -f a.txt; break; done",
        "while true; do exit 0 > /dev/null; done",
        "for i in 1 2; do /bin/rm -f a.txt; export K=1 2>&1; done",
        "if true; then if cd sub > /dev/null; then /bin/true; fi; fi",
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "DATA\n").unwrap();
        oxsh()
            .current_dir(dir.path())
            .args(["-c", script])
            .timeout(std::time::Duration::from_secs(20))
            .assert()
            .code(1)
            .stdout("")
            .stderr(predicate::str::contains("nothing on the line was run"));
        assert!(dir.path().join("a.txt").exists(), "{script}");
    }
}

/// R2-B1: a builtin produced by expansion inside a statement aborts the
/// whole statement with rc 1; its code never feeds a condition.
#[test]
fn builtin_refusal_by_expansion_aborts_the_statement() {
    for script in [
        "if $(echo cd) sub > /dev/null; then /bin/true; else /bin/touch ELSE; fi",
        "while $(echo true) > /dev/null; do /bin/touch ELSE; done",
        "while true; do $(echo exit) 0 > /dev/null; done",
        "for i in 1 2; do $(echo cd) sub 2> /dev/null; /bin/touch ELSE; done",
        "if /bin/true; then $(echo cd) sub > /dev/null; /bin/touch ELSE; fi",
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        oxsh()
            .current_dir(dir.path())
            .args(["-c", script])
            .timeout(std::time::Duration::from_secs(20))
            .assert()
            .code(1)
            .stdout("")
            .stderr(
                predicate::str::contains("the rest of the line was not run")
                    .and(predicate::str::contains("while loop exceeded").not()),
            );
        assert!(!dir.path().join("ELSE").exists(), "{script}");
    }
}

/// B3: past the brace limit the command fails loudly and runs nothing.
#[test]
fn brace_limit_is_an_explicit_error() {
    let dir = tempfile::tempdir().unwrap();
    oxsh()
        .current_dir(dir.path())
        .args(["-c", "/bin/echo {1..300000} > out.txt; /bin/touch AFTER"])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains(
            "brace expansion would produce more than",
        ));
    assert!(!dir.path().join("out.txt").exists());
    assert!(!dir.path().join("AFTER").exists());
}

/// R2-B2 (review round 2): brace output is bounded in bytes per command, so
/// long words fail with the D-BR error instead of exhausting memory. Run
/// under a 512 MiB address-space limit (Linux); before the fix rfb-0003
/// aborted with SIGABRT under 2 GiB.
#[cfg(target_os = "linux")]
#[test]
fn brace_output_is_bounded_under_a_memory_limit() {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn setrlimit(resource: i32, rlim: *const [u64; 2]) -> i32;
    }
    const RLIMIT_AS: i32 = 9;
    let long_word = format!("/bin/true {}{{1..150000}}; /bin/touch AFTER", "p".repeat(2000));
    let product = format!("/bin/true {}; /bin/touch AFTER", "{a,b}".repeat(1000));
    let wide = format!(
        "/bin/true {0}{{1..100000}} {0}{{1..100000}}; /bin/touch AFTER",
        "q".repeat(100)
    );
    for script in [long_word, product, wide] {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("oxsh"));
        cmd.current_dir(dir.path()).args(["-c", &script]);
        // SAFETY: setrlimit is async-signal-safe; the array matches
        // `struct rlimit` (two rlim_t = u64) on Linux.
        unsafe {
            cmd.pre_exec(|| {
                if setrlimit(RLIMIT_AS, &[512 << 20, 512 << 20]) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Command::from_std(cmd)
            .timeout(std::time::Duration::from_secs(60))
            .assert()
            .code(1)
            .stdout("")
            .stderr(predicate::str::contains(
                "brace expansion would produce more than 262144 words or 16777216 bytes",
            ));
        assert!(!dir.path().join("AFTER").exists());
    }
}

#[test]
fn redirect_target_must_be_exactly_one_field() {
    // D4: zero or several fields are an ambiguous redirect; nothing runs or is written (I5).
    for script in [
        "/bin/echo x > $(printf 'p q')",
        "/bin/echo x > $(true) b.txt",
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.txt"), "KEEP\n").unwrap();
        oxsh()
            .current_dir(dir.path())
            .args(["-c", script])
            .assert()
            .code(1)
            .stdout("")
            .stderr(predicate::str::contains("ambiguous redirect"));
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["b.txt"], "{script}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "KEEP\n"
        );
    }
}

#[test]
fn variable_values_are_not_expanded_twice() {
    // $FOO resolves to the literal "$BAR"; that result must NOT be expanded again.
    oxsh()
        .args(["-c", "echo $FOO"])
        .env("FOO", "$BAR")
        .env("BAR", "should-not-appear")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("$BAR")
                .and(predicate::str::contains("should-not-appear").not()),
        );
}

// ── Issue #6 integration coverage ──

#[test]
fn stderr_merge_survives_pipeline() {
    // `2>&1` must redirect stderr into the pipe write-end so the downstream
    // stage receives it on stdin (and hence stdout). The pipeline exit code is
    // that of the last stage (cat → 0), so the overall command succeeds.
    oxsh()
        .args(["-c", "ls /no-such-dir-oxsh-2and1-test 2>&1 | cat"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no-such-dir-oxsh-2and1-test"));
}

#[test]
fn env_prefix_sets_var_for_child_only() {
    // `VAR=val cmd` must inject VAR into cmd's environment.
    oxsh()
        .args(["-c", "OXSH_TESTVAR=hello123 printenv OXSH_TESTVAR"])
        .assert()
        .success()
        .stdout(predicate::str::contains("hello123"));
}

#[test]
fn exit_propagates_from_if_block() {
    oxsh()
        .args(["-c", "if true; then exit 42; fi"])
        .assert()
        .code(42);
}

#[test]
fn exit_propagates_from_for_block() {
    oxsh()
        .args(["-c", "for i in 1 2; do exit 7; done"])
        .assert()
        .code(7);
}

#[test]
fn exit_propagates_from_while_block() {
    oxsh()
        .args(["-c", "while true; do exit 3; done"])
        .assert()
        .code(3);
}

#[test]
fn partial_pipeline_consumer_does_not_hang() {
    // `head -1` closes the read-end of the pipe after one line; the upstream
    // producer must handle SIGPIPE / write errors without hanging.
    oxsh()
        .args(["-c", "printf 'line1\\nline2\\nline3\\n' | head -1"])
        .timeout(std::time::Duration::from_secs(5))
        .assert()
        .success()
        .stdout(predicate::str::contains("line1").and(predicate::str::contains("line2").not()));
}

// ── Issue #38 (debt B17): argv flags are options only before `-c`'s script ──
//
// Every test below runs oxsh with an empty environment, HOME in a temporary
// directory, a temporary working directory, and PATH pointing only at a stub
// `sudo` that records that it was called and fails. First-time setup (the only
// code that runs `sudo`) is never given the real `sudo` or `/etc/shells`: the
// only `sudo` on PATH is the stub. A sole `--setup` is run only in the
// install-safety tests at the end of this file (PR-I1), where the binary under
// test sits in a user-owned directory and is therefore refused before any
// `sudo` call; every other `--setup` must be refused or be plain data.

/// Result of one probe run.
#[cfg(unix)]
struct Probe {
    out: std::process::Output,
    home: tempfile::TempDir,
    work: tempfile::TempDir,
    sudo_called: bool,
}

#[cfg(unix)]
impl Probe {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.out.stdout).into_owned()
    }
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.out.stderr).into_owned()
    }
    fn rc(&self) -> i32 {
        self.out.status.code().expect("oxsh was killed by a signal")
    }
    /// Nothing was written anywhere oxsh could have written, and `sudo` was
    /// never reached.
    fn assert_wrote_nothing(&self, what: &str) {
        let names = |d: &std::path::Path| -> Vec<String> {
            std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(names(self.home.path()), Vec::<String>::new(), "{what}: HOME");
        assert_eq!(names(self.work.path()), Vec::<String>::new(), "{what}: cwd");
        assert!(!self.sudo_called, "{what}: sudo was called");
    }
}

#[cfg(unix)]
fn probe(args: &[&str]) -> Probe {
    probe_with(args, &[])
}

#[cfg(unix)]
fn probe_with(args: &[&str], extra_env: &[(&str, &std::ffi::OsStr)]) -> Probe {
    probe_prepared(args, extra_env, &|_home| {})
}

/// Like [`probe_with`], but `prepare` may populate the temporary HOME first.
#[cfg(unix)]
fn probe_prepared(
    args: &[&str],
    extra_env: &[(&str, &std::ffi::OsStr)],
    prepare: &dyn Fn(&std::path::Path),
) -> Probe {
    use std::os::unix::fs::PermissionsExt;
    let (home, work, stub) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    prepare(home.path());
    let marker = stub.path().join("sudo-called");
    let sudo = stub.path().join("sudo");
    std::fs::write(&sudo, format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display())).unwrap();
    std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = oxsh()
        .current_dir(work.path())
        .env_clear()
        .env("PATH", stub.path())
        .env("HOME", home.path())
        .env("TERM", "dumb")
        .envs(extra_env.iter().copied())
        .args(args)
        .timeout(std::time::Duration::from_secs(10))
        .output()
        .unwrap();
    Probe { out, home, work, sudo_called: marker.exists() }
}

/// The reproduction from the issue: a flag among `-c`'s arguments is data.
#[cfg(unix)]
#[test]
fn flags_among_script_arguments_are_data_not_options() {
    for flag in [
        "--init",
        "--init-force",
        "--setup",
        "--version",
        "-v",
        "--help",
        "-h",
        "--bogus",
        "-c",
        "--",
    ] {
        // `$1` is the first argument after the script (oxsh keeps its
        // documented numbering: there is no `$0` slot, unlike bash).
        // The oracle is `printf -- FORMAT DATA`: `--` before the format keeps
        // the host printf from reading `--version`, `--help` or `--` in the
        // data as its own options (GNU coreutils prints them as data; uutils
        // 0.10.0, the GitHub runner's /usr/bin/printf, does not).
        let p = probe(&["-c", "/usr/bin/printf -- '[%s]' \"$1\"", flag]);
        assert_eq!(p.stdout(), format!("[{flag}]"), "{flag}");
        assert_eq!(p.rc(), 0, "{flag}: {}", p.stderr());
        p.assert_wrote_nothing(flag);
        // Second position, after another argument.
        let p = probe(&["-c", "/usr/bin/printf -- '[%s]' \"$2\"", "_", flag]);
        assert_eq!(p.stdout(), format!("[{flag}]"), "{flag} as $2");
        p.assert_wrote_nothing(flag);
    }
}

#[cfg(unix)]
#[test]
fn flags_in_the_issue_examples_write_nothing() {
    for argv in [
        &["-c", "echo x", "--init"][..],
        &["-c", "echo x", "--init-force"],
        &["-c", "echo x", "--setup"],
        &["-c", "echo $1", "_", "--init"],
        &["-c", "echo $1", "_", "--setup"],
        &["-c", "echo x", "--", "--setup"],
        &["-l", "-c", "echo x", "--setup"],
    ] {
        let p = probe(argv);
        assert_eq!(p.rc(), 0, "{argv:?}: {}", p.stderr());
        assert!(p.stdout().starts_with("x") || p.stdout().starts_with("_"), "{argv:?}");
        p.assert_wrote_nothing(&format!("{argv:?}"));
    }
}

/// A file-writing flag combined with anything else is a usage error that
/// changes nothing and runs nothing (the script would have printed).
#[cfg(unix)]
#[test]
fn file_writing_flags_must_be_the_only_argument() {
    for flag in ["--init", "--init-force", "--setup"] {
        for argv in [
            vec![flag, "-c", "echo SCRIPT-RAN"],
            vec!["-c", flag, "echo SCRIPT-RAN"],
            vec!["-l", flag],
            vec![flag, "x"],
            vec![flag, flag],
            vec!["--", flag],
        ] {
            let p = probe(&argv);
            assert_eq!(p.rc(), 2, "{argv:?}: {}", p.stderr());
            assert_eq!(p.stdout(), "", "{argv:?}");
            assert!(!p.stderr().contains("SCRIPT-RAN"));
            assert!(p.stderr().starts_with("oxsh: "), "{argv:?}: {}", p.stderr());
            p.assert_wrote_nothing(&format!("{argv:?}"));
        }
    }
}

#[cfg(unix)]
#[test]
fn usage_errors_exit_2_without_side_effects() {
    for (argv, msg) in [
        (vec!["--bogus"], "unknown option: --bogus"),
        (vec!["-lx", "echo x"], "unknown option: -lx"),
        (vec!["-ec", "echo x"], "unknown option: -ec"),
        (vec!["-cs", "echo x"], "unknown option: -cs"),
        (vec!["-c", "-z", "echo x"], "unknown option: -z"),
        (vec!["-c"], "-c: option requires an argument"),
        (vec!["-l", "-c"], "-c: option requires an argument"),
        (vec!["-c", "--"], "-c: option requires an argument"),
        (vec!["foo.sh"], "foo.sh: script files are not supported"),
    ] {
        let p = probe(&argv);
        assert_eq!(p.rc(), 2, "{argv:?}");
        assert_eq!(p.stdout(), "", "{argv:?}");
        assert!(p.stderr().contains(msg), "{argv:?}: {}", p.stderr());
        assert!(p.stderr().contains("--help"), "{argv:?}");
        p.assert_wrote_nothing(&format!("{argv:?}"));
    }
}

/// Options before the script keep working: `--` and `-l`, and an option
/// between `-c` and the script (`--version`) is still an option there.
#[cfg(unix)]
#[test]
fn options_before_the_script_are_still_options() {
    let p = probe(&["-c", "--", "echo $1", "hi"]);
    assert_eq!((p.stdout().as_str(), p.rc()), ("hi\n", 0));
    p.assert_wrote_nothing("-c -- script");
    let p = probe(&["-l", "-c", "echo hi"]);
    assert_eq!((p.stdout().as_str(), p.rc()), ("hi\n", 0));
    let p = probe(&["-c", "--version"]);
    assert!(p.stdout().starts_with("oxsh "), "{}", p.stdout());
    p.assert_wrote_nothing("-c --version");
}

/// A sole `--init` / `--init-force` still works, in the temporary HOME only.
#[cfg(unix)]
#[test]
fn sole_init_flags_still_write_the_config_in_home() {
    for flag in ["--init", "--init-force"] {
        let p = probe(&[flag]);
        assert_eq!(p.rc(), 0, "{flag}: {}", p.stderr());
        assert!(p.stdout().contains("Config written to:"), "{flag}");
        assert!(p.home.path().join(".oxshrc").is_file(), "{flag}");
        assert_eq!(std::fs::read_dir(p.home.path()).unwrap().count(), 1, "{flag}");
        assert_eq!(std::fs::read_dir(p.work.path()).unwrap().count(), 0, "{flag}");
        assert!(!p.sudo_called, "{flag}");
    }
}

/// `$SHELL -lc '...'` (VS Code, ssh, su, wrappers): clusters of `c`, `i`, `l`
/// mean the separate letters; nothing in or after a cluster reaches setup.
#[cfg(unix)]
#[test]
fn clusters_of_c_i_l_run_the_script() {
    for cluster in ["-lc", "-cl", "-ic", "-ci", "-lic", "-ilc", "-cil"] {
        let p = probe(&[cluster, "echo hi"]);
        assert_eq!((p.stdout().as_str(), p.rc()), ("hi\n", 0), "{cluster}: {}", p.stderr());
        p.assert_wrote_nothing(cluster);
        // Arguments after the script stay data, flags included.
        for flag in ["--init", "--init-force", "--setup", "-lc", "--version"] {
            let p = probe(&[cluster, "/usr/bin/printf -- '[%s]' \"$1\"", flag]);
            assert_eq!(p.stdout(), format!("[{flag}]"), "{cluster} {flag}");
            assert_eq!(p.rc(), 0, "{cluster} {flag}: {}", p.stderr());
            p.assert_wrote_nothing(&format!("{cluster} {flag}"));
        }
        // A file-writing flag next to a cluster is a usage error: nothing runs.
        for flag in ["--init", "--init-force", "--setup"] {
            for argv in [vec![cluster, flag, "echo SCRIPT-RAN"], vec![flag, cluster, "echo SCRIPT-RAN"]] {
                let p = probe(&argv);
                assert_eq!(p.rc(), 2, "{argv:?}: {}", p.stderr());
                assert!(!p.stdout().contains("SCRIPT-RAN"), "{argv:?}");
                p.assert_wrote_nothing(&format!("{argv:?}"));
            }
        }
    }
    // `-c` inside a cluster still needs a script.
    let p = probe(&["-lc"]);
    assert_eq!(p.rc(), 2);
    assert!(p.stderr().contains("-c: option requires an argument"), "{}", p.stderr());
}

/// Command substitution runs `$SHELL -c TEXT`. With `SHELL` = oxsh, text that
/// starts with `-` must be a command that is not found, never an option of
/// the inner oxsh (version, help, usage error, setup).
#[cfg(unix)]
#[test]
fn command_substitution_text_starting_with_dash_is_data() {
    let oxsh_bin = assert_cmd::cargo::cargo_bin("oxsh");
    for text in ["--version", "-v", "--help", "-h", "-x", "-lc", "--init", "--setup", "-"] {
        let script = format!("echo A$({text})B");
        let p = probe_with(&["-c", &script], &[("SHELL", oxsh_bin.as_os_str())]);
        assert_eq!(p.stdout(), "AB\n", "$({text})");
        assert_eq!(p.rc(), 0, "$({text}): {}", p.stderr());
        // A failed command, not oxsh's own version/help/usage-error text.
        assert!(p.stderr().starts_with(&format!("oxsh: {text}:")), "$({text}): {}", p.stderr());
        assert!(!p.stderr().contains("unknown option"), "$({text}): {}", p.stderr());
        assert!(!p.stderr().contains("must be the only argument"), "$({text})");
        p.assert_wrote_nothing(&format!("$({text})"));
    }
    // The same text through `-c -- TEXT` is command-not-found (127).
    for text in ["--version", "-x", "--setup"] {
        let p = probe(&["-c", "--", text]);
        assert_eq!(p.rc(), 127, "{text}: {}", p.stderr());
        assert_eq!(p.stdout(), "", "{text}");
        p.assert_wrote_nothing(text);
    }
}

// ── PR-I1: install safety (plan findings 1-9, spec pr-i1-spec.md) ──

/// Effective uid is 0 (a `rust:*` Docker image, CI as root, `sudo cargo test`).
/// `--setup` refuses to run as root and root ignores directory permissions, so
/// a few tests assert the root behaviour instead of the unprivileged one.
#[cfg(unix)]
fn running_as_root() -> bool {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: no arguments, no side effects.
    unsafe { geteuid() == 0 }
}

/// `--setup` run as root (uid 0): refused before anything is written, sudo is
/// never reached, and there is no "Setup complete!".
#[cfg(unix)]
fn assert_setup_refused_as_root(p: &Probe, what: &str) {
    let (out, err) = (p.stdout(), p.stderr());
    assert_eq!(p.rc(), 1, "{what}\nstdout: {out}\nstderr: {err}");
    assert!(
        err.contains("must run as your normal user"),
        "{what}: {err}"
    );
    assert!(err.contains("nothing was changed"), "{what}: {err}");
    assert!(!out.contains("Setup complete!"), "{what}: {out}");
    assert!(!p.sudo_called, "{what}: sudo was called");
    assert!(
        !p.home.path().join(".oxshrc").exists(),
        "{what}: nothing may be written for root's account"
    );
}

/// `--setup` from the test binary (in the user-owned `target/` directory): the
/// config step works, registration is refused before any `sudo` call, the exit
/// status is non-zero, and there is no false "Setup complete!" or `chsh` line.
#[cfg(unix)]
#[test]
fn setup_refuses_a_user_owned_binary_without_calling_sudo() {
    let p = probe(&["--setup"]);
    if running_as_root() {
        // uid 0 (e.g. a rust:* Docker image): the root refusal comes first.
        assert_setup_refused_as_root(&p, "--setup as root");
        return;
    }
    assert_eq!(p.rc(), 1, "stdout: {}\nstderr: {}", p.stdout(), p.stderr());
    assert!(
        !p.sudo_called,
        "sudo must not be reached for an unsafe path"
    );
    assert!(
        p.home.path().join(".oxshrc").is_file(),
        "the config step still ran"
    );
    let (out, err) = (p.stdout(), p.stderr());
    assert!(
        err.contains("[!!]") && err.contains("not registering"),
        "{err}"
    );
    assert!(err.contains("Setup did not finish"), "{err}");
    assert!(err.contains("works without being a login shell"), "{err}");
    // The help names a directory that would be accepted, or says there is none.
    assert!(
        err.contains("sudo install -m 0755") || err.contains("ask whoever administers"),
        "{err}"
    );
    assert!(!out.contains("Setup complete!"), "{out}");
    assert!(
        !out.contains("chsh -s"),
        "no chsh suggestion for a refused path: {out}"
    );
    assert!(!err.contains("chsh -s"), "{err}");
}

/// Does a 0555 directory stop *this* process from creating files in it?
/// Yes for a normal user. No for a real root (Docker, `sudo cargo test`). Also
/// yes for "root" in a user namespace without capabilities (some sandboxes).
#[cfg(unix)]
fn read_only_directories_block_writes() -> bool {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let blocked = std::fs::write(d.path().join("probe"), "").is_err();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    blocked
}

/// A HOME that cannot be written: `--init` and `--setup` say so and fail
/// (was: rc 0). Where directory permissions do not stop the process (a real
/// root), the same flags are checked against what is observable instead:
/// `--setup` is refused for root, `--init` writes.
#[cfg(unix)]
#[test]
fn init_and_setup_fail_loudly_in_a_read_only_home() {
    use std::os::unix::fs::PermissionsExt;
    let ro = |home: &std::path::Path| {
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o555)).unwrap()
    };
    let blocks = read_only_directories_block_writes();
    for flag in ["--init", "--init-force", "--setup"] {
        let p = probe_prepared(&[flag], &[], &ro);
        std::fs::set_permissions(p.home.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if flag == "--setup" && running_as_root() {
            assert_setup_refused_as_root(&p, flag);
        } else if blocks {
            assert_eq!(p.rc(), 1, "{flag}: {}", p.stderr());
            assert!(
                p.stderr().contains("cannot write"),
                "{flag}: {}",
                p.stderr()
            );
            assert!(!p.stdout().contains("Setup complete!"), "{flag}");
            assert!(!p.sudo_called, "{flag}");
        } else {
            // A real root: a read-only directory is no obstacle.
            assert_eq!(p.rc(), 0, "{flag} as root: {}", p.stderr());
            assert!(p.home.path().join(".oxshrc").is_file(), "{flag} as root");
        }
    }
}

/// The same failure for every uid, root included: HOME is a regular file, so
/// `~/.oxshrc` can never be created.
#[cfg(unix)]
#[test]
fn init_and_setup_fail_loudly_when_home_is_not_a_directory() {
    let holder = tempfile::tempdir().unwrap();
    let not_a_dir = holder.path().join("home-is-a-file");
    std::fs::write(&not_a_dir, "").unwrap();
    for flag in ["--init", "--init-force", "--setup"] {
        let p = probe_with(&[flag], &[("HOME", not_a_dir.as_os_str())]);
        if flag == "--setup" && running_as_root() {
            assert_eq!(p.rc(), 1);
            assert!(p.stderr().contains("must run as your normal user"));
            continue;
        }
        assert_eq!(p.rc(), 1, "{flag}: {}", p.stderr());
        assert!(
            p.stderr().contains("cannot write"),
            "{flag}: {}",
            p.stderr()
        );
        assert!(!p.stdout().contains("Setup complete!"), "{flag}");
        assert!(!p.sudo_called, "{flag}");
    }
}

/// `--init` twice is fine and never overwrites; `~/.oxshrc` as a dangling
/// symlink is refused and not written through.
#[cfg(unix)]
#[test]
fn init_is_idempotent_and_never_writes_through_a_dangling_symlink() {
    let p = probe_prepared(&["--init"], &[], &|home| {
        std::fs::write(home.join(".oxshrc"), "# MINE\n").unwrap()
    });
    assert_eq!(p.rc(), 0, "{}", p.stderr());
    assert_eq!(
        std::fs::read_to_string(p.home.path().join(".oxshrc")).unwrap(),
        "# MINE\n"
    );

    let elsewhere = tempfile::tempdir().unwrap();
    let target = elsewhere.path().join("target-file");
    let t2 = target.clone();
    let p = probe_prepared(&["--init"], &[], &move |home| {
        std::os::unix::fs::symlink(&t2, home.join(".oxshrc")).unwrap()
    });
    assert_eq!(p.rc(), 1, "{}", p.stderr());
    assert!(
        p.stderr().contains("symlink to a missing file"),
        "{}",
        p.stderr()
    );
    assert!(!target.exists(), "the link target must not be created");
}

/// A bad `history.file` must not panic the interactive shell (was: rc 101).
#[cfg(unix)]
#[test]
fn a_bad_history_file_is_a_warning_not_a_panic() {
    let p = probe_prepared(&[], &[], &|home| {
        // The history file's parent is a regular file: it can never be created.
        std::fs::write(home.join("blocker"), "").unwrap();
        let rc = format!(
            "on_startup = []\n[history]\nfile = \"{}/blocker/history\"\n",
            home.display()
        );
        std::fs::write(home.join(".oxshrc"), rc).unwrap();
    });
    let err = p.stderr();
    assert!(!err.contains("panicked"), "{err}");
    assert_ne!(p.out.status.code(), Some(101), "{err}");
    assert!(err.contains("cannot use history file"), "{err}");
    assert!(err.contains("history will not be saved"), "{err}");
}

/// `~/.oxshrc` is a directory, a FIFO, a symlink to a directory or a dangling
/// symlink: `--init`, `--init-force` and `--setup` exit 1, say what is in the
/// way, never block on the FIFO, and leave it alone (spec S1).
#[cfg(unix)]
#[test]
fn init_and_setup_fail_when_the_config_path_is_not_a_regular_file() {
    use std::os::unix::fs::FileTypeExt;
    type Make = fn(&std::path::Path);
    let kinds: Vec<(&str, &str, Make)> = vec![
        ("directory", "is a directory", |h| {
            std::fs::create_dir(h.join(".oxshrc")).unwrap()
        }),
        ("symlink to a directory", "a symlink to a directory", |h| {
            std::fs::create_dir(h.join("elsewhere")).unwrap();
            std::os::unix::fs::symlink(h.join("elsewhere"), h.join(".oxshrc")).unwrap()
        }),
        ("dangling symlink", "symlink to a missing file", |h| {
            std::os::unix::fs::symlink(h.join("missing"), h.join(".oxshrc")).unwrap()
        }),
        ("FIFO", "is a FIFO", |h| {
            let ok = std::process::Command::new("mkfifo")
                .arg(h.join(".oxshrc"))
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "mkfifo is needed for this test");
        }),
    ];
    for (name, expect, make) in kinds {
        for flag in ["--init", "--init-force", "--setup"] {
            if flag == "--setup" && running_as_root() {
                continue; // refused before the config step; see the root test below
            }
            if flag == "--init-force" && name == "dangling symlink" {
                continue; // deliberate: --init-force follows links (dotfiles-managed config)
            }
            let p = probe_prepared(&[flag], &[], &make);
            let (out, err) = (p.stdout(), p.stderr());
            assert_eq!(p.rc(), 1, "{name} {flag}\nstdout: {out}\nstderr: {err}");
            assert!(err.contains(expect), "{name} {flag}: {err}");
            assert!(
                !out.contains("Config already exists") && !out.contains("Setup complete!"),
                "{name} {flag}: {out}"
            );
            assert!(!p.sudo_called, "{name} {flag}");
            let meta = std::fs::symlink_metadata(p.home.path().join(".oxshrc")).unwrap();
            match name {
                "directory" => assert!(meta.is_dir()),
                "FIFO" => assert!(meta.file_type().is_fifo()),
                _ => assert!(meta.file_type().is_symlink(), "{name}"),
            }
            assert!(
                !p.home.path().join("missing").exists(),
                "{name} {flag}: nothing may be created through a dangling link"
            );
        }
    }
}

/// `ld.so ./oxsh --setup`: the running program is the loader, which is
/// root-owned and passes every ownership check. It must be refused as "not
/// oxsh", with no sudo and no advice to install the loader as oxsh.
#[cfg(target_os = "linux")]
#[test]
fn setup_refuses_a_dynamic_loader_as_the_running_program() {
    let loaders = [
        "/lib64/ld-linux-x86-64.so.2",
        "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
        "/lib/ld-linux-aarch64.so.1",
        "/lib/aarch64-linux-gnu/ld-linux-aarch64.so.1",
    ];
    let Some(loader) = loaders.iter().find(|l| std::path::Path::new(l).is_file()) else {
        eprintln!("SKIPPED: no glibc dynamic loader at a known path on this machine");
        return;
    };
    let oxsh_bin = assert_cmd::cargo::cargo_bin("oxsh");
    let (home, stub) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let marker = stub.path().join("sudo-called");
    let sudo = stub.path().join("sudo");
    std::fs::write(
        &sudo,
        format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out = std::process::Command::new(loader)
        .arg(&oxsh_bin)
        .arg("--setup")
        .env_clear()
        .env("PATH", stub.path())
        .env("HOME", home.path())
        .env("TERM", "dumb")
        .output()
        .unwrap();
    let (so, se) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    if se.contains("cannot execute") || se.contains("error while loading") {
        eprintln!("SKIPPED: the loader cannot run the test binary here: {se}");
        return;
    }
    assert_eq!(out.status.code(), Some(1), "stdout: {so}\nstderr: {se}");
    assert!(!marker.exists(), "sudo must not be reached");
    assert!(!so.contains("Setup complete!"), "{so}");
    if running_as_root() {
        assert!(se.contains("must run as your normal user"), "{se}");
        return;
    }
    assert!(se.contains("not oxsh"), "{se}");
    assert!(se.contains("not through a loader"), "{se}");
    assert!(
        !se.contains("install -m"),
        "the loader must never be offered as oxsh: {se}"
    );
    assert!(!so.contains("chsh -s") && !se.contains("chsh -s"));
}

// ───────────────────── PR-I2: first-run defaults and config safety ─────────────────────
//
// Like the probes above, but with a PATH that holds only the standard tools a
// stock machine has (`ls`, `cat`, `grep`, symlinked from where the host keeps
// them) and never `eza`, `bat`, `nvim` or the real `sudo`.

#[cfg(unix)]
struct StockPc {
    home: tempfile::TempDir,
    work: tempfile::TempDir,
    bin: tempfile::TempDir,
}

#[cfg(unix)]
impl StockPc {
    fn new() -> StockPc {
        let pc = StockPc {
            home: tempfile::tempdir().unwrap(),
            work: tempfile::tempdir().unwrap(),
            bin: tempfile::tempdir().unwrap(),
        };
        for tool in ["ls", "cat", "grep"] {
            let found = ["/bin", "/usr/bin"]
                .iter()
                .map(|d| std::path::Path::new(d).join(tool))
                .find(|p| p.exists())
                .unwrap_or_else(|| panic!("the host has no {tool}"));
            std::os::unix::fs::symlink(found, pc.bin.path().join(tool)).unwrap();
        }
        std::fs::write(pc.work.path().join("a.txt"), "hello\n").unwrap();
        std::fs::write(pc.work.path().join("b.txt"), "").unwrap();
        pc
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        oxsh()
            .current_dir(self.work.path())
            .env_clear()
            .env("PATH", self.bin.path())
            .env("HOME", self.home.path())
            .env("TERM", "dumb")
            .args(args)
            .timeout(std::time::Duration::from_secs(10))
            .output()
            .unwrap()
    }
}

#[cfg(unix)]
fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A1: the issue that started this PR: a fresh `--init` made `ls` and `cat`
/// fail on a machine without eza/bat. Now the standard commands just work.
#[cfg(unix)]
#[test]
fn a_fresh_init_leaves_ls_ll_la_cat_and_grep_working_without_eza_or_bat() {
    let pc = StockPc::new();
    let init = pc.run(&["--init"]);
    assert_eq!(init.status.code(), Some(0), "{}", text(&init.stderr));
    assert!(pc.home.path().join(".oxshrc").is_file());
    for (script, expect) in [
        ("ls", "a.txt\nb.txt\n"),
        ("cat a.txt", "hello\n"),
        ("grep hello a.txt", "hello\n"),
    ] {
        let o = pc.run(&["-c", script]);
        assert_eq!(text(&o.stdout), expect, "{script}: {}", text(&o.stderr));
        assert_eq!(o.status.code(), Some(0), "{script}: {}", text(&o.stderr));
        assert_eq!(text(&o.stderr), "", "{script}");
    }
    for script in ["ll", "la"] {
        let o = pc.run(&["-c", script]);
        let (so, se) = (text(&o.stdout), text(&o.stderr));
        assert_eq!(o.status.code(), Some(0), "{script}: {se}");
        assert!(
            so.contains("a.txt") && so.contains("b.txt"),
            "{script}: {so}"
        );
        assert!(so.contains("-rw"), "{script} is a long listing: {so}");
        assert!(!se.contains("eza") && !se.contains("bat"), "{script}: {se}");
    }
    let la = text(&pc.run(&["-c", "la"]).stdout);
    assert!(
        la.lines().any(|l| l.ends_with(" .")),
        "la shows dotfiles: {la}"
    );
}

/// A3: the default does not shadow a real `jq`.
#[cfg(unix)]
#[test]
fn a_fresh_init_does_not_shadow_jq() {
    use std::os::unix::fs::PermissionsExt;
    let pc = StockPc::new();
    let jq = pc.bin.path().join("jq");
    std::fs::write(&jq, "#!/bin/sh\necho REAL-JQ\n").unwrap();
    std::fs::set_permissions(&jq, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(pc.run(&["--init"]).status.code(), Some(0));
    let o = pc.run(&["-c", "jq ."]);
    assert_eq!(text(&o.stdout), "REAL-JQ\n", "{}", text(&o.stderr));
}

/// A5/A16: an existing `~/.oxshrc` is left byte-for-byte alone (content, mode,
/// mtime) by `--init` and `--setup`, and neither flag makes a backup.
#[cfg(unix)]
#[test]
fn an_existing_oxshrc_is_untouched_and_never_backed_up_by_init_or_setup() {
    use std::os::unix::fs::PermissionsExt;
    let mine = "# my own config\n[aliases]\nls = \"eza -l\"\n";
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    for flag in ["--init", "--setup"] {
        if flag == "--setup" && running_as_root() {
            continue; // refused before the config step as root
        }
        let p = probe_prepared(&[flag], &[], &|h| {
            let f = h.join(".oxshrc");
            std::fs::write(&f, mine).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::File::options()
                .write(false)
                .read(true)
                .open(&f)
                .unwrap();
            // set_modified needs a writable handle on some platforms: use a
            // temporary writable mode, then restore it.
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
            let w = std::fs::OpenOptions::new().write(true).open(&f).unwrap();
            w.set_modified(when).unwrap();
            drop(w);
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o444)).unwrap();
        });
        let f = p.home.path().join(".oxshrc");
        let meta = std::fs::metadata(&f).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), mine, "{flag}");
        assert_eq!(meta.permissions().mode() & 0o777, 0o444, "{flag}");
        assert_eq!(meta.modified().unwrap(), when, "{flag}");
        let names: Vec<_> = std::fs::read_dir(p.home.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![".oxshrc".to_string()],
            "{flag}: no backups, no extra files"
        );
        if flag == "--init" {
            assert_eq!(p.rc(), 0, "{}", p.stderr());
            assert!(
                p.stdout().contains("Config already exists"),
                "{}",
                p.stdout()
            );
            assert!(!p.stdout().contains("Backed up"), "{}", p.stdout());
        }
    }
}

/// A6: `--init-force` keeps the old config as a private, timestamped copy and
/// says where.
#[cfg(unix)]
#[test]
fn init_force_saves_the_old_config_and_says_where() {
    use std::os::unix::fs::PermissionsExt;
    let mine = "# precious\n";
    let p = probe_prepared(&["--init-force"], &[], &|h| {
        std::fs::write(h.join(".oxshrc"), mine).unwrap()
    });
    assert_eq!(p.rc(), 0, "{}", p.stderr());
    let out = p.stdout();
    let line = out
        .lines()
        .find_map(|l| l.strip_prefix("Backed up the previous config to: "))
        .unwrap_or_else(|| panic!("no backup line in: {out}"));
    let backup = std::path::PathBuf::from(line);
    assert_eq!(backup.parent().unwrap(), p.home.path());
    let name = backup.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with(".oxshrc.bak.") && name.len() == ".oxshrc.bak.".len() + 15,
        "{name}"
    );
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), mine);
    assert_eq!(
        std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let new = std::fs::read_to_string(p.home.path().join(".oxshrc")).unwrap();
    assert!(new.contains("[aliases]") && !new.contains("precious"));
    assert!(out.contains("Config written to:"), "{out}");
}

/// A10: when the backup cannot be made, `--init-force` changes nothing, even
/// though the config file itself would still be writable.
#[cfg(unix)]
#[test]
fn init_force_changes_nothing_when_the_backup_cannot_be_made() {
    use std::os::unix::fs::PermissionsExt;
    if !read_only_directories_block_writes() {
        eprintln!(
            "SKIPPED: this process ignores directory permissions (root); covered by unit tests"
        );
        return;
    }
    let p = probe_prepared(&["--init-force"], &[], &|h| {
        std::fs::write(h.join(".oxshrc"), "# keep me\n").unwrap();
        std::fs::set_permissions(h, std::fs::Permissions::from_mode(0o555)).unwrap();
    });
    std::fs::set_permissions(p.home.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(p.rc(), 1, "{}", p.stdout());
    assert!(p.stderr().contains("cannot back it up"), "{}", p.stderr());
    assert_eq!(
        std::fs::read_to_string(p.home.path().join(".oxshrc")).unwrap(),
        "# keep me\n"
    );
    assert!(!p.stdout().contains("Config written"), "{}", p.stdout());
}

/// A17/A18: a working legacy config is not hidden by a new `~/.oxshrc`.
#[cfg(unix)]
#[test]
fn init_and_init_force_do_not_orphan_the_legacy_config() {
    let legacy_text = "[aliases]\nlegacyhello = \"echo from-legacy\"\n";
    let prepare = |h: &std::path::Path| {
        let d = h.join(".config").join("oxsh");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.toml"), legacy_text).unwrap();
    };
    for flag in ["--init", "--init-force"] {
        let p = probe_prepared(&[flag], &[], &prepare);
        let legacy = p.home.path().join(".config/oxsh/config.toml");
        assert!(
            !p.home.path().join(".oxshrc").exists(),
            "{flag}: ~/.oxshrc must not be created"
        );
        assert_eq!(
            std::fs::read_to_string(&legacy).unwrap(),
            legacy_text,
            "{flag}"
        );
        let (out, err) = (p.stdout(), p.stderr());
        if flag == "--init" {
            assert_eq!(p.rc(), 0, "{err}");
            assert!(out.contains("legacy"), "{out}");
            assert!(
                out.contains(&format!(
                    "cp '{}' '{}'",
                    legacy.display(),
                    p.home.path().join(".oxshrc").display()
                )),
                "{out}"
            );
        } else {
            assert_eq!(p.rc(), 1, "{out}");
            assert!(err.contains("would hide your existing config"), "{err}");
            assert!(err.contains("cp '"), "{err}");
        }
        assert!(!out.contains("Config written"), "{flag}: {out}");
    }
    // and the legacy config is still the one in use afterwards
    let pc = StockPc::new();
    prepare(pc.home.path());
    assert_eq!(pc.run(&["--init"]).status.code(), Some(0));
    let o = pc.run(&["-c", "legacyhello"]);
    assert_eq!(text(&o.stdout), "from-legacy\n", "{}", text(&o.stderr));
}

/// A19/A21: the legacy location is the one the loader reads (`XDG_CONFIG_HOME`
/// moves it); a legacy file that is not at that location does not block `--init`.
#[cfg(unix)]
#[test]
fn the_legacy_guard_follows_xdg_config_home() {
    // legacy config at the XDG location: guarded
    let xdg = tempfile::tempdir().unwrap();
    let p = probe_prepared(
        &["--init"],
        &[("XDG_CONFIG_HOME", xdg.path().as_os_str())],
        &|_| {
            let d = xdg.path().join("oxsh");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("config.toml"), "x = 1\n").unwrap();
        },
    );
    assert_eq!(p.rc(), 0, "{}", p.stderr());
    assert!(!p.home.path().join(".oxshrc").exists());
    // legacy file under ~/.config, but XDG points elsewhere: the loader would
    // not read it, so writing ~/.oxshrc hides nothing
    let elsewhere = tempfile::tempdir().unwrap();
    let p = probe_prepared(
        &["--init"],
        &[("XDG_CONFIG_HOME", elsewhere.path().as_os_str())],
        &|h| {
            let d = h.join(".config").join("oxsh");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("config.toml"), "x = 1\n").unwrap();
        },
    );
    assert_eq!(p.rc(), 0, "{}", p.stderr());
    assert!(p.home.path().join(".oxshrc").is_file());
}

/// `--help` tells the user about the backup before they run `--init-force`.
#[cfg(unix)]
#[test]
fn help_mentions_the_backup_of_init_force() {
    let o = oxsh().arg("--help").output().unwrap();
    let so = text(&o.stdout);
    let line = so
        .lines()
        .find(|l| l.contains("--init-force"))
        .expect("help lists --init-force");
    assert!(line.contains(".bak"), "{line}");
}

// ── Issue #49: non-UTF-8 argv must never panic (exit 101) ──

#[cfg(unix)]
#[test]
fn non_utf8_positional_arg_after_dash_c_fails_closed_without_panic() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::{Command as StdCommand, Stdio};

    // Round 2 (B1): a non-UTF-8 positional argument is a usage error, whether
    // or not the script uses it; nothing runs.
    let home = tempfile::tempdir().unwrap();
    let bad = OsStr::from_bytes(b"caf\xe9");
    for (script, args) in [
        ("echo hi", vec![bad]),
        ("echo \"$2\"", vec![OsStr::new("ok"), bad]),
        ("echo hi", vec![OsStr::new("ok"), bad]),
    ] {
        let o = StdCommand::new(env!("CARGO_BIN_EXE_oxsh"))
            .arg("-c")
            .arg(script)
            .args(&args)
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "script={script:?} stderr: {err}");
        assert_eq!(o.stdout, b"", "script={script:?}: no partial execution");
        assert!(err.contains("not valid UTF-8"), "script={script:?}: {err}");
        let n = args.iter().position(|a| *a == bad).unwrap() + 1;
        assert!(
            err.contains(&format!("positional argument ${n} is not valid UTF-8")),
            "script={script:?}: {err}"
        );
    }
}

/// B1 (Advocate r1): a non-UTF-8 positional argument must never be rewritten
/// to U+FFFD, or a command could act on a different file. With `caf\xe9`
/// ("ORIGINAL-LATIN1") and `caf\xef\xbf\xbd` ("DECOY-FFFD") both present,
/// `oxsh -c 'rm -- "$1"' caf\xe9` must exit 2 and delete neither.
#[cfg(unix)]
#[test]
fn non_utf8_positional_arg_never_acts_on_the_lossy_decoy_file() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let original = work.path().join(OsStr::from_bytes(b"caf\xe9"));
    let decoy = work.path().join("caf\u{FFFD}");
    std::fs::write(&original, b"ORIGINAL-LATIN1").unwrap();
    std::fs::write(&decoy, b"DECOY-FFFD").unwrap();

    let o = std::process::Command::new(env!("CARGO_BIN_EXE_oxsh"))
        .args(["-c", "rm -- \"$1\""])
        .arg(OsStr::from_bytes(b"caf\xe9"))
        .env("HOME", home.path())
        .current_dir(work.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "stderr: {err}");
    assert_eq!(o.stdout, b"");
    assert!(
        err.contains("positional argument $1 is not valid UTF-8"),
        "{err}"
    );
    assert_eq!(
        std::fs::read(&original).ok().as_deref(),
        Some(b"ORIGINAL-LATIN1".as_slice()),
        "caf\\xe9 must be untouched"
    );
    assert_eq!(
        std::fs::read(&decoy).ok().as_deref(),
        Some(b"DECOY-FFFD".as_slice()),
        "the U+FFFD decoy must be untouched"
    );
    assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 2);

    // Sanity: the same command with the UTF-8 decoy name does remove it, so
    // the assertions above are not vacuous.
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_oxsh"))
        .args(["-c", "rm -- \"$1\"", "caf\u{FFFD}"])
        .env("HOME", home.path())
        .current_dir(work.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(!decoy.exists());
    assert!(original.exists());
}

/// Validator r1 M3: an action flag followed by a non-UTF-8 extra argument is
/// a usage error (exit 2) and changes nothing.
#[cfg(unix)]
#[test]
fn action_flag_with_non_utf8_extra_arg_exits_2_and_changes_nothing() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let bad = OsStr::from_bytes(b"caf\xe9");
    for flag in ["--init", "--import-zsh"] {
        let home = tempfile::tempdir().unwrap();
        let xdg = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".zshrc"), "alias ll='ls -la'\n").unwrap();
        let list = |d: &std::path::Path| -> Vec<Vec<u8>> {
            let mut v: Vec<Vec<u8>> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().as_bytes().to_vec())
                .collect();
            v.sort();
            v
        };
        let (home_before, xdg_before) = (list(home.path()), list(xdg.path()));
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_oxsh"))
            .arg(flag)
            .arg(bad)
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("PATH", "/usr/bin:/bin")
            .current_dir(home.path())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{flag}: {err}");
        assert!(err.contains("nothing was changed"), "{flag}: {err}");
        assert!(
            err.contains(flag) || err.contains("--import-zsh accepts only"),
            "{flag}: {err}"
        );
        assert_eq!(list(home.path()), home_before, "{flag}: HOME changed");
        assert_eq!(
            list(xdg.path()),
            xdg_before,
            "{flag}: XDG_CONFIG_HOME changed"
        );
        assert!(!home.path().join(".oxshrc").exists(), "{flag}");
        assert!(
            !home.path().join(".oxshrc-from-zsh.toml").exists(),
            "{flag}"
        );
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_unknown_options_exit_2_without_panic_or_side_effects() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::{Command as StdCommand, Stdio};

    for bad_opt in [
        b"--caf\xe9".as_slice(),
        b"-\xe9".as_slice(),
        b"-c\xe9".as_slice(),
    ] {
        let home = tempfile::tempdir().unwrap();
        let o = StdCommand::new(env!("CARGO_BIN_EXE_oxsh"))
            .arg(OsStr::from_bytes(bad_opt))
            .arg("--init")
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(2),
            "opt={bad_opt:?} stderr={}",
            text(&o.stderr)
        );
        assert!(
            text(&o.stderr).contains("unknown option:"),
            "opt={bad_opt:?} stderr={}",
            text(&o.stderr)
        );
        assert!(
            !home.path().join(".oxshrc").exists(),
            "side effect on opt={bad_opt:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_dash_c_script_fails_closed_with_exit_2() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::{Command as StdCommand, Stdio};

    let home = tempfile::tempdir().unwrap();
    for args in [
        vec![OsStr::new("-c"), OsStr::from_bytes(b"caf\xe9")],
        vec![
            OsStr::new("-c"),
            OsStr::new("--"),
            OsStr::from_bytes(b"caf\xe9"),
        ],
    ] {
        let o = StdCommand::new(env!("CARGO_BIN_EXE_oxsh"))
            .args(&args)
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(2),
            "args={args:?} stderr={}",
            text(&o.stderr)
        );
        assert!(
            text(&o.stderr).contains("not valid UTF-8"),
            "args={args:?} stderr={}",
            text(&o.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_operand_after_double_dash_exits_2_without_panic() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::{Command as StdCommand, Stdio};

    let home = tempfile::tempdir().unwrap();
    let o = StdCommand::new(env!("CARGO_BIN_EXE_oxsh"))
        .arg("--")
        .arg(OsStr::from_bytes(b"caf\xe9"))
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2), "stderr: {}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("script files are not supported (use -c)"),
        "stderr: {}",
        text(&o.stderr)
    );
}

#[cfg(unix)]
#[test]
fn non_utf8_argv0_does_not_panic() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Command as StdCommand, Stdio};

    let home = tempfile::tempdir().unwrap();
    let o = StdCommand::new(env!("CARGO_BIN_EXE_oxsh"))
        .arg0(OsStr::from_bytes(b"-ox\xffsh"))
        .args(["-c", "echo argv0-ok"])
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "argv0-ok\n");
}
