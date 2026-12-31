//! Issue #34: POSIX pipeline negation (`!` as a reserved word in command position).
#![cfg(unix)]

use assert_cmd::Command;
use std::fs;
use std::process::Output;
use std::time::Duration;

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("home")).unwrap();
        fs::write(dir.path().join("a.txt"), "keep\n").unwrap();
        Fixture { dir }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::cargo_bin("oxsh").unwrap();
        c.current_dir(self.dir.path())
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home"))
            .env("SHELL", env!("CARGO_BIN_EXE_oxsh"))
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .timeout(Duration::from_secs(10));
        c
    }

    fn run(&self, script: &str) -> Output {
        self.cmd()
            .args(["-c", script])
            .write_stdin("")
            .output()
            .unwrap()
    }

    fn exists(&self, name: &str) -> bool {
        self.dir.path().join(name).exists()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn issue_34_if_bang_false_takes_then_branch_and_keeps_file() {
    let f = Fixture::new();
    let o = f.run("if ! /bin/false; then /bin/echo SAFE; else rm -v a.txt; fi");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "SAFE\n");
    assert!(f.exists("a.txt"), "a.txt must not be deleted");
}

#[test]
fn if_bang_true_takes_else_branch() {
    let f = Fixture::new();
    let o = f.run("if ! /bin/true; then rm -v a.txt; else /bin/echo ELSE; fi");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "ELSE\n");
    assert!(f.exists("a.txt"), "a.txt must not be deleted");
}

#[test]
fn elif_and_while_bang_conditions() {
    let f = Fixture::new();
    let o = f.run("if /bin/false; then touch M1; elif ! /bin/false; then touch M2; else touch M3; fi");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert!(!f.exists("M1"));
    assert!(f.exists("M2"));
    assert!(!f.exists("M3"));

    let f2 = Fixture::new();
    let o2 = f2.run("while ! test -f flag; do touch flag; /bin/echo ITER; done");
    assert_eq!(o2.status.code(), Some(0), "stderr: {}", text(&o2.stderr));
    assert_eq!(text(&o2.stdout), "ITER\n");
    assert!(f2.exists("flag"));
}

#[test]
fn bang_exit_status_and_dollar_question() {
    let f = Fixture::new();
    let cases = [
        ("! /bin/false", 0, ""),
        ("! /bin/true", 1, ""),
        ("! /bin/sh -c 'exit 42'", 0, ""),
        ("! /bin/nonexistent_cmd_i34_xyz", 0, ""),
        ("! /bin/false; /bin/echo $?", 0, "0\n"),
        ("! /bin/true; /bin/echo $?", 0, "1\n"),
        ("! /bin/sh -c 'exit 7'; /bin/echo $?", 0, "0\n"),
    ];
    for (script, want_rc, want_out) in cases {
        let o = f.run(script);
        assert_eq!(
            o.status.code(),
            Some(want_rc),
            "{script}: stdout={:?} stderr={:?}",
            text(&o.stdout),
            text(&o.stderr)
        );
        assert_eq!(text(&o.stdout), want_out, "{script}");
    }
}

#[test]
fn bang_in_and_or_lists_and_pipelines() {
    let f = Fixture::new();
    let o = f.run("! /bin/false && touch M1");
    assert_eq!(o.status.code(), Some(0));
    assert!(f.exists("M1"));

    let o = f.run("! /bin/true && touch M2");
    assert_eq!(o.status.code(), Some(1));
    assert!(!f.exists("M2"));

    let o = f.run("! /bin/true || touch M3");
    assert_eq!(o.status.code(), Some(0));
    assert!(f.exists("M3"));

    let o = f.run("! /bin/false || touch M4");
    assert_eq!(o.status.code(), Some(0));
    assert!(!f.exists("M4"));

    // Pipeline negation inverts the exit status of the entire pipeline.
    let o = f.run("! /bin/true | /bin/false");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));

    let o = f.run("! /bin/false | /bin/true");
    assert_eq!(o.status.code(), Some(1), "stderr: {}", text(&o.stderr));

    let o = f.run("! /bin/true | /bin/false && touch M5");
    assert_eq!(o.status.code(), Some(0));
    assert!(f.exists("M5"));
}

