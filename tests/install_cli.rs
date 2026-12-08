//! `oxsh --doctor`, `--setup --dry-run`, `--uninstall` (PR-I3), end to end.
//!
//! Every run gets a private HOME, an empty working directory and a PATH made
//! only of stub programs (`sudo` that records the call and fails, `id`,
//! `getent`). The real `sudo` is never reachable. `--uninstall` runs on a COPY
//! of the binary in a temporary directory, so the only file it can delete is
//! that copy; `/etc/shells` is only ever read.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn running_as_root() -> bool {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: no arguments, no side effects.
    unsafe { geteuid() == 0 }
}

/// Running a file this process just wrote can fail with ETXTBSY ("Text file
/// busy") when another test thread forked while the file was still open for
/// writing; the other child lets go at its exec, so a retry succeeds.
trait Retry {
    fn output_retry(&mut self) -> Output;
    fn spawn_retry(&mut self) -> std::process::Child;
}

const ETXTBSY: i32 = 26;

impl Retry for Command {
    fn output_retry(&mut self) -> Output {
        for _ in 0..200 {
            match self.output() {
                Err(e) if e.raw_os_error() == Some(ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => return other.unwrap(),
            }
        }
        self.output().unwrap()
    }
    fn spawn_retry(&mut self) -> std::process::Child {
        for _ in 0..200 {
            match self.spawn() {
                Err(e) if e.raw_os_error() == Some(ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => return other.unwrap(),
            }
        }
        self.spawn().unwrap()
    }
}

fn exec(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Rig {
    _root: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    stubs: PathBuf,
    bin: PathBuf,
    marker: PathBuf,
}

impl Rig {
    /// `login`: the shell the stub `getent` reports for the user.
    fn new(login: &str) -> Rig {
        let root = tempfile::tempdir().unwrap();
        let p = root.path().canonicalize().unwrap();
        let (home, work, stubs, bindir) = (
            p.join("home"),
            p.join("work"),
            p.join("stubs"),
            p.join("bin"),
        );
        for d in [&home, &work, &stubs, &bindir] {
            std::fs::create_dir(d).unwrap();
        }
        let bin = bindir.join("oxsh");
        std::fs::copy(env!("CARGO_BIN_EXE_oxsh"), &bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let marker = p.join("sudo-called");
        exec(
            &stubs.join("sudo"),
            &format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display()),
        );
        exec(&stubs.join("id"), "#!/bin/sh\necho ana\n");
        // the default config aliases `ls` and `grep`: the doctor checks they exist
        for tool in ["ls", "grep"] {
            exec(&stubs.join(tool), "#!/bin/sh\nexit 0\n");
        }
        exec(
            &stubs.join("getent"),
            &format!("#!/bin/sh\necho 'ana:x:1000:1000:Ana:/home/ana:{login}'\n"),
        );
        Rig {
            _root: root,
            home,
            work,
            stubs,
            bin,
            marker,
        }
    }

    fn command(&self, bin: &Path) -> Command {
        let mut c = Command::new(bin);
        c.current_dir(&self.work)
            .env_clear()
            .env("PATH", &self.stubs)
            .env("HOME", &self.home)
            .env("TERM", "dumb")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Run {
        let out = self.command(&self.bin).args(args).output_retry();
        Run {
            out,
            sudo: self.marker.exists(),
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.home.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    /// Names, kinds, sizes, modes and mtimes of everything under HOME and the
    /// working directory.
    fn snapshot(&self) -> Vec<String> {
        fn walk(d: &Path, out: &mut Vec<String>) {
            let mut es: Vec<_> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap()).collect();
            es.sort_by_key(|e| e.file_name());
            for e in es {
                let m = e.metadata().unwrap();
                out.push(format!(
                    "{} {:o} {} {:?}",
                    e.path().display(),
                    m.permissions().mode(),
                    m.len(),
                    m.modified().unwrap()
                ));
                if m.is_dir() {
                    walk(&e.path(), out);
                }
            }
        }
        let mut v = Vec::new();
        walk(&self.home, &mut v);
        walk(&self.work, &mut v);
        v
    }
}

struct Run {
    out: Output,
    sudo: bool,
}

impl Run {
    fn rc(&self) -> i32 {
        self.out.status.code().expect("killed by a signal")
    }
    fn out(&self) -> String {
        String::from_utf8_lossy(&self.out.stdout).into_owned()
    }
    fn err(&self) -> String {
        String::from_utf8_lossy(&self.out.stderr).into_owned()
    }
    fn all(&self) -> String {
        format!("{}{}", self.out(), self.err())
    }
}

// ── --doctor ──────────────────────────────────────────────────────────

/// D12/D14: strictly read-only, whatever it finds.
#[test]
fn doctor_changes_nothing_and_never_calls_sudo() {
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "[aliases]\nll = \"eza -l\"\n");
    r.write(".oxsh_history", "ls\n");
    r.write(".config/oxsh/config.toml", "x = 1\n");
    let before = r.snapshot();
    let run = r.run(&["--doctor"]);
    assert_eq!(run.rc(), 1, "{}", run.all());
    assert!(run.out().contains("alias ll runs `eza`"), "{}", run.all());
    assert!(
        run.out().contains("[!!]") && run.out().contains("fix:"),
        "{}",
        run.all()
    );
    assert!(run.out().contains("read-only"), "{}", run.all());
    assert_eq!(
        r.snapshot(),
        before,
        "HOME and cwd are identical afterwards"
    );
    assert!(!run.sudo, "sudo was called");
}

#[test]
fn doctor_exits_zero_on_a_healthy_setup_and_documents_the_codes() {
    let r = Rig::new("/bin/bash");
    let init = r.run(&["--init"]);
    assert_eq!(init.rc(), 0, "{}", init.all());
    let run = r.run(&["--doctor"]);
    let out = run.out();
    // The machine's real /etc/shells is read; a stale oxsh line there is the
    // host's own problem, not this test's.
    let host_problem = out
        .lines()
        .any(|l| l.starts_with("[!!]") && l.contains("/etc/shells"));
    if !host_problem {
        assert_eq!(run.rc(), 0, "{}", run.all());
        assert!(out.contains("No problems found."), "{out}");
    }
    assert!(
        out.contains("Exit status: 0 = no problems, 1 = problems found, 2 = usage error."),
        "{out}"
    );
    assert!(out.contains("oxsh") && out.contains("[ok]"), "{out}");
    // A copy in a user-owned directory is not eligible as a login shell: a note, not a failure.
    assert!(
        out.contains("[..]") && out.contains("cannot be a login shell"),
        "{out}"
    );
}

#[test]
fn doctor_reports_a_broken_config_and_a_legacy_one() {
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "this = = broken\n");
    let run = r.run(&["--doctor"]);
    assert_eq!(run.rc(), 1, "{}", run.all());
    assert!(run.out().contains("does not parse"), "{}", run.all());
    assert!(run.out().contains("--init-force"), "{}", run.all());

    let r = Rig::new("/bin/bash");
    r.write(".config/oxsh/config.toml", "x = 1\n");
    let run = r.run(&["--doctor"]);
    let out = run.out();
    // HOME is private, but XDG_CONFIG_HOME is unset, so the legacy path is under HOME.
    assert!(out.contains("legacy config location"), "{out}");
    assert!(out.contains("to switch to") && out.contains("cp "), "{out}");
    assert!(!out.contains("to move"), "{out}");
}

#[test]
fn doctor_takes_the_login_shell_from_the_account_database_not_from_shell() {
    let r = Rig::new("/bin/bash");
    let out = r
        .command(&r.bin)
        .arg("--doctor")
        .env("SHELL", "/usr/bin/fish")
        .output_retry();
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(t.contains("your login shell is /bin/bash"), "{t}");
    assert!(t.contains("$SHELL is /usr/bin/fish"), "{t}");
}

#[test]
fn doctor_without_home_is_a_problem_not_a_panic() {
    let r = Rig::new("/bin/bash");
    let out = r
        .command(&r.bin)
        .arg("--doctor")
        .env_remove("HOME")
        .output_retry();
    assert_ne!(out.status.code(), Some(101), "panicked");
    assert!(out.status.code().is_some());
}

#[test]
fn doctor_and_the_other_new_flags_are_usage_errors_in_bad_company() {
    for args in [
        &["--doctor", "x"][..],
        &["--doctor", "--setup"],
        &["--doctor", "--dry-run"],
        &["--dry-run"],
        &["--purge"],
        &["--yes"],
        &["--init", "--dry-run"],
        &["--setup", "--purge"],
        &["--setup", "--yes"],
        &["--uninstall", "--uninstall"],
        &["--uninstall", "--yes", "--yes"],
        &["--uninstall", "-l"],
        &["--Doctor"],
        &["--doctor=1"],
    ] {
        let r = Rig::new("/bin/bash");
        let before = r.snapshot();
        let run = r.run(args);
        assert_eq!(run.rc(), 2, "{args:?}: {}", run.all());
        assert!(!run.err().is_empty(), "{args:?}");
        assert_eq!(r.snapshot(), before, "{args:?}");
        assert!(!run.sudo, "{args:?}");
        assert!(r.bin.exists(), "{args:?}");
    }
}

#[test]
fn the_new_flags_after_the_script_are_data() {
    for flag in ["--doctor", "--uninstall", "--dry-run", "--purge", "--yes"] {
        let r = Rig::new("/bin/bash");
        let run = r.run(&["-c", "echo \"$1\"", "x", flag]);
        // `$1` is the first script argument, `x`; the flag is `$2` and never an option
        assert_eq!(run.rc(), 0, "{flag}: {}", run.all());
        assert_eq!(run.out().trim(), "x", "{flag}");
        assert!(r.bin.exists() && !run.sudo, "{flag}");
        let run = r.run(&["-c", "echo \"$1\"", flag]);
        assert_eq!(run.out().trim(), flag, "{flag}");
        assert!(r.bin.exists() && !run.sudo, "{flag}");
    }
}

/// D13/S8: a closed stdout must not turn into a panic (101).
#[test]
fn a_closed_stdout_is_not_a_panic() {
    for args in [
        &["--doctor"][..],
        &["--setup", "--dry-run"],
        &["--uninstall", "--dry-run"],
    ] {
        let r = Rig::new("/bin/bash");
        let mut child = r
            .command(&r.bin)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_retry();
        drop(child.stdout.take()); // the reader is gone before the first write
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.code().is_some_and(|c| c != 101),
            "{args:?}: {:?} {err}",
            out.status
        );
        assert!(!err.contains("panicked"), "{args:?}: {err}");
    }
}

// ── --setup --dry-run ─────────────────────────────────────────────────

/// S1/S5: same refusal as the real `--setup`, nothing created, no sudo.
#[test]
fn setup_dry_run_says_what_setup_would_say_and_writes_nothing() {
    let r = Rig::new("/bin/bash");
    let run = r.run(&["--setup", "--dry-run"]);
    assert!(!run.sudo, "sudo was called");
    assert!(r.snapshot().is_empty(), "{:?}", r.snapshot());
    if running_as_root() {
        assert_eq!(run.rc(), 1, "{}", run.all());
        assert!(
            run.err().contains("must run as your normal user"),
            "{}",
            run.all()
        );
        return;
    }
    assert_eq!(run.rc(), 1, "{}", run.all());
    assert!(run.out().contains("dry run"), "{}", run.all());
    assert!(
        run.out()
            .contains("[dry-run] would write the default config to"),
        "{}",
        run.all()
    );
    assert!(run.err().contains("not registering"), "{}", run.all());
    assert!(run.out().contains("sudo was not called"), "{}", run.all());
    assert!(
        run.err().contains("A real `oxsh --setup` would stop"),
        "{}",
        run.all()
    );
    // the real --setup in the same state reaches the same refusal
    let real = r.run(&["--setup"]);
    assert_eq!(real.rc(), 1);
    assert!(real.err().contains("not registering"), "{}", real.all());
    assert!(!real.sudo);
    assert!(
        r.home.join(".oxshrc").is_file(),
        "only the real run wrote the config"
    );
}

#[test]
fn setup_dry_run_leaves_an_existing_config_alone_and_says_so() {
    if running_as_root() {
        return;
    }
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "x = 1\n");
    let before = r.snapshot();
    let run = r.run(&["--setup", "--dry-run"]);
    assert!(
        run.out().contains("config already exists") && run.out().contains("left alone"),
        "{}",
        run.all()
    );
    assert_eq!(r.snapshot(), before);
    // a legacy config: nothing would be written, the migration is shown
    let r = Rig::new("/bin/bash");
    r.write(".config/oxsh/config.toml", "x = 1\n");
    let before = r.snapshot();
    let run = r.run(&["--setup", "--dry-run"]);
    assert!(run.out().contains("legacy location"), "{}", run.all());
    assert!(run.out().contains("cp "), "{}", run.all());
    assert_eq!(r.snapshot(), before);
}

// ── --uninstall ───────────────────────────────────────────────────────

#[test]
fn uninstall_without_yes_and_without_a_terminal_changes_nothing() {
    let r = Rig::new("/bin/bash");
    let run = r.run(&["--uninstall"]);
    assert_eq!(run.rc(), 1, "{}", run.all());
    assert!(r.bin.exists());
    assert!(!run.sudo);
    if !running_as_root() {
        assert!(
            run.err().contains("not a terminal and no --yes"),
            "{}",
            run.all()
        );
    }
}

#[test]
fn uninstall_dry_run_prints_the_plan_and_changes_nothing() {
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "x = 1\n");
    let before = r.snapshot();
    let run = r.run(&["--uninstall", "--dry-run", "--purge"]);
    assert!(r.bin.exists() && !run.sudo);
    assert_eq!(r.snapshot(), before);
    if running_as_root() {
        assert_eq!(run.rc(), 1);
        assert!(run.err().contains("not as root"), "{}", run.all());
        return;
    }
    assert_eq!(run.rc(), 0, "{}", run.all());
    let out = run.out();
    assert!(out.contains("dry run") && out.contains("delete"), "{out}");
    assert!(
        out.contains("1. copy config") && out.contains(".oxshrc.bak."),
        "{out}"
    );
    assert!(out.contains("sudo was not called"), "{out}");
}

