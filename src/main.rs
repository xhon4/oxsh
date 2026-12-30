/// `println!` that ignores write errors: `oxsh --doctor | head -1` (a closed
/// pipe) must not panic with status 101 (I3).
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}
/// `eprintln!` that ignores write errors.
macro_rules! sayerr {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}
/// `eprint!` (no newline) that ignores write errors.
macro_rules! sayerr_raw {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stderr(), $($arg)*);
    }};
}

mod builtins;
mod cli;
mod completer;
mod config;
mod cpr;
mod context;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod doctor;
mod executor;
mod expand;
mod highlight;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod importzsh;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod zshoracle;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod loginshell;
mod parser;
mod prompt;
mod scripting;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod setlogin;
mod setup;
mod shell;
mod structured;
mod syntax;
mod sysenv;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod uninstall;
mod value;

use completer::OxshCompleter;
use config::{Config, HistoryConfig};
use highlight::OxshHighlighter;
use reedline::{
    default_emacs_keybindings, default_vi_insert_keybindings, default_vi_normal_keybindings,
    ColumnarMenu, EditMode, Emacs, FileBackedHistory, History, HistoryItem, HistoryItemId,
    HistorySessionId, KeyCode, KeyModifiers, MenuBuilder, Reedline, ReedlineEvent, ReedlineMenu,
    DefaultHinter, SearchQuery, Vi,
};

/// Wraps any History backend and skips saving consecutive identical commands.
struct DedupHistory {
    inner: FileBackedHistory,
    last_cmd: Option<String>,
}

impl DedupHistory {
    fn new(inner: FileBackedHistory) -> Self {
        Self { inner, last_cmd: None }
    }
}

