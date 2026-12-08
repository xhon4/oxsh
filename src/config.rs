use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    pub shell: ShellConfig,
    pub prompt: PromptConfig,
    pub history: HistoryConfig,
    pub aliases: HashMap<String, String>,
    pub env: HashMap<String, String>,
    pub path: PathConfig,
    pub on_startup: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ShellConfig {
    pub auto_cd: bool,
    pub glob: bool,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct PromptConfig {
    pub left: String,
    pub right: String,
    pub vi_mode: bool,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct HistoryConfig {
    pub max_size: usize,
    pub file: String,
    pub ignore_dups: bool,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
#[derive(Default)]
pub struct PathConfig {
    pub prepend: Vec<String>,
    pub scan_dirs: Vec<String>,
}


impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            auto_cd: true,
            glob: true,
        }
    }
}

impl Default for PromptConfig {
    fn default() -> Self {
        Self {
            left: "{status}{cwd}{git}{context}".into(),
            right: "{duration}".into(),
            vi_mode: false,
        }
    }
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            max_size: 50000,
            file: "~/.oxsh_history".into(),
            ignore_dups: true,
        }
    }
}


impl Config {
    pub fn load() -> Self {
        let config_path = config_file_path();
        if config_path.exists() {
            return Self::load_from(&config_path);
        }
        Config::default()
    }

    pub fn load_from(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(content) => match toml::from_str::<Config>(&content) {
                Ok(cfg) => cfg,
                Err(e) => {
                    eprintln!("oxsh: config parse error: {e}");
                    Config::default()
                }
            },
            Err(e) => {
                eprintln!("oxsh: {}: {e}", path.display());
                Config::default()
            }
        }
    }

    /// Apply env vars and PATH from config
    pub fn apply_env(&self) {
        // PATH prepend
        let mut path = std::env::var("PATH").unwrap_or_default();
        for dir in self.path.prepend.iter().rev() {
            let expanded = shellexpand::tilde(dir).to_string();
            if std::path::Path::new(&expanded).is_dir()
                && !path.split(':').any(|p| p == expanded)
            {
                path = format!("{expanded}:{path}");
            }
        }
        // Scan dirs: add all subdirectories
        for scan in &self.path.scan_dirs {
            let expanded = shellexpand::tilde(scan).to_string();
            if let Ok(entries) = std::fs::read_dir(&expanded) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let ps = p.display().to_string();
                    if p.is_dir() && !path.split(':').any(|e| e == ps) {
                        path = format!("{ps}:{path}");
                    }
                }
            }
        }
        // SAFETY: apply_env() is called at startup before any threads are spawned.
        unsafe { std::env::set_var("PATH", &path); }

        // Set env vars
        for (key, val) in &self.env {
            let expanded = shellexpand::tilde(val).to_string();
            // SAFETY: startup only, pre-threads.
            unsafe { std::env::set_var(key, &expanded); }
        }
    }
}

pub fn config_path() -> PathBuf {
    config_file_path()
}

/// Embedded default config — compiled into the binary.
/// Platform-specific: different defaults for Linux vs Windows.
fn default_config_content() -> &'static str {
    if cfg!(windows) {
        include_str!("defaults/config_windows.toml")
    } else {
        include_str!("defaults/config_linux.toml")
    }
}

/// What `--init` / `--init-force` / `--setup` managed to do about the config.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigOutcome {
    /// The default config was written to this path.
    Written(PathBuf),
    /// A config is already there; nothing was touched (`--init`, `--setup`).
    AlreadyExists(PathBuf),
    /// Nothing was written; the reason was already reported on stderr.
    Failed,
}

impl ConfigOutcome {
    /// Process exit status: only a failure is non-zero.
    pub fn exit_code(&self) -> i32 {
        i32::from(*self == ConfigOutcome::Failed)
    }
}

/// Generate the default config file at `~/.oxshrc` (Windows:
/// `%APPDATA%\oxsh\config.toml`). Never writes into the current directory:
/// with no known home directory it fails instead. Never writes a default that
/// would hide a legacy config (see [`init_config_with_legacy`]).
pub fn init_config(force: bool) -> ConfigOutcome {
    match default_config_destination() {
        Some(path) => init_config_with_legacy(&path, legacy_config_path().as_deref(), force),
        None => {
            eprintln!("oxsh: cannot determine your home directory; no config was written");
            ConfigOutcome::Failed
        }
    }
}

/// The pre-`~/.oxshrc` location the loader still reads when `~/.oxshrc` is
/// missing. `None` where `~/.oxshrc` is not the destination (Windows).
fn legacy_config_path() -> Option<PathBuf> {
    if cfg!(windows) {
        return None;
    }
    dirs::config_dir().map(|d| d.join("oxsh").join("config.toml"))
}