/// U7: the copy of the binary goes; the data stays; sudo is never needed.
#[test]
fn uninstall_deletes_the_binary_only() {
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "x = 1\n");
    r.write(".oxsh_history", "ls\n");
    let run = r.run(&["--uninstall", "--yes"]);
    if running_as_root() {
        assert_eq!(run.rc(), 1, "{}", run.all());
        assert!(r.bin.exists());
        assert!(run.err().contains("not as root"), "{}", run.all());
        return;
    }
    assert_eq!(run.rc(), 0, "{}", run.all());
    assert!(!r.bin.exists(), "the binary is gone");
    assert_eq!(
        std::fs::read_to_string(r.home.join(".oxshrc")).unwrap(),
        "x = 1\n"
    );
    assert_eq!(
        std::fs::read_to_string(r.home.join(".oxsh_history")).unwrap(),
        "ls\n"
    );
    assert!(!run.sudo, "a user-owned directory needs no sudo");
    assert!(run.out().contains("oxsh is uninstalled."), "{}", run.all());
    assert!(
        run.out().contains("--purge"),
        "the leftovers are named: {}",
        run.all()
    );
}

/// U15: `--purge` backs up first (0600, same bytes), then removes.
#[test]
fn uninstall_purge_backs_up_then_removes_the_config_and_history() {
    if running_as_root() {
        return;
    }
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "x = 1\n");
    r.write(".oxsh_history", "ls\n");
    r.write("keep.txt", "mine");
    let run = r.run(&["--uninstall", "--yes", "--purge"]);
    assert_eq!(run.rc(), 0, "{}", run.all());
    assert!(!r.bin.exists());
    assert!(!r.home.join(".oxshrc").exists() && !r.home.join(".oxsh_history").exists());
    let mut baks = Vec::new();
    for e in std::fs::read_dir(&r.home).unwrap() {
        let e = e.unwrap();
        let n = e.file_name().to_string_lossy().into_owned();
        if n.contains(".bak.") {
            assert_eq!(
                e.metadata().unwrap().permissions().mode() & 0o777,
                0o600,
                "{n}"
            );
            baks.push((n, std::fs::read_to_string(e.path()).unwrap()));
        }
    }
    baks.sort();
    assert_eq!(baks.len(), 2, "{baks:?}");
    assert!(
        baks[0].0.starts_with(".oxsh_history.bak.") && baks[0].1 == "ls\n",
        "{baks:?}"
    );
    assert!(
        baks[1].0.starts_with(".oxshrc.bak.") && baks[1].1 == "x = 1\n",
        "{baks:?}"
    );
    assert_eq!(
        std::fs::read_to_string(r.home.join("keep.txt")).unwrap(),
        "mine"
    );
    assert!(!run.sudo);
}

