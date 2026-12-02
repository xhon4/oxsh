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

/// Debt B17 pin (validator N9): `--init`/`--init-force` anywhere in argv,
/// even as a `-c` script argument, writes the default config and the script
/// never runs. The corpus runner refuses these flags (rf-0184/0185 are
/// skipped), so this test pins the debt with HOME in a temporary directory
/// and checks that the write lands there.
#[cfg(unix)]
#[test]
fn init_flag_among_script_args_is_debt_b17() {
    for flag in ["--init", "--init-force"] {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        oxsh()
            .current_dir(work.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .args(["-c", "/usr/bin/printf '[%s]' \"$1\"", flag])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("Config written to:")
                    .and(predicate::str::contains("[").not()),
            );
        let rc = home.path().join(".oxshrc");
        assert!(rc.is_file(), "{flag}: the write must land in the temp HOME");
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 1, "{flag}");
        assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0, "{flag}");
    }
}