/// [`init_config`] with an explicit legacy path (testable).
///
/// The loader prefers `~/.oxshrc` over the legacy file, so writing a default
/// `~/.oxshrc` next to a working legacy config would silently stop it from
/// loading. When `path` does not exist and `legacy` is a regular file:
/// `--init` / `--setup` write nothing and succeed (a config is there and keeps
/// loading), `--init-force` fails (the requested new file cannot be created
/// without hiding the old one). Both say how to migrate.
pub fn init_config_with_legacy(
    path: &std::path::Path,
    legacy: Option<&std::path::Path>,
    force: bool,
) -> ConfigOutcome {
    let missing = matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if missing
        && let Some(legacy) = legacy
        && std::fs::metadata(legacy).is_ok_and(|m| m.is_file())
    {
        let migrate = migrate_command(legacy, path);
        if force {
            eprintln!(
                "oxsh: not writing {}: it would hide your existing config {}, which oxsh still loads",
                path.display(),
                legacy.display()
            );
            eprintln!("To switch to the new location first, copy it:");
            eprintln!("  {migrate}");
            eprintln!("then run oxsh --init-force again if you still want the default file.");
            return ConfigOutcome::Failed;
        }
        println!(
            "Config already exists (legacy location): {}",
            legacy.display()
        );
        println!("Not writing {}, which would hide it.", path.display());
        println!(
            "To switch to the new location, copy it (then remove the old file when you are happy):"
        );
        println!("  {migrate}");
        return ConfigOutcome::AlreadyExists(legacy.to_path_buf());
    }
    init_config_at(path, force)
}

/// `Some(why)` when something that is not a regular file (a directory, FIFO,
/// socket, device, or a symlink to one) is at `path`; shared by `--init` and
/// its dry run so both say the same thing.
fn not_a_config_file(path: &std::path::Path) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    if m.is_file() {
        return None;
    }
    let link = std::fs::symlink_metadata(path).is_ok_and(|l| l.file_type().is_symlink());
    Some(format!(
        "{} is {}{}, not a config file; move or remove it, then run oxsh --init again",
        path.display(),
        if link { "a symlink to " } else { "" },
        describe_file_type(&m.file_type()),
    ))
}

fn dangling_link_message(path: &std::path::Path) -> String {
    format!(
        "{} is a symlink to a missing file; not writing through it (fix or remove the link)",
        path.display()
    )
}

/// What `--init` / `--setup` would do about the config, decided without
/// writing anything (`--setup --dry-run`). Mirrors
/// [`init_config_with_legacy`] with `force == false`; a test runs both on a
/// matrix of states.
#[derive(Debug, PartialEq, Eq)]
pub enum InitPlan {
    /// Would write the default config (creating `create_dir` first, if any).
    Write {
        path: PathBuf,
        create_dir: Option<PathBuf>,
    },
    /// A config is there; it would be left alone.
    KeepExisting(PathBuf),
    /// A legacy config is in use; nothing would be written (`migrate` is the
    /// `cp` that moves to the new location).
    Legacy { legacy: PathBuf, migrate: String },
    /// Would fail, for this reason.
    Blocked(String),
}

