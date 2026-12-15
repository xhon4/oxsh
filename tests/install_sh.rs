//! `install.sh` (PR-I1): MSRV gate, no root, no `$USER` dependence, sudo only
//! when needed, honest exit status.
//!
//! The script runs with an empty environment and a PATH made only of a stub
//! directory (fake `cargo`, `rustc`, `sudo`, `id`) and a directory of symlinks
//! to the few system tools it needs. No real `sudo` or compiler is ever on that
//! PATH, so nothing here can escalate, build, or touch the system.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TOOLS: &[&str] = &[
    "bash", "env", "dirname", "grep", "sed", "awk", "head", "du", "cut", "install", "mkdir", "id",
    "cat", "chmod", "rm", "cp",
];

fn host_tool(name: &str) -> PathBuf {
    for dir in ["/usr/bin", "/bin", "/usr/local/bin"] {
        let p = Path::new(dir).join(name);
        if p.is_file() {
            return p;
        }
    }
    panic!("host tool {name} not found");
}

/// Executing a file this process just wrote can fail with ETXTBSY when another
/// test thread forked while it was still open for writing; a retry succeeds.
fn output_retry(c: &mut Command) -> Output {
    for _ in 0..200 {
        match c.output() {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(o)
                if String::from_utf8_lossy(&o.stderr).contains("Text file busy")
                    || String::from_utf8_lossy(&o.stdout).contains("Text file busy") =>
            {
                // a stub script was executed while another test thread's fork
                // still held it open for writing ("bad interpreter: Text file
                // busy"); the same race, reported by the shell instead of exec
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other.unwrap(),
        }
    }
    c.output().unwrap()
}

fn write_exec(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Setup {
    root: tempfile::TempDir,
    repo: PathBuf,
    stubs: PathBuf,
    tools: PathBuf,
    log: PathBuf,
    home: PathBuf,
}

const FAKE_CARGO: &str = r#"#!/bin/sh
echo "cargo $*" >> "$LOG"
[ "$1" = build ] || exit 1
d="${CARGO_TARGET_DIR:-target}/release"
mkdir -p "$d"
cat > "$d/oxsh" <<'EOS'
#!/bin/sh
echo "oxsh $*" >> "$LOG"
case "$1" in
  --version) echo "oxsh 0.0.0" ;;
  --setup|--init) exit "${FAKE_SETUP_RC:-0}" ;;
esac
exit 0
EOS
chmod 755 "$d/oxsh"
"#;

/// `id -u` always reports an ordinary user, so the suite behaves the same when
/// `cargo test` itself runs as root (a `rust:*` container). The root refusal is
/// tested by replacing this stub with one that says 0.
const FAKE_ID: &str = "#!/bin/sh\necho 1000\n";

const FAKE_RUSTC: &str = "#!/bin/sh\necho \"rustc $FAKE_RUSTC_VERSION (fake 2026-01-01)\"\n";

/// Logs, optionally makes `$STUB_CHMOD` writable (to model what a real sudo
/// is allowed to do), then runs the command.
const FAKE_SUDO: &str = r#"#!/bin/sh
echo "sudo $*" >> "$LOG"
[ -n "$STUB_CHMOD" ] && chmod u+w "$STUB_CHMOD"
exec "$@"
"#;

fn setup() -> Setup {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let stubs = root.path().join("stubs");
    let tools = root.path().join("tools");
    let home = root.path().join("home");
    for d in [&repo, &stubs, &tools, &home] {
        std::fs::create_dir(d).unwrap();
    }
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"),
        repo.join("install.sh"),
    )
    .unwrap();
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"oxsh\"\nversion = \"0.0.0\"\nrust-version = \"1.88\"\n",
    )
    .unwrap();
    for t in TOOLS {
        std::os::unix::fs::symlink(host_tool(t), tools.join(t)).unwrap();
    }
    write_exec(&stubs.join("cargo"), FAKE_CARGO);
    write_exec(&stubs.join("rustc"), FAKE_RUSTC);
    write_exec(&stubs.join("sudo"), FAKE_SUDO);
    write_exec(&stubs.join("id"), FAKE_ID);
    let log = root.path().join("log");
    std::fs::write(&log, "").unwrap();
    Setup {
        root,
        repo,
        stubs,
        tools,
        log,
        home,
    }
}