/// U3: refuses while oxsh is the login shell; prints the way back first.
#[test]
fn uninstall_refuses_while_oxsh_is_the_login_shell() {
    if running_as_root() {
        return;
    }
    let r = Rig::new("/bin/bash");
    // the stub getent now names the copy as the login shell
    exec(
        &r.stubs.join("getent"),
        &format!(
            "#!/bin/sh\necho 'ana:x:1000:1000::/home/ana:{}'\n",
            r.bin.display()
        ),
    );
    r.write(".oxshrc", "x = 1\n");
    let before = r.snapshot();
    let run = r.run(&["--uninstall", "--yes", "--purge"]);
    assert_eq!(run.rc(), 1, "{}", run.all());
    let err = run.err();
    let why = err.find("is your login shell").expect(&err);
    let chsh = err.find("chsh -s").expect(&err);
    assert!(why < chsh, "{err}");
    assert!(err.contains("Nothing was changed"), "{err}");
    assert!(r.bin.exists());
    assert_eq!(r.snapshot(), before);
    assert!(!run.sudo);
}

#[test]
fn uninstall_refuses_when_the_login_shell_cannot_be_determined() {
    if running_as_root() {
        return;
    }
    let r = Rig::new("/bin/bash");
    exec(&r.stubs.join("getent"), "#!/bin/sh\nexit 2\n");
    let run = r.run(&["--uninstall", "--yes"]);
    assert_eq!(run.rc(), 1, "{}", run.all());
    assert!(
        run.err().contains("cannot tell what your login shell is"),
        "{}",
        run.all()
    );
    assert!(r.bin.exists());
}

