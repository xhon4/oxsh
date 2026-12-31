//! Issue #35: unimplemented or malformed braced parameters fail explicitly.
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
        fs::write(dir.path().join("victim"), "keep").unwrap();
        Fixture { dir }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::cargo_bin("oxsh").unwrap();
        c.current_dir(self.dir.path())
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home"))
            .env("SHELL", env!("CARGO_BIN_EXE_oxsh"))
            .env_remove("U35")
            .env_remove("DIR")
            .env("é", "unicode")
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

    fn assert_untouched(&self, script: &str) {
        assert_eq!(
            fs::read_to_string(self.dir.path().join("victim")).unwrap(),
            "keep",
            "{script}"
        );
        let entries: Vec<_> = fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "home" && n != "victim")
            .collect();
        assert!(entries.is_empty(), "{script}: unexpected files {entries:?}");
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn refused(f: &Fixture, script: &str) -> String {
    let o = f.run(script);
    let err = text(&o.stderr);
    assert_eq!(
        o.status.code(),
        Some(1),
        "{script}\nstdout: {}\nstderr: {err}",
        text(&o.stdout)
    );
    assert!(
        err.contains("oxsh: unsupported or malformed parameter expansion"),
        "{script}\nstderr: {err}"
    );
    err
}

const BAD: &[&str] = &[
    "${X%/}",
    "${X%%/}",
    "${X#a}",
    "${X##a}",
    "${#X}",
    "${!X}",
    "${X:=d}",
    "${X=d}",
    "${X:0:3}",
    "${X-d}",
    "${X:?msg}",
    "${X?msg}",
    "${X:+w}",
    "${X+w}",
    "${X/a/b}",
    "${X//a/b}",
    "${X^^}",
    "${X,,}",
    "${X:u}",
    "${X[1]}",
    "${(U)X}",
    "${}",
    "${ X}",
    "${1abc}",
    "${?x}",
    "${$$}",
    "${${X}}",
    "${$(touch sub)}",
    "${#X:-d}",
    "${!X:-d}",
    "${:-d}",
    "${##}",
    "${X::}",
    "${X;y}",
];

#[test]
fn every_unsupported_form_is_refused_before_the_command_runs() {
    for state in ["X=abc/", "X=", "unset X"] {
        for bad in BAD {
            for form in [bad.to_string(), format!("\"pre{bad}post\"")] {
                let f = Fixture::new();
                let script = format!("{state}; touch marker {form}; touch after");
                refused(&f, &script);
                f.assert_untouched(&script);
            }
        }
    }
}

#[test]
fn rm_repro_preserves_the_file_and_runs_no_following_command() {
    let f = Fixture::new();
    refused(&f, "unset DIR; /bin/echo rm -rf ${DIR%/}/x");
    let o = f.run("unset DIR; /bin/echo rm -rf ${DIR%/}/x");
    assert!(!text(&o.stdout).contains("rm -rf"));
    refused(&f, "unset DIR; rm -rf ./${DIR%/}victim");
    refused(&f, "rm -rf ./${DIR%/}victim && touch marker");
    refused(&f, "rm -rf ./${DIR%/}victim || touch marker");
    refused(&f, "rm -rf ./${DIR%/}victim; touch marker");
    f.assert_untouched("rm repro");
}

#[test]
fn unsupported_forms_are_refused_in_every_expansion_context() {
    let cases = [
        "X=abc; Y=${X%/}; touch marker",
        "X=abc; Y=\"${X%/}\"; touch marker",
        "X=abc; Y=${X%/} touch marker",
        "X=abc; Y=$(touch sub) touch marker ${X%/}",
        "X=abc; export Y=${X%/}; touch marker",
        "X=abc; ${X%/} touch marker",
        "X=abc; touch marker > victim ${X%/}",
        "X=abc; touch marker > ${X%/}newfile",
        "X=abc; touch marker < ${X%/}victim",
        "X=abc; touch marker >> victim ${#X}",
        "X=abc; touch marker $(touch sub) > victim ${X%/}",
        "X=abc; touch marker | cat ${X%/}",
        "X=abc; touch one | touch marker > victim | cat ${X%/}",
        "X=abc; alias a='touch marker ${X%/}'; a",
        "X=abc; for i in 1 2; do touch marker ${X%/}; done; touch after",
        "X=abc; if touch marker ${#X}; then touch after; else touch after2; fi",
        "X=abc; while touch marker ${X%/}; do touch after; done; touch after2",
        "X=abc; /bin/echo $(touch sub) ${X%/}",
        "X=abc; /bin/echo ${U35:-$(touch sub)${X%/}}",
        "X=abc; /bin/echo ${U35:-\"${X#a}\"}; touch marker",
        "X=abc; /bin/echo ${X:+$(touch sub)}; touch marker",
        "X=abc; /bin/echo hi <<< ${X%/}; touch marker",
        "X=abc; /bin/echo ${X%/\\}still}; touch marker",
    ];
    for c in cases {
        let f = Fixture::new();
        refused(&f, c);
        f.assert_untouched(c);
    }
}