impl Setup {
    fn run(&self, rustc: &str, extra: &[(&str, &str)], without_stub: &[&str]) -> Output {
        self.run_in(&self.repo, rustc, extra, without_stub)
    }
    fn run_in(
        &self,
        cwd: &Path,
        rustc: &str,
        extra: &[(&str, &str)],
        without_stub: &[&str],
    ) -> Output {
        self.run_with("/bin/bash", cwd, rustc, extra, without_stub)
    }
    fn run_with(
        &self,
        interpreter: &str,
        cwd: &Path,
        rustc: &str,
        extra: &[(&str, &str)],
        without_stub: &[&str],
    ) -> Output {
        output_retry(&mut self.command(interpreter, cwd, rustc, extra, without_stub))
    }
    /// `install.sh ARGS...` with the default environment of [`Setup::run`].
    fn run_args(&self, args: &[&str], extra: &[(&str, &str)], without_stub: &[&str]) -> Output {
        output_retry(
            self.command("/bin/bash", &self.repo, "1.100.1", extra, without_stub)
                .args(args),
        )
    }
    fn command(
        &self,
        interpreter: &str,
        cwd: &Path,
        rustc: &str,
        extra: &[(&str, &str)],
        without_stub: &[&str],
    ) -> Command {
        // Per-run PATH: the stubs minus the ones the test removes, then the tools.
        let stubs = self.root.path().join("stubs-run");
        let _ = std::fs::remove_dir_all(&stubs);
        std::fs::create_dir(&stubs).unwrap();
        for entry in std::fs::read_dir(&self.stubs).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if !without_stub.contains(&name.to_string_lossy().as_ref()) {
                std::fs::copy(entry.path(), stubs.join(&name)).unwrap();
            }
        }
        let mut c = Command::new(interpreter);
        c.arg(self.repo.join("install.sh"))
            .current_dir(cwd)
            .env_clear()
            .env(
                "PATH",
                format!("{}:{}", stubs.display(), self.tools.display()),
            )
            .env("HOME", &self.home)
            .env("LOG", &self.log)
            .env("FAKE_RUSTC_VERSION", rustc)
            .envs(extra.iter().copied());
        c
    }
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap()
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn rc(o: &Output) -> i32 {
    o.status.code().expect("killed by a signal")
}

#[test]
fn an_old_rust_is_refused_before_any_build() {
    for v in ["1.85.1", "1.87.9", "1.0.0", "0.99.0"] {
        let s = setup();
        let dest = s.root.path().join("bin");
        let o = s.run(v, &[("INSTALL_DIR", dest.to_str().unwrap())], &[]);
        let t = text(&o);
        assert_eq!(rc(&o), 1, "{v}: {t}");
        assert!(t.contains("1.88") && t.contains(v), "{v}: {t}");
        assert!(t.contains("rustup"), "{v}: {t}");
        assert!(
            !s.log().contains("cargo build"),
            "{v}: build must not start"
        );
        assert!(!dest.exists(), "{v}");
    }
}

#[test]
fn the_version_comparison_is_numeric_not_textual() {
    // "1.100.1" < "1.88" as text; it is newer as a number.
    for v in ["1.88.0", "1.88.3", "1.89.0-nightly", "1.100.1", "2.0.0"] {
        let s = setup();
        let dest = s.root.path().join("bin");
        let o = s.run(v, &[("INSTALL_DIR", dest.to_str().unwrap())], &[]);
        assert_eq!(rc(&o), 0, "{v}: {}", text(&o));
        assert!(s.log().contains("cargo build --release --locked"), "{v}");
    }
    // Garbage from rustc is an error, not a pass.
    let s = setup();
    let o = s.run("banana", &[], &[]);
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert!(!s.log().contains("cargo build"));
}

