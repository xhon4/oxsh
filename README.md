# 🔮 oxsh

Hybrid shell built in Rust. oxsh blends POSIX-style shell syntax with structured data pipelines, real-time editing feedback, and environment-aware intelligence.

## ✨ Features

### 🔀 Structured Data Pipelines
- **First-Class JSON Processing**: Pipe structured data through built-in operators like `where`, `select`, `sort-by`, and `to-table` — no `jq` or `awk` needed.
- **Hybrid Execution Engine**: Seamlessly chains external processes with in-process data stages in the same pipeline.
- **Rich Operator Set**: Filter with `where`, project with `select`, aggregate with `count`, slice with `first`/`last`, deduplicate with `uniq`, and more.
- **Word-Based Comparison**: Use `gt`, `lt`, `ge`, `le`, `eq`, `ne` to avoid conflicts with shell redirect syntax.

```bash
# Query an API, shape the data, render a table
curl -s https://api.github.com/repos/rust-lang/rust/releases \
  | from-json | first 5 | select name published_at | to-table

# Filter Kubernetes pods by status
kubectl get pods -o json | from-json | get items \
  | where .status.phase == Running | count
```

### ⚡ Zero-Latency Editing Experience
- **Live Syntax Highlighting**: Commands turn green or red instantly as you type — valid or not found. Flags, strings, numbers, pipes, and variables are all colored distinctly.
- **Background PATH Scanning**: The command cache is built at startup in the background, eliminating per-keystroke filesystem I/O.
- **Skim-Powered Fuzzy Completion**: Intelligent fuzzy matching for commands, files, and directories with context-aware subcommand hints for `git`, `docker`, `kubectl`, `cargo`, `systemctl`, and `pacman`.
- **Fish-Style Autosuggestions**: Grayed-out inline suggestions drawn from your command history.

### 🧭 Environment-Aware Intelligence
- **Automatic Project Detection**: Recognizes Rust, Node.js, Python, Go, Kubernetes, and Docker projects and surfaces relevant context in your prompt.
- **Adaptive Powerline Prompt**: Modular segments for CWD, git branch, project type, command duration, virtualenv, Kubernetes context, SSH session indicator, and more — all configurable via TOML.
- **Git Integration**: The current branch is shown directly in the prompt, without external scripts.

```
 ~/project  main  rust 🦀 ❯
```

### 📂 Navigation & Productivity
- **Browser-Style Directory History**: `back` and `next` commands to traverse your directory history like a browser.
- **Auto-cd**: Type a directory name and you're there — no `cd` required.
- **History Expansion**: `!!` expands to your previous command and `!$` to its last argument, anywhere in the line (e.g., `sudo !!`).
- **Inline Help**: `?? command` tells you whether a command is a builtin, a structured pipeline command (with its usage), or an executable on your `PATH` — without running it.
- **Glob Expansion**: Native support for `*`, `?`, and `[]` patterns in command arguments.

### 🔧 Shell Scripting
oxsh supports the everyday shell constructs:

```bash
# Loops, conditionals, variables
for f in app.log db.log; do grep -c ERROR "$f"; done
if cargo build; then cargo test; else echo "build failed"; fi
NAME="world"; echo "hello $NAME"
echo "editor: ${EDITOR:-vi}"
```

Also supported: `for`/`while`/`if` blocks, `&&`/`||` chains, pipes, redirects for external commands (`<`, `>`, `>>`, `2>`, `2>>`, `2>&1`), `VAR=val cmd` prefixes, `${VAR:-default}`, command substitution (`$(...)` and backticks), trailing background jobs (`cmd &`, with `$!`), and brace expansion (`{a,b}`, `{1..5}`).

