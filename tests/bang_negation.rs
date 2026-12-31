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

#[test]
fn differential_against_zsh_and_dash() {
    let zsh = std::env::var("OXSH_TEST_ZSH").ok();
    let dash = std::path::Path::new("/usr/bin/dash")
        .exists()
        .then(|| "/usr/bin/dash".to_string());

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
}
