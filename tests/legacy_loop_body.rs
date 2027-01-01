//! Issue #40: legacy no-semicolon loop/if bodies must refuse inner chain
//! operators (`;`, `&&`, `||`), mixed strict/legacy delimiters, and nested
//! compound statements (rc 2, nothing runs).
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
        fs::write(dir.path().join("a.txt"), "keep-a
").unwrap();
        fs::write(dir.path().join("b.txt"), "keep-b
").unwrap();
        Fixture { dir }
    }

    fn with_oxshrc(rc_content: &str) -> Self {
        let f = Self::new();
        fs::write(f.dir.path().join("home/.oxshrc"), rc_content).unwrap();
        f
    }

    fn cmd(&self) -> Command {
        let mut c = Command::cargo_bin("oxsh").unwrap();
        c.current_dir(self.dir.path())
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home"))
            .env("SHELL", env!("CARGO_BIN_EXE_oxsh"))
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("OXSH_MAX_ITERATIONS", "5")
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

fn assert_refused_syntax(script: &str) {
    let f = Fixture::new();
    let o = f.run(script);
    assert_eq!(
        o.status.code(),
        Some(2),
        "expected rc 2 for: {script}\nstdout: {}\nstderr: {}",
        text(&o.stdout),
        text(&o.stderr)
    );
    assert!(
        o.stdout.is_empty(),
        "expected empty stdout for: {script}\nstdout: {}",
        text(&o.stdout)
    );
    assert!(
        !o.stderr.is_empty(),
        "expected diagnostic on stderr for: {script}"
    );
    assert!(f.exists("a.txt"), "a.txt was deleted by: {script}");
    assert!(f.exists("b.txt"), "b.txt was deleted by: {script}");
    assert!(!f.exists("RAN"), "side-effect RAN created by: {script}");
}

#[test]
fn issue_40_exact_repro_refused_and_keeps_file() {
    assert_refused_syntax("for i in a.txt do echo $i; rm -f $i done");
}

#[test]
fn for_legacy_inner_chain_ops_and_mixed_delimiters_refused() {
    for script in [
        "for i in a.txt b.txt do echo $i; rm -f $i done",
        "for i in a.txt do echo $i && rm -f $i done",
        "for i in a.txt do false || rm -f $i done",
        "for i in a.txt do echo $i; rm -f $i; done",
        "for i in a.txt; do echo $i; rm -f $i done",
        "for i in a.txt do rm -f $i; done",
        "for i in a.txt; do rm -f $i done",
        "for i in a.txt do ; rm -f $i done",
        "for i in do echo $i; rm -f a.txt done",
        "touch RAN; for i in a.txt do echo $i; rm -f $i done",
    ] {
        assert_refused_syntax(script);
    }
}

#[test]
fn while_legacy_inner_chain_ops_and_mixed_delimiters_refused() {
    for script in [
        "while test -f a.txt do echo a; rm -f a.txt done",
        "while test -f a.txt do echo a && rm -f a.txt done",
        "while test -f a.txt do false || rm -f a.txt done",
        "while test -f a.txt; rm -f a.txt do echo a done",
        "while test -f a.txt && rm -f a.txt do echo a done",
        "while false || rm -f a.txt do echo a done",
        "while test -f a.txt; do echo a; rm -f a.txt done",
        "while test -f a.txt do echo a; rm -f a.txt; done",
        "while test -f a.txt; do rm -f a.txt done",
        "while test -f a.txt do rm -f a.txt; done",
        "while test -f a.txt do ; rm -f a.txt done",
        "touch RAN; while test -f a.txt do echo a; rm -f a.txt done",
    ] {
        assert_refused_syntax(script);
    }
}

#[test]
fn if_legacy_inner_chain_ops_refused() {
    for script in [
        "if true; then echo a; rm -f a.txt fi",
        "if true; then echo a && rm -f a.txt fi",
        "if true; then false || rm -f a.txt fi",
        "if false; then echo a; else echo b; rm -f a.txt fi",
        "if false; then echo a; elif true; then echo b; rm -f a.txt fi",
        "if true; then ; rm -f a.txt fi",
        "touch RAN; if true; then echo a; rm -f a.txt fi",
    ] {
        assert_refused_syntax(script);
    }
}

#[test]
fn nested_and_negated_legacy_forms_refused() {
    for script in [
        "for i in a.txt do for j in b do rm -f $i done done",
        "for i in a.txt do for j in b; do rm -f $i; done done",
        "for i in a.txt do if true; then rm -f $i; fi done",
        "for i in a.txt do ! if true; then rm -f $i; fi done",
        "if true; then for i in a.txt do echo $i; rm -f $i done; fi",
        "! for i in a.txt do echo $i; rm -f $i done",
        "! while test -f a.txt do echo a; rm -f a.txt done",
        "! if true; then echo a; rm -f a.txt fi",
        "if ! for i in a.txt do echo $i; rm -f $i done; then rm -f a.txt; fi",
    ] {
        assert_refused_syntax(script);
    }
}

#[test]
fn glued_keywords_and_malformed_legacy_forms_refused() {
    for script in [
        "for i in a.txt doecho $i done",
        "for i in a.txt do rm -f $i donex",
        "for i in do do rm -f a.txt done",
    ] {
        assert_refused_syntax(script);
    }
}

#[test]
fn aliases_cannot_smuggle_legacy_loop_deletion() {
    // 1. Alias containing ';' is refused by alias command-list check (rc 1).
    let f1 = Fixture::with_oxshrc(
        r#"[aliases]
bad = "for i in a.txt do echo $i; rm -f $i done"
"#,
    );
    let o1 = f1.run("bad");
    assert_eq!(o1.status.code(), Some(1), "stderr: {}", text(&o1.stderr));
    assert!(f1.exists("a.txt"));

    // 2. Alias expanding to 'for ...' without ';' is not a keyword (I1): rc 127.
    let f2 = Fixture::with_oxshrc(
        r#"[aliases]
foralias = "for i in a.txt do rm -f $i done"
"#,
    );
    let o2 = f2.run("foralias");
    assert_eq!(o2.status.code(), Some(127), "stderr: {}", text(&o2.stderr));
    assert!(f2.exists("a.txt"));

    // 3. Alias with ';' invoked inside a valid legacy loop body is refused (rc 1, Flow::Stop).
    let f3 = Fixture::with_oxshrc(
        r#"[aliases]
body = "echo hi; rm -f a.txt"
"#,
    );
    let o3 = f3.run("for i in a.txt do body done");
    assert_eq!(o3.status.code(), Some(1), "stderr: {}", text(&o3.stderr));
    assert!(f3.exists("a.txt"));

    // 4. Benign alias inside a refused legacy loop: whole line fails at parse time (rc 2).
    let f4 = Fixture::with_oxshrc(r#"[aliases]
myecho = "echo"
"#);
    let o4 = f4.run("for i in a.txt do myecho $i; rm -f $i done");
    assert_eq!(o4.status.code(), Some(2), "stderr: {}", text(&o4.stderr));
    assert!(f4.exists("a.txt"));
}

#[test]
fn valid_legacy_single_command_forms_and_quoted_keywords_keep_working() {
    let f = Fixture::new();

    let o = f.run("for i in 1 2 3 do echo $i done");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "1\n2\n3\n");

    let o = f.run("for i in 1 2 do /bin/echo $i | cat done");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "1\n2\n");

    let o = f.run("for i in a.txt do echo done done");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "done\n");

    let o = f.run("for i in a.txt do echo 'done' done");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "done\n");

    let o = f.run(r#"for i in a.txt do echo "do" done"#);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "do\n");

    let o = f.run("for i in a.txt do echo $idone done");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "\n");

    let o = f.run("! for i in 1 2 do echo $i done");
    assert_eq!(o.status.code(), Some(1), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "1\n2\n");

    let o = f.run("for i in 1 do ! /bin/false done");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));

    let o = f.run("if true; then echo yes fi");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "yes\n");

    let o = f.run("if ! false; then echo yes fi");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "yes\n");

    let o = f.run("if false; then echo a; else echo b fi");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "b\n");

    let f_while = Fixture::new();
    let o = f_while.run("while test -f a.txt do rm -f a.txt done");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert!(!f_while.exists("a.txt"));

    let f_while_bang = Fixture::new();
    let o = f_while_bang.run("while ! test -f flag do touch flag done");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", text(&o.stderr));
    assert!(f_while_bang.exists("flag"));
}