pub fn plan_init(path: &std::path::Path, legacy: Option<&std::path::Path>) -> InitPlan {
    let missing = matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if missing
        && let Some(legacy) = legacy
        && std::fs::metadata(legacy).is_ok_and(|m| m.is_file())
    {
        return InitPlan::Legacy {
            legacy: legacy.to_path_buf(),
            migrate: migrate_command(legacy, path),
        };
    }
    if let Some(why) = not_a_config_file(path) {
        return InitPlan::Blocked(why);
    }
    match std::fs::metadata(path) {
        Ok(_) => return InitPlan::KeepExisting(path.to_path_buf()),
        Err(_) if std::fs::symlink_metadata(path).is_ok() => {
            return InitPlan::Blocked(dangling_link_message(path));
        }
        Err(_) => {}
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let create_dir = parent.filter(|p| !p.exists()).map(|p| p.to_path_buf());
    // The directory that must be writable: the parent, or the nearest
    // existing ancestor when it would be created.
    let probe = parent.and_then(|p| p.ancestors().find(|a| a.exists()));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(dir) = probe
        && !crate::setup::sys_writable(dir)
    {
        return InitPlan::Blocked(format!(
            "cannot write {}: {} is not writable",
            path.display(),
            dir.display()
        ));
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = probe;
    InitPlan::Write {
        path: path.to_path_buf(),
        create_dir,
    }
}

/// [`plan_init`] for the real destination.
pub fn plan_init_default() -> InitPlan {
    match default_config_destination() {
        Some(path) => plan_init(&path, legacy_config_path().as_deref()),
        None => InitPlan::Blocked(
            "cannot determine your home directory; no config would be written".to_string(),
        ),
    }
}

/// The `cp` command (for a POSIX shell) that copies the legacy config to the
/// new location; both paths are quoted so it can be pasted as it is.
pub fn migrate_command(legacy: &std::path::Path, path: &std::path::Path) -> String {
    format!(
        "cp {} {}",
        crate::setup::sh_quote_always(&legacy.to_string_lossy()),
        crate::setup::sh_quote_always(&path.to_string_lossy()),
    )
}

/// [`init_config`] for an explicit path (the testable core).
///
/// Without `force` the file is created with `O_EXCL`: an existing path is
/// never opened for writing, and a dangling symlink is not written through to
/// its (missing) target. With `force` an existing config is first copied to
/// `<path>.bak.<UTC timestamp>` (see [`backup_existing`]).
pub fn init_config_at(path: &std::path::Path, force: bool) -> ConfigOutcome {
    use std::io::Write;

    if let Some(parent) = path.parent()
        && !parent.exists()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        eprintln!("oxsh: cannot create {}: {e}", parent.display());
        return ConfigOutcome::Failed;
    }

    // Whatever is at the path (a symlink is followed) must be a regular file or
    // not exist. A directory, FIFO, socket or device is not a config: report it
    // instead of calling it "already exists", and never open it for writing
    // (opening a FIFO for writing would block forever).
    if let Some(why) = not_a_config_file(path) {
        eprintln!("oxsh: {why}");
        return ConfigOutcome::Failed;
    }

    // `--init-force` replaces a config the user may have spent time on: keep a
    // verified copy first, and write nothing if that is not possible.
    if force && std::fs::metadata(path).is_ok() {
        match backup_existing(path, &utc_stamp(now_secs())) {
            Ok(backup) => println!("Backed up the previous config to: {}", backup.display()),
            Err(e) => {
                eprintln!(
                    "oxsh: not overwriting {}: cannot back it up first ({e}); nothing was changed",
                    path.display()
                );
                return ConfigOutcome::Failed;
            }
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    if force {
        opts.create(true).truncate(true);
    } else {
        opts.create_new(true);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // `create_new` also fails for a dangling symlink: that is not a
            // config, and it must not be reported as one.
            let dangling = std::fs::symlink_metadata(path)
                .is_ok_and(|m| m.file_type().is_symlink())
                && !path.exists();
            if dangling {
                eprintln!("oxsh: {}", dangling_link_message(path));
                return ConfigOutcome::Failed;
            }
            // A regular file (checked above): the user's config, left alone.
            println!("Config already exists: {}", path.display());
            println!(
                "Use --init-force to replace it (the current file is saved as a .bak copy first)."
            );
            return ConfigOutcome::AlreadyExists(path.to_path_buf());
        }
        Err(e) => {
            eprintln!("oxsh: cannot write {}: {e}", path.display());
            return ConfigOutcome::Failed;
        }
    };

    // A hostile umask (0777) must not leave the owner without access to the
    // file they just asked for: ask for at least rw for the owner (fchmod on
    // the open file). A normal umask (022, 077) is respected as it is.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = file.metadata() {
            let mode = m.permissions().mode();
            if mode & 0o600 != 0o600 {
                let _ = file.set_permissions(std::fs::Permissions::from_mode(mode | 0o600));
            }
        }
    }

    match file.write_all(default_config_content().as_bytes()) {
        Ok(()) => {
            println!("Config written to: {}", path.display());
            println!("Edit it to customize your shell.");
            ConfigOutcome::Written(path.to_path_buf())
        }
        Err(e) => {
            eprintln!("oxsh: cannot write {}: {e}", path.display());
            ConfigOutcome::Failed
        }
    }
}

/// Copy the current config to a fresh `<path>.bak.<stamp>` next to `path`
/// (not next to a symlink's target) and return the backup's path.
///
/// The backup is created with `O_EXCL`, so nothing that already exists there
/// (a file, a directory, a symlink, even a dangling one) is overwritten or
/// followed; the next free suffix `.1` .. `.99` is used instead. Mode `0600`
/// (a config can hold tokens). The copy is flushed and its length checked
/// against the source; on any error the partial backup (a file this call
/// created) is removed and the caller must not overwrite anything.
pub fn backup_existing(path: &std::path::Path, stamp: &str) -> Result<PathBuf, String> {
    use std::io::ErrorKind;

    let mut src = std::fs::File::open(path).map_err(|e| format!("cannot read it: {e}"))?;
    let src_len = src
        .metadata()
        .map_err(|e| format!("cannot read it: {e}"))?
        .len();
    let name = path
        .file_name()
        .ok_or_else(|| "the config path has no file name".to_string())?
        .to_string_lossy()
        .into_owned();
    let dir = path.parent().unwrap_or(std::path::Path::new(""));

    for n in 0..100u32 {
        let candidate = if n == 0 {
            format!("{name}.bak.{stamp}")
        } else {
            format!("{name}.bak.{stamp}.{n}")
        };
        let target = dir.join(candidate);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut dst = match opts.open(&target) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create {}: {e}", target.display())),
        };
        // `mode(0o600)` is masked by the umask (`umask 0777` would leave 0000):
        // fix the mode on the open file itself (fchmod), before any data.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = dst.set_permissions(std::fs::Permissions::from_mode(0o600)) {
                drop(dst);
                let _ = std::fs::remove_file(&target); // created just now by this call
                return Err(format!("cannot set the mode of {}: {e}", target.display()));
            }
        }
        let copied = std::io::copy(&mut src, &mut dst).and_then(|n| dst.sync_all().map(|()| n));
        let verified = match copied {
            Ok(n) if n == src_len => dst.metadata().map(|m| m.len() == n).unwrap_or(false),
            _ => false,
        };
        if !verified {
            let why = match copied {
                Err(e) => e.to_string(),
                Ok(n) => format!("copied {n} of {src_len} bytes"),
            };
            drop(dst);
            let _ = std::fs::remove_file(&target); // a file this call just created
            return Err(format!("writing {} failed: {why}", target.display()));
        }
        return Ok(target);
    }
    Err(format!(
        "{name}.bak.{stamp} and its 99 numbered variants already exist in {}",
        dir.display()
    ))
}