#[test]
fn literal_and_escaped_forms_remain_literal() {
    let f = Fixture::new();
    let cases = [
        ("/bin/echo '${X%/}'", "${X%/}\n"),
        ("/bin/echo \\${X%/}", "${X%/}\n"),
        ("/bin/echo \"\\${X%/}\"", "${X%/}\n"),
        ("/bin/echo 'a'\"b\"'${#X}'", "ab${#X}\n"),
        ("V='${X%/}'; /bin/echo $V ${V}", "${X%/} ${X%/}\n"),
        ("/bin/echo ${U35:-'${X%/}'}", "${X%/}\n"),
        ("/bin/echo ${U35:-\\${X%/}}", "${X%/}\n"),
        ("/bin/echo '${X'", "${X\n"),
        ("/bin/echo $", "$\n"),
        ("Y='${X%/}'; /bin/echo $Y", "${X%/}\n"),
        ("alias a='/bin/echo ${X%/}'; /bin/echo defined", "defined\n"),
    ];
    for (script, want) in cases {
        let o = f.run(script);
        assert_eq!(o.status.code(), Some(0), "{script}: {}", text(&o.stderr));
        assert_eq!(text(&o.stdout), want, "{script}");
        assert_eq!(text(&o.stderr), "", "{script}");
    }

    let o = f.run("/bin/echo \\\\${X%/}");
    assert_eq!(o.status.code(), Some(1));

    let o = f.run("/usr/bin/printf '[%s]\\n' $${X} $${X%/} \"$${#X}\"");
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<_> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    for (line, suffix) in lines.iter().zip(["{X}]", "{X%/}]", "{#X}]"]) {
        let pid = line
            .strip_prefix('[')
            .unwrap()
            .strip_suffix(suffix)
            .unwrap();
        assert!(
            !pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit()),
            "{out}"
        );
    }

    for script in ["/bin/echo ${X", "/bin/echo ${X%/", "/bin/echo \"${X\""] {
        let o = f.run(&format!("touch marker; {script}"));
        assert_eq!(o.status.code(), Some(2), "{script}: {}", text(&o.stderr));
        assert!(
            text(&o.stderr).contains("syntax error"),
            "{}",
            text(&o.stderr)
        );
    }
    f.assert_untouched("literal forms");
}

#[test]
fn supported_parameters_and_lazy_defaults_are_unchanged() {
    let f = Fixture::new();
    let script = concat!(
        "X=abc; E=; _a=under; unicode=uni; ",
        "/usr/bin/printf '[%s]' ${X} \"${X}\" ${U35} ${E} ${_a} ${é} ",
        "${X:-d} ${U35:-d} ${E:-d} ${U35:-} ${U35:-${X}} ",
        "\"${X:-${X%/}}\" ${X:-$(touch marker)} ${X:-${#X}} ",
        "${U35:-${E:-${X}}}; ",
        "Y=${X}-${U35:-z}; /bin/echo $Y"
    );
    let o = f.run(script);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout),
        "[abc][abc][][][under][unicode][abc][d][d][][abc][abc][abc][abc][abc]abc-z\n"
    );

    let o = f.run("false; /usr/bin/printf '[%s]' ${?}; ");
    assert_eq!(text(&o.stdout), "[1]");

    let o = f.run("/usr/bin/printf '[%s]' ${0} ${1} ${10} ${#} ${$} ${!} ${@} ${*} ${-}");
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "[]".repeat(9));

    // Unselected branches and skipped chains do not expand anything.
    let o = f.run(
        "if false; then touch ${X%/}; fi; if true; then /bin/echo ok; else /bin/echo ${X%/}; fi",
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "ok\n");
    f.assert_untouched("supported forms");
}

#[test]
fn errors_inside_oxsh_command_substitutions_are_reported() {
    let f = Fixture::new();
    for script in [
        "/bin/echo $(touch marker ${X%/})",
        "/bin/echo \"$(touch marker ${#X})\"",
        "/bin/echo `touch marker ${X%/}`",
    ] {
        let o = f.run(script);
        assert!(
            text(&o.stderr).contains("oxsh: unsupported or malformed parameter expansion"),
            "{script}: {}",
            text(&o.stderr)
        );
        f.assert_untouched(script);
    }
}