impl History for DedupHistory {
    fn save(&mut self, h: HistoryItem) -> reedline::Result<HistoryItem> {
        if self.last_cmd.as_deref() == Some(h.command_line.as_str()) {
            return Ok(h);
        }
        self.last_cmd = Some(h.command_line.clone());
        self.inner.save(h)
    }
    fn load(&self, id: HistoryItemId) -> reedline::Result<HistoryItem> {
        self.inner.load(id)
    }
    fn count(&self, query: SearchQuery) -> reedline::Result<i64> {
        self.inner.count(query)
    }
    fn search(&self, query: SearchQuery) -> reedline::Result<Vec<HistoryItem>> {
        self.inner.search(query)
    }
    fn update(
        &mut self,
        id: HistoryItemId,
        updater: &dyn Fn(HistoryItem) -> HistoryItem,
    ) -> reedline::Result<()> {
        self.inner.update(id, updater)
    }
    fn clear(&mut self) -> reedline::Result<()> {
        self.inner.clear()
    }
    fn delete(&mut self, h: HistoryItemId) -> reedline::Result<()> {
        self.inner.delete(h)
    }
    fn sync(&mut self) -> std::io::Result<()> {
        self.inner.sync()
    }
    fn session(&self) -> Option<HistorySessionId> {
        self.inner.session()
    }
}
use nu_ansi_term::{Color, Style};
use std::collections::HashMap;

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();

    // Parse the whole command line first (pure); only then act. Options are
    // recognised only before `-c`'s script, so script arguments such as
    // `--init` can never trigger setup (debt B17, issue #38, issue #49).
    let action = match cli::parse_os(&args) {
        Ok(a) => a,
        Err(cli::UsageError(msg)) => {
            eprintln!("oxsh: {msg}");
            eprintln!("Try 'oxsh --help' for usage.");
            std::process::exit(2);
        }
    };

    // --init-force: overwrite existing config; --init: generate it if missing;
    // --setup: first-time setup (config + /etc/shells registration through sudo,
    // only for a binary that only root can modify; see setup.rs).
    let command = match action {
        cli::Action::Version => {
            println!("oxsh {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        cli::Action::Help => {
            print_usage();
            return;
        }
        // The exit status says whether the request really succeeded (I3,
        // fail closed): a failed write or registration is never rc 0.
        cli::Action::Init => std::process::exit(config::init_config(false).exit_code()),
        cli::Action::InitForce => std::process::exit(config::init_config(true).exit_code()),
        cli::Action::Setup => std::process::exit(setup::run_setup()),
        cli::Action::SetupDryRun => std::process::exit(setup::run_setup_dry_run()),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        cli::Action::Doctor => std::process::exit(doctor::run_doctor()),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        cli::Action::Uninstall {
            dry_run,
            purge,
            yes,
        } => std::process::exit(uninstall::run_uninstall(uninstall::Opts {
            dry_run,
            purge,
            yes,
        })),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        cli::Action::SetLoginShell { dry_run, yes } => {
            std::process::exit(setlogin::run_set_login_shell(setlogin::Opts {
                dry_run,
                yes,
            }))
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        cli::Action::ImportZsh {
            from,
            write,
            zsh,
            no_zsh_check,
        } => std::process::exit(importzsh::run_import_zsh(importzsh::Opts {
            from,
            write,
            zsh,
            no_zsh_check,
        })),
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        cli::Action::Doctor
        | cli::Action::Uninstall { .. }
        | cli::Action::SetLoginShell { .. }
        | cli::Action::ImportZsh { .. } => {
            eprintln!(
                "oxsh: --doctor, --uninstall, --set-login-shell and --import-zsh are not supported on this platform"
            );
            std::process::exit(1);
        }
        cli::Action::Command { script, args } => Some((script, args)),
        cli::Action::Interactive => None,
    };

    let config = Config::load();
    config.apply_env();

    // oxsh -c "command [args...]"
    // Route through the full shell engine so `;`, `&&`, loops, and all
    // builtins (including stateful ones like `read`) work correctly.
    if let Some((script, script_args)) = command {
        let line_editor = Reedline::create();
        let mut sh = shell::Shell::new(config, line_editor);
        // Expose positional parameters ($1, $2, ...) for script use.
        // cli::parse_os has already rejected any non-UTF-8 positional
        // argument, so these are the exact bytes given on the command line.
        for (i, arg) in script_args.iter().enumerate() {
            sh.set_positional(i + 1, arg);
        }
        let exit_code = sh.run_command(&script);
        std::process::exit(exit_code);
    }

    // Interactive session from here on: Ctrl-C / Ctrl-\ must stop the running
    // command, not the shell itself.
    executor::install_interactive_signal_handlers();

    // ── Startup: parallelize PATH scan with on_startup commands ──
    // Kick off PATH scan in background thread while startup commands run
    let aliases_clone = config.aliases.clone();
    let path_handle = std::thread::spawn(move || collect_path_commands(&aliases_clone));

    // Run on_startup commands (e.g., fastfetch) — while PATH scan runs in parallel
    for cmd in &config.on_startup {
        // D-START: literal words, no expansion (main's meaning), typed operators.
        match shell::literal_commands(cmd) {
            Ok(pipeline) => {
                executor::execute_pipeline(pipeline);
            }
            Err(e) => eprintln!("oxsh: on_startup: syntax error: {e}"),
        }
    }

    // Setup history
    let history_path = shellexpand::tilde(&config.history.file).to_string();
    // A bad `history.file` (unwritable, parent is a file, ...) must not panic
    // (I3), and must not stop a login shell from starting: warn and keep the
    // history in memory only.
    let (history, history_on_disk) =
        match FileBackedHistory::with_file(config.history.max_size, history_path.clone().into()) {
            Ok(h) => (h, true),
            Err(e) => {
                eprintln!(
                    "oxsh: cannot use history file '{history_path}': {e}; history will not be saved"
                );
                let h = FileBackedHistory::new(config.history.max_size)
                    .or_else(|_| FileBackedHistory::new(HistoryConfig::default().max_size))
                    .expect("in-memory history with the default capacity");
                (h, false)
            }
        };
    // History may contain secrets typed inline — restrict to owner-only.
    #[cfg(unix)]
    if history_on_disk {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            &history_path,
            std::fs::Permissions::from_mode(0o600),
        );
    }

    // Setup keybindings — support vi_mode from config
    let edit_mode: Box<dyn EditMode> = if config.prompt.vi_mode {
        let mut insert_kb = default_vi_insert_keybindings();
        let normal_kb = default_vi_normal_keybindings();
        insert_kb.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('l'),
            ReedlineEvent::ExecuteHostCommand("clear".into()),
        );
        insert_kb.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('r'),
            ReedlineEvent::SearchHistory,
        );
        insert_kb.add_binding(
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu("completion_menu".to_string()),
                ReedlineEvent::MenuNext,
            ]),
        );
        Box::new(Vi::new(insert_kb, normal_kb))
    } else {
        let mut keybindings = default_emacs_keybindings();
        keybindings.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('l'),
            ReedlineEvent::ExecuteHostCommand("clear".into()),
        );
        keybindings.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('r'),
            ReedlineEvent::SearchHistory,
        );
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu("completion_menu".to_string()),
                ReedlineEvent::MenuNext,
            ]),
        );
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Up,
            ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuUp, ReedlineEvent::Up]),
        );
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Down,
            ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuDown, ReedlineEvent::Down]),
        );
        Box::new(Emacs::new(keybindings))
    };

    // Setup completer with PATH commands + builtins (collected in background thread)
    let commands = path_handle.join().unwrap_or_default();
    let highlighter = OxshHighlighter::new();
    highlighter.seed_commands(&commands);
    let completer = Box::new(OxshCompleter::new(commands.clone()));
    let completion_menu = Box::new(
        ColumnarMenu::default()
            .with_name("completion_menu")
            .with_columns(4)
            .with_column_padding(2),
    );

    // Fish-style autosuggestions from history
    let hinter = Box::new(
        DefaultHinter::default().with_style(Style::new().fg(Color::DarkGray)),
    );

    // Build reedline
    let boxed_history: Box<dyn History> = if config.history.ignore_dups {
        Box::new(DedupHistory::new(history))
    } else {
        Box::new(history)
    };
    let line_editor = Reedline::create()
        .with_history(boxed_history)
        .with_history_session_id(Reedline::create_history_session_id())
        .with_history_exclusion_prefix(Some(" ".to_string()))
        .with_edit_mode(edit_mode)
        .with_highlighter(Box::new(highlighter))
        .with_completer(completer)
        .with_hinter(hinter)
        .with_quick_completions(true)
        .with_partial_completions(true)
        .with_menu(ReedlineMenu::EngineCompleter(completion_menu));

    let mut shell = shell::Shell::new(config, line_editor);
    // Provide pre-scanned command list so typo suggestions don't re-scan PATH
    shell.seed_known_commands(commands);
    std::process::exit(shell.run());
}