/// `YYYYMMDDTHHMMSS` (UTC) for now.
pub fn now_stamp() -> String {
    utc_stamp(now_secs())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `YYYYMMDDTHHMMSS` in UTC for a Unix time (civil-from-days, no dependency).
pub fn utc_stamp(secs: u64) -> String {
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}{mo:02}{d:02}T{h:02}{m:02}{s:02}")
}

/// "a directory", "a FIFO", ... for the error message.
fn describe_file_type(ft: &std::fs::FileType) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return "a FIFO (named pipe)";
        }
        if ft.is_socket() {
            return "a socket";
        }
        if ft.is_block_device() || ft.is_char_device() {
            return "a device file";
        }
    }
    if ft.is_dir() {
        "a directory"
    } else {
        "not a regular file"
    }
}

/// Where the config file should live by default (for new installs); `None`
/// when the platform reports no home/config directory.
fn default_config_destination() -> Option<PathBuf> {
    if cfg!(windows) {
        // Windows: %APPDATA%\oxsh\config.toml
        dirs::config_dir().map(|d| d.join("oxsh").join("config.toml"))
    } else {
        // Linux/macOS: ~/.oxshrc
        dirs::home_dir().map(|h| h.join(".oxshrc"))
    }
}

fn config_file_path() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));

    // Primary: ~/.oxshrc (Linux/macOS)
    let oxshrc = home.join(".oxshrc");
    if oxshrc.exists() {
        return oxshrc;
    }

    // Windows primary: %APPDATA%\oxsh\config.toml
    if cfg!(windows)
        && let Some(config_dir) = dirs::config_dir()
    {
        let win_config = config_dir.join("oxsh").join("config.toml");
        if win_config.exists() {
            return win_config;
        }
    }

    // Fallback: ~/.config/oxsh/config.toml (legacy)
    if let Some(config_dir) = dirs::config_dir() {
        let legacy = config_dir.join("oxsh").join("config.toml");
        if legacy.exists() {
            eprintln!(
                "oxsh: hint: copy {} to ~/.oxshrc to switch to the new location",
                legacy.display()
            );
            return legacy;
        }
    }

    // Return the platform-appropriate default (even if doesn't exist yet)
    default_config_destination().unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(all(test, unix))]