/// U2: a loader running the binary is not oxsh; nothing is deleted.
#[test]
fn uninstall_run_through_the_dynamic_loader_deletes_nothing() {
    if running_as_root() {
        return;
    }
    let Some(loader) = [
        "/lib64/ld-linux-x86-64.so.2",
        "/lib/ld-linux-aarch64.so.1",
        "/lib/ld-musl-x86_64.so.1",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| p.is_file()) else {
        return;
    };
    let r = Rig::new("/bin/bash");
    let out = r
        .command(&loader)
        .arg(&r.bin)
        .args(["--uninstall", "--yes"])
        .output_retry();
    let t = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(t.contains("not oxsh"), "{t}");
    assert!(r.bin.exists() && loader.exists());
}

// ── B1: the backup under a hostile umask ──────────────────────────────

/// `oxsh FLAG` run by `sh` under `umask`. `sh` reports a text-busy binary as
/// status 126 without having run it (see [`Retry`]): that is retried.
fn under_umask(r: &Rig, umask: &str, flag: &str) -> Output {
    let mut last = None;
    for _ in 0..200 {
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("umask {umask}; exec \"$0\" {flag}"))
            .arg(&r.bin)
            .current_dir(&r.work)
            .env_clear()
            .env("PATH", &r.stubs)
            .env("HOME", &r.home)
            .stdin(Stdio::null())
            .output_retry();
        if out.status.code() != Some(126) {
            return out;
        }
        last = Some(out);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    last.unwrap()
}