#[test]
fn diagnostic_escapes_control_characters_and_is_bounded() {
    let f = Fixture::new();
    let script = "/bin/echo ${X%\u{1b}[31m".to_string() + &"a".repeat(1000) + "}";
    let err = refused(&f, &script);
    assert!(!err.contains('\u{1b}'), "{err:?}");
    assert!(err.len() < 600, "diagnostic length {}", err.len());
}

#[test]
fn for_lists_refuse_active_unsupported_forms_but_keep_literals() {
    for list in ["a ${X%/} b", "\"${#X}\"", "${U35:-${X:-}} ${${X}}"] {
        let f = Fixture::new();
        let script = format!("for i in {list}; do touch marker; done; touch after");
        refused(&f, &script);
        f.assert_untouched(&script);
    }
    let f = Fixture::new();
    let o =
        f.run("X=1; for i in '${X%/}' \\${X%/} $${X} ${X} ${X:-${X%/}}; do /bin/echo \"$i\"; done");
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let pid_line = text(&o.stdout);
    assert_eq!(pid_line, "'${X%/}'\n\\${X%/}\n$${X}\n${X}\n${X:-${X%/}}\n");
}

#[test]
fn environment_prefix_still_controls_lazy_defaults() {
    let f = Fixture::new();
    let o = f.run("U35=set /bin/echo ${U35:-${X%/}}");
    // Shell-local variables take precedence over the environment; an unset
    // local variable falls back to the temporary environment.
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "set\n");
}

/// Round 2 (B1): every leading environment prefix is skipped before the
/// command word is resolved as an alias, and every prefix word is checked,
/// before the first prefix value is evaluated.
#[test]
fn prefixes_before_an_alias_are_not_evaluated_when_the_command_is_refused() {
    let cases = [
        // 1, 2 and 3 prefixes, alias command word.
        "alias boom='/bin/echo ${X%/}'; A=$(touch m1) boom; touch after",
        "alias boom='/bin/echo ${X%/}'; A=$(touch m1) B=1 boom; touch after",
        "alias boom='/bin/echo ${X%/}'; A=$(touch m1) B=1 C=2 boom; touch after",
        // 1, 2 and 3 prefixes, direct command word.
        "A=$(touch m1) /bin/echo ${X%/}; touch after",
        "A=$(touch m1) B=1 /bin/echo ${X%/}; touch after",
        "A=$(touch m1) B=1 C=2 /bin/echo ${X%/}; touch after",
        // A redirect inside the alias body.
        "alias boom='/bin/echo hi > ${X%/}'; A=$(touch m1) boom; touch after",
        "alias boom='/bin/echo hi > ${X%/}'; A=$(touch m1) B=1 boom; touch after",
        "alias boom='> ${X%/}'; A=$(touch m1) B=1 C=2 boom; touch after",
        // A command substitution in the second (or third) prefix.
        "alias boom='/bin/echo ${X%/}'; A=1 B=$(touch m2) boom; touch after",
        "alias boom='/bin/echo ${X%/}'; A=$(touch m1) B=$(touch m2) boom; touch after",
        "alias boom='/bin/echo ${X%/}'; A=$(touch m1) B=1 C=$(touch m3) boom; touch after",
        "A=1 B=$(touch m2) /bin/echo ${X%/}; touch after",
        // An unsupported form in a later prefix word.
        "alias boom='/bin/echo hi'; A=$(touch m1) B=${Y%/} boom; touch after",
        "A=$(touch m1) B=1 C=${Y%/} /bin/echo hi; touch after",
        // Nested aliases, pipelines, chains, loop and branch bodies.
        "alias b2=boom; alias boom='/bin/echo ${X%/}'; A=$(touch m1) B=1 b2; touch after",
        "alias boom='B=1 /bin/echo ${X%/}'; A=$(touch m1) boom; touch after",
        "alias boom='/bin/echo ${X%/}'; A=$(touch m1) B=1 boom | cat; touch after",
        "alias boom='/bin/echo ${X%/}'; true && A=$(touch m1) B=1 boom; touch after",
        "alias boom='/bin/echo ${X%/}'; false || A=$(touch m1) B=1 boom; touch after",
        "alias boom='/bin/echo ${X%/}'; for i in 1; do A=$(touch m1) B=1 boom; done; touch after",
        "alias boom='/bin/echo ${X%/}'; if true; then A=$(touch m1) B=1 boom; fi; touch after",
        "alias boom='/bin/echo ${X%/}'; while A=$(touch m1) B=1 boom; do break; done; touch after",
        // Builtins and redirect-only commands.
        "alias boom='cd ${X%/}'; A=$(touch m1) B=1 boom; touch after",
        "A=$(touch m1) B=1 > ${X%/}; touch after",
        "A=$(touch m1) B=1 C=2 >> ${X%/}; touch after",
    ];
    for c in cases {
        let f = Fixture::new();
        refused(&f, c);
        f.assert_untouched(c);
    }
}