mod init_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn init_writes_once_and_never_overwrites_without_force() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        assert_eq!(init_config_at(&p, false), ConfigOutcome::Written(p.clone()));
        let default = default_config_content();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), default);
        std::fs::write(&p, "# MINE\n").unwrap();
        let again = init_config_at(&p, false);
        assert_eq!(again, ConfigOutcome::AlreadyExists(p.clone()));
        assert_eq!(again.exit_code(), 0);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "# MINE\n");
        assert_eq!(init_config_at(&p, true), ConfigOutcome::Written(p.clone()));
        let default = default_config_content();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), default);
    }

    #[test]
    fn init_creates_missing_parent_directories() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a").join("b").join("config.toml");
        assert_eq!(init_config_at(&p, false), ConfigOutcome::Written(p.clone()));
    }

    #[test]
    fn init_into_a_read_only_directory_fails_with_a_non_zero_status() {
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let p = d.path().join(".oxshrc");
        if std::fs::write(d.path().join("probe"), "").is_ok() {
            return; // running as root: read-only directories do not stop us
        }
        let r = init_config_at(&p, false);
        assert_eq!(r, ConfigOutcome::Failed);
        assert_eq!(r.exit_code(), 1);
        assert!(!p.exists());
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_dangling_symlink_is_not_written_through() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("elsewhere");
        let p = d.path().join(".oxshrc");
        std::os::unix::fs::symlink(&target, &p).unwrap();
        // Without --force only; --init-force deliberately follows symlinks (a
        // dotfiles-managed ~/.oxshrc is a normal setup).
        assert_eq!(init_config_at(&p, false), ConfigOutcome::Failed);
        assert!(!target.exists(), "the link target must not be created");
    }

    /// Something that exists but is not a regular file is not a config: both
    /// modes fail (exit 1), say what it is, and leave it alone (spec S1).
    #[test]
    fn a_directory_in_the_way_fails_in_both_modes() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        std::fs::create_dir(&p).unwrap();
        for force in [true, false] {
            let r = init_config_at(&p, force);
            assert_eq!(r, ConfigOutcome::Failed, "force={force}");
            assert_eq!(r.exit_code(), 1, "force={force}");
        }
        assert!(p.is_dir() && std::fs::read_dir(&p).unwrap().count() == 0);
    }

    #[test]
    fn a_fifo_in_the_way_fails_and_never_blocks() {
        use std::os::unix::fs::FileTypeExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        let made = std::process::Command::new("mkfifo")
            .arg(&p)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            eprintln!("SKIPPED: mkfifo is not available on this machine");
            return;
        }
        // Opening a FIFO for writing blocks until a reader shows up: reaching
        // `open` at all would hang this test, so a pass proves it is not.
        for force in [true, false] {
            let r = init_config_at(&p, force);
            assert_eq!(r, ConfigOutcome::Failed, "force={force}");
        }
        assert!(std::fs::symlink_metadata(&p).unwrap().file_type().is_fifo());
    }

    #[test]
    fn a_symlink_to_a_directory_fails_and_a_symlink_to_a_file_is_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        let dir = d.path().join("adir");
        std::fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&dir, &p).unwrap();
        for force in [true, false] {
            assert_eq!(init_config_at(&p, force), ConfigOutcome::Failed);
        }
        // A link to a regular file is a dotfiles-managed config: `--init` keeps it.
        std::fs::remove_file(&p).unwrap();
        let real = d.path().join("managed");
        std::fs::write(&real, "# MANAGED\n").unwrap();
        std::os::unix::fs::symlink(&real, &p).unwrap();
        assert_eq!(
            init_config_at(&p, false),
            ConfigOutcome::AlreadyExists(p.clone())
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "# MANAGED\n");
    }

    // ── PR-I2: backup, legacy config, default content (spec S1–S4) ───────

    fn baks(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".oxshrc.bak.")
            })
            .collect();
        v.sort();
        v
    }

    fn blocks_dir_writes_for_this_process() -> bool {
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let blocked = std::fs::write(d.path().join("probe"), "").is_err();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        blocked
    }

    #[test]
    fn utc_stamp_known_values() {
        assert_eq!(utc_stamp(0), "19700101T000000");
        assert_eq!(utc_stamp(951_782_400), "20000229T000000"); // leap day
        assert_eq!(utc_stamp(1_700_000_000), "20231114T221320");
        assert_eq!(utc_stamp(4_102_444_799), "20991231T235959");
    }

    /// A6: `--init-force` keeps the old content in a timestamped, private copy.
    #[test]
    fn force_backs_up_the_old_config_first() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        std::fs::write(&p, "# MINE\naliases = 1\n").unwrap();
        assert_eq!(init_config_at(&p, true), ConfigOutcome::Written(p.clone()));
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            default_config_content()
        );
        let b = baks(d.path());
        assert_eq!(b.len(), 1, "{b:?}");
        let name = b[0].file_name().unwrap().to_string_lossy().into_owned();
        let stamp = name.strip_prefix(".oxshrc.bak.").unwrap();
        assert_eq!(stamp.len(), 15, "{name}");
        assert_eq!(&stamp[8..9], "T");
        assert!(
            stamp
                .bytes()
                .enumerate()
                .all(|(i, c)| i == 8 || c.is_ascii_digit())
        );
        assert_eq!(
            std::fs::read_to_string(&b[0]).unwrap(),
            "# MINE\naliases = 1\n"
        );
        let mode = std::fs::metadata(&b[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    /// A7: two backups in the same second never collide or overwrite.
    #[test]
    fn same_stamp_gets_the_next_free_suffix() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        std::fs::write(&p, "one").unwrap();
        let a = backup_existing(&p, "20300101T000000").unwrap();
        std::fs::write(&p, "two").unwrap();
        let b = backup_existing(&p, "20300101T000000").unwrap();
        assert_eq!(a.file_name().unwrap(), ".oxshrc.bak.20300101T000000");
        assert_eq!(b.file_name().unwrap(), ".oxshrc.bak.20300101T000000.1");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "two");
    }

    /// A8: whatever sits on the backup name (file, directory, symlink, dangling
    /// symlink) is skipped, never overwritten or written through.
    #[test]
    fn planted_backup_names_are_never_overwritten_or_followed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        std::fs::write(&p, "CONFIG").unwrap();
        let stamp = "20300101T000000";
        let victim = d.path().join("victim");
        std::fs::write(&victim, "PRECIOUS").unwrap();
        let missing = d.path().join("not-there");
        std::fs::write(d.path().join(format!(".oxshrc.bak.{stamp}")), "OLD BACKUP").unwrap();
        std::fs::create_dir(d.path().join(format!(".oxshrc.bak.{stamp}.1"))).unwrap();
        std::os::unix::fs::symlink(&victim, d.path().join(format!(".oxshrc.bak.{stamp}.2")))
            .unwrap();
        std::os::unix::fs::symlink(&missing, d.path().join(format!(".oxshrc.bak.{stamp}.3")))
            .unwrap();
        let b = backup_existing(&p, stamp).unwrap();
        assert_eq!(
            b.file_name().unwrap().to_string_lossy(),
            format!(".oxshrc.bak.{stamp}.4")
        );
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "CONFIG");
        assert_eq!(
            std::fs::read_to_string(d.path().join(format!(".oxshrc.bak.{stamp}"))).unwrap(),
            "OLD BACKUP"
        );
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "PRECIOUS");
        assert!(
            !missing.exists(),
            "a dangling link must not be created through"
        );
    }

    /// A9: every candidate taken -> an error, and `--init-force` writes nothing.
    #[test]
    fn exhausted_backup_names_fail_closed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        std::fs::write(&p, "CONFIG").unwrap();
        let stamp = "20300101T000000";
        std::fs::write(d.path().join(format!(".oxshrc.bak.{stamp}")), "x").unwrap();
        for n in 1..100 {
            std::fs::write(d.path().join(format!(".oxshrc.bak.{stamp}.{n}")), "x").unwrap();
        }
        let e = backup_existing(&p, stamp).unwrap_err();
        assert!(e.contains("already exist"), "{e}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "CONFIG");
        assert_eq!(baks(d.path()).len(), 100);
    }

    /// A10: the backup cannot be created -> the old config is not touched.
    #[test]
    fn force_fails_closed_when_the_backup_cannot_be_created() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        std::fs::write(&p, "CONFIG").unwrap();
        if !blocks_dir_writes_for_this_process() {
            // Running as root: directory permissions do not stop us, so make
            // creation fail in a way that does not depend on them. A file
            // named like the directory component makes `create_new` fail with
            // a non-AlreadyExists error.
            let bogus = d.path().join("config-file").join(".oxshrc");
            std::fs::write(d.path().join("config-file"), "x").unwrap();
            assert!(backup_existing(&bogus, "20300101T000000").is_err());
            return;
        }
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = init_config_at(&p, true);
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r, ConfigOutcome::Failed);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "CONFIG");
        assert!(baks(d.path()).is_empty());
    }

    /// A11: an unreadable config cannot be backed up, so it is not replaced.
    #[test]
    fn force_fails_closed_on_an_unreadable_config() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        std::fs::write(&p, "CONFIG").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&p).is_ok() {
            return; // root reads everything: nothing to observe here
        }
        assert_eq!(init_config_at(&p, true), ConfigOutcome::Failed);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "CONFIG");
        assert!(baks(d.path()).is_empty());
    }

    /// A12: `--init-force` through a symlinked (dotfiles) config backs up the
    /// content next to the link and rewrites the target; the link stays.
    #[test]
    fn force_through_a_symlink_backs_up_next_to_the_link() {
        let d = tempfile::tempdir().unwrap();
        let dots = d.path().join("dotfiles");
        std::fs::create_dir(&dots).unwrap();
        let real = dots.join("oxshrc");
        std::fs::write(&real, "# MANAGED\n").unwrap();
        let p = d.path().join(".oxshrc");
        std::os::unix::fs::symlink(&real, &p).unwrap();
        assert_eq!(init_config_at(&p, true), ConfigOutcome::Written(p.clone()));
        assert!(
            std::fs::symlink_metadata(&p)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            default_config_content()
        );
        let b = baks(d.path());
        assert_eq!(b.len(), 1);
        assert_eq!(std::fs::read_to_string(&b[0]).unwrap(), "# MANAGED\n");
        assert!(std::fs::read_dir(&dots).unwrap().count() == 1);
    }

    /// A13/A15: a missing config needs no backup; an empty one gets an empty one.
    #[test]
    fn force_without_an_existing_config_makes_no_backup_and_empty_is_backed_up() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        assert_eq!(init_config_at(&p, true), ConfigOutcome::Written(p.clone()));
        assert!(baks(d.path()).is_empty());
        std::fs::write(&p, "").unwrap();
        assert_eq!(init_config_at(&p, true), ConfigOutcome::Written(p.clone()));
        let b = baks(d.path());
        assert_eq!(b.len(), 1);
        assert_eq!(std::fs::metadata(&b[0]).unwrap().len(), 0);
    }

    /// `--init` (no force) never makes a backup (A16 at unit level).
    #[test]
    fn plain_init_never_makes_a_backup() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".oxshrc");
        std::fs::write(&p, "# MINE\n").unwrap();
        assert_eq!(
            init_config_at(&p, false),
            ConfigOutcome::AlreadyExists(p.clone())
        );
        assert!(baks(d.path()).is_empty());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "# MINE\n");
    }

    fn legacy_pair(d: &std::path::Path) -> (PathBuf, PathBuf) {
        let legacy = d.join(".config").join("oxsh").join("config.toml");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "[aliases]\nx = \"echo legacy\"\n").unwrap();
        (d.join(".oxshrc"), legacy)
    }

    /// A17: `--init` next to a working legacy config writes nothing, exit 0.
    #[test]
    fn init_does_not_orphan_the_legacy_config() {
        let d = tempfile::tempdir().unwrap();
        let (p, legacy) = legacy_pair(d.path());
        let r = init_config_with_legacy(&p, Some(&legacy), false);
        assert_eq!(r, ConfigOutcome::AlreadyExists(legacy.clone()));
        assert_eq!(r.exit_code(), 0);
        assert!(!p.exists());
        assert_eq!(
            std::fs::read_to_string(&legacy).unwrap(),
            "[aliases]\nx = \"echo legacy\"\n"
        );
    }

    /// A18: `--init-force` refuses too (exit 1) and writes nothing.
    #[test]
    fn init_force_does_not_orphan_the_legacy_config() {
        let d = tempfile::tempdir().unwrap();
        let (p, legacy) = legacy_pair(d.path());
        let r = init_config_with_legacy(&p, Some(&legacy), true);
        assert_eq!(r, ConfigOutcome::Failed);
        assert_eq!(r.exit_code(), 1);
        assert!(!p.exists());
        assert!(baks(d.path()).is_empty());
    }

    /// A19/A20: when `~/.oxshrc` exists the legacy file is irrelevant; with no
    /// legacy file, or a legacy path that is not a regular file, `--init`
    /// writes the default as before.
    #[test]
    fn legacy_only_matters_when_it_is_a_regular_file_and_oxshrc_is_absent() {
        let d = tempfile::tempdir().unwrap();
        let (p, legacy) = legacy_pair(d.path());
        std::fs::write(&p, "# MINE\n").unwrap();
        assert_eq!(
            init_config_with_legacy(&p, Some(&legacy), false),
            ConfigOutcome::AlreadyExists(p.clone())
        );
        // force with ~/.oxshrc present: normal backup + overwrite
        assert_eq!(
            init_config_with_legacy(&p, Some(&legacy), true),
            ConfigOutcome::Written(p.clone())
        );
        assert_eq!(baks(d.path()).len(), 1);

        let e = tempfile::tempdir().unwrap();
        let p2 = e.path().join(".oxshrc");
        let no_legacy = e.path().join("nope.toml");
        assert_eq!(
            init_config_with_legacy(&p2, Some(&no_legacy), false),
            ConfigOutcome::Written(p2.clone())
        );
        let f = tempfile::tempdir().unwrap();
        let p3 = f.path().join(".oxshrc");
        let dir_legacy = f.path().join("legacydir");
        std::fs::create_dir(&dir_legacy).unwrap();
        assert_eq!(
            init_config_with_legacy(&p3, Some(&dir_legacy), false),
            ConfigOutcome::Written(p3.clone())
        );
        let g = tempfile::tempdir().unwrap();
        let p4 = g.path().join(".oxshrc");
        assert_eq!(
            init_config_with_legacy(&p4, None, false),
            ConfigOutcome::Written(p4.clone())
        );
    }

    /// A22: a legacy file reached through a symlink still counts.
    #[test]
    fn a_symlinked_legacy_config_counts() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real.toml");
        std::fs::write(&real, "x = 1\n").unwrap();
        let legacy = d.path().join("legacy.toml");
        std::os::unix::fs::symlink(&real, &legacy).unwrap();
        let p = d.path().join(".oxshrc");
        assert_eq!(
            init_config_with_legacy(&p, Some(&legacy), false),
            ConfigOutcome::AlreadyExists(legacy.clone())
        );
        assert!(!p.exists());
    }

    /// A23: the printed `cp` survives spaces and quotes in both paths, and
    /// actually copies when a POSIX shell runs it.
    #[test]
    fn the_migration_command_is_quoted_and_works() {
        let d = tempfile::tempdir().unwrap();
        let legacy = d.path().join("it's a dir").join("config.toml");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "x = 1\n").unwrap();
        let dest = d.path().join("new dir; touch pwned").join(".oxshrc");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let cmd = migrate_command(&legacy, &dest);
        let st = std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .status()
            .unwrap();
        assert!(st.success(), "{cmd}");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "x = 1\n");
        assert!(
            !d.path().join("pwned").exists() && !d.path().join("new dir").join("pwned").exists()
        );
        assert!(!dest.parent().unwrap().join("pwned").exists());
    }

    // ── default content (spec S1) ─────────────────────────────────────

    /// The aliases and variables a default config *activates* (comments do not).
    fn active(content: &str) -> Config {
        toml::from_str(content).expect("the shipped default parses")
    }

    /// A2/A4: nothing in the default replaces a standard tool, runs a tool that
    /// may not exist, or forces an editor.
    #[test]
    fn the_default_config_is_conservative() {
        for (name, content) in [
            ("linux", include_str!("defaults/config_linux.toml")),
            ("windows", include_str!("defaults/config_windows.toml")),
        ] {
            let c = active(content);
            assert!(
                c.env.is_empty(),
                "{name}: no environment is forced: {:?}",
                c.env
            );
            assert!(!c.aliases.contains_key("cat"), "{name}");
            assert!(!c.aliases.contains_key("jq"), "{name}");
            for (k, v) in &c.aliases {
                for tool in ["eza", "bat", "from-json", "nvim", "fastfetch"] {
                    assert!(!v.contains(tool), "{name}: alias {k} = {v}");
                }
            }
            assert!(c.on_startup.is_empty(), "{name}");
        }
        let linux = active(include_str!("defaults/config_linux.toml"));
        assert!(!linux.aliases.contains_key("ls"), "ls stays the system ls");
        let keys: std::collections::BTreeSet<_> = linux.aliases.keys().cloned().collect();
        let want: std::collections::BTreeSet<_> = ["..", "...", "ll", "la", "grep"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(keys, want);
        assert_eq!(linux.aliases["ll"], "ls -l");
        assert_eq!(linux.aliases["la"], "ls -la");
        // the same tools are offered as comments, not dropped
        let raw = include_str!("defaults/config_linux.toml");
        for example in [
            "# ls = \"eza",
            "# cat = \"bat",
            "# jq = \"from-json\"",
            "# EDITOR = \"nvim\"",
        ] {
            assert!(raw.contains(example), "missing example {example}");
        }
    }

    /// The copy of the default kept at the repository root cannot drift.
    #[test]
    fn the_root_default_file_matches_the_shipped_linux_default() {
        assert_eq!(
            include_str!("../config.default.toml"),
            include_str!("defaults/config_linux.toml")
        );
    }

    /// A24: the default printed in the README is the shipped default.
    #[cfg(not(windows))]
    #[test]
    fn the_readme_shows_the_shipped_default() {
        let readme = include_str!("../README.md");
        let start = readme
            .find("<!-- default-config:start -->")
            .expect("README marks the start of the default config");
        let rest = &readme[start..];
        let open = rest
            .find("```toml\n")
            .expect("a toml block follows the marker")
            + "```toml\n".len();
        let close = rest[open..].find("\n```").expect("the block is closed") + open;
        let end = rest
            .find("<!-- default-config:end -->")
            .expect("README marks the end");
        assert!(close < end);
        assert_eq!(
            format!("{}\n", &rest[open..close]),
            include_str!("defaults/config_linux.toml")
        );
    }
}