/// Collect all executable names from PATH for completion.
/// Optimized: skips per-file lstat() — everything in PATH dirs is assumed executable.
fn collect_path_commands(aliases: &HashMap<String, String>) -> Vec<String> {
    let mut commands: Vec<String> = Vec::with_capacity(4096);

    // Builtins + structured commands (instant)
    for &b in builtins::BUILTIN_NAMES {
        commands.push(b.to_string());
    }
    for name in structured::STRUCTURED_COMMANDS {
        commands.push(name.to_string());
    }
    for name in aliases.keys() {
        commands.push(name.clone());
    }

    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                // Just take the name — skip file_type() which triggers lstat() per file.
                // Directories in PATH are rare and harmless as completion candidates.
                if let Some(name) = entry.file_name().to_str()
                    && !name.starts_with('.') {
                        commands.push(name.to_string());
                    }
            }
        }
    }

    commands.sort_unstable();
    commands.dedup();
    commands
}

fn print_usage() {
    println!("oxsh {} — next-gen hybrid shell", env!("CARGO_PKG_VERSION"));
    println!();
    println!("USAGE:");
    println!("  oxsh                    Start interactive shell");
    println!("  oxsh -c \"command\" [args...]  Execute a command and exit (args: $1, $2, ...)");
    println!("  oxsh --init             Generate default config (~/.oxshrc)");
    println!("  oxsh --init-force       Overwrite existing config (the old one is saved as <config>.bak.<UTC time> first)");
    println!("  oxsh --setup            First-time setup: config + /etc/shells (sudo; root-owned path only)");
    println!("  oxsh --setup --dry-run  Print what --setup would do; change nothing, no sudo");
    println!(
        "  oxsh --doctor           Read-only health check of the install (exit 0 = healthy, 1 = problems)"
    );
    println!("  oxsh --uninstall [--dry-run] [--purge] [--yes]");
    println!(
        "                          Remove this binary and its /etc/shells line (sudo where needed);"
    );
    println!(
        "                          refuses while oxsh is your login shell; --purge also removes the"
    );
    println!("                          config and history (each is backed up first)");
    println!("  oxsh --set-login-shell [--dry-run] [--yes]");
    println!(
        "                          Make this oxsh your login shell, only after every safety check"
    );
    println!(
        "                          passed and you confirmed; prints the way back first (not when it"
    );
    println!(
        "                          already is your login shell); needs a terminal even with --yes"
    );
    println!("  oxsh --import-zsh [--from FILE] [--write] [--zsh PATH | --no-zsh-check]");
    println!(
        "                          Translate ~/.zshrc (or FILE) as text, never running it, into"
    );
    println!(
        "                          ~/.oxshrc-from-zsh.toml: shows a preview and lists what it skips;"
    );
    println!(
        "                          writes only after you confirm or with --write (backup first)."
    );
    println!(
        "                          If zsh is found (PATH, --zsh PATH or OXSH_IMPORT_ZSH), it checks"
    );
    println!(
        "                          the file parse-only first (`zsh -n -f`) and stops at the first"
    );
    println!(
        "                          syntax error zsh reports; --no-zsh-check turns that off"
    );
    println!("  oxsh --version          Show version");
    println!("  oxsh --help             Show this help");
    println!();
    println!("Options are read only before the -c script. --init, --init-force, --setup,");
    println!("--doctor, --uninstall, --set-login-shell and --import-zsh must be the only action");
    println!("(--dry-run goes with --setup, --uninstall or --set-login-shell; --purge only with");
    println!("--uninstall; --yes with --uninstall or --set-login-shell; --from FILE and --write");
    println!("only with --import-zsh, as are --zsh PATH and --no-zsh-check). They exit 0 on success, 1");
    println!("when a step fails or is refused, 2 for a usage error. --setup refuses user-writable");
    println!("or temporary binary paths.");
    println!();
    println!("CONFIG:");
    println!("  Linux/macOS:  ~/.oxshrc");
    println!("  Windows:      %APPDATA%\\oxsh\\config.toml");
    println!();
    println!("Run 'help' inside the shell for builtin commands.");
}