#[test]
fn a_backup_made_under_umask_0777_is_mode_0600() {
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "x = 1\n");
    let out = under_umask(&r, "0777", "--init-force");
    let t = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let baks: Vec<_> = std::fs::read_dir(&r.home)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".oxshrc.bak."))
        .collect();
    assert_eq!(baks.len(), 1, "{t}");
    assert_eq!(
        baks[0].metadata().unwrap().permissions().mode() & 0o777,
        0o600,
        "{t}"
    );
    assert_eq!(std::fs::read_to_string(baks[0].path()).unwrap(), "x = 1\n");
}

/// With umask 0777 the new config used to be created with mode 0000 (unreadable
/// by its owner). The owner always gets read/write; a normal umask is respected.
#[test]
fn a_new_config_is_never_locked_against_its_owner_by_the_umask() {
    for (umask, want) in [
        ("0777", 0o600),
        ("0077", 0o600),
        ("0022", 0o644),
        ("0277", 0o600),
    ] {
        let r = Rig::new("/bin/bash");
        let out = under_umask(&r, umask, "--init");
        assert_eq!(out.status.code(), Some(0), "umask {umask}");
        let mode = std::fs::metadata(r.home.join(".oxshrc"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, want, "umask {umask}: {mode:o}");
        assert!(std::fs::read_to_string(r.home.join(".oxshrc")).is_ok() || running_as_root());
    }
}

// ── review round 1 (PR #46) ──────────────────────────────────────────────

/// B2: a read-only check must not let `rustc` (a rustup shim) act on the
/// project it happens to be started in, or install a toolchain.
#[test]
fn doctor_runs_its_helpers_from_the_root_directory_without_rustup_auto_install() {
    let r = Rig::new("/bin/bash");
    let saw = r.work.join("..").join("rustc-saw");
    exec(
        &r.stubs.join("rustc"),
        &format!(
            "#!/bin/sh\n{{ pwd; echo \"auto=$RUSTUP_AUTO_INSTALL\"; }} > '{}'\necho 'rustc 1.99.0 (x 2026-01-01)'\n",
            saw.display()
        ),
    );
    // a project the shim would act on, if it were started here
    std::fs::write(
        r.work.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"nightly-2020-01-01\"\n",
    )
    .unwrap();
    let before = r.snapshot();
    let run = r.run(&["--doctor"]);
    assert!(saw.exists(), "the stub rustc was never run: {}", run.all());
    assert_eq!(
        std::fs::read_to_string(&saw).unwrap(),
        "/\nauto=0\n",
        "cwd is / and rustup may not auto-install"
    );
    assert_eq!(r.snapshot(), before);
    assert!(!run.sudo);
}

/// B2 (and the stall nit): a helper that prints a lot and one that hangs.
#[test]
fn doctor_survives_a_helper_that_prints_a_lot() {
    let r = Rig::new("/bin/bash");
    exec(
        &r.stubs.join("rustc"),
        "#!/bin/sh\nhead -c 2000000 /dev/zero | tr '\\0' x\n",
    );
    let t = std::time::Instant::now();
    let run = r.run(&["--doctor"]);
    assert!(
        t.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        t.elapsed()
    );
    assert!(run.out().contains("oxsh"), "{}", run.all());
}

/// B3: the loader reads the config as strict UTF-8; so does the doctor.
#[test]
fn doctor_reports_a_config_that_is_not_utf8_as_a_problem() {
    let r = Rig::new("/bin/bash");
    // valid TOML apart from one byte that is not UTF-8
    std::fs::write(
        r.home.join(".oxshrc"),
        b"[aliases]\nll = \"ls -l\" # caf\xe9\n",
    )
    .unwrap();
    let before = r.snapshot();
    let run = r.run(&["--doctor"]);
    assert_eq!(run.rc(), 1, "{}", run.all());
    assert!(run.out().contains("is not valid UTF-8"), "{}", run.all());
    assert!(
        !run.out().contains("config") || !run.out().contains("parses"),
        "{}",
        run.all()
    );
    assert_eq!(r.snapshot(), before);
}

/// Nit: an alias to a program the config's `path.prepend` provides is fine.
#[test]
fn doctor_counts_the_configs_path_prepend_when_it_looks_for_alias_programs() {
    let r = Rig::new("/bin/bash");
    let tools = r.home.join("tools");
    std::fs::create_dir(&tools).unwrap();
    exec(&tools.join("mytool"), "#!/bin/sh\nexit 0\n");
    r.write(
        ".oxshrc",
        "[path]\nprepend = [\"~/tools\"]\n[aliases]\nmt = \"mytool --x\"\nnope = \"nosuchtool\"\n",
    );
    let run = r.run(&["--doctor"]);
    assert!(!run.out().contains("alias mt "), "{}", run.all());
    assert!(
        run.out().contains("alias nope runs `nosuchtool`"),
        "{}",
        run.all()
    );
}

/// Nit: a ~/.oxshrc link to nothing is reported as that.
#[test]
fn doctor_reports_a_dangling_oxshrc_as_dangling() {
    let r = Rig::new("/bin/bash");
    std::os::unix::fs::symlink(r.home.join("nowhere"), r.home.join(".oxshrc")).unwrap();
    let run = r.run(&["--doctor"]);
    assert_eq!(run.rc(), 1, "{}", run.all());
    assert!(
        run.out()
            .contains("symbolic link to something that does not exist"),
        "{}",
        run.all()
    );
    assert!(
        !run.out().contains("does not exist); the built-in"),
        "{}",
        run.all()
    );
}

/// B1: ANOTHER account's login shell is this binary.
#[test]
fn uninstall_refuses_while_another_account_uses_the_binary_and_when_the_list_is_unreadable() {
    if running_as_root() {
        return;
    }
    let r = Rig::new("/bin/bash");
    // `getent passwd NAME` is the invoker (bash); `getent passwd` lists bob too
    exec(
        &r.stubs.join("getent"),
        &format!(
            "#!/bin/sh\nif [ $# -eq 1 ]; then echo 'root:x:0:0::/root:/bin/bash'; echo 'bob:x:1001:1001::/home/bob:{}'; fi\necho 'ana:x:1000:1000::/home/ana:/bin/bash'\n",
            r.bin.display()
        ),
    );
    let before = r.snapshot();
    for args in [
        &["--uninstall", "--yes"][..],
        &["--uninstall", "--yes", "--purge"],
        &["--uninstall", "--dry-run"],
    ] {
        let run = r.run(args);
        assert_eq!(run.rc(), 1, "{args:?}: {}", run.all());
        assert!(run.err().contains("bob"), "{}", run.all());
        assert!(run.err().contains("Nothing was changed"), "{}", run.all());
        assert!(r.bin.exists());
        assert_eq!(r.snapshot(), before);
        assert!(!run.sudo);
    }
    // the invoker looks fine, the full list cannot be had: fail closed
    exec(
        &r.stubs.join("getent"),
        "#!/bin/sh\nif [ $# -eq 1 ]; then exit 2; fi\necho 'ana:x:1000:1000::/home/ana:/bin/bash'\n",
    );
    let run = r.run(&["--uninstall", "--yes"]);
    assert_eq!(run.rc(), 1, "{}", run.all());
    assert!(
        run.err().contains("cannot check whether another account"),
        "{}",
        run.all()
    );
    assert!(r.bin.exists());
}

/// Nit: `--purge` with a relative HOME deletes nothing.
#[test]
fn uninstall_purge_refuses_a_relative_home() {
    if running_as_root() {
        return;
    }
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "x = 1\n");
    let mut c = r.command(&r.bin);
    c.env("HOME", "home").current_dir(r.home.parent().unwrap());
    let out = c.args(["--uninstall", "--yes", "--purge"]).output_retry();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("--purge needs HOME"));
    assert!(r.bin.exists() && r.home.join(".oxshrc").exists());
}