/// Round 2: D5 skipped only one prefix, so a builtin with a redirect after
/// two or more prefixes ran the earlier prefix substitutions first.
#[test]
fn prefixes_before_a_redirected_builtin_are_not_evaluated() {
    for c in [
        "A=$(touch m1) cd > victim; touch after",
        "A=$(touch m1) B=1 cd > victim; touch after",
        "A=$(touch m1) B=1 C=2 cd > victim; touch after",
        "alias boom='cd'; A=$(touch m1) B=1 boom > victim; touch after",
        "A=1 B=$(touch m2) cd > victim; touch after",
    ] {
        let f = Fixture::new();
        let o = f.run(c);
        assert_eq!(o.status.code(), Some(1), "{c}: {}", text(&o.stderr));
        assert!(
            text(&o.stderr).contains("not supported for builtins yet"),
            "{c}: {}",
            text(&o.stderr)
        );
        f.assert_untouched(c);
    }
}

/// Round 2: valid commands with several prefixes keep working.
#[test]
fn several_prefixes_before_valid_commands_still_apply() {
    let f = Fixture::new();
    let o = f.run("alias boom='/bin/echo $A$B$C'; A=1 B=2 boom; A=1 B=2 C=3 boom");
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "12\n123\n");
    let o = f.run("A=1 B=2; /bin/echo $B");
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "2\n");
    let o = f.run("X=set; A=1 B=2 /bin/echo ${X:-${X%/}} ${X}");
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "set set\n");
}

/// Round 3 (Advocate r2 B1): the D5 pre-refusal before env prefixes must look
/// only at the first argument. A non-literal command word (`$CMD`, `${...}`,
/// `$(...)`) or an operator kept as text (`&`) is not skipped in favour of a
/// later literal argument that happens to be a builtin name. Expected rc,
/// stdout and stderr are those of main (f4db71e).
#[test]
fn non_literal_command_words_after_prefixes_are_not_refused_as_builtins() {
    let cases: &[(&str, i32, &str, &str)] = &[
        ("CMD=/bin/echo; A=1 $CMD cd | cat", 0, "cd\n", ""),
        (
            "BIN=/bin; A=1 $BIN/echo exit > out; /bin/cat out",
            0,
            "exit\n",
            "",
        ),
        ("A=1 /bin/${X:-echo} read | cat", 0, "read\n", ""),
        ("CMD=/bin/echo; ARG=-n; A=1 $CMD $ARG cd | cat", 0, "cd", ""),
        (
            "CMD=/bin/echo; alias run=\"\\$CMD cd\"; A=1 run | cat",
            0,
            "cd\n",
            "",
        ),
        (
            "A=1 & cd > out",
            127,
            "",
            "oxsh: &: No such file or directory (os error 2)\n",
        ),
        // Further variants from the same review.
        ("CMD=/bin/echo; A=1 \"$CMD\" cd | cat", 0, "cd\n", ""),
        ("A=1 $(/bin/echo /bin/echo) cd | cat", 0, "cd\n", ""),
        (
            "CMD=/bin/echo; A=1 B=2 $CMD exit > out; /bin/cat out",
            0,
            "exit\n",
            "",
        ),
        (
            "unset U; A=1 $U cd > out",
            127,
            "",
            "oxsh: : No such file or directory (os error 2)\n",
        ),
        (
            "A=1 > out $CMD cd",
            127,
            "",
            "oxsh: : No such file or directory (os error 2)\n",
        ),
    ];
    for (c, rc, stdout, stderr) in cases {
        let f = Fixture::new();
        let o = f.run(c);
        assert_eq!(o.status.code(), Some(*rc), "{c}: {}", text(&o.stderr));
        assert_eq!(text(&o.stdout), *stdout, "{c}");
        assert_eq!(text(&o.stderr), *stderr, "{c}");
    }
}

/// Round 3: literal builtin command words after prefixes are still refused
/// before the prefixes run, including after a leading redirect or a
/// builtin alias.
#[test]
fn literal_redirected_builtins_after_prefixes_are_still_refused() {
    for c in [
        "A=$(touch m1) cd > victim",
        "A=$(touch m1) B=1 > victim cd",
        "A=$(touch m1) B=1 cd | cat",
        "alias boom=cd; A=$(touch m1) B=1 boom > victim",
        "A=$(touch m1) exit > victim",
    ] {
        let f = Fixture::new();
        let o = f.run(c);
        assert_eq!(o.status.code(), Some(1), "{c}: {}", text(&o.stderr));
        assert!(
            text(&o.stderr).contains("not supported for builtins yet"),
            "{c}: {}",
            text(&o.stderr)
        );
        f.assert_untouched(c);
    }
}
