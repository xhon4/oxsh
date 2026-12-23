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

// ── round 11: the zsh syntax check (spec v2.0) ────────────────────────────

fn oxsh_env(home: &Path, args: &[&std::ffi::OsStr], extra: &[(&str, &std::ffi::OsStr)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_oxsh"));
    c.args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(home)
        .stdin(Stdio::null());
    for (k, v) in extra {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn os<'a>(v: &'a [&'a str]) -> Vec<&'a std::ffi::OsStr> {
    v.iter().map(std::ffi::OsStr::new).collect()
}

/// A real zsh: `OXSH_TEST_ZSH`, else `zsh` on this process's PATH.
fn real_zsh() -> Option<PathBuf> {
    if let Some(z) = std::env::var_os("OXSH_TEST_ZSH") {
        let z = PathBuf::from(z);
        // OXSH_TEST_ZSH says a zsh is there: a missing binary is a failure,
        // not a silent skip
        assert!(z.is_file(), "OXSH_TEST_ZSH={} is not a file", z.display());
        return Some(z);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("zsh"))
        .find(|c| c.is_file())
}

fn fake_zsh(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

const R10_LEAKS: &[&str] = &[
    // B1: `}` attached to a word or in a context the built-in check misses
    "echo x}\n",
    "echo ${x}}\n",
    "echo ${x:-}}\n",
    "cat <<<}\n",
    "echo $}\n",
    "echo $(echo })\n",
    "echo `echo }`\n",
    "a=( } )\n",
    "a=(x})\n",
    "x=(\n}\n)\n",
    "{ echo x} ; }\n",
    "for i in 1; do echo x}; done\n",
    "case x in a) echo x};; esac\n",
    "( echo x} )\n",
    "function f() { echo x} }\n",
    // validator r10: `}` attached to a `${...}` expansion
    "echo ${x}}\n",
    // B2: a non-command word after an assignment, then `&`
    "x=1 ! &\n",
    "x=1 time &\n",
    "x=1 coproc &\n",
    "x=1 nocorrect &\n",
    "x=1 repeat 2 &\n",
    "x=1 do &\n",
    "x=1 [[ a ]] &\n",
    "x=1 (( 1 )) &\n",
    "x=1 ( : ) &\n",
    "1=2 &\n",
    "x[1]=(2) &\n",
    "if x=1 &\nthen :; fi\n",
    // B3: errors inside spans, as far as `zsh -n` reports them
    "echo $[\n&\n]\n",
    "echo ${\n}\n",
    "echo ${\n(j:,:)a}\n",
    "cat <<EOF\n$(\n&\n)\nEOF\n",
    "cat <<EOF\n$(echo\n})\nEOF\n",
];

#[test]
fn round11_oracle_stops_at_the_zsh_syntax_error_r10_repros() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    for (n, bad) in R10_LEAKS.iter().enumerate() {
        let h = home(&format!("r11-oracle-{n}"));
        let rc = h.join("z");
        std::fs::write(&rc, format!("alias before=1\n{bad}alias ok=ls\n")).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{bad:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{bad:?}: {out}");
        assert!(out.contains("\"before\" = \"1\""), "{bad:?}: {out}");
        // either the zsh check stopped here, or a built-in check stopped at
        // the same line or earlier
        assert!(
            out.contains("zsh reports a syntax error here") || out.contains("not read past line"),
            "{bad:?}: {out}"
        );
        // the check line names the reported line, or, when the stop was
        // moved before it (spec v2.3/v2.4), says "reports an error:" and
        // then the reported line
        assert!(
            out.contains("-n -f reports an error on line")
                || (out.contains("-n -f reports an error: ")
                    && out.contains("zsh reports it on line ")),
            "{bad:?}: {out}"
        );
        let _ = std::fs::remove_dir_all(&h);
    }
}

#[test]
fn round11_oracle_keeps_valid_files_and_quoted_heredocs() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    for (n, src) in [
        "alias ok=ls\nexport EDITOR=vim\n",
        "cat <<'EOF'\n$(\n&\n)\nEOF\nalias ok=ls\n",
        "echo '}'\nalias ok=ls\n",
        "x=1 cmd &\nalias ok=ls\n",
        "repeat 3 { alias zz=b }\nalias ok=ls\n",
    ]
    .iter()
    .enumerate()
    {
        let h = home(&format!("r11-valid-{n}"));
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
        assert!(out.contains("found no syntax error"), "{src:?}: {out}");
        assert!(!out.contains("not read past"), "{src:?}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

#[test]
fn round11_oracle_runs_nothing_from_the_zshrc() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r11-noexec");
    let m = h.join("MARKER");
    std::fs::write(h.join("s.sh"), format!("touch {}\n", m.display())).unwrap();
    std::fs::write(
        h.join("z"),
        format!(
            "$(touch {m})\n`touch {m}`\nprint hi > {m}\nsource {h}/s.sh\neval 'touch {m}'\nzmodload zsh/system\nautoload -Uz compinit\nexec touch {m}\nalias a='touch {m}'\na\nalias ok=ls\n",
            m = m.display(),
            h = h.display()
        ),
    )
    .unwrap();
    let o = oxsh_env(
        &h,
        &[
            std::ffi::OsStr::new("--import-zsh"),
            std::ffi::OsStr::new("--from"),
            std::ffi::OsStr::new("z"),
            std::ffi::OsStr::new("--zsh"),
            zsh.as_os_str(),
        ],
        &[],
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(!m.exists(), "the syntax check ran code: {out}");
    assert!(out.contains("\"ok\" = \"ls\""), "{out}");
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round11_fallback_when_the_zsh_check_cannot_be_done() {
    let h = home("r11-fallback");
    // a file the built-in checks import to the end
    std::fs::write(h.join("z"), "echo x}\nalias ok=ls\n").unwrap();
    let base = ["--import-zsh", "--from", "z"];
    // no zsh on PATH: an empty private directory, so an installed
    // /usr/bin/zsh (as in CI) cannot be found either
    let empty = h.join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();
    let o = oxsh_env(&h, &os(&base), &[("PATH", empty.as_os_str())]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("The zsh syntax check was not performed (zsh `zsh` was not found on PATH)"),
        "{out}"
    );
    // --no-zsh-check
    let mut a = base.to_vec();
    a.push("--no-zsh-check");
    let o = oxsh_env(&h, &os(&a), &[]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("not performed (disabled by --no-zsh-check)"),
        "{out}"
    );
    // missing --zsh
    let miss = h.join("no-such-zsh");
    let o = oxsh_env(
        &h,
        &[
            std::ffi::OsStr::new("--import-zsh"),
            std::ffi::OsStr::new("--from"),
            std::ffi::OsStr::new("z"),
            std::ffi::OsStr::new("--zsh"),
            miss.as_os_str(),
        ],
        &[],
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("is not an executable file"), "{out}");
    assert!(
        out.contains("\"ok\" = \"ls\""),
        "fallback keeps built-in result: {out}"
    );

    let with = |z: &Path| -> String {
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                z.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    // a fake zsh that hangs: timeout, not performed, built-in result kept
    let hang = fake_zsh(&h, "hang-zsh", "exec sleep 60");
    let t0 = Instant::now();
    let out = with(&hang);
    assert!(
        t0.elapsed() < Duration::from_secs(30),
        "timeout not enforced"
    );
    assert!(out.contains("did not finish within"), "{out}");
    assert!(out.contains("\"ok\" = \"ls\""), "{out}");
    // garbage, exit 0: not performed
    let g0 = fake_zsh(&h, "garbage0-zsh", "echo nonsense");
    let out = with(&g0);
    assert!(out.contains("not performed"), "{out}");
    assert!(out.contains("\"ok\" = \"ls\""), "{out}");
    // garbage, exit 1: fail closed, stop at line 1
    let g1 = fake_zsh(&h, "garbage1-zsh", "echo nonsense; exit 1");
    let out = with(&g1);
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(out.contains("not read past line 1"), "{out}");
    // exit 1 without a line number: fail closed
    let s1 = fake_zsh(&h, "silent1-zsh", "exit 1");
    let out = with(&s1);
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(out.contains("not read past line 1"), "{out}");
    // the environment variable names the zsh too
    let o = oxsh_env(&h, &os(&base), &[("OXSH_IMPORT_ZSH", s1.as_os_str())]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("not read past line 1"), "{out}");
    // odd file names: a colon and a newline in the name, with a real diagnostic
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round11_builtin_prefix_and_assignment_background_gaps() {
    // validator r10 test gap (prefixes_are_cmdword) and refuter r10 B2
    let cases: &[(&str, bool)] = &[
        ("time x=1 &\nalias ok=ls\n", false),
        ("time >x &\nalias ok=ls\n", false),
        ("! >x &\nalias ok=ls\n", false),
        ("x=1 ! &\nalias ok=ls\n", false),
        ("x=1 time &\nalias ok=ls\n", false),
        ("x=1 repeat 2 &\nalias ok=ls\n", false),
        ("x=1 do &\nalias ok=ls\n", false),
        ("x=1 [[ a ]] &\nalias ok=ls\n", false),
        ("x=1 (( 1 )) &\nalias ok=ls\n", false),
        ("x=1 ( : ) &\nalias ok=ls\n", false),
        ("1=2 &\nalias ok=ls\n", false),
        ("x[1]=(2) &\nalias ok=ls\n", false),
        ("x=1 cmd &\nalias ok=ls\n", true),
        ("time echo a &\nalias ok=ls\n", true),
    ];
    for (n, (src, want_ok)) in cases.iter().enumerate() {
        let h = home(&format!("r11-b2-{n}"));
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &os(&["--import-zsh", "--from", "z", "--no-zsh-check"]),
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(out.contains("\"ok\" = \"ls\""), *want_ok, "{src:?}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

#[test]
fn round11_oracle_with_odd_file_names() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    for (n, name) in ["a:b:3: c", "new\nline:1: x", "sp ace", "tab\there"]
        .iter()
        .enumerate()
    {
        let h = home(&format!("r11-names-{n}"));
        std::fs::write(h.join(name), "alias before=1\necho x}\nalias ok=ls\n").unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new(name),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(!out.contains("\"ok\" = \"ls\""), "{name:?}: {out}");
        assert!(out.contains("\"before\" = \"1\""), "{name:?}: {out}");
        assert!(
            out.contains("-n -f reports an error on line 2"),
            "{name:?}: {out}"
        );
        let _ = std::fs::remove_dir_all(&h);
    }
}

/// Known limitation of `zsh -n` (documented in spec v2.0): errors that zsh
/// only raises when it evaluates the line are not reported by the parse-only
/// run, so the oracle does not stop there. This test pins the current
/// behaviour; if a later change closes it, update the test and the docs.
#[test]
fn round11_oracle_does_not_see_evaluation_time_errors_limitation() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    for (n, src) in [
        "x=$((\n&\n))\nalias ok=ls\n",
        "x=\"${(f)\n}\"\nalias ok=ls\n",
        "cat <<-EOF\n`\n&\n`\n\tEOF\nalias ok=ls\n",
    ]
    .iter()
    .enumerate()
    {
        let h = home(&format!("r11-limit-{n}"));
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{src:?}: {out}");
        let _ = std::fs::remove_dir_all(&h);
    }
}

/// Validator r10 (1): `echo ${x}}` is a parse error that `zsh -n` reports.
/// `x="${(f)` / `}"` is a bad substitution that `zsh -n` does not report
/// (evaluation time); it is a documented limitation, pinned here.
#[test]
fn round11_validator_r10_attached_brace_and_assignment_substitution() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let run = |tag: &str, src: &str| -> String {
        let h = home(tag);
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        let _ = std::fs::remove_dir_all(&h);
        out
    };
    let out = run("r11-v10a", "echo ${x}}\nalias ok=ls\n");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(out.contains("reports an error on line 1"), "{out}");
    let out = run("r11-v10b", "x=\"${(f)\n}\"\nalias ok=ls\n");
    // limitation: not seen by `zsh -n`; update this assertion if that changes
    assert!(out.contains("found no syntax error"), "{out}");
}

// ── advocate r11 B1: a diagnostic with exit status 0 is not a syntax error ──

#[test]
fn round11_b1_fake_zsh_diagnostic_with_exit_zero_does_not_stop() {
    let h = home("r11-b1-fake");
    std::fs::write(
        h.join("z"),
        "alias before=1\nbindkey -e\nalias after=1\nalias ll='ls -l'\n",
    )
    .unwrap();
    let msg = "failed to load module zsh/zle: cannot open shared object file";
    let run = |z: &Path| -> String {
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                z.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    // diagnostic on stderr, exit 0: everything is imported, and the message
    // is shown as a note, not as a syntax error
    let z0 = fake_zsh(
        &h,
        "diag0-zsh",
        &format!("printf '%s\\n' \"$4:2: {msg}\" >&2; exit 0"),
    );
    let out = run(&z0);
    for want in [
        "\"before\" = \"1\"",
        "\"after\" = \"1\"",
        "\"ll\" = \"ls -l\"",
        "vi_mode = false",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
    assert!(!out.contains("not read past"), "{out}");
    assert!(!out.contains("syntax error here"), "{out}");
    assert!(out.contains("found no syntax error"), "{out}");
    assert!(out.contains("not a syntax error"), "{out}");
    // the same diagnostic, then a real error, exit 1: stop at the real error
    let z1 = fake_zsh(
        &h,
        "diag1-zsh",
        &format!(
            // like zsh, a prefix that ends before the error (fewer than 3 lines) parses cleanly
            "if [ \"$(wc -l < \"$4\")\" -lt 3 ]; then exit 0; fi\nprintf '%s\\n' \"$4:2: {msg}\" >&2; printf '%s\\n' \"$4:3: parse error near brace\" >&2; exit 1"
        ),
    );
    let out = run(&z1);
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"after\" = \"1\""), "{out}");
    assert!(out.contains("reports an error on line 3"), "{out}");
    // exit 1 with only the module notice: fail closed
    let z2 = fake_zsh(
        &h,
        "diag2-zsh",
        &format!("printf '%s\\n' \"$4:2: {msg}\" >&2; exit 1"),
    );
    let out = run(&z2);
    assert!(!out.contains("\"before\" = \"1\""), "{out}");
    assert!(out.contains("not read past line 1"), "{out}");
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round11_b1_real_zsh_bindkey_and_zstyle_keep_later_items() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let cases = [
        "alias before=1\nbindkey -e\nalias after=1\nalias ll='ls -l'\n",
        "bindkey -v\nalias ll='ls -l'\nexport EDITOR=vim\n",
        "alias before=1\nzstyle ':x' y z\nalias after=1\n",
        "alias before=1\nzle -l\nalias after=1\n",
        "alias before=1\nsched\nalias after=1\n",
        // a module notice before a real syntax error: stop at the syntax error
        "alias before=1\nbindkey -e\necho }\nalias after=1\n",
    ];
    for (n, src) in cases.iter().enumerate() {
        let h = home(&format!("r11-b1-real-{n}"));
        std::fs::write(h.join("z"), src).unwrap();
        let run = |extra: &[&std::ffi::OsStr]| -> String {
            let mut args: Vec<&std::ffi::OsStr> = os(&["--import-zsh", "--from", "z"]);
            args.extend_from_slice(extra);
            let o = oxsh_env(&h, &args, &[]);
            assert_eq!(o.status.code(), Some(0));
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        let with = run(&[std::ffi::OsStr::new("--zsh"), zsh.as_os_str()]);
        let without = run(&[std::ffi::OsStr::new("--no-zsh-check")]);
        let items = |s: &str| -> Vec<String> {
            s.lines()
                .filter(|l| l.contains(" = ") && !l.starts_with('#'))
                .map(str::to_string)
                .collect()
        };
        if n < 5 {
            assert_eq!(items(&with), items(&without), "{src:?}\n{with}\n{without}");
            assert!(!with.contains("not read past"), "{src:?}: {with}");
            assert!(!items(&with).is_empty(), "{src:?}: {with}");
        } else {
            assert!(with.contains("\"before\" = \"1\""), "{with}");
            assert!(!with.contains("\"after\" = \"1\""), "{with}");
            assert!(with.contains("reports an error on line 3"), "{with}");
        }
        let _ = std::fs::remove_dir_all(&h);
    }
}

// ── refuter r11 B1: `=(...)` made the oracle's zsh abort ─────────────────

#[test]
fn round11c_equals_substitution_does_not_disable_the_oracle() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let run = |tag: &str, src: &str| -> String {
        let h = home(tag);
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        let _ = std::fs::remove_dir_all(&h);
        out
    };
    for (n, src) in [
        "=(echo a)\necho x}\nalias ok=ls\n",
        "echo =(x)\necho x}\nalias ok=ls\n",
        "cat =(echo a)\necho x}\nalias ok=ls\n",
        "echo =(x)\na=( } )\nalias ok=ls\n",
        "echo =(x)\necho ${\n}\nalias ok=ls\n",
    ]
    .iter()
    .enumerate()
    {
        let out = run(&format!("r11c-eq-{n}"), src);
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
        assert!(!out.contains("not performed"), "{src:?}: {out}");
        assert!(out.contains("reports an error on line"), "{src:?}: {out}");
    }
    // valid files with `=(...)`: later items are still imported
    for (n, src) in [
        "alias before=1\necho =(echo b)\nalias ok=ls\n",
        "alias before=1\ncat =(echo b)\nalias ok=ls\n",
        "alias before=1\ncat =(echo b) =(echo c)\nalias ok=ls\n",
    ]
    .iter()
    .enumerate()
    {
        let out = run(&format!("r11c-eqok-{n}"), src);
        assert!(out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(out.contains("found no syntax error"), "{src:?}: {out}");
    }
}

#[test]
fn round11c_signal_death_stops_at_line_1_instead_of_falling_back() {
    let h = home("r11c-signal");
    std::fs::write(h.join("z"), "alias before=1\necho x}\nalias ok=ls\n").unwrap();
    let z = fake_zsh(&h, "crash-zsh", "kill -ABRT $$");
    let o = oxsh_env(
        &h,
        &[
            std::ffi::OsStr::new("--import-zsh"),
            std::ffi::OsStr::new("--from"),
            std::ffi::OsStr::new("z"),
            std::ffi::OsStr::new("--zsh"),
            z.as_os_str(),
        ],
        &[],
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(!out.contains("\"before\" = \"1\""), "{out}");
    assert!(out.contains("not read past line 1"), "{out}");
    assert!(out.contains("killed by a signal"), "{out}");
    assert!(out.contains("--no-zsh-check"), "{out}");
    assert!(!out.contains("only the built-in checks were used"), "{out}");
    // a timeout is still a fallback (unchanged)
    let hang = fake_zsh(&h, "hang-zsh2", "exec sleep 60");
    let o = oxsh_env(
        &h,
        &[
            std::ffi::OsStr::new("--import-zsh"),
            std::ffi::OsStr::new("--from"),
            std::ffi::OsStr::new("z"),
            std::ffi::OsStr::new("--zsh"),
            hang.as_os_str(),
        ],
        &[],
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("did not finish within"), "{out}");
    let _ = std::fs::remove_dir_all(&h);
}

// ── validator r11 non-blockers ───────────────────────────────────────────

#[test]
fn round11c_non_ascii_file_name_keeps_the_aliases_before_the_error() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r11c-nonascii");
    for (n, name) in ["uni-é", "日本.zshrc", "latin-ü-ñ"].iter().enumerate() {
        std::fs::write(h.join(name), "alias before=1\necho x}\nalias ok=ls\n").unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new(name),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{name}: {out}");
        assert!(out.contains("\"before\" = \"1\""), "{n} {name}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{name}: {out}");
        assert!(out.contains("reports an error on line 2"), "{name}: {out}");
        assert!(!out.contains("fail closed"), "{name}: {out}");
        // a valid file with such a name imports everything
        std::fs::write(h.join(name), "alias before=1\nalias ok=ls\n").unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new(name),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(out.contains("\"ok\" = \"ls\""), "{name}: {out}");
        assert!(out.contains("found no syntax error"), "{name}: {out}");
    }
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round11c_exit_zero_with_output_that_is_not_a_diagnostic_is_not_called_clean() {
    let h = home("r11c-garbage0");
    std::fs::write(h.join("z"), "alias before=1\necho x}\nalias ok=ls\n").unwrap();
    for (name, body) in [
        ("garb-err", "echo 'some garbage' >&2; exit 0"),
        ("garb-out", "echo 'some garbage'; exit 0"),
        (
            "garb-other",
            "printf '%s\\n' 'other-file:1: parse error' >&2; exit 0",
        ),
    ] {
        let z = fake_zsh(&h, name, body);
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                z.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{name}: {out}");
        assert!(
            out.contains("The zsh syntax check was not performed"),
            "{name}: {out}"
        );
        assert!(!out.contains("found no syntax error"), "{name}: {out}");
    }
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round11c_parse_error_without_a_line_number_still_fails_closed() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r11c-noline");
    for (n, src) in [
        "alias before=1\n{ f() }\nalias ok=ls\n",
        "alias before=1\nf() && :\nalias ok=ls\n",
        "alias before=1\nf() }\nalias ok=ls\n",
    ]
    .iter()
    .enumerate()
    {
        for name in ["z", "uni-é"] {
            std::fs::write(h.join(name), src).unwrap();
            let o = oxsh_env(
                &h,
                &[
                    std::ffi::OsStr::new("--import-zsh"),
                    std::ffi::OsStr::new("--from"),
                    std::ffi::OsStr::new(name),
                    std::ffi::OsStr::new("--zsh"),
                    zsh.as_os_str(),
                ],
                &[],
            );
            let out = String::from_utf8_lossy(&o.stdout);
            assert_eq!(o.status.code(), Some(0), "{src:?}: {out}");
            assert!(
                !out.contains("\"ok\" = \"ls\""),
                "{n} {name} {src:?}: {out}"
            );
            assert!(
                !out.contains("\"before\" = \"1\""),
                "{n} {name} {src:?}: {out}"
            );
            assert!(out.contains("fail closed"), "{src:?}: {out}");
        }
    }
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round11c_oracle_environment_stdin_and_path_lookup() {
    let h = home("r11c-env");
    std::fs::write(h.join("z"), "alias before=1\nalias ok=ls\n").unwrap();
    let log = h.join("log");
    let args = |z: &Path| -> Vec<std::ffi::OsString> {
        vec![
            "--import-zsh".into(),
            "--from".into(),
            "z".into(),
            "--zsh".into(),
            z.as_os_str().to_owned(),
        ]
    };
    let run = |z: &Path, extra: &[(&str, &std::ffi::OsStr)]| -> String {
        let a = args(z);
        let a: Vec<&std::ffi::OsStr> = a.iter().map(|s| s.as_os_str()).collect();
        let o = oxsh_env(&h, &a, extra);
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    // environment: only PATH, LC_ALL, TMPPREFIX (plus what sh itself sets)
    let z = fake_zsh(
        &h,
        "rec-env",
        &format!(
            "{{ env | cut -d= -f1 | sort | tr '\\n' ' '; printf '\\n'; printf 'OXSH_MARK=%s\\n' \"${{OXSH_MARK-unset}}\"; printf 'LC_ALL=%s\\n' \"$LC_ALL\"; printf 'PATH=%s\\n' \"$PATH\"; }} > '{}'",
            log.display()
        ),
    );
    let out = run(&z, &[("OXSH_MARK", std::ffi::OsStr::new("leak"))]);
    assert!(out.contains("found no syntax error"), "{out}");
    let text = std::fs::read_to_string(&log).unwrap();
    let mut it = text.lines();
    let vars = it.next().unwrap();
    for v in vars.split_whitespace() {
        assert!(
            ["PATH", "LC_ALL", "TMPPREFIX", "PWD", "OLDPWD", "SHLVL", "_"].contains(&v),
            "unexpected variable {v} in {vars}"
        );
    }
    assert!(vars.split_whitespace().any(|v| v == "PATH"), "{vars}");
    assert!(vars.split_whitespace().any(|v| v == "LC_ALL"), "{vars}");
    assert!(vars.split_whitespace().any(|v| v == "TMPPREFIX"), "{vars}");
    assert_eq!(it.next(), Some("OXSH_MARK=unset"));
    assert_eq!(it.next(), Some("LC_ALL=C"));
    assert_eq!(it.next(), Some("PATH=/usr/bin:/bin"));
    // stdin is /dev/null: reading it gives nothing, and it is not a terminal
    let z = fake_zsh(
        &h,
        "rec-stdin",
        &format!(
            "if [ -t 0 ]; then echo tty > '{0}'; else read x; printf 'read=[%s]\\n' \"$x\" > '{0}'; fi",
            log.display()
        ),
    );
    let out = run(&z, &[]);
    assert!(out.contains("found no syntax error"), "{out}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "read=[]\n");
    // PATH lookup: a zsh in a relative PATH directory is not used
    let rel = h.join("rel");
    std::fs::create_dir_all(&rel).unwrap();
    let marker = h.join("rel-ran");
    let rz = fake_zsh(
        &rel,
        "zsh",
        &format!("echo ran > '{}'; exit 0", marker.display()),
    );
    let _ = rz;
    let a: Vec<&std::ffi::OsStr> = vec![
        std::ffi::OsStr::new("--import-zsh"),
        std::ffi::OsStr::new("--from"),
        std::ffi::OsStr::new("z"),
    ];
    for path in ["rel", "./rel", ":rel", "rel:", ""] {
        let _ = std::fs::remove_file(&marker);
        let o = oxsh_env(&h, &a, &[("PATH", std::ffi::OsStr::new(path))]);
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(
            !marker.exists(),
            "PATH={path:?}: the relative zsh ran: {out}"
        );
        assert!(
            out.contains("The zsh syntax check was not performed"),
            "PATH={path:?}: {out}"
        );
    }
    // an absolute directory is used
    let o = oxsh_env(&h, &a, &[("PATH", rel.as_os_str())]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(marker.exists(), "{out}");
    assert!(out.contains("found no syntax error"), "{out}");
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round11c_temp_dir_is_removed_after_the_check() {
    let h = home("r11c-tmpdir");
    std::fs::write(h.join("z"), "=(echo a)\nalias ok=ls\n").unwrap();
    let td = h.join("tmp");
    std::fs::create_dir_all(&td).unwrap();
    let z = fake_zsh(
        &h,
        "rec-cwd",
        &format!(
            "pwd > '{}'; ls -A > '{}'",
            h.join("cwd").display(),
            h.join("listing").display()
        ),
    );
    let o = oxsh_env(
        &h,
        &[
            std::ffi::OsStr::new("--import-zsh"),
            std::ffi::OsStr::new("--from"),
            std::ffi::OsStr::new("z"),
            std::ffi::OsStr::new("--zsh"),
            z.as_os_str(),
        ],
        &[("TMPDIR", td.as_os_str())],
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{out}");
    let cwd = std::fs::read_to_string(h.join("cwd")).unwrap();
    let cwd = cwd.trim();
    assert!(
        cwd.starts_with(&format!("{}/oxsh-zsh-check-", td.display())),
        "{cwd}"
    );
    // the copy of the input is there while zsh runs
    assert_eq!(
        std::fs::read_to_string(h.join("listing")).unwrap(),
        "input.zsh\n"
    );
    assert!(!Path::new(cwd).exists(), "{cwd} was not removed");
    assert_eq!(std::fs::read_dir(&td).unwrap().count(), 0);
    // and after a signal death and a timeout
    for (name, body) in [
        ("sig", "pwd > CWD; kill -ABRT $$"),
        ("hang", "pwd > CWD; exec sleep 30"),
    ] {
        let body = body.replace("CWD", &format!("'{}'", h.join("cwd").display()));
        let z = fake_zsh(&h, name, &body);
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                z.as_os_str(),
            ],
            &[("TMPDIR", td.as_os_str())],
        );
        assert_eq!(o.status.code(), Some(0));
        let cwd = std::fs::read_to_string(h.join("cwd")).unwrap();
        assert!(
            !Path::new(cwd.trim()).exists(),
            "{name}: {} was not removed",
            cwd.trim()
        );
        assert_eq!(std::fs::read_dir(&td).unwrap().count(), 0, "{name}");
    }
    let _ = std::fs::remove_dir_all(&h);
}

// ── refuter r12 B1: zsh reports some parse errors past the end of the file ──

#[test]
fn round12_errors_reported_past_the_end_do_not_leak() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r12-eof");
    // (source, aliases that must not be imported, aliases that must be kept)
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("[[ a =~ ( ]]\nalias ok=ls\n", &["\"ok\" = \"ls\""], &[]),
        ("{{{ : }}}\nalias ok=ls\n", &["\"ok\" = \"ls\""], &[]),
        ("[[ a =~ ( ]]\nalias ok=ls\n\n\n", &["\"ok\" = \"ls\""], &[]),
        (
            "# c\n{{{ : }}}\nalias a1=b\n\nalias ok=ls\n",
            &["\"a1\" = \"b\"", "\"ok\" = \"ls\""],
            &[],
        ),
        (
            "alias before=1\n{{{ : }}}\nalias a2=b\nalias ok=ls\n",
            &["\"a2\" = \"b\"", "\"ok\" = \"ls\""],
            &["\"before\" = \"1\""],
        ),
        (
            "alias before=1\n[[ a\n=~ (\nalias mid=1\n]]\nalias ok=ls\n",
            &["\"mid\" = \"1\"", "\"ok\" = \"ls\""],
            &["\"before\" = \"1\""],
        ),
        (
            "alias before=1\n{{{ :\n:\n}}}\nalias ok=ls\n# c\n\n",
            &["\"ok\" = \"ls\""],
            &["\"before\" = \"1\""],
        ),
        // in-range reported line, but after the start of the bad construct
        (
            "alias before=1\n[[ a ==\nalias mid=1\n]]\nalias ok=ls\n",
            &["\"mid\" = \"1\"", "\"ok\" = \"ls\""],
            &["\"before\" = \"1\""],
        ),
        (
            "alias before=1\n! [[ a == b\nalias mid=1\n]]\nalias ok=ls\n",
            &["\"mid\" = \"1\"", "\"ok\" = \"ls\""],
            &["\"before\" = \"1\""],
        ),
        (
            "alias before=1\n[[ a == b\nalias ok=ls",
            &["\"ok\" = \"ls\""],
            &["\"before\" = \"1\""],
        ),
        // unterminated if: later aliases are inside it, earlier ones stay
        (
            "alias before=1\nif true; then\n:\nalias ok=ls\n",
            &["\"ok\" = \"ls\""],
            &["\"before\" = \"1\""],
        ),
    ];
    for (n, (src, gone, kept)) in cases.iter().enumerate() {
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{src:?}: {out}");
        for g in *gone {
            assert!(!out.contains(g), "case {n} {src:?}: {g} imported: {out}");
        }
        for k in *kept {
            assert!(out.contains(k), "case {n} {src:?}: {k} lost: {out}");
        }
    }
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round12_fake_zsh_error_past_the_end_uses_prefix_checks() {
    let h = home("r12-fake-eof");
    // the fake zsh reports an error past the end for the whole file, and
    // accepts a prefix only if it does not contain `BAD`
    let z = fake_zsh(
        &h,
        "eof-zsh",
        "if grep -q BAD \"$4\"; then\n  if [ \"$(wc -l < \"$4\")\" -ge 3 ]; then printf '%s\\n' \"$4:9: parse error\" >&2; else printf '%s\\n' \"$4:2: parse error\" >&2; fi\n  exit 1\nfi\nexit 0",
    );
    let run = |src: &str| -> String {
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                z.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let out = run("alias before=1\nBAD\nalias ok=ls\n");
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(out.contains("past the last line with a command"), "{out}");
    let out = run("BAD\nalias ok=ls\n\n");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    // a fake that never accepts any prefix: nothing is imported
    let z2 = fake_zsh(
        &h,
        "eof-zsh2",
        "printf '%s\\n' \"$4:9: parse error\" >&2; exit 1",
    );
    std::fs::write(h.join("z"), "alias before=1\nalias ok=ls\n").unwrap();
    let o = oxsh_env(
        &h,
        &[
            std::ffi::OsStr::new("--import-zsh"),
            std::ffi::OsStr::new("--from"),
            std::ffi::OsStr::new("z"),
            std::ffi::OsStr::new("--zsh"),
            z2.as_os_str(),
        ],
        &[],
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(!out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn round12_relative_or_empty_tmpdir_still_runs_the_check() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r12-tmpdir");
    std::fs::create_dir_all(h.join("reltmp")).unwrap();
    std::fs::write(h.join("z"), "echo x}\nalias ok=ls\n").unwrap();
    for t in ["reltmp", "", ".", "reltmp/"] {
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[("TMPDIR", std::ffi::OsStr::new(t))],
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "TMPDIR={t:?}: {out}");
        assert!(!out.contains("not performed"), "TMPDIR={t:?}: {out}");
        assert!(
            out.contains("reports an error on line 1"),
            "TMPDIR={t:?}: {out}"
        );
        assert!(!out.contains("\"ok\" = \"ls\""), "TMPDIR={t:?}: {out}");
    }
    let _ = std::fs::remove_dir_all(&h);
}

// ── advocate r13 B1: long broken files must keep the items before the error ──

fn r13_pairs(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        s.push_str(&format!("alias a{i}=1\nexport E{i}=v\n"));
    }
    s
}

fn r13_run(h: &Path, zsh: &Path, src: &str) -> (String, Duration) {
    std::fs::write(h.join("z"), src).unwrap();
    let t0 = Instant::now();
    let o = oxsh_env(
        h,
        &[
            std::ffi::OsStr::new("--import-zsh"),
            std::ffi::OsStr::new("--from"),
            std::ffi::OsStr::new("z"),
            std::ffi::OsStr::new("--zsh"),
            zsh.as_os_str(),
        ],
        &[],
    );
    let el = t0.elapsed();
    assert_eq!(o.status.code(), Some(0));
    (String::from_utf8_lossy(&o.stdout).into_owned(), el)
}

fn r13_items(out: &str) -> usize {
    out.lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.starts_with('#') && (t.contains(" = ") || t.starts_with("\"~"))
        })
        .count()
}

#[test]
fn round13_long_broken_files_keep_the_items_before_the_error() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r13-long");
    // advocate r13: 522 lines, 260 alias/export pairs, alias ok=ls, `)`
    let src = format!("{}alias ok=ls\n)\n", r13_pairs(260));
    let (out, el) = r13_run(&h, &zsh, &src);
    assert_eq!(r13_items(&out), 521, "{out}");
    assert!(out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(el < Duration::from_secs(10), "{el:?}");
    // 4000 and 40000 lines followed by a multi-line `[[` that leaks `mid`
    for pairs in [2000usize, 20000] {
        let src = format!(
            "{}[[ a ==\nalias mid=1\n]]\nalias ok=ls\n",
            r13_pairs(pairs)
        );
        let (out, el) = r13_run(&h, &zsh, &src);
        assert_eq!(
            r13_items(&out),
            2 * pairs,
            "pairs {pairs}: {}",
            &out[..out.len().min(600)]
        );
        assert!(!out.contains("\"mid\" = \"1\""), "pairs {pairs}");
        assert!(!out.contains("\"ok\" = \"ls\""), "pairs {pairs}");
        assert!(el < Duration::from_secs(15), "pairs {pairs}: {el:?}");
    }
    // the bad construct starts far above the reported line
    let src = format!(
        "{}[[ a ==\n{}]]\nalias ok=ls\n",
        r13_pairs(2000),
        "alias mid=1\n".repeat(3000)
    );
    let (out, el) = r13_run(&h, &zsh, &src);
    assert_eq!(r13_items(&out), 4000, "{}", &out[..out.len().min(600)]);
    assert!(!out.contains("\"mid\" = \"1\""));
    assert!(el < Duration::from_secs(15), "{el:?}");
    let _ = std::fs::remove_dir_all(&h);
}

// ── refuter r13 B1: aliases whose body is shell syntax ───────────────────

#[test]
fn round13_alias_bodies_that_are_syntax_stop_at_their_use() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r13-alias");
    let run = |src: &str| -> String {
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    for src in [
        "alias before=1\nalias ob='{'\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias op='('\nop\nalias mid=1\n)\n[[ a =~ ( ]]\nalias ok=ls\n",
        "alias before=1\nalias i='if true; then'\ni\nalias mid=1\n{{{ : }}}\nfi\nalias ok=ls\n",
        "alias before=1\nalias op='('\nop\nalias mid=1\n)\necho x}\nalias ok=ls\n",
        "alias before=1\nalias cb='}'\ncb\nalias ok=ls\n",
        "alias before=1\nalias cf='fi'\ncf\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
        assert!(
            out.contains("has a body that is shell syntax"),
            "{src:?}: {out}"
        );
    }
    // a syntax alias that is never used does not stop anything
    let out = run("alias before=1\nalias ob='{'\nalias mid=1\nalias ok=ls\n");
    assert!(out.contains("\"mid\" = \"1\""), "{out}");
    assert!(out.contains("\"ok\" = \"ls\""), "{out}");
    // grammar-neutral bodies keep working
    let out = run("alias before=1\nalias ll='ls -l'\nll\nalias ok=ls\n");
    assert!(out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(out.contains("\"ll\" = \"ls -l\""), "{out}");
    let _ = std::fs::remove_dir_all(&h);
}

// ── round 14: fail-closed alias rule ─────────────────────────────────────

#[test]
fn round14_alias_definitions_in_other_forms_and_heredoc_bodies_do_not_leak() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r14-alias");
    let run = |src: &str| -> String {
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let tail = "ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n";
    // B1: definitions the v2.4 scan did not see
    for def in [
        "builtin alias ob='{'",
        "noglob alias ob='{'",
        "nocorrect alias ob='{'",
        "true && \\\nalias ob='{'",
        ": \\\n; alias ob='{'",
        "alias \\\nob='{'",
    ] {
        let src = format!("alias before=1\n{def}\n{tail}");
        let out = run(&src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    for src in [
        // alias of alias
        "alias before=1\nalias al=alias\nal alias ob='{'\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        // a body that names an earlier alias with a syntax body
        "alias before=1\nalias ob='{'\nalias x=ob\nx\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        // B2: heredoc bodies
        "alias before=1\nalias c='cat <<EOF'\nc\nalias mid=1\nEOF\n[[ a =~ ( ]]\nalias ok=ls\n",
        "alias before=1\nalias c='cat <<'\"'\"'EOF'\"'\"''\nc\nalias mid=1\nEOF\n{{{ : }}}\nalias ok=ls\n",
        "alias before=1\nalias c='cat <<EOF'\nc\nalias ok=ls\nEOF\necho x}\n",
        // an unbalanced backquote in a body
        "alias before=1\nalias b='`'\nb\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    // spec v2.6 (refuter r15 B6): `command` can be shadowed by a function,
    // so `command alias` is no longer exempt and stops at that line
    let out = run(&format!("alias before=1\ncommand alias ob='{{'\n{tail}"));
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"mid\" = \"1\""), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(
        out.contains("outside a plain `alias name=body` command"),
        "{out}"
    );
    // forms that were already handled stay handled
    for def in [
        "\\alias ob='{'",
        "alias -- ob='{'",
        "alias 'ob'='{'",
        "alias -g ob='{'",
        "alias x=1 ob='{'",
        "'alias' ob='{'",
    ] {
        let src = format!("alias before=1\n{def}\n{tail}");
        let out = run(&src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
    }
    // spec v2.6 (refuter r15 B6 / validator r15 B3): any later word matching
    // a non-simple alias stops at that line (closes `nocorrect`, `repeat N`,
    // trailing-space aliases without a fragile keyword list)
    for src in [
        "alias before=1\nalias ob='{'\necho ob\nalias ok=ls\n",
        "alias before=1\nalias p='echo {x}'\necho p\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
        assert!(
            out.contains("has a body that is shell syntax"),
            "{src:?}: {out}"
        );
    }
    // simple bodies keep working, `<<<` included
    for src in [
        "alias before=1\nalias ll='ls -l'\nll\nalias ok=ls\n",
        "alias before=1\nalias g='cmd | grep x'\ng\nalias ok=ls\n",
        "alias before=1\nalias x='cat <<<EOF'\nx\nalias ok=ls\n",
        "alias before=1\nalias x='ls > /dev/null'\nx\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    // the hint says the built-in checks are weaker
    let out = run("alias before=1\nalias ob='{'\nob\nalias ok=ls\n");
    assert!(
        out.contains("--no-zsh-check to import with the weaker built-in checks only"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&h);
}

// ── round 15 (spec v2.6): hardened alias rule and mutant coverage ────────

#[test]
fn round15_refuter_and_validator_alias_bypasses_do_not_leak() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r15-alias");
    let run = |src: &str| -> String {
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let tail = "ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n";

    // Refuter B1: quoted or escaped `=` in alias definition
    for def in ["alias 'ob={'", "alias \"ob={\"", "alias ob\\='{'"] {
        let src = format!("alias before=1\n{def}\n{tail}");
        let out = run(&src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    // `alias $'ob={'` also fails closed (built-in importer drops `before` too on opaque alias arg)
    let out = run(&format!("alias before=1\nalias $'ob={{'\n{tail}"));
    assert!(!out.contains("\"mid\" = \"1\""), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(out.contains("cannot be classified"), "{out}");

    // Refuter B2: quoted options (`-g`, `-s`)
    for src in [
        "alias before=1\nalias '-g' ob='; {'\necho ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias -'g' ob='; {'\necho ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias \"-g\" ob='; {'\necho ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias \\-g ob='; {'\necho ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias '-s' txt='{'\na.txt\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }

    // Refuter B3: redirection inside an `alias` command
    for def in [
        "alias >/dev/null ob='{'",
        "alias 2>/dev/null ob='{'",
        "alias x=1 >/dev/null ob='{'",
    ] {
        let src = format!("alias before=1\n{def}\n{tail}");
        let out = run(&src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }

    // Refuter B4: `$'...'` ANSI-C escapes in command name
    for src in [
        format!("alias before=1\n$'\\x61lias' ob='{{'\n{tail}"),
        format!("alias before=1\nbuiltin $'\\x61lias' ob='{{'\n{tail}"),
    ] {
        let out = run(&src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    // Refuter B4: `$'...'` inside `alias` arguments fails closed at the `alias` line
    for src in [
        format!("alias before=1\nalias ob=$'\\x7b'\n{tail}"),
        format!("alias before=1\nalias ob=$'\\173'\n{tail}"),
        "alias before=1\nalias c=$'cat \\x3c\\x3cEOF'\nc\nalias mid=1\nEOF\n[[ a =~ ( ]]\nalias ok=ls\n".into(),
        "alias before=1\nalias sp=$'echo\\x20'\nalias ob='; {'\nsp ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n".into(),
    ] {
        let out = run(&src);
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
        assert!(out.contains("cannot be classified"), "{src:?}: {out}");
    }
    // Normal `$'...'` outside `alias` commands stays allowed
    let out = run("alias before=1\nIFS=$'\n'\nalias ok=ls\n");
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(out.contains("\"ok\" = \"ls\""), "{out}");

    // Refuter B5: forward alias references and untaken-branch / uncalled-function redefs
    for src in [
        "alias before=1\nalias x=ob\nalias ob='{'\nx\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias -g G='ob'\nalias ob='{'\nG\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias ob='{'\nif false; then\n  alias ob=ls\nfi\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias ob='{'\nf() { alias ob=ls; }\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }

    // Refuter B6: `nocorrect`, `repeat N`, and `command()` shadowing
    for src in [
        "alias before=1\nalias ob='{'\nnocorrect ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\nalias ob='{'\nrepeat 1 ob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\ncommand() { builtin \"$@\"; }\ncommand alias ob='{'\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }

    // Validator B1-B3: Gate (a) error-free zsh files with heredoc aliases
    for src in [
        "alias before=1\nalias 'c=cat <<EOF >/dev/null'\nc\nalias ok=ls\nEOF\n",
        "alias before=1\nalias \"c=cat <<EOF >/dev/null\"\nc\nalias ok=ls\nEOF\n",
        "alias before=1\nalias '-g' c='<<EOF >/dev/null'\ncat c\nalias ok=ls\nEOF\n",
        "alias before=1\nalias c='cat <<EOF >/dev/null'\nnocorrect c\nalias ok=ls\nEOF\n",
        "alias before=1\nalias c='cat <<EOF >/dev/null'\nrepeat 1 c\nalias ok=ls\nEOF\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }

    // Validator r15 surviving mutants:
    // - body_trailing_space_allowed
    let out = run("alias before=1\nalias sp='echo '\nsp hello\nalias ok=ls\n");
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    // - def_unknown_opt_classified
    let out = run("alias before=1\nalias -z x=1\nalias ok=ls\n");
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    // - def_global_no_stop_at_def (unused global syntax alias still stops at def)
    let out = run("alias before=1\nalias -g G='| grep'\nalias ok=ls\n");
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    // - use_opaque_cmdpos_ignored (opaque expansion in command position while syntax alias active)
    for src in [
        "alias before=1\nalias ob='{'\n$cmd\nalias ok=ls\n",
        "alias before=1\nalias ob='{'\n$(echo x)\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    let _ = std::fs::remove_dir_all(&h);
}

// ── round 16 (refuter r16 B1): here-document bodies in the alias scan ────

#[test]
fn round16_heredoc_bodies_do_not_desync_the_alias_scan() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r16-heredoc");
    let run = |src: &str| -> String {
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    // the four refuter repros: leaks before the fix
    for src in [
        "alias before=1\ncat <<EOF >/dev/null\n'\nEOF\nalias c='cat <<END >/dev/null' # '\nc\nalias phantom=1\nEND\n",
        "alias before=1\ncat <<EOF >/dev/null\n\"\nEOF\nalias c=\"cat <<END >/dev/null\" # \"\nc\nalias phantom=1\nEND\n",
        "alias before=1\ncat <<EOF\n'\nEOF\nalias ob='{' # '\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
        "alias before=1\ncat <<EOF\n\"\nEOF\nalias ob=\"{\" # \"\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"phantom\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    // valid files with here-documents keep their later aliases
    for src in [
        // <<- with a tab-indented closing delimiter
        "alias before=1\ncat <<-EOF\n\tbody\n\tEOF\nalias ok=ls\n",
        // quoted and escaped delimiters
        "alias before=1\ncat <<'EOF'\n'\nEOF\nalias ok=ls\n",
        "alias before=1\ncat <<\"EOF\"\n\"\nEOF\nalias ok=ls\n",
        "alias before=1\ncat <<\\EOF\n'\nEOF\nalias ok=ls\n",
        // several here-documents on one line, consumed in order
        "alias before=1\ncat <<A <<B\n'\nA\n\"\nB\nalias ok=ls\n",
        // <<< is a here-string, not a here-document
        "alias before=1\ncat <<<'x'\nalias ok=ls\n",
        // alias text, quotes, backticks and comments inside a body are data
        "alias before=1\ncat <<'EOF'\nalias inbody=1\ndon't \" ` $( #\nEOF\nalias ok=ls\n",
        // a newline after a continuation does not start the body
        "alias before=1\ncat <<\\\nEOF\n'\nEOF\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
        assert!(!out.contains("\"inbody\""), "{src:?}: {out}");
    }
    // `<<` inside an `alias` command still fails closed at that line
    let out = run("alias before=1\nalias <<EOF x=1\nalias ok=ls\nEOF\n");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    let _ = std::fs::remove_dir_all(&h);
}

// ── round 17: arithmetic `<<` and CR on here-document delimiter lines ───

#[test]
fn round17_arithmetic_shifts_and_cr_delimiters_do_not_leak() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r17-arith");
    let run = |src: &str| -> String {
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let phantom_tail = "alias c='cat <<END >/dev/null'\n2\nc\nalias phantom=1\nEND\n";
    // refuter r17 B1 and validator r17 B1: `<<` in arithmetic is a shift
    for src in [
        "alias before=1\n(( 1 << true ))\nalias c='cat <<END >/dev/null'\ntrue\nc\nalias phantom=1\nEND\n".to_string(),
        "alias before=1\n(( 1 << true ))\nalias ob='{'\ntrue\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n".to_string(),
        "alias before=1\n(( 1 << 2 ))\nalias ob='{'\n2\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n".to_string(),
        format!("(( 1 << 2 ))\n{phantom_tail}"),
        format!("(( x = 1 << 2 ))\n{phantom_tail}"),
        format!("echo $[ 1 << 2 ]\n{phantom_tail}"),
        "[[ 1 -lt 2 ]] && (( 4 << 5 ))\nalias c='cat <<END >/dev/null'\n5\nc\nalias phantom=1\nEND\n".to_string(),
        format!("for ((i=1 << 2; i<0; i++)); do :; done\n{phantom_tail}"),
        format!("if (( 1 << 2 )); then :; fi\n{phantom_tail}"),
        format!("while (( 0 << 2 )); do :; done\n{phantom_tail}"),
        "(( 1 << two ))\nalias c='cat <<END >/dev/null'\ntwo\nc\nalias phantom=1\nEND\n".to_string(),
        "(( 1 << 2 ))\nalias ob='{'\n2\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n".to_string(),
    ] {
        let out = run(&src);
        assert!(!out.contains("\"phantom\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    // arithmetic shifts no longer stop valid files
    for src in [
        "(( x = 1 << 2 ))\nalias ok=ls\n",
        "(( 1 << 2 ))\nalias ok=ls\n",
        "echo $[ 1 << 2 ]\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    // subshell fallback `((cmd <<EOF); :)`: the here-document is still tracked
    let out = run(
        "alias before=1\n((cat <<EOF); :)\n'\nEOF\nalias ob='{' # '\nob\nalias mid=1\n{{{ : }}}\nalias ok=ls\n}\n",
    );
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"mid\" = \"1\""), "{out}");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");

    // refuter r17 B2: zsh does not ignore a trailing CR on the delimiter line
    for src in [
        "alias before=1\ncat <<EOF >/dev/null\nEOF\r\nalias phantom=1\nEOF\n",
        "alias before=1\r\ncat <<EOF >/dev/null\r\nEOF\r\nalias phantom=1\r\nEOF\r\n",
        "alias before=1\ncat <<EOF\nEOF\r\nalias mid=1\nEOF\n{{{ : }}}\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"phantom\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
    }

    // surviving heredoc mutants
    // prefix match: `EOFX` does not close `<<EOF`
    let out = run("alias before=1\ncat <<EOF >/dev/null\nEOFX\nalias phantom=1\nEOF\n");
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(!out.contains("\"phantom\" = \"1\""), "{out}");
    // unterminated body and pending here-document at EOF fail closed
    let out = run("alias before=1\ncat <<EOF\nalias phantom=1\n");
    assert!(!out.contains("\"phantom\" = \"1\""), "{out}");
    assert!(
        out.contains("here-document that is not terminated"),
        "{out}"
    );
    // a here-document opened on the last line, with no body: the aliases
    // before it are defined by zsh and stay; the stop is recorded there
    let out = run("alias before=1\nalias ok=ls\ncat <<EOF\n");
    assert!(out.contains("\"before\" = \"1\""), "{out}");
    assert!(out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(
        out.contains("here-document that is not terminated"),
        "{out}"
    );
    // opaque delimiter fails closed
    let out = run("alias before=1\ncat <<$D\nalias ok=ls\n$D\n");
    assert!(!out.contains("\"ok\" = \"ls\""), "{out}");
    assert!(
        out.contains("delimiter is not literal") || out.contains("delimiter cannot be classified"),
        "{out}"
    );
    // missing delimiter at a newline or at an operator fails closed
    for src in [
        "alias before=1\ncat <<\nalias ok=ls\n",
        "alias before=1\ncat << ; alias ok=ls\n",
    ] {
        let out = run(src);
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
        assert!(
            out.contains("here-document without a delimiter"),
            "{src:?}: {out}"
        );
    }
    let _ = std::fs::remove_dir_all(&h);
}

// ── round 18: `\r` right after a here-document delimiter word ────────────

#[test]
fn round18_cr_after_the_heredoc_delimiter_word_is_part_of_it() {
    let Some(zsh) = real_zsh() else {
        eprintln!("skipped: no zsh (set OXSH_TEST_ZSH)");
        return;
    };
    let h = home("r18-cr");
    let run = |src: &str| -> String {
        std::fs::write(h.join("z"), src).unwrap();
        let o = oxsh_env(
            &h,
            &[
                std::ffi::OsStr::new("--import-zsh"),
                std::ffi::OsStr::new("--from"),
                std::ffi::OsStr::new("z"),
                std::ffi::OsStr::new("--zsh"),
                zsh.as_os_str(),
            ],
            &[],
        );
        assert_eq!(o.status.code(), Some(0));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    // refuter r18 B1: the delimiter is `EOF\r`, so a line `EOF` does not close it
    for src in [
        "alias before=1\ncat <<EOF\r\nbody\nEOF\nalias phantom=1\n",
        "alias before=1\ncat <<'EOF'\r\nbody\nEOF\nalias phantom=1\n",
        "alias before=1\ncat <<-EOF\r\nbody\nEOF\nalias phantom=1\n",
        "alias before=1\ncat <<EOF\r\nbody\nEOF\nalias mid=1\n{{{ : }}}\nalias ok=ls\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"phantom\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"mid\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"ok\" = \"ls\""), "{src:?}: {out}");
    }
    // advocate r18 B1: CRLF files close the body at `EOF\r`
    for src in [
        "cat <<EOF\r\nx\r\nEOF\r\nalias after=1\r\n",
        "cat <<-EOF\r\nx\r\n\tEOF\r\nalias after=1\r\n",
        "cat <<'EOF'\r\nx\r\nEOF\r\nalias after=1\r\n",
        "alias before=1\ncat <<EOF\r\nbody\nEOF\r\nalias after=1\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"after\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("not terminated"), "{src:?}: {out}");
    }
    // refuter r17 B2 stays fixed: `\r` after a redirection is not in the delimiter
    for src in [
        "alias before=1\ncat <<EOF >/dev/null\nEOF\r\nalias phantom=1\nEOF\n",
        "alias before=1\r\ncat <<EOF >/dev/null\r\nEOF\r\nalias phantom=1\r\nEOF\r\n",
    ] {
        let out = run(src);
        assert!(out.contains("\"before\" = \"1\""), "{src:?}: {out}");
        assert!(!out.contains("\"phantom\" = \"1\""), "{src:?}: {out}");
    }
    let _ = std::fs::remove_dir_all(&h);
}

#[cfg(unix)]
#[test]
fn issue49_import_zsh_preserves_non_utf8_from_and_zsh_paths() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let h = home("issue49-non-utf8");
    let raw_name = OsStr::from_bytes(b"caf\xe9.zshrc");
    let src_path = h.join(raw_name);
    std::fs::write(&src_path, "alias ll='ls -la'\nexport EDITOR=vim\n").unwrap();

    // Exact raw bytes for --from must open the real file (not ENOENT from lossy U+FFFD).
    let o = oxsh_env(
        &h,
        &[
            OsStr::new("--import-zsh"),
            OsStr::new("--from"),
            src_path.as_os_str(),
            OsStr::new("--no-zsh-check"),
        ],
        &[],
    );
    let out = String::from_utf8_lossy(&o.stdout);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(0), "out={out}\nerr={err}");
    assert!(out.contains("\"ll\" = \"ls -la\""), "{out}");
    assert!(out.contains("\"EDITOR\" = \"vim\""), "{out}");

    // If real zsh is available, also verify non-UTF-8 --from and --zsh symlink path with the oracle.
    if let Some(zsh) = real_zsh() {
        let non_utf8_zsh = h.join(OsStr::from_bytes(b"z\xe9-bin"));
        std::os::unix::fs::symlink(&zsh, &non_utf8_zsh).unwrap();
        let o2 = oxsh_env(
            &h,
            &[
                OsStr::new("--import-zsh"),
                OsStr::new("--from"),
                src_path.as_os_str(),
                OsStr::new("--zsh"),
                non_utf8_zsh.as_os_str(),
            ],
            &[],
        );
        let out2 = String::from_utf8_lossy(&o2.stdout);
        let err2 = String::from_utf8_lossy(&o2.stderr);
        assert_eq!(o2.status.code(), Some(0), "out={out2}\nerr={err2}");
        assert!(out2.contains("\"ll\" = \"ls -la\""), "{out2}");
        assert!(!out2.contains("not performed"), "{out2}");
    }

    let _ = std::fs::remove_dir_all(&h);
}