// ── review round 2 (PR #46) ──────────────────────────────────────────────

/// A `getent` stub: `getent passwd NAME` is the invoker (bash); the bare
/// `getent passwd` prints `head_cmd`'s output, then bob (this binary), then ana.
fn getent_with_long_list(r: &Rig, head_cmd: &str) {
    exec(
        &r.stubs.join("getent"),
        &format!(
            "#!/bin/sh\nif [ $# -eq 1 ]; then\n  {head_cmd}\n  echo 'bob:x:1001:1001::/home/bob:{}'\nfi\necho 'ana:x:1000:1000::/home/ana:/bin/bash'\n",
            r.bin.display()
        ),
    );
}

/// R2-B1: a listing longer than the capture limit (32 MiB) is not parsed as a
/// prefix: bob, whose line is past the cut, must still stop the uninstall.
/// The two cut positions that used to parse: at a line end, and inside a
/// line's shell field.
#[test]
fn uninstall_refuses_a_listing_longer_than_the_limit_whatever_the_cut() {
    if running_as_root() {
        return;
    }
    // 32 MiB = 524288 lines of exactly 64 bytes: the old cut fell on a line end.
    // The second variant uses 70-byte lines so the cut falls inside a shell field.
    let line64 = format!("u:x:1:1::/home/u:/bin/{}", "a".repeat(64 - 24 - 1));
    let line70 = format!("u:x:1:1::/home/u:/bin/{}", "a".repeat(70 - 24 - 1));
    for (name, line, bytes) in [
        ("line end", line64, 32usize << 20),
        ("mid shell field", line70, (32usize << 20) + 100),
    ] {
        let r = Rig::new("/bin/bash");
        getent_with_long_list(
            &r,
            &format!("/usr/bin/yes '{line}' | /usr/bin/head -c {bytes}; echo"),
        );
        let before = r.snapshot();
        let run = r.run(&["--uninstall", "--yes"]);
        assert_eq!(run.rc(), 1, "{name}: {}", run.all());
        assert!(
            run.err().contains("cannot check whether another account"),
            "{name}: {}",
            run.all()
        );
        assert!(run.err().contains("more than"), "{name}: {}", run.all());
        assert!(r.bin.exists(), "{name}: the binary must stay");
        assert_eq!(r.snapshot(), before, "{name}");
        assert!(!run.sudo);
    }
}