/// S7: `--setup --dry-run` must announce what the real `--init` / `--setup`
/// config step then does. Both run on the same states.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod plan_cross_check {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    type Prep = fn(&std::path::Path, &std::path::Path);

    fn write(p: &std::path::Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn the_plan_matches_the_real_outcome_on_every_config_state() {
        // (name, prepare(path, legacy))
        let states: Vec<(&str, Prep)> = vec![
            ("missing", |_p, _l| {}),
            ("regular file", |p, _| write(p, "x = 1\n")),
            ("empty file", |p, _| write(p, "")),
            ("directory", |p, _| std::fs::create_dir_all(p).unwrap()),
            ("fifo", |p, _| {
                let st = std::process::Command::new("mkfifo")
                    .arg(p)
                    .status()
                    .unwrap();
                assert!(st.success());
            }),
            ("dangling link", |p, _| {
                std::os::unix::fs::symlink(p.with_file_name("nowhere"), p).unwrap();
            }),
            ("link to a file", |p, _| {
                let t = p.with_file_name("target");
                write(&t, "x = 1\n");
                std::os::unix::fs::symlink(&t, p).unwrap();
            }),
            ("link to a directory", |p, _| {
                let t = p.with_file_name("tdir");
                std::fs::create_dir_all(&t).unwrap();
                std::os::unix::fs::symlink(&t, p).unwrap();
            }),
            ("legacy only", |_p, l| write(l, "y = 2\n")),
            ("legacy and new", |p, l| {
                write(l, "y = 2\n");
                write(p, "x = 1\n");
            }),
            ("legacy is a directory", |_p, l| {
                std::fs::create_dir_all(l).unwrap()
            }),
        ];
        for (name, prep) in states {
            let d = tempfile::tempdir().unwrap();
            let path = d.path().join("home").join(".oxshrc");
            let legacy = d.path().join("cfg").join("oxsh").join("config.toml");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            prep(&path, &legacy);
            let before = |p: &std::path::Path| {
                // never read a FIFO (it would block): a regular file's bytes, else its type
                match std::fs::metadata(p) {
                    Ok(m) if m.is_file() => Some(std::fs::read(p).unwrap()),
                    Ok(m) => Some(format!("{:?}", m.file_type()).into_bytes()),
                    Err(_) => None,
                }
            };
            let (b_path, b_legacy) = (before(&path), before(&legacy));

            let plan = plan_init(&path, Some(&legacy));
            // the plan itself wrote nothing
            assert_eq!(
                (before(&path), before(&legacy)),
                (b_path, b_legacy),
                "{name}"
            );

            let real = init_config_with_legacy(&path, Some(&legacy), false);
            match (&plan, &real) {
                (InitPlan::Write { path: p, .. }, ConfigOutcome::Written(w)) => {
                    assert_eq!(p, w, "{name}")
                }
                (InitPlan::KeepExisting(p), ConfigOutcome::AlreadyExists(w)) => {
                    assert_eq!(p, w, "{name}")
                }
                (InitPlan::Legacy { legacy: l, .. }, ConfigOutcome::AlreadyExists(w)) => {
                    assert_eq!(l, w, "{name}")
                }
                (InitPlan::Blocked(_), ConfigOutcome::Failed) => {}
                _ => panic!("{name}: plan {plan:?} but the real run gave {real:?}"),
            }
        }
    }

    #[test]
    fn a_missing_parent_directory_is_planned_and_created() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("a").join("b").join(".oxshrc");
        match plan_init(&path, None) {
            InitPlan::Write {
                create_dir: Some(c),
                ..
            } => assert_eq!(c, d.path().join("a").join("b")),
            other => panic!("{other:?}"),
        }
        assert!(!d.path().join("a").exists());
        assert!(matches!(
            init_config_with_legacy(&path, None, false),
            ConfigOutcome::Written(_)
        ));
    }

    #[test]
    fn an_unwritable_directory_is_blocked_in_the_plan_and_fails_for_real() {
        if crate::setup::sys_euid() == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("ro");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let path = dir.join(".oxshrc");
        let plan = plan_init(&path, None);
        let real = init_config_with_legacy(&path, None, false);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(plan, InitPlan::Blocked(_)), "{plan:?}");
        assert_eq!(real, ConfigOutcome::Failed);
    }
}