#[test]
fn strict_semicolon_forms_unaffected() {
    let f1 = Fixture::new();
    let o1 = f1.run("for i in a.txt; do echo $i; rm -f $i; done");
    assert_eq!(o1.status.code(), Some(0), "stderr: {}", text(&o1.stderr));
    assert_eq!(text(&o1.stdout), "a.txt\n");
    assert!(!f1.exists("a.txt"));
    assert!(f1.exists("b.txt"));

    let f2 = Fixture::new();
    let o2 = f2.run("while test -f a.txt; do echo a; rm -f a.txt; done");
    assert_eq!(o2.status.code(), Some(0), "stderr: {}", text(&o2.stderr));
    assert_eq!(text(&o2.stdout), "a\n");
    assert!(!f2.exists("a.txt"));

    let f3 = Fixture::new();
    let o3 = f3.run("if true; then echo a; rm -f a.txt; fi");
    assert_eq!(o3.status.code(), Some(0), "stderr: {}", text(&o3.stderr));
    assert_eq!(text(&o3.stdout), "a\n");
    assert!(!f3.exists("a.txt"));
}

#[test]
fn differential_against_dash_on_refused_and_strict_forms() {
    let dash = std::path::Path::new("/bin/dash");
    if !dash.exists() {
        eprintln!("skipped: no /bin/dash");
        return;
    }

    let cases = [
        "for i in a.txt do echo $i; rm -f $i done",
        "for i in a.txt do echo $i && rm -f $i done",
        "for i in a.txt do echo $i; rm -f $i; done",
        "for i in a.txt; do echo $i; rm -f $i done",
        "while test -f a.txt do echo a; rm -f a.txt done",
        "while test -f a.txt; rm -f a.txt do echo a done",
        "if true; then echo a; rm -f a.txt fi",
        "for i in a.txt; do echo $i; rm -f $i; done",
        "while test -f a.txt; do echo a; rm -f a.txt; done",
        "if true; then echo a; rm -f a.txt; fi",
    ];

    for script in cases {
        let f_ox = Fixture::new();
        let o_ox = f_ox.run(script);

        let f_dash = Fixture::new();
        let o_dash = std::process::Command::new(dash)
            .args(["-c", script])
            .current_dir(f_dash.dir.path())
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .output()
            .unwrap();

        assert_eq!(
            o_ox.status.code(),
            o_dash.status.code(),
            "rc mismatch vs dash for: {script}\noxsh stderr: {}\ndash stderr: {}",
            text(&o_ox.stderr),
            text(&o_dash.stderr)
        );
        assert_eq!(
            text(&o_ox.stdout),
            text(&o_dash.stdout),
            "stdout mismatch vs dash for: {script}"
        );
        assert_eq!(
            f_ox.exists("a.txt"),
            f_dash.exists("a.txt"),
            "a.txt existence mismatch vs dash for: {script}"
        );
    }
}