/// R2-N1: a helper that leaves a background process holding its stdout must
/// not hang `--doctor`.
#[test]
fn doctor_does_not_hang_on_a_helper_that_leaves_a_background_process() {
    let r = Rig::new("/bin/bash");
    exec(
        &r.stubs.join("id"),
        "#!/bin/sh\necho ana\n/bin/sleep 30 &\n",
    );
    let t = std::time::Instant::now();
    let run = r.run(&["--doctor"]);
    assert!(
        t.elapsed() < std::time::Duration::from_secs(15),
        "{:?}",
        t.elapsed()
    );
    assert!(run.out().contains("login shell"), "{}", run.all());
}

/// R2-B2 end to end: nothing the user typed after the backup is lost. The
/// stub `sudo` is only reached when /etc/shells lists the binary, which the
/// jail's real /etc/shells does not, so this checks the unchanged-file path
/// and the report format; the changed-file path is the unit test.
#[test]
fn uninstall_purge_still_deletes_unchanged_files_and_names_the_backups() {
    if running_as_root() {
        return;
    }
    let r = Rig::new("/bin/bash");
    r.write(".oxshrc", "x = 1\n");
    r.write(".oxsh_history", "ls\n");
    let run = r.run(&["--uninstall", "--yes", "--purge"]);
    assert_eq!(run.rc(), 0, "{}", run.all());
    assert!(run.out().contains("backed up"), "{}", run.all());
    assert!(!r.home.join(".oxshrc").exists());
    let baks: Vec<_> = std::fs::read_dir(&r.home)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".bak."))
        .collect();
    assert_eq!(baks.len(), 2, "{baks:?}");
}