### ⚠️ Known Limitations
oxsh is not a full POSIX shell yet. Notable gaps, most of them tracked in the [issue tracker](https://github.com/xhon4/oxsh/issues):

- `case`, shell functions, and heredocs are not supported yet.
- A `for`/`while`/`if` block must be the whole command line: it can't be combined with other commands through `;`, `&&` or `||` yet.
- Builtins and control-flow blocks don't take part in pipes and redirections yet ([#11](https://github.com/xhon4/oxsh/issues/11)).
- A failed `&&`/`||` chain also skips independent commands after `;` ([#12](https://github.com/xhon4/oxsh/issues/12)).
- Quotes are not fully preserved before expansion: a quoted `>` can still act as a redirection ([#10](https://github.com/xhon4/oxsh/issues/10), fix pending merge), and brace expansion also applies inside quotes.
- Redirect order is not fully honored, e.g. `cmd > file 2>&1` ([#16](https://github.com/xhon4/oxsh/issues/16)).
- Very large brace ranges are not bounded ([#25](https://github.com/xhon4/oxsh/issues/25)).
- A glob in a `for` list (`for f in *.log`) is passed as a single item.
- Only a trailing `&` starts a background job, and there is no job control yet.
- Command line: there is no script-file mode (`oxsh script.sh`, `oxsh -` and shebangs are a usage error, exit status 2), and an unknown option is also exit status 2 (`-e`, `-x`, `-n`, `-s`, `--norc`, `--noprofile`, `+x`, ...). Only `-c`, `-i`, `-l` (alone or clustered: `-lc`, `-ic`, `-lic`, ...), `--login`, `-v`/`--version` and `-h`/`--help` are options; `-v` is the version, not bash's verbose mode.
- With `oxsh -c SCRIPT ARG...` the first argument after the script is `$1`; bash, dash and zsh make it `$0` (oxsh has no `$0` slot yet).

**Platforms**: developed and tested on Linux (CI builds and runs the test suite on Ubuntu). macOS has a check-only CI job (`cargo check`: type-checked, not built or tested; verified on GitHub Actions). Windows does not currently compile ([#30](https://github.com/xhon4/oxsh/issues/30)); there is no Windows CI job until that is fixed. Neither macOS nor Windows has been functionally verified.

### 🛠️ Built-in Commands

| Command | Description |
|---------|-------------|
| `cd [dir]` | Change directory (`cd -` for previous) |
| `back` / `next` | Browser-style directory history |
| `alias` / `unalias` | Manage shell aliases |
| `export VAR=val` / `unset VAR` | Set or remove environment variables |
| `read [-p prompt] VAR` | Read a line from stdin into a variable |
| `source [file]` | Reload configuration (`reload` alias) |
| `history` | Browse command history |
| `which` / `type` | Locate and identify commands |
| `context` | Show detected project environment |
| `?? command` | Explain what a command is, without running it |
| `help` / `exit` | Show built-in help / exit the shell |
| `echo`, `pwd`, `true`, `false` | Standard POSIX builtins |

### 🔀 Pipeline Commands Reference

| Command | Description | Example |
|---------|-------------|---------|
| `from-json` | Parse JSON input into structured data | `cat data.json \| from-json` |
| `to-json [--pretty]` | Serialize back to JSON | `... \| to-json -p` |
| `to-table` | Render as a formatted terminal table | `... \| to-table` |
| `where FIELD OP VAL` | Filter records by condition | `... \| where age gt 18` |
| `select F1 F2...` | Project specific fields | `... \| select name email` |
| `sort-by FIELD [--desc]` | Sort by a field | `... \| sort-by score -d` |
| `get FIELD` | Extract nested field values | `... \| get name` |
| `first [N]` / `last [N]` | Take the first or last N items | `... \| first 5` |
| `count` | Count items in a collection | `... \| count` |
| `uniq` | Remove duplicate items (keeps the first occurrence) | `... \| uniq` |
| `reverse` | Reverse item order | `... \| reverse` |
| `flatten` | Flatten nested arrays | `... \| flatten` |

Comparison operators for `where`: `eq`/`==`, `ne`/`!=`, `gt`, `lt`, `ge`, `le`, `=~` (contains), `^=` (starts-with). Use the word forms for ordering comparisons: an unquoted `>` or `<` is parsed as a redirection.

## 🚀 Quick Start

**Platforms**: Linux is tested in CI (build, tests, clippy, and the minimum supported Rust version). macOS is only type-checked in CI (`cargo check`): it is expected to work but has not been verified. Windows does not compile yet ([#30](https://github.com/xhon4/oxsh/issues/30)); there is no supported Windows install today.

**Requirements**: Rust 1.88 or later (the minimum supported version, `package.rust-version`; install via [rustup](https://rustup.rs), check with `rustc --version`) and a C toolchain for your platform. Edition 2024 is used.

### 1. Install

Pick one. None of them changes your login shell.

```bash
# From GitHub (no clone). Installs to ~/.cargo/bin/oxsh; --locked uses the tested dependency versions.
cargo install --git https://github.com/xhon4/oxsh --locked

# From a clone
git clone https://github.com/xhon4/oxsh.git && cd oxsh
cargo install --path . --locked
```

Make sure `~/.cargo/bin` is on your `PATH` (rustup normally arranges it). Or use the installer script, which builds and copies the binary to a system directory (see `install.sh` below):

```bash
git clone https://github.com/xhon4/oxsh.git && cd oxsh
./install.sh
```

### 2. Create the config and try it

```bash
oxsh --init     # writes ~/.oxshrc if it does not exist; never overwrites an existing one
oxsh            # start it inside your current shell
exit            # (or Ctrl-D) goes straight back to your previous shell
```

Nothing else is needed to use oxsh: it does not have to be your login shell. To make a terminal start it, set the terminal's "command" or "shell" profile option to `oxsh` (or add `exec oxsh` to the end of your shell's rc file once you are happy with it). A fresh machine needs no extra tools: the default config only uses standard commands (see Configuration below).

### 3. Optional: use it as your login shell

Only do this once you have used oxsh for a while. Two things to know first:

- oxsh cannot run script files yet (see Known Limitations), so tools that run `$SHELL script` will fail if oxsh is your login shell.
- A login shell must be listed in `/etc/shells`, and oxsh only registers a binary that nobody but root can replace. `~/.cargo/bin/oxsh` (from `cargo install`) is **refused on purpose**: your user can modify it. Copy it to a root-owned directory first:

```bash
sudo install -m 0755 ~/.cargo/bin/oxsh /usr/local/bin/oxsh
/usr/local/bin/oxsh --setup      # registers /usr/local/bin/oxsh in /etc/shells (asks for sudo)
```

`--setup` prints the `chsh` command to run (it never runs it for you) and how to switch back. If a step is refused, it says why and prints the exact command to run by hand.

### Uninstall

Undo in this order, so you can never be left with a login shell that no longer exists:

1. If you changed your login shell, switch back first: `chsh -s /bin/bash` (macOS: `chsh -s /bin/zsh`), then log out and in.
2. If you registered it, remove its line (for example `/usr/local/bin/oxsh`) from `/etc/shells` with `sudo` and your editor.
3. Remove the binary: `cargo uninstall oxsh` for `cargo install`, `sudo rm /usr/local/bin/oxsh` for a copy made by `install.sh` or the recipe above.
4. Your files are never removed automatically. Delete them yourself if you want to: `~/.oxshrc`, `~/.oxshrc.bak.*` (backups), `~/.oxsh_history`, and `~/.config/oxsh/` (legacy config location).

### `install.sh`

`install.sh` must be run with bash (`./install.sh` or `bash install.sh`, not `sh install.sh`) as your normal user (never with `sudo`). It checks that `rustc` meets the minimum version before building, builds with `cargo build --release --locked`, and copies the binary to `/usr/local/bin` (`INSTALL_DIR=...` to change it), using `sudo` only for that copy and only when you cannot write to the directory. A relative `INSTALL_DIR` is relative to the directory you run the script from (not the repository); a literal `~` that your shell did not expand is refused (use `$HOME`).

- A root-owned location (the default, `/usr/local/bin`): it then runs `oxsh --setup`, which writes `~/.oxshrc` if missing and adds oxsh to `/etc/shells` through `sudo`.
- A directory you own (for example `INSTALL_DIR=$HOME/.local/bin ./install.sh`): no `sudo` at all; it only runs `oxsh --init`. A binary your user can modify is never offered as a login shell.
- On a machine where you are root and have no `sudo`: do not run the script as root. Build as a normal user, then as root run `install -m 0755 target/release/oxsh /usr/local/bin/oxsh` and add that path to `/etc/shells` yourself.

Neither the script nor `--setup` changes your login shell. They print the `chsh` command and how to switch back (Linux: `chsh`, `usermod`, `su -s`; macOS: `chsh -s /bin/zsh`, `dscl`).

`--init`, `--init-force` and `--setup` exit with a non-zero status when a step fails: no write access, no home directory, `~/.oxshrc` is a directory, FIFO or other non-regular file (or a symlink to one, or a dangling symlink for `--init`), no `/etc/shells`, `sudo` missing or denied. `--setup` prints "Setup complete!" only when everything succeeded.

`--setup` registers only the canonical path of the running binary, and only if it is named `oxsh*` (not a dynamic loader or wrapper that started it) and every directory from `/` to the file is owned by root and not writable by your user or by everyone. Temporary directories, your home directory, symlinks, and paths with spaces or control characters are refused with the reason. It never runs as root. What it prints depends on what went wrong:

- Refused path: a command that copies oxsh to a directory that would be accepted (`sudo install -m 0755 <binary> /usr/local/bin/oxsh && /usr/local/bin/oxsh --setup`), or `/opt/oxsh/bin` with `sudo mkdir -p` when `/usr/local/bin` is owned by your user (Intel Homebrew), or the path of a root-owned oxsh that is already installed.
- `sudo` missing, denied or not effective on a path that passed the checks: the exact command to run by hand, e.g. `printf '%s\n' '/usr/local/bin/oxsh' | sudo tee -a /etc/shells`.
- On macOS, Homebrew prefixes are owned by your user and are therefore refused.

#### Changes from earlier versions

- The default config no longer aliases `ls` to `eza` or `cat` to `bat`, no longer replaces `jq`, and no longer forces `EDITOR=nvim`: a fresh install on a machine without those tools works. They are available as commented examples in `~/.oxshrc` (see "Customization examples" under Configuration). A `~/.oxshrc` you already have is never touched.
- `oxsh --init-force` first saves the existing config as `~/.oxshrc.bak.<UTC time>` (private, never overwriting an earlier backup) and writes nothing if that fails.
- `oxsh --init` and `--setup` no longer create a `~/.oxshrc` that would silently hide an existing `~/.config/oxsh/config.toml`: oxsh prints how to copy it instead.
- `oxsh --init`, `--init-force` and `--setup` now **exit 1** when they fail (they used to exit 0 even if nothing was written, or after `sudo` failed). Scripts that ignored the exit status may now see failures.
- `oxsh --setup` no longer registers a binary in `~/.cargo/bin`, `~/.local/bin`, a temporary directory or anywhere your user can write; it still writes the config, then exits 1 with the next step. `cargo install --path . && oxsh --setup` therefore fails by design: copy the binary to a root-owned directory first (see step 3). oxsh works without being registered.
- `./install.sh` can no longer be run with `sudo`, builds with `--locked`, and does not use `sudo` for a prefix you own.

### Windows (PowerShell)

Not working yet: Windows does not currently compile ([#30](https://github.com/xhon4/oxsh/issues/30)). There is no supported install path until that is fixed. `install.ps1` remains in the repository as the intended script once the tree builds on Windows; do not run it expecting a working shell today.

### Running a single command

```bash
oxsh -c 'ls | wc -l'
oxsh -c 'echo "first: $1"' --init   # arguments after the script are $1, $2, ... (never options)
```

Options are read only before the script. `--init`, `--init-force` and `--setup` write
files, so they are accepted only as the sole argument (`oxsh --setup`); combined with
anything else they are a usage error (exit status 2) and change nothing.

## ⚙️ Configuration

All settings live in a single TOML file at `~/.oxshrc` (Linux/macOS) or `%APPDATA%\oxsh\config.toml` (Windows). A config at the older location `~/.config/oxsh/config.toml` is still read when `~/.oxshrc` does not exist.

```bash
oxsh --init        # generate the default config if there is none (never overwrites)
oxsh --init-force  # replace it with the default; the old file is first saved as ~/.oxshrc.bak.<UTC time>
```

`--init-force` refuses to write anything if it cannot make that backup. It never overwrites an earlier backup (a second one in the same second gets a `.1`, `.2`, ... suffix). If you have only the older `~/.config/oxsh/config.toml`, both flags leave it alone and print the `cp` command to move it to `~/.oxshrc`.

The default config (Linux/macOS) uses only standard commands, so it works on a machine with nothing extra installed:

<!-- default-config:start -->
```toml
# oxsh shell configuration — Linux/macOS
# Edit this file to customize your shell.
# Reload with: source  (or just: reload)

on_startup = [
    # "fastfetch",
]

[shell]
auto_cd = true
glob = true

[prompt]
left = "{cwd:short} {git:branch} {context} {status}"
right = "{duration}"
vi_mode = false

[history]
max_size = 50000
file = "~/.oxsh_history"
ignore_dups = true

[path]
prepend = [
    "~/.cargo/bin",
    "~/.local/bin",
]
scan_dirs = []

[aliases]
".." = "cd .."
"..." = "cd ../.."
ll = "ls -l"
la = "ls -la"
grep = "grep --color=auto"
# Optional examples (uncomment after installing the tools; they replace the
# standard commands, so they are off by default):
# ls = "eza --icons --group-directories-first"   # needs eza
# cat = "bat --style=plain"                      # needs bat
# jq = "from-json"                               # oxsh's built-in JSON parser instead of jq

# Environment variables set at startup. Nothing is forced by default.
[env]
# EDITOR = "nvim"
```
<!-- default-config:end -->

### Customization examples

These are not in the default because they need other programs or change what standard commands do. Add what you want to `~/.oxshrc`:

```toml
[aliases]
ls = "eza --icons --group-directories-first"   # needs eza
cat = "bat --style=plain"                      # needs bat
jq = "from-json"                               # oxsh's built-in JSON parser instead of jq
gs = "git status"
pods = "kubectl get pods -o json"

[env]
EDITOR = "nvim"
```

Available prompt tokens: `{cwd}`, `{cwd:short}`, `{cwd:full}`, `{git}` (alias `{git:branch}`), `{project}`, `{context}`, `{status}`, `{duration}`, `{venv}`, `{k8s}`, `{ssh}`, `{user}`, `{host}`

## 🗺️ Roadmap

- Plugin system (IPC-based, language-agnostic)
- SQLite-backed queryable history
- Async prompt rendering (git status in background)
- Job control (`fg`, `bg`, `jobs`)
- Heredocs
- Session recording & replay

Planned fixes and smaller improvements are tracked in the [open issues](https://github.com/xhon4/oxsh/issues).

## 🤝 Contributing

Contributions are welcome. Feel free to open issues or submit pull requests.

## 📄 License

This project is licensed under the **MIT License**.

## 👤 Author

Developed by **[occhi](https://github.com/xhon4)**.
