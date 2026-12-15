//! `oxsh --import-zsh` (PR-I5), end to end with a private HOME.
//!
//! The zshrc is only ever read as text: every test checks a marker that zsh
//! code in it would have created, and none may appear. Standard input is
//! `/dev/null` (not a terminal), so without `--write` nothing is written.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn home(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("oxsh-it-import-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn oxsh(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oxsh"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

const TARGET: &str = ".oxshrc-from-zsh.toml";

fn zshrc(home: &Path) -> PathBuf {
    let m = home.join("MARKER");
    let src = format!(
        "alias ll='ls -la'\n\
         export EDITOR=vim\n\
         export PATH=\"$HOME/bin:$PATH\"\n\
         setopt autocd\n\
         touch {m}\n\
         alias x=\"$(touch {m})\"\n\
         export Y=`touch {m}`\n\
         eval 'touch {m}'\n\
         source {m}.sh\n",
        m = m.display()
    );
    std::fs::write(home.join("MARKER.sh"), format!("touch {}\n", m.display())).unwrap();
    std::fs::write(home.join(".zshrc"), src).unwrap();
    m
}

#[test]
fn preview_writes_nothing_and_runs_nothing() {
    let h = home("preview");
    let marker = zshrc(&h);
    let o = oxsh(&h, &["--import-zsh"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{out}");
    assert!(out.contains("\"ll\" = \"ls -la\""), "{out}");
    assert!(out.contains("\"EDITOR\" = \"vim\""));
    assert!(out.contains("\"~/bin\""));
    assert!(out.contains("auto_cd = true"));
    assert!(out.contains("Nothing written"));
    assert!(!h.join(TARGET).exists());
    assert!(!h.join(".oxshrc").exists());
    assert!(!marker.exists(), "zsh code ran");
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn write_then_backup_then_load() {
    let h = home("write");
    let marker = zshrc(&h);
    let o = oxsh(&h, &["--import-zsh", "--write"]);
    assert_eq!(o.status.code(), Some(0));
    let first = std::fs::read_to_string(h.join(TARGET)).unwrap();
    let o = oxsh(&h, &["--write", "--import-zsh"]);
    assert_eq!(o.status.code(), Some(0));
    let backups: Vec<_> = std::fs::read_dir(&h)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".oxshrc-from-zsh.toml.bak.")
        })
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(std::fs::read_to_string(backups[0].path()).unwrap(), first);
    assert!(!marker.exists(), "zsh code ran");
    // the file works as an oxsh config
    std::fs::copy(h.join(TARGET), h.join(".oxshrc")).unwrap();
    let o = oxsh(&h, &["-c", "echo $EDITOR"]);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "vim");
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn bad_inputs_fail_closed_and_fast() {
    let h = home("bad");
    let started = Instant::now();
    // FIFO: refused without blocking
    let fifo = h.join("fifo");
    if Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .is_ok_and(|s| s.success())
    {
        let o = oxsh(&h, &["--import-zsh", "--from", fifo.to_str().unwrap()]);
        assert_eq!(o.status.code(), Some(1));
    }
    // too large
    let big = h.join("big");
    std::fs::write(&big, vec![b'#'; 2 << 20]).unwrap();
    let o = oxsh(
        &h,
        &["--import-zsh", "--write", "--from", big.to_str().unwrap()],
    );
    assert_eq!(o.status.code(), Some(1));
    // missing
    let o = oxsh(&h, &["--import-zsh", "--write"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(!h.join(TARGET).exists());
    // usage errors
    for bad in [
        &["--write"][..],
        &["--import-zsh", "--yes"],
        &["--import-zsh", "--from"],
    ] {
        assert_eq!(oxsh(&h, bad).status.code(), Some(2), "{bad:?}");
    }
    // a symlinked target is not followed
    std::fs::write(h.join(".zshrc"), "alias a=b\n").unwrap();
    std::fs::write(h.join("victim"), "keep").unwrap();
    std::os::unix::fs::symlink(h.join("victim"), h.join(TARGET)).unwrap();
    let o = oxsh(&h, &["--import-zsh", "--write"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(std::fs::read_to_string(h.join("victim")).unwrap(), "keep");
    assert!(started.elapsed() < Duration::from_secs(30));
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn from_reads_the_named_file_and_not_the_default() {
    let h = home("from");
    std::fs::write(h.join(".zshrc"), "alias fromdefault=1\n").unwrap();
    std::fs::write(h.join("other"), "alias fromother=1\n").unwrap();
    let o = oxsh(&h, &["--import-zsh", "--from", "other"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{out}");
    assert!(out.contains("\"fromother\" = \"1\""), "{out}");
    assert!(!out.contains("fromdefault"), "{out}");
    // an option-looking file name is data, and no .zshrc is needed
    std::fs::remove_file(h.join(".zshrc")).unwrap();
    std::fs::write(h.join("--init"), "alias dashed=1\n").unwrap();
    let o = oxsh(&h, &["--import-zsh", "--from", "--init", "--write"]);
    assert_eq!(o.status.code(), Some(0));
    let w = std::fs::read_to_string(h.join(TARGET)).unwrap();
    assert!(w.contains("\"dashed\" = \"1\""), "{w}");
    assert!(!h.join(".oxshrc").exists());
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn from_and_write_alone_name_the_missing_import_zsh() {
    let h = home("alone");
    for args in [&["--write"][..], &["--from", "x"][..]] {
        let o = oxsh(&h, args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("need --import-zsh"), "{args:?}: {err}");
    }
    assert!(!h.join(TARGET).exists());
    let _ = std::fs::remove_dir_all(&h);
}

/// Round 1 (PR #50): a function body on the line after its header is code that
/// only runs when the function is called, and a skipped later line that may
/// change a name drops the earlier value; both end to end, nothing is run.
#[test]
fn function_bodies_and_later_changes_are_not_imported() {
    let h = home("fnbody");
    std::fs::write(
        h.join(".zshrc"),
        "f()\nalias zz=b\nfunction g\nexport ZZ=1\nh()\nPATH=/zz:$PATH\n\
         alias gs='git status'\nunalias -a\nexport A=1\n(( A = 2 ))\nalias ok=ls\n",
    )
    .unwrap();
    let o = oxsh(&h, &["--import-zsh", "--write"]);
    assert_eq!(o.status.code(), Some(0));
    let w = std::fs::read_to_string(h.join(TARGET)).unwrap();
    assert!(w.contains("\"ok\" = \"ls\""), "{w}");
    for gone in ["\"zz\" =", "\"ZZ\" =", "\"/zz\"", "\"gs\" =", "\"A\" ="] {
        assert!(!w.contains(gone), "{gone}: {w}");
    }
    assert!(w.contains("alias gs: dropped, line 8 changes it"), "{w}");
    assert!(w.contains("| alias zz=b"), "{w}");
    let _ = std::fs::remove_dir_all(&h);
}

/// Standard output that cannot be written (a full disk) means the preview was
/// not seen: exit 1 and nothing written, even with `--write`.
#[cfg(target_os = "linux")]
#[test]
fn an_unwritable_standard_output_writes_nothing() {
    let h = home("devfull");
    std::fs::write(h.join(".zshrc"), "alias a=b\n").unwrap();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_oxsh"))
        .args(["--import-zsh", "--write"])
        .env_clear()
        .env("HOME", &h)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&h)
        .stdin(Stdio::null())
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("standard output"));
    assert!(!h.join(TARGET).exists());
    let _ = std::fs::remove_dir_all(&h);
}

/// `>/dev/null` discards the preview on purpose (install scripts do this):
/// `--write` still writes and the exit status is 0. A closed standard output
/// (`1>&-`) is reopened on /dev/null by the Rust runtime, so it behaves the same.
#[cfg(target_os = "linux")]
#[test]
fn standard_output_to_dev_null_still_writes() {
    use std::os::unix::process::CommandExt;
    for closed in [false, true] {
        let h = home(if closed { "closedout" } else { "devnull" });
        std::fs::write(h.join(".zshrc"), "alias a=b\n").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_oxsh"));
        cmd.args(["--import-zsh", "--write"])
            .env_clear()
            .env("HOME", &h)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&h)
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        if closed {
            // SAFETY: close(1) is async-signal-safe and runs in the child before exec.
            unsafe {
                cmd.pre_exec(|| {
                    unsafe extern "C" {
                        fn close(fd: i32) -> i32;
                    }
                    close(1);
                    Ok(())
                });
            }
        } else {
            cmd.stdout(Stdio::from(std::fs::File::create("/dev/null").unwrap()));
        }
        let o = cmd.output().unwrap();
        assert_eq!(o.status.code(), Some(0), "closed={closed}: {o:?}");
        assert!(h.join(TARGET).exists(), "closed={closed}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

/// I3: no input makes `--import-zsh` run forever. Function headers after a
/// `{` (and other odd headers) once looped; each input runs in its own process
/// and the test fails if one takes more than 5 seconds.
#[test]
fn odd_function_headers_never_hang() {
    let inputs: &[&str] = &[
        "{ f()\n}\n",
        "{ f()\nalias zz=b\n}\n",
        "{ f() { :; }\n}\n",
        "{ f g()\n}\n",
        "{ f g() { :; }\n}\n",
        "{\nf()\n}\nalias ok=ls\n",
        "( f()\n)\n",
        "} f()\n",
        "{ function f\n}\n",
        "{ f >x g()\n}\n",
        "f >x g()\nalias zz=b\nalias ok=ls\n",
        "f <(x) g()\nalias ok=ls\n",
        "function\n",
        "function {\n",
        "f ()\n",
        "()\n",
        "f (\n",
        "repeat\n",
        "repeat 3\n",
    ];
    for (n, src) in inputs.iter().enumerate() {
        let h = home(&format!("hang{n}"));
        let rc = h.join("z");
        std::fs::write(&rc, src).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_oxsh"))
            .args(["--import-zsh", "--from"])
            .arg(&rc)
            .env_clear()
            .env("HOME", &h)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&h)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break Some(s);
            }
            if start.elapsed() > Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let status = status.unwrap_or_else(|| panic!("hang (more than 5 s) on {src:?}"));
        assert_eq!(status.code(), Some(0), "{src:?}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

/// The body on the next line is never imported as top-level code, whatever
/// sits between the names and `()` (checked against zsh 5.9.2 by hand).
#[test]
fn function_headers_with_redirections_do_not_leak_the_body() {
    for (n, header) in [
        "f >x g()",
        "f 2>/dev/null g()",
        "f <x g()",
        "f >>x g()",
        "f >| x g()",
        "f <<<x g()",
        "f {v}>x g()",
        "f <>x g()",
        "f >x g h()",
        "f >x ()",
        "noglob f()",
        "f g h ()",
    ]
    .iter()
    .enumerate()
    {
        let h = home(&format!("leak{n}"));
        let rc = h.join("z");
        std::fs::write(&rc, format!("{header}\nalias zz=b\nalias ok=ls\n")).unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_oxsh"))
            .args(["--import-zsh", "--from"])
            .arg(&rc)
            .env_clear()
            .env("HOME", &h)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&h)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{header}");
        assert!(out.contains("\"ok\" = \"ls\""), "{header}: {out}");
        assert!(!out.contains("\"zz\" = "), "{header}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

#[test]
fn a_continuation_after_and_or_is_not_imported() {
    // (input, ok imported?) compared with zsh 5.9.2
    let cases: &[(&str, bool)] = &[
        ("false &&\nalias ok=ls\n", false),
        ("[[ -f /nonexistent ]] &&\n  alias ok=ls\n", false),
        ("true ||\nalias ok=ls\n", false),
        ("function f\nalias zz=b &&\nalias ok=ls\n", false),
        ("false &&\n\n# c\nalias ok=ls\n", false),
        ("f()\nalias zz=b &&\nalias ok=ls\n", false),
        ("f()\nalias zz=b ||\nalias ok=ls\n", false),
        ("f() ;\ntrue ||\nalias ok=ls\n", false),
        ("f() { :; } ||\nalias ok=ls\n", false),
        ("{ f() { :; } } ||\nalias ok=ls\n", false),
        ("false && f() { :; } &&\nalias ok=ls\n", false),
        ("echo hi && f() { :; } ||\nalias ok=ls\n", false),
        ("false &&\nf()\nalias zz=b &&\nalias ok=ls\n", false),
        ("false &&\nalias zz=b |\nalias ok=ls\n", false),
        ("true ||\nalias zz=b |&\nalias ok=ls\n", false),
        ("alias a1=b ||\nalias a2=c |\nalias ok=ls\n", false),
        ("f()\nrepeat 2\nalias zz=b &&\nalias ok=ls\n", false),
        ("{ f()\nalias zz=b\n}\nalias ok=ls\n", true),
        // a zsh parse error (`name()` without its body): stopped since round 7
        ("if true; then f()\nfi\nalias ok=ls\n", false),
    ];
    for (n, (src, want_ok)) in cases.iter().enumerate() {
        let h = home(&format!("cont{n}"));
        let rc = h.join("z");
        std::fs::write(&rc, src).unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_oxsh"))
            .args(["--import-zsh", "--from"])
            .arg(&rc)
            .env_clear()
            .env("HOME", &h)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&h)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{src:?}");
        assert_eq!(out.contains("\"ok\" = \"ls\""), *want_ok, "{src:?}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

#[test]
fn round7_backslash_blank_stray_ampersand_and_unfinished_blocks() {
    // (input, ok imported?) compared with zsh 5.9.2
    let cases: &[(&str, bool)] = &[
        ("false && \\\n\nalias ok=ls\n", false),
        ("false && \\\n# c\nalias ok=ls\n", false),
        ("false && \\\n\\\n\nalias ok=ls\n", false),
        ("false | \\\n\nalias ok=ls\n", false),
        ("false || \\\n\nalias ok=ls\n", false),
        ("alias a1=b\n&\nalias ok=ls\n", false),
        ("alias a1=b\n&|\nalias ok=ls\n", false),
        ("{\nalias zz=b |\n}\nalias ok=ls\n", false),
        ("if true; then f()\nfi\nalias ok=ls\n", false),
        ("{ f()\nalias zz=b\n}\nalias ok=ls\n", true),
        ("alias a1=b &\nalias ok=ls\n", true),
    ];
    for (n, (src, want_ok)) in cases.iter().enumerate() {
        let h = home(&format!("r7-{n}"));
        let rc = h.join("z");
        std::fs::write(&rc, src).unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_oxsh"))
            .args(["--import-zsh", "--from"])
            .arg(&rc)
            .env_clear()
            .env("HOME", &h)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&h)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{src:?}");
        assert_eq!(out.contains("\"ok\" = \"ls\""), *want_ok, "{src:?}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

#[test]
fn round9_allow_list_leading_operators_do_repeat_and_operators_after_headers() {
    // (input, ok imported?) compared with zsh 5.9.2
    let cases: &[(&str, bool)] = &[
        ("alias a1=b\n& 2>&1\nalias ok=ls\n", false),
        ("& >x\nalias ok=ls\n", false),
        ("& <x\nalias ok=ls\n", false),
        ("& <<EOF\nxx\nEOF\nalias ok=ls\n", false),
        ("& 2>/dev/null\nalias ok=ls\n", false),
        ("| &\nalias ok=ls\n", false),
        ("| &|\nalias ok=ls\n", false),
        ("| >x\nalias ok=ls\n", false),
        ("&& 2>&1\nalias ok=ls\n", false),
        ("|| >x\nalias ok=ls\n", false),
        ("while f()\ndo\n:\ndone\nalias ok=ls\n", false),
        ("while f(); do :; done\nalias ok=ls\n", false),
        ("until f()\ndo :\n:\ndone\nalias ok=ls\n", false),
        ("while\nf()\ndo :\ndone\nalias ok=ls\n", false),
        ("while alias zz=b |\ndo :\ndone\nalias ok=ls\n", false),
        ("repeat 2 f()\nalias ok=ls\n", false),
        ("repeat 2\nf()\nalias ok=ls\n", false),
        ("f() && :\nalias ok=ls\n", false),
        ("f() ||\nalias zz=b\nalias ok=ls\n", false),
        ("f() &&\nalias zz=b\nalias ok=ls\n", false),
        ("f() |\nalias zz=b\nalias ok=ls\n", false),
        ("f() &\nalias zz=b\nalias ok=ls\n", false),
        ("{ f() && :; }\nalias ok=ls\n", false),
        ("if true; then f() && :; fi\nalias ok=ls\n", false),
        ("for x in f(); do :; done\nalias ok=ls\n", false),
        ("f() coproc :\nalias ok=ls\n", false),
        // valid in zsh 5.9.2
        ("f() { :; }\nalias ok=ls\n", true),
        ("f()\nalias zz=b\nalias ok=ls\n", true),
        ("f(); alias zz=b\nalias ok=ls\n", true),
        ("function f { :; }\nalias ok=ls\n", true),
        ("function f && :\nalias ok=ls\n", true),
        ("{ f() { g() { :; }; } }\nalias ok=ls\n", true),
        (";\nalias ok=ls\n", true),
    ];
    for (n, (src, want_ok)) in cases.iter().enumerate() {
        let h = home(&format!("r9-{n}"));
        let rc = h.join("z");
        std::fs::write(&rc, src).unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_oxsh"))
            .args(["--import-zsh", "--from"])
            .arg(&rc)
            .env_clear()
            .env("HOME", &h)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&h)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{src:?}");
        assert_eq!(out.contains("\"ok\" = \"ls\""), *want_ok, "{src:?}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

#[test]
fn round9_operators_in_command_position_and_validator_test_gaps() {
    // (input, ok imported?) compared with zsh 5.9.2
    let cases: &[(&str, bool)] = &[
        ("alias a1=b; &\nalias ok=ls\n", false),
        ("alias a1=b & &\nalias ok=ls\n", false),
        ("alias a1=b &&&\nalias ok=ls\n", false),
        ("alias a1=b\n| &\nalias ok=ls\n", false),
        ("{ & }\nalias ok=ls\n", false),
        ("coproc &\nalias ok=ls\n", false),
        ("f() |\ncat\nalias ok=ls\n", false),
        ("alias a1=b\n&!\nalias ok=ls\n", false),
        ("{\nalias zz=b |&\n}\nalias ok=ls\n", false),
        ("if true; then\nf()\nthen :; fi\nalias ok=ls\n", false),
        ("foreach i (1)\nf()\nend\nalias ok=ls\n", false),
        ("case x in a) f()\n;&\nb) :;;\nesac\nalias ok=ls\n", false),
        ("alias a1=b &\nalias ok=ls\n", true),
        ("{ :; } &\nalias ok=ls\n", true),
        ("case x in a) f() { :; } ;; esac\nalias ok=ls\n", true),
    ];
    for (n, (src, want_ok)) in cases.iter().enumerate() {
        let h = home(&format!("r9b-{n}"));
        let rc = h.join("z");
        std::fs::write(&rc, src).unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_oxsh"))
            .args(["--import-zsh", "--from"])
            .arg(&rc)
            .env_clear()
            .env("HOME", &h)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&h)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{src:?}");
        assert_eq!(out.contains("\"ok\" = \"ls\""), *want_ok, "{src:?}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
    // the preview note of a continuation
    let h = home("r9b-note");
    let rc = h.join("z");
    std::fs::write(&rc, "false &&\nalias ok=ls\n").unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_oxsh"))
        .args(["--import-zsh", "--from"])
        .arg(&rc)
        .env_clear()
        .env("HOME", &h)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&h)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("; continues on line 2"), "{out}");
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round10_assignments_redirections_brace_substitutions_and_conditions() {
    // (input, ok imported?) compared with zsh 5.9.2
    let cases: &[(&str, bool)] = &[
        ("x=1 &\nalias ok=ls\n", false),
        ("x=1 &|\nalias ok=ls\n", false),
        ("a=1 b=2 &\nalias ok=ls\n", false),
        ("x=(1) &\nalias ok=ls\n", false),
        (">x &\nalias ok=ls\n", false),
        ("2>x &\nalias ok=ls\n", false),
        ("{ >x & }\nalias ok=ls\n", false),
        (">x & >y\nalias ok=ls\n", false),
        (">x & echo a\nalias ok=ls\n", false),
        ("<x &\nalias ok=ls\n", false),
        (">>x &\nalias ok=ls\n", false),
        ("2>/dev/null &\nalias ok=ls\n", false),
        ("{ f() <()\n}\nalias ok=ls\n", false),
        ("echo }\nalias ok=ls\n", false),
        ("echo hi; echo }\nalias ok=ls\n", false),
        ("echo } &\nalias ok=ls\n", false),
        ("echo } ;\nalias ok=ls\n", false),
        ("echo } }\nalias ok=ls\n", false),
        ("x=$(\n&\n)\nalias ok=ls\n", false),
        ("echo `\n&\n`\nalias ok=ls\n", false),
        ("x=$(\necho }\n)\nalias ok=ls\n", false),
        ("x=$(\n}\n)\nalias ok=ls\n", false),
        ("echo $(\nfi\n)\nalias ok=ls\n", false),
        ("x=$(\nfi\n)\nalias ok=ls\n", false),
        ("x=`\n}\n`\nalias ok=ls\n", false),
        ("x=\"${(\n)}\"\nalias ok=ls\n", false),
        ("if f()\n:\nfi\nalias ok=ls\n", false),
        ("while f()\n:\ndone\nalias ok=ls\n", false),
        ("until f()\n:\ndone\nalias ok=ls\n", false),
        ("if true; then\nelif f()\n:\nfi\nalias ok=ls\n", false),
        ("if f() { :; }\n:\nfi\nalias ok=ls\n", false),
        ("if function f\n:\nfi\nalias ok=ls\n", false),
        ("if noglob f()\n:\nfi\nalias ok=ls\n", false),
        ("if f g h ()\n:\nfi\nalias ok=ls\n", false),
        ("if f() >x\n:\nfi\nalias ok=ls\n", false),
        ("if f()\n{\n:\n}\nfi\nalias ok=ls\n", false),
        // valid in zsh 5.9.2
        (">x echo a &\nalias ok=ls\n", true),
        ("x=1 echo a &\nalias ok=ls\n", true),
        ("echo '}'\nalias ok=ls\n", true),
        ("{ echo }\nalias ok=ls\n", true),
        ("repeat 3 { alias zz=b }\nalias ok=ls\n", true),
        ("x=\"a\nb\"\nalias ok=ls\n", true),
        ("if true; then f()\n:\nfi\nalias ok=ls\n", true),
    ];
    for (n, (src, want_ok)) in cases.iter().enumerate() {
        let h = home(&format!("r10-{n}"));
        let rc = h.join("z");
        std::fs::write(&rc, src).unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_oxsh"))
            .args(["--import-zsh", "--from"])
            .arg(&rc)
            .env_clear()
            .env("HOME", &h)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&h)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{src:?}");
        assert_eq!(out.contains("\"ok\" = \"ls\""), *want_ok, "{src:?}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
}