#[test]
fn differential_against_zsh_on_strict_and_non_shortloop_refusals() {
    let zsh = std::env::var_os("OXSH_TEST_ZSH")
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            let p = std::path::PathBuf::from("/usr/bin/zsh");
            p.exists().then_some(p)
        });
    let Some(zsh) = zsh else {
        eprintln!("skipped: no zsh");
        return;
    };

    // Strict forms: oxsh and zsh must agree on rc, stdout, and file effect.
    for script in [
        "for i in a.txt; do echo $i; rm -f $i; done",
        "while test -f a.txt; do echo a; rm -f a.txt; done",
        "if true; then echo a; rm -f a.txt; fi",
    ] {
        let f_ox = Fixture::new();
        let o_ox = f_ox.run(script);

        let f_zsh = Fixture::new();
        let o_zsh = std::process::Command::new(&zsh)
            .args(["-c", script])
            .current_dir(f_zsh.dir.path())
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .output()
            .unwrap();

        assert_eq!(o_ox.status.code(), o_zsh.status.code(), "strict rc mismatch vs zsh: {script}");
        assert_eq!(text(&o_ox.stdout), text(&o_zsh.stdout), "strict stdout mismatch vs zsh: {script}");
        assert_eq!(f_ox.exists("a.txt"), f_zsh.exists("a.txt"), "strict a.txt mismatch vs zsh: {script}");
    }

    // Refused forms where zsh also rejects (non-zero, keeps a.txt; zsh exits 1 on parse errors, oxsh exits 2).
    for script in [
        "for i in a.txt do echo $i && rm -f $i done",
        "for i in a.txt do echo $i; rm -f $i; done",
        "for i in a.txt; do echo $i; rm -f $i done",
        "if true; then echo a; rm -f a.txt fi",
    ] {
        let f_ox = Fixture::new();
        let o_ox = f_ox.run(script);

        let f_zsh = Fixture::new();
        let o_zsh = std::process::Command::new(&zsh)
            .args(["-c", script])
            .current_dir(f_zsh.dir.path())
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .output()
            .unwrap();

        assert_eq!(o_ox.status.code(), Some(2), "oxsh must exit 2: {script}");
        assert!(!o_zsh.status.success(), "zsh expected non-zero: {script}");
        assert!(f_ox.exists("a.txt"), "oxsh must keep a.txt: {script}");
        assert!(f_zsh.exists("a.txt"), "zsh keeps a.txt: {script}");
    }
}
