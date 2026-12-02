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
/// with no known home directory it fails instead.
pub fn init_config(force: bool) -> ConfigOutcome {
    match default_config_destination() {
        Some(path) => init_config_at(&path, force),
        None => {
            eprintln!("oxsh: cannot determine your home directory; no config was written");
            ConfigOutcome::Failed
        }
    }
}

/// [`init_config`] for an explicit path (the testable core).
///
/// Without `force` the file is created with `O_EXCL`: an existing path is
/// never opened for writing, and a dangling symlink is not written through to
/// its (missing) target.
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
    if let Ok(m) = std::fs::metadata(path)
        && !m.is_file()
    {
        let link = std::fs::symlink_metadata(path).is_ok_and(|l| l.file_type().is_symlink());
        eprintln!(
            "oxsh: {} is {}{}, not a config file; move or remove it, then run oxsh --init again",
            path.display(),
            if link { "a symlink to " } else { "" },
            describe_file_type(&m.file_type()),
        );
        return ConfigOutcome::Failed;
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
                eprintln!(
                    "oxsh: {} is a symlink to a missing file; not writing through it (fix or remove the link)",
                    path.display()
                );
                return ConfigOutcome::Failed;
            }
            // A regular file (checked above): the user's config, left alone.
            println!("Config already exists: {}", path.display());
            println!("Use --init-force to overwrite.");
            return ConfigOutcome::AlreadyExists(path.to_path_buf());
        }
        Err(e) => {
            eprintln!("oxsh: cannot write {}: {e}", path.display());
            return ConfigOutcome::Failed;
        }
    };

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
        && let Some(config_dir) = dirs::config_dir() {
            let win_config = config_dir.join("oxsh").join("config.toml");
            if win_config.exists() {
                return win_config;
            }
        }

    // Fallback: ~/.config/oxsh/config.toml (legacy)
    if let Some(config_dir) = dirs::config_dir() {
        let legacy = config_dir.join("oxsh").join("config.toml");
        if legacy.exists() {
            eprintln!("oxsh: hint: move {} to ~/.oxshrc", legacy.display());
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
}