#[test]
fn a_clean_environment_without_user_or_logname_works() {
    let s = setup();
    let dest = s.root.path().join("bin");
    let o = s.run("1.100.1", &[("INSTALL_DIR", dest.to_str().unwrap())], &[]);
    let t = text(&o);
    assert_eq!(rc(&o), 0, "{t}");
    assert!(!t.contains("unbound variable"), "{t}");
}

#[test]
fn it_refuses_to_run_as_root_and_builds_nothing() {
    let s = setup();
    write_exec(&s.stubs.join("id"), "#!/bin/sh\necho 0\n");
    let o = s.run("1.100.1", &[], &[]);
    let t = text(&o);
    assert_eq!(rc(&o), 1, "{t}");
    assert!(t.contains("Do not run this script as root"), "{t}");
    assert_eq!(s.log(), "", "nothing may run: {}", s.log());
    // ... and `sudo ./install.sh` (SUDO_USER set, uid 0) is no exception.
    let o = s.run("1.100.1", &[("SUDO_USER", "alice")], &[]);
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert_eq!(s.log(), "");
}

#[test]
fn a_user_owned_prefix_never_calls_sudo_and_only_writes_the_config() {
    let s = setup();
    let dest = s.root.path().join("prefix").join("bin");
    let o = s.run("1.100.1", &[("INSTALL_DIR", dest.to_str().unwrap())], &[]);
    let t = text(&o);
    assert_eq!(rc(&o), 0, "{t}");
    let log = s.log();
    assert!(!log.contains("sudo"), "{log}");
    assert!(log.contains("oxsh --init"), "{log}");
    assert!(
        !log.contains("--setup"),
        "a user-writable binary is never registered: {log}"
    );
    let bin = dest.join("oxsh");
    assert_eq!(
        std::fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(
        !t.contains("chsh"),
        "install.sh has no chsh line of its own: {t}"
    );
    assert!(t.contains("not offered as a login shell"), "{t}");
}

/// A directory the current user cannot write to, or `None` when this process
/// ignores directory permissions (a real root): the script's `-w` test then
/// sees every directory as writable, so a protected prefix cannot be modelled.
fn read_only_dir(s: &Setup) -> Option<PathBuf> {
    let dir = s.root.path().join("sysdir");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(dir.join("probe"), "").is_ok() {
        return None;
    }
    Some(dir)
}

/// What the script does when it is run (as the stubbed ordinary user) by a
/// process that ignores directory permissions: the directory counts as
/// writable, so no sudo, no registration, only `--init`. This replaces the
/// protected-prefix tests in that environment.
fn assert_root_like_process_takes_the_user_owned_path(s: &Setup, test: &str) {
    eprintln!(
        "{test}: this process ignores directory permissions (uid 0 with DAC override), so a \
         protected prefix cannot be modelled; asserting the writable-prefix behaviour instead"
    );
    let dir = s.root.path().join("sysdir");
    let o = s.run("1.100.1", &[("INSTALL_DIR", dir.to_str().unwrap())], &[]);
    assert_eq!(rc(&o), 0, "{}", text(&o));
    let log = s.log();
    assert!(!log.contains("sudo"), "{log}");
    assert!(
        log.contains("oxsh --init") && !log.contains("--setup"),
        "{log}"
    );
}

#[test]
fn a_protected_prefix_uses_sudo_only_for_the_copy_then_runs_setup() {
    let s = setup();
    let Some(dir) = read_only_dir(&s) else {
        return assert_root_like_process_takes_the_user_owned_path(&s, "protected_prefix");
    };
    let o = s.run(
        "1.100.1",
        &[
            ("INSTALL_DIR", dir.to_str().unwrap()),
            ("STUB_CHMOD", dir.to_str().unwrap()),
        ],
        &[],
    );
    let t = text(&o);
    assert_eq!(rc(&o), 0, "{t}");
    let log = s.log();
    let sudo_lines: Vec<_> = log.lines().filter(|l| l.starts_with("sudo ")).collect();
    assert_eq!(sudo_lines.len(), 2, "{log}");
    assert!(sudo_lines[0].starts_with("sudo mkdir -p "), "{log}");
    assert!(sudo_lines[1].starts_with("sudo install -m 755 "), "{log}");
    assert!(
        !log.lines().any(|l| l.starts_with("sudo cargo")),
        "never build as root: {log}"
    );
    assert!(log.contains("oxsh --setup"), "{log}");
    assert!(!t.contains("chsh"), "{t}");
}

#[test]
fn a_failed_setup_is_reported_honestly_with_a_failing_status() {
    let s = setup();
    let Some(dir) = read_only_dir(&s) else {
        // The same honesty rule is asserted for every uid by
        // `a_failed_init_is_reported_honestly_with_a_failing_status` below.
        return assert_root_like_process_takes_the_user_owned_path(&s, "failed_setup");
    };
    let o = s.run(
        "1.100.1",
        &[
            ("INSTALL_DIR", dir.to_str().unwrap()),
            ("STUB_CHMOD", dir.to_str().unwrap()),
            ("FAKE_SETUP_RC", "1"),
        ],
        &[],
    );
    let t = text(&o);
    assert_eq!(rc(&o), 1, "{t}");
    assert!(t.contains("setup did not finish"), "{t}");
    assert!(!t.contains("installed successfully"), "{t}");
}

#[test]
fn a_protected_prefix_without_sudo_is_a_clear_error_and_builds_no_install() {
    let s = setup();
    let Some(dir) = read_only_dir(&s) else {
        return assert_root_like_process_takes_the_user_owned_path(&s, "no_sudo");
    };
    let o = s.run(
        "1.100.1",
        &[("INSTALL_DIR", dir.to_str().unwrap())],
        &["sudo"],
    );
    let t = text(&o);
    assert_eq!(rc(&o), 1, "{t}");
    assert!(t.contains("sudo is not available"), "{t}");
    assert!(!dir.join("oxsh").exists());
}

#[test]
fn a_directory_that_is_not_the_oxsh_repo_is_refused() {
    let s = setup();
    std::fs::write(s.repo.join("Cargo.toml"), "[package]\nname = \"other\"\n").unwrap();
    let o = s.run("1.100.1", &[], &[]);
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert_eq!(s.log(), "");
}

#[test]
fn it_builds_from_the_script_directory_and_honours_cargo_target_dir() {
    let s = setup();
    let dest = s.root.path().join("bin");
    let target = s.root.path().join("elsewhere");
    let o = s.run_in(
        s.root.path(), // not the repository
        "1.100.1",
        &[
            ("INSTALL_DIR", dest.to_str().unwrap()),
            ("CARGO_TARGET_DIR", target.to_str().unwrap()),
        ],
        &[],
    );
    assert_eq!(rc(&o), 0, "{}", text(&o));
    assert!(
        target.join("release/oxsh").is_file(),
        "built into CARGO_TARGET_DIR"
    );
    assert!(dest.join("oxsh").is_file());
    assert!(!s.root.path().join("target").exists());
}

#[test]
fn a_failed_init_is_reported_honestly_with_a_failing_status() {
    // Works for every uid: a user-owned prefix, and the config step fails.
    let s = setup();
    let dest = s.root.path().join("bin");
    let o = s.run(
        "1.100.1",
        &[
            ("INSTALL_DIR", dest.to_str().unwrap()),
            ("FAKE_SETUP_RC", "1"),
        ],
        &[],
    );
    let t = text(&o);
    assert_eq!(rc(&o), 1, "{t}");
    assert!(t.contains("setup did not finish"), "{t}");
    assert!(!t.contains("installed successfully"), "{t}");
    assert!(dest.join("oxsh").is_file(), "the binary stays installed");
}

#[test]
fn it_refuses_to_run_under_sh_or_dash_with_a_clear_message() {
    let Some(dash) = ["/usr/bin/dash", "/bin/dash"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
    else {
        eprintln!("SKIPPED: dash is not installed on this machine");
        return;
    };
    for interpreter in [dash, "/bin/sh"] {
        // /bin/sh may be bash itself (Fedora, macOS); then the script is fine.
        let s = setup();
        // Even with a uid-0 `id`, the guard must speak before anything else.
        write_exec(&s.stubs.join("id"), "#!/bin/sh\necho 0\n");
        let o = s.run_with(interpreter, &s.repo, "1.100.1", &[], &[]);
        let t = text(&o);
        let is_bash = interpreter == "/bin/sh"
            && Command::new(interpreter)
                .args(["-c", "test -n \"$BASH_VERSION\""])
                .status()
                .is_ok_and(|st| st.success());
        if is_bash {
            continue;
        }
        assert_eq!(rc(&o), 1, "{interpreter}: {t}");
        assert!(
            t.contains("needs bash") && t.contains("bash install.sh"),
            "{interpreter}: {t}"
        );
        assert!(
            !t.contains("not found") && !t.contains("Bad substitution"),
            "{interpreter}: {t}"
        );
        assert_eq!(s.log(), "", "{interpreter}: nothing may run");
    }
}

#[test]
fn a_relative_install_dir_is_relative_to_where_the_script_was_started() {
    let s = setup();
    let cwd = s.root.path().join("elsewhere");
    std::fs::create_dir(&cwd).unwrap();
    let o = s.run_in(&cwd, "1.100.1", &[("INSTALL_DIR", "rel/bin")], &[]);
    let t = text(&o);
    assert_eq!(rc(&o), 0, "{t}");
    let cwd = cwd.canonicalize().unwrap();
    assert!(cwd.join("rel/bin/oxsh").is_file(), "{t}");
    assert!(
        !s.repo.join("rel").exists(),
        "must not land inside the repository"
    );
    assert!(
        t.contains(&format!("{}/rel/bin/oxsh", cwd.display())),
        "{t}"
    );
    // A directory named like an option is just a directory.
    let o = s.run_in(&cwd, "1.100.1", &[("INSTALL_DIR", "-x")], &[]);
    assert_eq!(rc(&o), 0, "{}", text(&o));
    assert!(cwd.join("-x/oxsh").is_file());
}

#[test]
fn a_literal_tilde_in_install_dir_is_refused_not_created_in_the_repo() {
    for dir in ["~", "~/bin", "~/.local/bin"] {
        let s = setup();
        let o = s.run("1.100.1", &[("INSTALL_DIR", dir)], &[]);
        let t = text(&o);
        assert_eq!(rc(&o), 1, "{dir}: {t}");
        assert!(
            t.contains("literal '~'") && t.contains("$HOME"),
            "{dir}: {t}"
        );
        assert_eq!(s.log(), "", "{dir}: nothing may run");
        assert!(!s.repo.join("~").exists(), "{dir}");
    }
}

#[test]
fn rust_versions_with_leading_zeros_are_compared_as_decimals() {
    // "1.088.0" is 1.88, not an invalid octal number that slips through.
    let s = setup();
    let o = s.run("1.087.0", &[], &[]);
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert!(!text(&o).contains("value too great"), "{}", text(&o));
    assert!(!s.log().contains("cargo build"));
    let s = setup();
    let dest = s.root.path().join("bin");
    let o = s.run("1.088.0", &[("INSTALL_DIR", dest.to_str().unwrap())], &[]);
    assert_eq!(rc(&o), 0, "{}", text(&o));
    assert!(!text(&o).contains("value too great"), "{}", text(&o));
}

// ── PR-I3: --help, --dry-run, --uninstall ─────────────────────────────

/// A fake installed `oxsh` that records how it was called.
const FAKE_INSTALLED: &str =
    "#!/bin/sh\necho \"installed-oxsh $*\" >> \"$LOG\"\nexit \"${FAKE_UNINSTALL_RC:-0}\"\n";

fn install_fake(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join("oxsh");
    write_exec(&p, FAKE_INSTALLED);
    p
}

#[test]
fn help_exits_zero_and_changes_nothing() {
    for flag in ["--help", "-h"] {
        let s = setup();
        let o = s.run_args(&[flag], &[], &["cargo", "rustc", "sudo"]);
        let t = text(&o);
        assert_eq!(rc(&o), 0, "{t}");
        assert!(
            t.contains("--uninstall") && t.contains("--dry-run") && t.contains("INSTALL_DIR"),
            "{t}"
        );
        assert_eq!(s.log(), "");
    }
}

#[test]
fn unknown_arguments_are_a_usage_error_before_anything_runs() {
    for args in [
        &["--bogus"][..],
        &["uninstall"],
        &["--dry-run", "extra"],
        &["--purge"],
        &["--yes"],
        &["--dry-run", "--purge"],
        &["--uninstall=1"],
    ] {
        let s = setup();
        let dest = s.root.path().join("bin");
        let o = s.run_args(args, &[("INSTALL_DIR", dest.to_str().unwrap())], &[]);
        assert_eq!(rc(&o), 2, "{args:?}: {}", text(&o));
        assert_eq!(s.log(), "", "{args:?}: nothing ran");
        assert!(!dest.exists(), "{args:?}");
    }
}

#[test]
fn dry_run_prints_the_steps_and_builds_installs_nothing() {
    // a user-owned prefix: no sudo anywhere in the plan
    let s = setup();
    let dest = s.root.path().join("bin");
    let o = s.run_args(
        &["--dry-run"],
        &[("INSTALL_DIR", dest.to_str().unwrap())],
        &[],
    );
    let t = text(&o);
    assert_eq!(rc(&o), 0, "{t}");
    assert!(t.contains("cargo build --release --locked"), "{t}");
    assert!(t.contains("--init") && !t.contains("sudo install"), "{t}");
    assert_eq!(s.log(), "", "no cargo, no sudo, no oxsh was run");
    assert!(!dest.exists());
    assert!(!s.repo.join("target").exists());
    // a protected prefix: the plan names sudo, and still does not call it
    if let Some(dir) = read_only_dir(&s) {
        let o = s.run_args(
            &["--dry-run"],
            &[("INSTALL_DIR", dir.to_str().unwrap())],
            &[],
        );
        let t = text(&o);
        assert_eq!(rc(&o), 0, "{t}");
        assert!(
            t.contains("sudo install -m 755") && t.contains("--setup"),
            "{t}"
        );
        assert_eq!(s.log(), "");
        assert!(!dir.join("oxsh").exists());
    }
}

#[test]
fn dry_run_still_refuses_an_old_rust_and_a_missing_sudo() {
    let s = setup();
    let dest = s.root.path().join("bin");
    let o = s
        .command(
            "/bin/bash",
            &s.repo,
            "1.70.0",
            &[("INSTALL_DIR", dest.to_str().unwrap())],
            &[],
        )
        .arg("--dry-run")
        .output()
        .unwrap();
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert!(text(&o).contains("1.88"), "{}", text(&o));
    if let Some(dir) = read_only_dir(&s) {
        let o = s.run_args(
            &["--dry-run"],
            &[("INSTALL_DIR", dir.to_str().unwrap())],
            &["sudo"],
        );
        assert_eq!(rc(&o), 1, "{}", text(&o));
        assert!(text(&o).contains("sudo is not available"), "{}", text(&o));
    }
}

#[test]
fn a_missing_sudo_is_found_before_the_build_not_after() {
    let s = setup();
    let Some(dir) = read_only_dir(&s) else { return };
    let o = s.run(
        "1.100.1",
        &[("INSTALL_DIR", dir.to_str().unwrap())],
        &["sudo"],
    );
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert!(
        !s.log().contains("cargo build"),
        "the build must not start: {}",
        s.log()
    );
}

/// U20: the wrapper runs the installed binary with the same flags.
#[test]
fn uninstall_runs_the_installed_binary_with_the_flags_given() {
    for (args, want) in [
        (&["--uninstall"][..], "--uninstall"),
        (&["--uninstall", "--dry-run"], "--uninstall --dry-run"),
        (
            &["--uninstall", "--yes", "--purge"],
            "--uninstall --purge --yes",
        ),
        (
            &["--purge", "--uninstall", "--dry-run", "--yes"],
            "--uninstall --dry-run --purge --yes",
        ),
    ] {
        let s = setup();
        let dir = s.root.path().join("with space").join("it's");
        install_fake(&dir);
        let o = s.run_args(
            args,
            &[("INSTALL_DIR", dir.to_str().unwrap())],
            &["cargo", "rustc", "sudo"],
        );
        assert_eq!(rc(&o), 0, "{args:?}: {}", text(&o));
        assert_eq!(s.log().trim(), format!("installed-oxsh {want}"), "{args:?}");
    }
}

#[test]
fn uninstall_passes_the_exit_status_of_the_binary_through() {
    let s = setup();
    let dir = s.root.path().join("bin");
    install_fake(&dir);
    let o = s.run_args(
        &["--uninstall", "--yes"],
        &[
            ("INSTALL_DIR", dir.to_str().unwrap()),
            ("FAKE_UNINSTALL_RC", "1"),
        ],
        &[],
    );
    assert_eq!(rc(&o), 1);
}

/// U22: no cargo, no rustc, no sudo are needed (or touched) to uninstall.
#[test]
fn uninstall_needs_no_toolchain() {
    let s = setup();
    let dir = s.root.path().join("bin");
    install_fake(&dir);
    let o = s.run_args(
        &["--uninstall", "--yes"],
        &[("INSTALL_DIR", dir.to_str().unwrap())],
        &["cargo", "rustc", "sudo"],
    );
    assert_eq!(rc(&o), 0, "{}", text(&o));
    assert!(
        !s.log().contains("cargo") && !s.log().contains("sudo"),
        "{}",
        s.log()
    );
}

#[test]
fn uninstall_without_an_installed_binary_or_with_a_symlink_is_refused() {
    let s = setup();
    let dir = s.root.path().join("bin");
    std::fs::create_dir(&dir).unwrap();
    let o = s.run_args(
        &["--uninstall", "--yes"],
        &[("INSTALL_DIR", dir.to_str().unwrap())],
        &[],
    );
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert!(text(&o).contains("no oxsh found at"), "{}", text(&o));
    assert_eq!(s.log(), "");
    // a symlink is never followed by the wrapper
    let real = install_fake(&s.root.path().join("elsewhere"));
    std::os::unix::fs::symlink(&real, dir.join("oxsh")).unwrap();
    let o = s.run_args(
        &["--uninstall", "--yes"],
        &[("INSTALL_DIR", dir.to_str().unwrap())],
        &[],
    );
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert!(text(&o).contains("is a symlink"), "{}", text(&o));
    assert_eq!(s.log(), "");
    assert!(real.exists());
}

#[test]
fn uninstall_as_root_is_refused_like_install() {
    let s = setup();
    let dir = s.root.path().join("bin");
    install_fake(&dir);
    write_exec(&s.stubs.join("id"), "#!/bin/sh\necho 0\n");
    let o = s.run_args(
        &["--uninstall", "--yes"],
        &[("INSTALL_DIR", dir.to_str().unwrap())],
        &[],
    );
    assert_eq!(rc(&o), 1, "{}", text(&o));
    assert_eq!(s.log(), "");
}

#[test]
fn every_tilde_install_dir_is_refused_not_just_the_bare_one() {
    for d in ["~", "~/bin", "~root/bin", "~nobody", "~+/x"] {
        for args in [&[][..], &["--dry-run"], &["--uninstall"]] {
            let s = setup();
            let o = s.run_args(args, &[("INSTALL_DIR", d)], &[]);
            assert_eq!(rc(&o), 1, "{d} {args:?}: {}", text(&o));
            assert!(text(&o).contains('~'), "{d}: {}", text(&o));
            assert_eq!(s.log(), "");
            assert!(
                !s.repo.join(d).exists() && !s.repo.join("~").exists(),
                "{d}"
            );
        }
    }
}

#[test]
fn a_relative_install_dir_works_for_uninstall_too() {
    let s = setup();
    install_fake(&s.repo.join("rel"));
    let o = s.run_args(&["--uninstall", "--yes"], &[("INSTALL_DIR", "rel")], &[]);
    assert_eq!(rc(&o), 0, "{}", text(&o));
    assert!(
        s.log().contains("installed-oxsh --uninstall --yes"),
        "{}",
        s.log()
    );
}