// ── --set-login-shell (PR-I4) ─────────────────────────────────────────────

/// The copy of the binary lives in a user-owned temp dir, so the policy check
/// refuses it: nothing can reach `chsh`. Usage errors are checked too.
#[test]
fn set_login_shell_refuses_a_user_owned_binary_and_runs_no_chsh() {
    let r = Rig::new("/bin/bash");
    let before = r.snapshot();
    for args in [
        &["--set-login-shell"][..],
        &["--set-login-shell", "--dry-run"],
        &["--set-login-shell", "--yes"],
    ] {
        let run = r.run(args);
        assert_eq!(run.rc(), 1, "{args:?}: {}", run.all());
        assert!(
            run.all().contains("cannot be a login shell") || run.all().contains("not as root"),
            "{args:?}: {}",
            run.all()
        );
        assert!(
            run.all().contains("cannot run script files yet"),
            "the warning is always printed: {}",
            run.all()
        );
        assert!(!run.sudo);
    }
    assert_eq!(r.snapshot(), before);
}

#[test]
fn set_login_shell_usage_errors() {
    let r = Rig::new("/bin/bash");
    for args in [
        &["--set-login-shell", "--purge"][..],
        &["--set-login-shell", "--uninstall"],
        &["--set-login-shell", "--doctor"],
        &["--set-login-shell", "x"],
        &["--set-login-shell", "--yes", "--yes"],
        &["--set-login-shell", "--dry-run", "--dry-run"],
        &["-l", "--set-login-shell"],
    ] {
        let run = r.run(args);
        assert_eq!(run.rc(), 2, "{args:?}: {}", run.all());
    }
    // after -c it is data
    let run = r.run(&["-c", "echo \"$2\"", "x", "--set-login-shell"]);
    assert_eq!(run.rc(), 0, "{}", run.all());
    assert_eq!(run.out().trim(), "--set-login-shell");
}