#[test]
fn bang_before_compound_commands_and_assignments() {
    let f = Fixture::new();
    let o = f.run("! if /bin/false; then /bin/true; fi");
    assert_eq!(o.status.code(), Some(1));

    let o = f.run("! if /bin/true; then /bin/false; fi");
    assert_eq!(o.status.code(), Some(0));

    let o = f.run("! for i in 1; do /bin/false; done");
    assert_eq!(o.status.code(), Some(0));

    let o = f.run("! A=1");
    assert_eq!(o.status.code(), Some(1));

    let o = f.run("! A=1; /bin/echo $A");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(text(&o.stdout), "1\n");

    let o = f.run(r#"! A=hello /bin/sh -c 'test "$A" = hello'"#);
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn bang_does_not_invert_exit_or_refusals() {
    let f = Fixture::new();
    assert_eq!(f.run("! exit 0").status.code(), Some(0));
    assert_eq!(f.run("! exit 5").status.code(), Some(5));

    // Static D5 refusal: rc 1, nothing runs.
    let o = f.run("! cd /tmp > out.txt; touch M1");
    assert_eq!(o.status.code(), Some(1), "stderr: {}", text(&o.stderr));
    assert!(!f.exists("out.txt"));
    assert!(!f.exists("M1"));

    // Runtime D5 refusal: rc 1, rest of line does not run.
    let o = f.run("CMD=cd; ! $CMD /tmp > out2.txt; touch M2");
    assert_eq!(o.status.code(), Some(1), "stderr: {}", text(&o.stderr));
    assert!(!f.exists("M2"));

    // Unsupported parameter expansion refusal (#35): rc 1, not inverted to 0.
    let o = f.run("! /bin/echo ${X#a}; touch M3");
    assert_eq!(o.status.code(), Some(1), "stderr: {}", text(&o.stderr));
    assert!(!f.exists("M3"));

    // Refusal inside negated if condition must still stop (never take then/else).
    let o = f.run("if ! /bin/echo ${X#a}; then touch T; else touch E; fi");
    assert_eq!(o.status.code(), Some(1), "stderr: {}", text(&o.stderr));
    assert!(!f.exists("T"));
    assert!(!f.exists("E"));
}

#[test]
fn bang_syntax_errors_run_nothing_and_exit_2() {
    let bad_scripts = [
        "!",
        "!; touch M",
        "! && touch M",
        "! || touch M",
        "! | touch M",
        "! &",
        "! ! /bin/true; touch M",
        "! ! ! /bin/false; touch M",
        "if !; then touch M; fi",
        "if ! then touch M; fi",
        "while !; do touch M; done",
        "while ! do touch M; done",
        "/bin/true | ! /bin/false; touch M",
        "/bin/true | !; touch M",
        "touch M; !",
        "! if /bin/true; then /bin/true; fi > M",
    ];
    for script in bad_scripts {
        let f = Fixture::new();
        let o = f.run(script);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{script}: expected rc 2, got {:?}\nstdout={:?}\nstderr={:?}",
            o.status.code(),
            text(&o.stdout),
            text(&o.stderr)
        );
        assert!(
            text(&o.stderr).contains("syntax error"),
            "{script}: stderr={:?}",
            text(&o.stderr)
        );
        assert!(!f.exists("M"), "{script}: marker M must not be created");
    }
}

#[test]
fn non_keyword_bang_positions_and_quoting() {
    let f = Fixture::new();

    // No space: !true is a single command word, not negation.
    assert_eq!(f.run("!true").status.code(), Some(127));

    // Quoted / escaped / expanded ! is not the reserved word (I1).
    assert_eq!(f.run("'!' /bin/false").status.code(), Some(127));
    assert_eq!(f.run(r#""!" /bin/false"#).status.code(), Some(127));
    assert_eq!(f.run(r"\! /bin/false").status.code(), Some(127));
    assert_eq!(f.run("X='!'; $X /bin/false").status.code(), Some(127));

    // ! as an argument.
    let o = f.run("/bin/echo !");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(text(&o.stdout), "!\n");

    let o = f.run("test ! -f nonexistent && /bin/echo OK");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(text(&o.stdout), "OK\n");

    let o = f.run("[ ! -f nonexistent ] && /bin/echo OK");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(text(&o.stdout), "OK\n");

    // Negated glob [!a]* still works.
    let o = f.run("touch afile bfile; /bin/echo [!a]*file");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(text(&o.stdout), "bfile\n");
}

/// A real zsh: `OXSH_TEST_ZSH`, else `zsh` on this process's PATH.
/// Mirrors `tests/import_zsh.rs::real_zsh`: if `OXSH_TEST_ZSH` is set, a
/// missing binary fails rather than silently skipping.
fn real_zsh() -> Option<std::path::PathBuf> {
    if let Some(z) = std::env::var_os("OXSH_TEST_ZSH") {
        let z = std::path::PathBuf::from(z);
        assert!(z.is_file(), "OXSH_TEST_ZSH={} is not a file", z.display());
        return Some(z);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("zsh"))
        .find(|c| c.is_file())
}

fn real_dash() -> Option<std::path::PathBuf> {
    let fixed = std::path::PathBuf::from("/usr/bin/dash");
    if fixed.is_file() {
        return Some(fixed);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("dash"))
        .find(|c| c.is_file())
}

#[test]
fn b1_zero_body_compounds_and_empty_expansion_reset_status() {
    let f = Fixture::new();

    // Round 2 B1 repros: preceding /bin/false must not be inverted by !.
    let negated_else_cases = [
        "/bin/false; if ! if /bin/false; then /bin/echo A; fi; then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/false; if ! while /bin/false; do /bin/echo A; done; then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/false; if ! for i in; do /bin/echo $i; done; then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/false; if ! $(/bin/true); then /bin/echo THEN; else /bin/echo ELSE; fi",
    ];
    for script in negated_else_cases {
        let o = f.run(script);
        assert_eq!(o.status.code(), Some(0), "{script}: stderr={}", text(&o.stderr));
        assert_eq!(text(&o.stdout), "ELSE\n", "wrong branch for: {script}");
    }

    // Global POSIX $? semantics (without !): zero-body compound / empty expansion => 0.
    let plain_zero_cases = [
        "/bin/false; if /bin/false; then /bin/echo A; fi; /bin/echo $?",
        "/bin/false; while /bin/false; do /bin/echo A; done; /bin/echo $?",
        "/bin/false; for i in; do /bin/echo $i; done; /bin/echo $?",
        "/bin/false; $(/bin/true); /bin/echo $?",
    ];
    for script in plain_zero_cases {
        let o = f.run(script);
        assert_eq!(o.status.code(), Some(0), "{script}: stderr={}", text(&o.stderr));
        assert_eq!(text(&o.stdout), "0\n", "expected $?=0 for: {script}");
    }

    // A while loop with >= 1 iteration must still preserve the last body's exit code
    // (not overwrite it with 0 when the condition later turns false).
    let f2 = Fixture::new();
    let o = f2.run("while ! test -f RAN; do touch RAN; /bin/false; done; /bin/echo $?");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(text(&o.stdout), "1\n");

    let f3 = Fixture::new();
    let o = f3.run("! while ! test -f RAN; do touch RAN; /bin/false; done; /bin/echo $?");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(text(&o.stdout), "0\n");
}

#[test]
fn r3_empty_expansion_takes_last_command_substitution_status() {
    let f = Fixture::new();

    // Advocate r2 B-r2-1: a failing command substitution in a command that
    // expands to nothing must not be reset to 0 (POSIX 2.9.1).
    let o = f.run("/bin/false; $(/bin/false) && touch OK_PATH");
    assert_eq!(o.status.code(), Some(1), "stderr={}", text(&o.stderr));
    assert!(!f.exists("OK_PATH"), "OK_PATH must not be created");

    let f = Fixture::new();
    let o = f.run(
        "/bin/false; $(/bin/false); if [ $? -eq 0 ]; then touch OK_PATH; else touch ERR_PATH; fi",
    );
    assert_eq!(o.status.code(), Some(0), "stderr={}", text(&o.stderr));
    assert!(!f.exists("OK_PATH"));
    assert!(f.exists("ERR_PATH"));

    let status_cases = [
        ("/bin/false; $(/bin/false); /bin/echo st=$?", "st=1\n"),
        ("/bin/true; $(/bin/false); /bin/echo st=$?", "st=1\n"),
        ("/bin/false; $(/bin/true); /bin/echo st=$?", "st=0\n"),
        ("/bin/false; $(exit 42); /bin/echo st=$?", "st=42\n"),
        ("/bin/false; $(/nonexistent_cmd_xyz); /bin/echo st=$?", "st=127\n"),
        // The last substitution performed decides.
        ("/bin/false; $(/bin/true) $(/bin/false); /bin/echo st=$?", "st=1\n"),
        ("/bin/false; $(/bin/false) $(/bin/true); /bin/echo st=$?", "st=0\n"),
        ("/bin/false; $(/bin/true; /bin/false); /bin/echo st=$?", "st=1\n"),
        ("/bin/false; `/bin/false`; /bin/echo st=$?", "st=1\n"),
        // Assignment prefixes: zsh and dash expand the words first and the
        // prefixes afterwards, so a prefix substitution is the last one.
        ("/bin/true; A=$(/bin/false) $(/bin/echo); /bin/echo st=$?", "st=1\n"),
        ("A=$(/bin/false) $(/bin/true); /bin/echo st=$?", "st=1\n"),
        (
            "A=$(/bin/true) B=$(/bin/false) $(/bin/echo); /bin/echo st=$?",
            "st=1\n",
        ),
        ("/bin/false; A=$(/bin/true) $(/bin/false); /bin/echo st=$?", "st=0\n"),
        ("/bin/false; A=1 $(/bin/false); /bin/echo st=$?", "st=1\n"),
        // Under `!`, the inverted value comes from the substitution status.
        ("/bin/false; ! $(/bin/false); /bin/echo st=$?", "st=0\n"),
        ("/bin/false; ! $(/bin/true); /bin/echo st=$?", "st=1\n"),
        ("/bin/true; ! $(/bin/false); /bin/echo st=$?", "st=0\n"),
        // Round 2 compound resets stay in place.
        (
            "/bin/false; if /bin/false; then /bin/echo A; fi; /bin/echo st=$?",
            "st=0\n",
        ),
        (
            "/bin/false; while /bin/false; do /bin/echo A; done; /bin/echo st=$?",
            "st=0\n",
        ),
        (
            "/bin/false; for i in; do /bin/echo $i; done; /bin/echo st=$?",
            "st=0\n",
        ),
    ];
    for (script, want) in status_cases {
        let f = Fixture::new();
        let o = f.run(script);
        assert_eq!(
            o.status.code(),
            Some(0),
            "{script}: stderr={}",
            text(&o.stderr)
        );
        assert_eq!(text(&o.stdout), want, "wrong status for: {script}");
    }

    // A background empty command reports the launch status 0.
    let f = Fixture::new();
    let o = f.run("/bin/false; $(/bin/false) &");
    assert_eq!(o.status.code(), Some(0), "stderr={}", text(&o.stderr));

    let branch_cases = [
        (
            "/bin/false; if ! $(/bin/false); then /bin/echo THEN; else /bin/echo ELSE; fi",
            "THEN\n",
        ),
        (
            "/bin/true; if ! $(/bin/false); then /bin/echo THEN; else /bin/echo ELSE; fi",
            "THEN\n",
        ),
        (
            "/bin/false; if ! $(/bin/true); then /bin/echo THEN; else /bin/echo ELSE; fi",
            "ELSE\n",
        ),
        (
            "/bin/false; if $(/bin/false); then /bin/echo T; else /bin/echo E; fi",
            "E\n",
        ),
        ("/bin/false; $(/bin/false) || /bin/echo OR", "OR\n"),
        (
            "/bin/false; while $(/bin/false); do /bin/echo T; done; /bin/echo st=$?",
            "st=0\n",
        ),
    ];
    for (script, want) in branch_cases {
        let f = Fixture::new();
        let o = f.run(script);
        assert_eq!(text(&o.stdout), want, "wrong branch for: {script}");
    }
}

#[test]
fn b2_negated_background_is_syntax_error_and_runs_nothing() {
    let bad_bg_cases = [
        "! /bin/false &",
        "! /bin/true &",
        "! touch M &",
        "if ! touch M &; then touch A; else touch B; fi",
        "if ! /bin/false &; then /bin/echo A; else /bin/echo B; fi",
        "! /bin/true | touch M &",
        "! touch M & | /bin/cat",
        "touch M; ! /bin/false &",
        "! touch M & touch N",
    ];
    for script in bad_bg_cases {
        let f = Fixture::new();
        let o = f.run(script);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{script}: expected rc 2, got {:?}\nstdout={:?}\nstderr={:?}",
            o.status.code(),
            text(&o.stdout),
            text(&o.stderr)
        );
        assert!(
            text(&o.stderr).contains("syntax error"),
            "{script}: stderr={:?}",
            text(&o.stderr)
        );
        assert!(text(&o.stdout).is_empty(), "{script}: stdout={:?}", text(&o.stdout));
        // Give any accidental background job a moment? No — parse fails before exec,
        // so no child is ever spawned. Still check all markers.
        assert!(!f.exists("M"), "{script}: marker M must not be created");
        assert!(!f.exists("N"), "{script}: marker N must not be created");
        assert!(!f.exists("A"), "{script}: marker A must not be created");
        assert!(!f.exists("B"), "{script}: marker B must not be created");
    }

    // Quoted '&' inside ! is a literal argument, not background.
    let f = Fixture::new();
    let o = f.run("! /bin/echo '&'");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(text(&o.stdout), "&\n");

    // Plain background without ! stays accepted.
    let f = Fixture::new();
    let o = f.run("/bin/true &");
    assert_eq!(o.status.code(), Some(0));
}

#[test]
fn differential_against_zsh_and_dash() {
    let zsh = real_zsh();
    if zsh.is_none() {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
    }
    let dash = real_dash();
    if dash.is_none() {
        eprintln!("skipped: no dash");
    }

    let cases = [
        "if ! /bin/false; then /bin/echo SAFE; else /bin/echo BAD; fi",
        "if ! /bin/true; then /bin/echo BAD; else /bin/echo SAFE; fi",
        "if /bin/false; then /bin/echo A; elif ! /bin/false; then /bin/echo B; else /bin/echo C; fi",
        "! /bin/false",
        "! /bin/true",
        "! /bin/sh -c 'exit 42'",
        "! /bin/false; /bin/echo $?",
        "! /bin/true; /bin/echo $?",
        "! /bin/false && /bin/echo OK",
        "! /bin/true || /bin/echo FALLBACK",
        "! /bin/true | /bin/false",
        "! /bin/false | /bin/true",
        "! exit 0",
        "! exit 5",
        "! A=1; /bin/echo $A",
        "! A=1",
        "/bin/echo !",
        "test ! -f nonexistent && /bin/echo OK",
        "[ ! -f nonexistent ] && /bin/echo OK",
        "! if /bin/false; then /bin/true; fi",
        "! for i in 1; do /bin/false; done",
        // Round 2 B1: zero-body compounds and empty expansions after /bin/false
        "/bin/false; if ! if /bin/false; then /bin/echo A; fi; then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/false; if ! while /bin/false; do /bin/echo A; done; then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/false; if ! for i in; do /bin/echo $i; done; then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/false; if ! $(/bin/true); then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/false; if /bin/false; then /bin/echo A; fi; /bin/echo $?",
        "/bin/false; while /bin/false; do /bin/echo A; done; /bin/echo $?",
        "/bin/false; for i in; do /bin/echo $i; done; /bin/echo $?",
        "/bin/false; $(/bin/true); /bin/echo $?",
        // Round 3: empty expansion takes the last command substitution status.
        "/bin/false; $(/bin/false); /bin/echo st=$?",
        "/bin/true; $(/bin/false); /bin/echo st=$?",
        "/bin/false; $(/bin/false) && /bin/echo AND",
        "/bin/false; $(/bin/false) || /bin/echo OR",
        "/bin/false; $(/bin/false); if [ $? -eq 0 ]; then /bin/echo OK_PATH; else /bin/echo ERR_PATH; fi",
        "/bin/false; if ! $(/bin/false); then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/true; if ! $(/bin/false); then /bin/echo THEN; else /bin/echo ELSE; fi",
        "/bin/false; ! $(/bin/false); /bin/echo st=$?",
        "/bin/false; $(exit 42); /bin/echo st=$?",
        "/bin/false; $(/bin/true) $(/bin/false); /bin/echo st=$?",
        "/bin/false; $(/bin/false) $(/bin/true); /bin/echo st=$?",
        "/bin/false; `/bin/false`; /bin/echo st=$?",
        "/bin/true; A=$(/bin/false) $(/bin/echo); /bin/echo st=$?",
        "A=$(/bin/false) $(/bin/true); /bin/echo st=$?",
        "/bin/false; if $(/bin/false); then /bin/echo T; else /bin/echo E; fi",
    ];

    for script in cases {
        let f = Fixture::new();
        let ox = f.run(script);
        let ox_rc = ox.status.code();
        let ox_out = text(&ox.stdout);

        if let Some(ref z) = zsh {
            let zout = std::process::Command::new(z)
                .args(["-f", "-c", script])
                .current_dir(f.dir.path())
                .output()
                .unwrap();
            assert_eq!(
                (ox_rc, ox_out.as_str()),
                (zout.status.code(), text(&zout.stdout).as_str()),
                "mismatch vs zsh for: {script}"
            );
        }
        if let Some(ref d) = dash {
            let dout = std::process::Command::new(d)
                .args(["-c", script])
                .current_dir(f.dir.path())
                .output()
                .unwrap();
            assert_eq!(
                (ox_rc, ox_out.as_str()),
                (dout.status.code(), text(&dout.stdout).as_str()),
                "mismatch vs dash for: {script}"
            );
        }
    }

    // Syntax-error cases rejected by oxsh (rc 2), dash (rc 2), and zsh (rc 1).
    let both_reject = [
        "! ! /bin/true",
        "! ! ! /bin/false",
        "/bin/true | ! /bin/false",
        "/bin/true | !",
        "! | /bin/true",
    ];
    for script in both_reject {
        let f = Fixture::new();
        let ox = f.run(script);
        assert_eq!(ox.status.code(), Some(2), "oxsh rc for: {script}");
        assert!(text(&ox.stdout).is_empty(), "oxsh stdout for: {script}");

        if let Some(ref z) = zsh {
            let zout = std::process::Command::new(z)
                .args(["-f", "-c", script])
                .current_dir(f.dir.path())
                .output()
                .unwrap();
            assert_ne!(zout.status.code(), Some(0), "zsh should reject: {script}");
            assert!(text(&zout.stdout).is_empty(), "zsh stdout for: {script}");
        }
        if let Some(ref d) = dash {
            let dout = std::process::Command::new(d)
                .args(["-c", script])
                .current_dir(f.dir.path())
                .output()
                .unwrap();
            assert_eq!(dout.status.code(), Some(2), "dash rc for: {script}");
            assert!(text(&dout.stdout).is_empty(), "dash stdout for: {script}");
        }
    }

    // Bare ! before ; / || / then: oxsh fails closed with rc 2 matching POSIX/dash
    // (zsh 5.9.2 treats bare ! as status 1 and continues).
    let dash_reject = [
        "!; /bin/echo AFTER",
        "! || /bin/echo AFTER",
        "if !; then /bin/echo THEN; fi",
    ];
    for script in dash_reject {
        let f = Fixture::new();
        let ox = f.run(script);
        assert_eq!(ox.status.code(), Some(2), "oxsh rc for: {script}");
        assert!(text(&ox.stdout).is_empty(), "oxsh stdout for: {script}");

        if let Some(ref d) = dash {
            let dout = std::process::Command::new(d)
                .args(["-c", script])
                .current_dir(f.dir.path())
                .output()
                .unwrap();
            assert_eq!(dout.status.code(), Some(2), "dash rc for: {script}");
            assert!(text(&dout.stdout).is_empty(), "dash stdout for: {script}");
        }
    }
}

#[test]
fn bang_never_inverts_arith_unsupported_refusal() {
    // B-r3-1: ArithUnsupported returns Flow::Stop so ! never inverts rc 1 -> 0
    // and no guarded branch runs.
    let cases = [
        "! /bin/echo $((1+1)) && touch DANGER",
        "! /bin/echo $((1+1)) || touch DANGER",
        "! /bin/echo $((1+1)); touch DANGER",
        "if ! /bin/echo $((1+1)); then touch DANGER; else /bin/echo SAFE; fi",
        "while ! /bin/echo $((1+1)); do touch DANGER; exit 0; done",
        // Non-! fail-closed consistency: refused condition is never false.
        "/bin/echo $((1+1)) || touch DANGER",
        "if /bin/echo $((1+1)); then /bin/echo THEN; else touch DANGER; fi",
    ];
    for script in cases {
        let f = Fixture::new();
        let o = f.run(script);
        assert_eq!(
            o.status.code(),
            Some(1),
            "rc for {script}: stderr={}",
            text(&o.stderr)
        );
        assert!(text(&o.stdout).is_empty(), "stdout for {script}");
        assert!(
            text(&o.stderr).contains("arithmetic expansion not supported yet"),
            "stderr for {script}: {}",
            text(&o.stderr)
        );
        assert!(!f.exists("DANGER"), "DANGER must not exist for: {script}");
    }
}

#[test]
fn bang_refuses_background_alias_after_resolution() {
    // B-r3-2 part 1: post-alias & under ! is refused with rc 2 and Flow::Stop,
    // matching parse-time `! cmd &`, and before any env-prefix substitution runs.
    let cases = [
        "alias mybg='/bin/false &'; ! mybg; touch DANGER",
        "alias mybg='/bin/false &'; ! mybg && touch DANGER",
        "alias mybg='/bin/false &'; ! mybg || touch DANGER",
        "alias mybg='/bin/false &'; if ! mybg; then touch DANGER; else /bin/echo ELSE; fi",
        "alias mybg='/bin/false &'; while ! mybg; do touch DANGER; exit 0; done",
        "alias mybg='/bin/false &'; ! A=1 mybg && touch DANGER",
        "alias mybg='/bin/false &'; ! A=$(touch SIDE) mybg && touch DANGER",
        "alias a='b'; alias b='/bin/false &'; ! a && touch DANGER",
        "alias mybg='echo hi &'; ! mybg && touch DANGER",
        "alias mybg='/bin/true | /bin/false &'; ! mybg && touch DANGER",
    ];
    for script in cases {
        let f = Fixture::new();
        let o = f.run(script);
        assert_eq!(
            o.status.code(),
            Some(2),
            "rc for {script}: stderr={}",
            text(&o.stderr)
        );
        assert!(text(&o.stdout).is_empty(), "stdout for {script}");
        assert!(
            text(&o.stderr).contains("background `&` in negated pipeline is not supported"),
            "stderr for {script}: {}",
            text(&o.stderr)
        );
        assert!(!f.exists("DANGER"), "DANGER must not exist for: {script}");
        assert!(!f.exists("SIDE"), "SIDE must not exist for: {script}");
    }

    // Preloaded alias via ~/.oxshrc is also refused under !.
    let f_rc = Fixture::new();
    fs::write(
        f_rc.dir.path().join("home/.oxshrc"),
        "[aliases]\nmybg = \"/bin/false &\"\n",
    )
    .unwrap();
    let o_rc = f_rc.run("if ! mybg; then touch DANGER; else /bin/echo ELSE; fi");
    assert_eq!(o_rc.status.code(), Some(2), "stderr: {}", text(&o_rc.stderr));
    assert!(text(&o_rc.stdout).is_empty());
    assert!(!f_rc.exists("DANGER"));

    // Quoted & in an alias is a literal argument, NOT a background operator.
    let f_q = Fixture::new();
    let o_q = f_q.run("alias qbg='/bin/echo \"&\"'; ! qbg");
    assert_eq!(o_q.status.code(), Some(1), "stderr: {}", text(&o_q.stderr));
    assert_eq!(text(&o_q.stdout), "&\n");

    // Background job inside a compound statement body under ! is allowed
    // (the & is inside the if-body list, not on the negated simple pipeline).
    let f_if = Fixture::new();
    let o_if = f_if.run("! if /bin/true; then /bin/false &; fi");
    assert_eq!(o_if.status.code(), Some(1), "stderr: {}", text(&o_if.stderr));
}

#[test]
fn bang_never_inverts_alias_error_refusals() {
    // B-r3-2 part 2: alias command-list refusal (rc 1) and alias syntax error
    // (rc 2) return Flow::Stop, preserve their exit codes in conditions, and
    // run nothing in env-prefixes or guarded branches.
    let list_cases = [
        "alias c='/bin/true; /bin/true'; ! c && touch DANGER",
        "alias c='/bin/true; /bin/true'; ! c || touch DANGER",
        "alias c='/bin/true; /bin/true'; if ! c; then touch DANGER; else /bin/echo ELSE; fi",
        "alias c='/bin/true; /bin/true'; ! A=$(touch SIDE) c && touch DANGER",
    ];
    for script in list_cases {
        let f = Fixture::new();
        let o = f.run(script);
        assert_eq!(
            o.status.code(),
            Some(1),
            "rc for {script}: stderr={}",
            text(&o.stderr)
        );
        assert!(text(&o.stdout).is_empty(), "stdout for {script}");
        assert!(
            text(&o.stderr).contains("command lists in aliases are not supported yet"),
            "stderr for {script}: {}",
            text(&o.stderr)
        );
        assert!(!f.exists("DANGER"), "DANGER must not exist for: {script}");
        assert!(!f.exists("SIDE"), "SIDE must not exist for: {script}");
    }

    let syn_cases = [
        "alias g='/bin/echo \"x'; ! g && touch DANGER",
        "alias g='/bin/echo \"x'; if ! g; then touch DANGER; else /bin/echo ELSE; fi",
        "alias g='/bin/echo \"x'; ! A=$(touch SIDE) g && touch DANGER",
    ];
    for script in syn_cases {
        let f = Fixture::new();
        let o = f.run(script);
        assert_eq!(
            o.status.code(),
            Some(2),
            "rc for {script}: stderr={}",
            text(&o.stderr)
        );
        assert!(text(&o.stdout).is_empty(), "stdout for {script}");
        assert!(
            text(&o.stderr).contains("syntax error"),
            "stderr for {script}: {}",
            text(&o.stderr)
        );
        assert!(!f.exists("DANGER"), "DANGER must not exist for: {script}");
        assert!(!f.exists("SIDE"), "SIDE must not exist for: {script}");
    }
}

#[test]
fn bang_never_inverts_while_max_iterations_refusal() {
    // Audit item: while loop exceeding OXSH_MAX_ITERATIONS returns Flow::Stop
    // (rc 1) so ! never inverts a runaway-loop cap into success.
    let cases = [
        "! while /bin/true; do :; done && touch DANGER",
        "! while /bin/true; do :; done || touch DANGER",
        "if ! while /bin/true; do :; done; then touch DANGER; else /bin/echo ELSE; fi",
    ];
    for script in cases {
        let f = Fixture::new();
        let o = f
            .cmd()
            .env("OXSH_MAX_ITERATIONS", "3")
            .args(["-c", script])
            .write_stdin("")
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(1),
            "rc for {script}: stderr={}",
            text(&o.stderr)
        );
        assert!(text(&o.stdout).is_empty(), "stdout for {script}");
        assert!(
            text(&o.stderr).contains("while loop exceeded 3 iterations"),
            "stderr for {script}: {}",
            text(&o.stderr)
        );
        assert!(!f.exists("DANGER"), "DANGER must not exist for: {script}");
    }
}

#[test]
fn bang_inverts_posix_ambiguous_redirect_like_dash() {
    // Audit item: ExpandError::Ambiguous (D4) is a standard POSIX redirection
    // error, NOT an oxsh-unsupported-feature refusal, so it stays Flow::Next
    // and ! inverts it from rc 1 to rc 0 (matching dash).
    let f = Fixture::new();
    let o = f.run("! /bin/echo hi > $(printf 'p q') && /bin/echo INVERTED");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "INVERTED\n");
    assert!(text(&o.stderr).contains("ambiguous redirect"));

    // Differential check against dash on a POSIX redirection error under !.
    if std::path::Path::new("/bin/dash").exists() {
        let f2 = Fixture::new();
        let script = "! /bin/echo hi > /nonexistent_dir_i34/f && /bin/echo INVERTED";
        let ox = f2.run(script);
        let dout = std::process::Command::new("/bin/dash")
            .args(["-c", script])
            .current_dir(f2.dir.path())
            .output()
            .unwrap();
        assert_eq!(ox.status.code(), Some(0), "oxsh stderr: {}", text(&ox.stderr));
        assert_eq!(dout.status.code(), Some(0), "dash stderr: {}", text(&dout.stderr));
        assert_eq!(text(&ox.stdout), "INVERTED\n");
        assert_eq!(text(&dout.stdout), "INVERTED\n");
    }
}
