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

Also supported: `for`/`while`/`if` blocks, `!` pipeline negation, `&&`/`||` chains, pipes, redirects for external commands (`<`, `>`, `>>`, `2>`, `2>>`, `2>&1`), `VAR=val cmd` prefixes, `${VAR:-default}`, command substitution (`$(...)` and backticks), trailing background jobs (`cmd &`, with `$!`), and brace expansion (`{a,b}`, `{1..5}`).

Parameter expansions support `${VAR}` and `${VAR:-default}`. Other or malformed braced parameter forms produce an explicit error, and the command and the rest of the line do not run.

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

CI runs also attach a Linux x86_64 test build of `oxsh` as a GitHub Actions artifact (`oxsh-linux-x86_64`, with `SHA256SUMS` and `BUILD_INFO.txt`). It is not an official release: it is built on `ubuntu-latest`, expires after 14 days, and downloading it requires being signed in to GitHub. `cargo install` and `install.sh` above remain the install paths.

### 2. Create the config and try it

```bash
oxsh --init     # writes ~/.oxshrc if it does not exist; never overwrites an existing one
oxsh            # start it inside your current shell
exit            # (or Ctrl-D) goes straight back to your previous shell
```

Nothing else is needed to use oxsh: it does not have to be your login shell. To make a terminal start it, set the terminal's "command" or "shell" profile option to `oxsh` (or add `exec oxsh` to the end of your shell's rc file once you are happy with it). A fresh machine needs no extra tools: the default config only uses standard commands (see Configuration below).

### 3. Optional: use it as your login shell

Only do this once you have used oxsh for a while. Two things to know first:

- oxsh cannot run script files yet (see Known Limitations), so tools that run `$SHELL script` will fail if oxsh is your login shell, and oxsh does not read commands from standard input either: `ssh host < script` and `ssh -T host <<EOF` run nothing, print `oxsh: input error: No such device or address` and still exit with status 0.
- A login shell must be listed in `/etc/shells`, and oxsh only registers a binary that nobody but root can replace. `~/.cargo/bin/oxsh` (from `cargo install`) is **refused on purpose**: your user can modify it. Copy it to a root-owned directory first:

```bash
sudo install -m 0755 ~/.cargo/bin/oxsh /usr/local/bin/oxsh
/usr/local/bin/oxsh --setup --dry-run   # prints exactly what --setup would do; changes nothing, no sudo
/usr/local/bin/oxsh --setup             # registers /usr/local/bin/oxsh in /etc/shells (asks for sudo)
/usr/local/bin/oxsh --doctor            # read-only check of the result (see below)
```

On macOS with an Intel Homebrew, `/usr/local/bin` is owned by your user and is refused; use another root-owned directory such as `/opt/oxsh/bin` (`sudo mkdir -p /opt/oxsh/bin && sudo install -m 0755 ~/.cargo/bin/oxsh /opt/oxsh/bin/oxsh`). `--setup` and `--setup --dry-run` print the right command for your machine when they refuse a path.

### Make oxsh your login shell: `oxsh --set-login-shell`

```bash
oxsh --set-login-shell --dry-run   # runs every check (and the probe, unless your login shell is already this oxsh), prints what would run; never runs chsh
oxsh --set-login-shell            # asks "Proceed? [y/N]" on a terminal, then runs chsh
```

oxsh never runs `chsh` on its own: only this explicit flag does, and only after **all** of these checks passed. The first one that fails refuses (exit 1) and changes nothing:

1. you are not root;
2. this binary passes the login-shell safety rules above (root-owned path, not in your home or a temporary directory, named `oxsh*`);
3. `/etc/shells` lists exactly this binary (a missing line points you to `oxsh --setup --dry-run`); `/etc/shells` must be a regular file;
4. your current login shell can be read from the account database (`getent passwd` / `dscl`, never `$SHELL`);
5. if it is already this oxsh (the same file, even through another path), it says so and stops (exit 0). This is decided before the next checks, so a missing `chsh` does not matter then;
6. the way back exists: your current login shell is an absolute path to an executable shell listed in `/etc/shells`, not another oxsh, not `nologin`/`false`/`true`, and every part of that path, links included, is owned by root and not writable by others or by you (a link in your home to `/bin/bash` is refused: you could re-point it);
7. a trustworthy `chsh` exists at `/usr/bin/chsh` or `/bin/chsh` (never looked up on `PATH`; it must be root-owned and not writable by others or by you);
8. a probe: this binary is started as `<binary> -lc 'echo -n oxsh-login-probe'` and must exit 0 and print exactly `oxsh-login-probe`. oxsh ignores `-l`, so the probe shows only that this binary accepts the flag and runs one command; it does not test the `-oxsh` name that `login` and ssh use, and does not prove that an interactive login (login, ssh) works.

Before asking, it always prints the warning that oxsh cannot run script files yet (and does not read commands from standard input, such as `ssh host < script`), and, unless your login shell is already this oxsh, the way back (`chsh -s <your previous shell>`, plus the recovery commands). It asks only on a terminal; without a terminal it refuses even with `--yes`, because `chsh` may ask for your password. `--yes` skips the question, never a check. After the confirmation it repeats checks 2-4 and the probe (the answer can take a while); if anything changed it stops before `chsh`. Then it runs `chsh -s <this binary>` with your terminal attached. Ctrl-C while `chsh` runs stops `chsh`, not oxsh: oxsh still reads the account database and tells you what it says.

Afterwards it reads the account database again. Exit status **0** only if it now names this oxsh; otherwise **1**, saying what the database says now (or that it could not be read) and printing the manual command. Dry run: **0** if all checks pass. Usage error: **2**. `--set-login-shell` is one action: combined with anything else it is a usage error, and after `-c SCRIPT` it is plain data.


`--setup` prints the `chsh` command to run (it never runs it for you) and how to switch back. If a step is refused, it says why and prints the exact command to run by hand.

### Check the install: `oxsh --doctor`

`oxsh --doctor` is strictly read-only (it writes nothing, creates nothing and never runs `sudo`; the few helper programs it runs, such as `id`, `getent` and `rustc --version`, start in `/` with `RUSTUP_AUTO_INSTALL=0` and are looked up only in the absolute directories of `PATH`, as is `sudo` in `--setup` and `--uninstall`; a helper that hangs or leaves a process holding its output is an error, not a wait). It reports, each problem with a `fix:` line:

- the binary's path and whether it would pass the login-shell safety rules above;
- `/etc/shells`: whether this oxsh is listed, plus stale lines (a listed oxsh that no longer exists), unsafe lines (a listed oxsh your user can modify), and duplicates;
- your login shell, read from the account database (`getent passwd` on Linux, `dscl` on macOS; never from `$SHELL`, which only describes the current session), and whether it is a registered oxsh;
- the config: whether it is valid UTF-8 and parses (a file that is not UTF-8 is a problem: oxsh itself would not read it), whether `~/.oxshrc` is a link to nothing, whether `~/.oxshrc` hides the older `~/.config/oxsh/config.toml`, and whether the history file can be written;
- aliases and `on_startup` commands whose program is not installed or not on `PATH` (the first word is checked; builtins, other aliases, absolute paths and the config's `path.prepend` directories count);
- the Rust version, only when it is older than the minimum needed to rebuild oxsh.

Each line starts with `[ok]`, `[..]` (a note: information that never changes the exit status; for example a `cargo install` binary that cannot be a login shell, which is normal) or `[!!]` (a problem). Exit status: **0** no problems, **1** at least one `[!!]`, **2** usage error. It is not an auditing tool for the rest of your system; it only looks at oxsh's own files and `/etc/shells`.

### Bring your zsh settings: `oxsh --import-zsh`

`oxsh --import-zsh [--from FILE] [--write] [--zsh PATH | --no-zsh-check]` reads `~/.zshrc` (or `FILE`) **as text only**: nothing in the file is run, sourced or expanded by oxsh. What can be translated without guessing goes into a separate file, `~/.oxshrc-from-zsh.toml`; `~/.oxshrc` itself is never changed, so copy what you want from the new file into it.

- **zsh syntax check.** If a `zsh` is found, oxsh first runs it parse-only on the file: `zsh -n -f -- FILE`, directly (no shell), with standard input from `/dev/null`, a minimal environment (`PATH`, `LC_ALL` and `TMPPREFIX`), a 5-second limit and capped output. zsh runs in a fresh private temporary directory (mode 0700), which is removed afterwards, also after an error or a timeout; this is where zsh puts the temporary file that `=(...)` makes it create while parsing. zsh parses a copy of the file under a fixed name in that directory, so file names with non-ASCII characters do not change the result. Under `-n` zsh only parses; nothing in the file runs, and `-f` skips the startup files. If zsh exits with an error and reports an error for the file, the translation stops at the line zsh names ("not read past line N: zsh reports a syntax error here: ..."), and only what comes before it is kept, as for the built-in stops. The zsh used is `--zsh PATH`, else `OXSH_IMPORT_ZSH`, else `zsh` on `PATH` (only absolute `PATH` directories are searched). `--no-zsh-check` turns the check off. If zsh is missing, cannot be started, the private temporary directory cannot be created, zsh times out or writes output that cannot be read, the preview says that the zsh syntax check was not performed and why, and only the built-in checks apply. If zsh is killed by a signal other than the timeout kill, nothing is imported (fail closed, stop at line 1); `--no-zsh-check` then imports with the built-in checks only. If zsh exits with an error but no readable error line, nothing is imported (fail closed). If zsh exits 0, it found no syntax error, even if it printed a message (for example that a module such as `zsh/zle` for `bindkey` could not be loaded); such a message is shown as a note and stops nothing. `zsh -n` does not evaluate the file, so some errors that zsh only raises while running it (a bad `$((...))` expression, a bad `${...}` on the right of an assignment, a parse error inside backticks) are not reported by the check. On Windows `--import-zsh` is not supported at all.
- It always shows a preview first. On a terminal it then asks `Write this to ...? [y/N]`; without a terminal it writes only with `--write`. An existing `~/.oxshrc-from-zsh.toml` is backed up first (`.bak.<UTC time>`), and the new file replaces it atomically, so an interrupted run leaves the old file or the new one, never a part of either. A symlink or anything else that is not a regular file at that path is refused.
- The input must be a regular file (a symlink to one is fine) of at most 1 MiB. A FIFO, device or directory is refused without being opened; a larger file is refused, not cut.
- **Translated** (top level, unconditional, single-line commands only): `alias name='plain words'`; `export NAME=value` with a literal value (`$HOME` at the start becomes `~`); PATH prepends such as `export PATH="$HOME/bin:$PATH"` or `path=(~/bin $path)` (into `path.prepend`; absolute or `~` entries only); `setopt`/`unsetopt` of `autocd`, `glob` and `histignoredups` (also as `no...`); `bindkey -v` / `-e` (`prompt.vi_mode`).
- **Skipped, with the line number, the reason and a short escaped snippet of the line**: anything inside functions, `if`/`case`/loops or `{ }`, and the body of a function whose `{` or first command is on the next line. In zsh a `;` after the header (`f();`, `function f;`) is only a separator, so the next command is still the body, also when blank, comment or `;`-only lines are in between. A command on the same line after the header and its `;` is the body, and the next line is top level again. A header may have several names (`f g()`), a precommand (`noglob f()`) or redirections between the names and `()` (`f >x g()`); the body rule is the same. A header followed by `&`, `&&`, `|`, `||` or a redirection is treated the same way (fail closed): the next command is skipped as the body. The short form `repeat N command` works like this too; `source`, `eval` and plugin managers (the preview warns that they may set more, and an oh-my-zsh style file (`ZSH...=`, `plugins=`, or sourcing `oh-my-zsh.sh`) gets a one-line hint that plugins and themes are not translated; a plain `source` only gets the generic warning); command substitution, backquotes, `${...}`, `$'...'`, variables other than a leading `$HOME`/`$PATH`; globs, `~user`, a `~` after `:` or after an empty quoted prefix (`''~/x`); relative PATH entries (`.`, `bin`); alias bodies with shell syntax (operators, quotes, `$`, `%`, globs), starting with `NAME=`, global/suffix aliases and a trailing space; PATH appends or replacements; environment variables that change how programs are loaded or started (`LD_*`, `DYLD_*`, `BASH_ENV`, `ENV`, `PROMPT_COMMAND`, `IFS`; skipped for security); shell-managed names (`HISTFILE`, `PS1`, `ZSH...`, ...) and the lowercase names zsh ties to them (`path`, `manpath`, ...); unexported variables; here-documents (their bodies are data, never commands); lines that are not valid UTF-8 or that continue over several lines. Bidi controls and other invisible format characters (U+202A to U+202E, U+2066 to U+2069, zero-width characters, BOM, ...) are shown as `\uXXXX` escapes, in the preview, in the snippets and in the TOML values.
- **Later lines win, fail closed.** If a later line that cannot be translated may change a name that was translated earlier, the earlier value is dropped too, and the skip list says which name and which line: `NAME+=`, `NAME[i]=`, `"NAME"=`, `typeset`/`declare`/`local`/`readonly`/`unset` (also `unset -m`), `read`, `let`, `(( ))`, `${A:=x}`, `for A in`, `unalias -a`/`-m`/quoted or dynamic names, `unhash`, `disable`, `setopt`/`unsetopt`/`set -o`/`emulate` and `bindkey` forms that switch the keymap. A name that cannot be read (`unset $x`) drops every variable. If the structure of the file cannot be followed (a stray `fi`, `then`, `do`, `end`, `;;`, `)`, a here-document that never ends, a quote still open after 200 lines), nothing after that point is translated, but what those lines visibly set still drops earlier values.
- **Writing.** SIGINT and SIGQUIT are held while the backup and the temporary file are written and renamed (the same guard as `--set-login-shell`), so Ctrl-C cannot leave a `.oxshrc-from-zsh.toml.tmp.*` file. SIGTERM, SIGHUP and SIGKILL are not held: they can leave that temporary file next to the target, never a partial target. If standard output cannot be written (a closed pipe, a full disk) nothing is written and the exit status is 1. `>/dev/null` is different: it discards the preview on purpose, so `--write` still writes and the exit status is 0. A closed standard output (`1>&-`) is reopened on `/dev/null` by the Rust runtime before `main`, so it behaves like `>/dev/null`.

Exit status: **0** previewed, written or declined; **1** the input cannot be read, the file cannot be written or standard output cannot be written (nothing is changed); **2** usage error. Linux and macOS only.

### Uninstall

The safe way is the built-in command, which does the steps below in order and stops at the first failure:

```bash
oxsh --uninstall --dry-run     # prints the plan; changes nothing, no sudo
oxsh --uninstall               # asks "Proceed? [y/N]" on a terminal; add --yes to skip it (needed without a terminal)
./install.sh --uninstall       # same thing, for the binary at $INSTALL_DIR (default /usr/local/bin)
```

1. **Refuses while oxsh is any account's login shell**: yours, or another user's (it reads the account list that `getent passwd` or `dscl . -list /Users UserShell` prints, and names up to ten accounts). It also refuses when your login shell, or that list, cannot be read completely (an error, a timeout, an answer longer than 32 MiB, a line it does not understand): it never guesses and never decides on a partial list. It prints how to switch back (`chsh -s <your previous shell>`; usually `/bin/bash` on Linux and `/bin/zsh` on macOS) and changes nothing. Switch back from a session that stays open, log out and in, and run it again. Accounts that LDAP, NIS or another network directory does not list to `getent passwd` (for example sssd without `enumerate = true`) cannot be seen: on a shared machine, check them yourself first.
2. Removes only the exact line for this binary from `/etc/shells` (with `sudo`: it writes the new file next to it, checks it, and renames it over `/etc/shells`). It will not touch `/etc/shells` if it is a symlink, or if the result would list no shell at all.
3. Deletes this binary (with `sudo` only when its directory is not yours). A binary in the directory cargo installs into (`$CARGO_HOME/bin` if `CARGO_HOME` is set, otherwise `~/.cargo/bin`) is **not** deleted: it prints `cargo uninstall oxsh` and exits 1 (and `--purge` is skipped, as the plan says).
4. Your config and history stay unless you add `--purge`: then `~/.oxshrc`, the older `~/.config/oxsh/config.toml` and `~/.oxsh_history` are each copied to `<file>.bak.<UTC time>` (private, never overwriting an earlier backup) and only then deleted. The backups are made first, before `/etc/shells` or the binary is touched, so if any backup fails nothing at all has changed. Each original is deleted only if it is still byte for byte equal to its backup at that moment: a file you or another oxsh session changed in the meantime (the `sudo` prompt can take a while) is kept, reported, and the exit status is 1. `--purge` needs `HOME` set to an absolute path. A history file you configured somewhere else is never deleted.

Exit status: **0** done (or, with `--dry-run`, the plan can run; it asks no confirmation, so a real run you decline exits 1 even when the dry run said 0), **1** refused or failed (the output says what, if anything, already ran), **2** usage error. Run it as your normal user, not as root. It never runs `chsh`.

The uninstall lives in the binary so there is one implementation of the path rules and of the `/etc/shells` edit; `install.sh --uninstall` just runs `$INSTALL_DIR/oxsh --uninstall` with the same flags (it needs no Rust toolchain).

To do it by hand instead, in this order, so you can never be left with a login shell that no longer exists:

1. If you changed your login shell, switch back first (`chsh -s /bin/bash` on Linux, `chsh -s /bin/zsh` on macOS, or whatever you used before), then log out and in.
2. If you registered it, remove its line (for example `/usr/local/bin/oxsh`) from `/etc/shells` with `sudo` and your editor.
3. Remove the binary: `cargo uninstall oxsh` for `cargo install`, `sudo rm /usr/local/bin/oxsh` for a copy made by `install.sh` or the recipe above.
4. Delete your files yourself if you want to: `~/.oxshrc`, `~/.oxshrc.bak.*` (backups), `~/.oxsh_history`, and `~/.config/oxsh/` (legacy config location).

### `install.sh`

`install.sh` must be run with bash (`./install.sh` or `bash install.sh`, not `sh install.sh`) as your normal user (never with `sudo`). It checks that `rustc` meets the minimum version before building, builds with `cargo build --release --locked`, and copies the binary to `/usr/local/bin` (`INSTALL_DIR=...` to change it), using `sudo` only for that copy and only when you cannot write to the directory. A relative `INSTALL_DIR` is relative to the directory you run the script from (not the repository); anything starting with `~` that your shell did not expand (`~`, `~/bin`, `~user/bin`) is refused (use `$HOME`).

`./install.sh --dry-run` prints the steps (build, copy with or without `sudo`, `--setup` or `--init`) and does nothing: no build, no `sudo`, no files. `./install.sh --help` lists the options, and `./install.sh --uninstall [--dry-run] [--purge] [--yes]` is described under Uninstall. An unknown option is a usage error (exit 2) before anything runs. The check for a usable `sudo` now happens before the build, not after it.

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
- New: `oxsh --doctor` (read-only health check, exit 0/1), `oxsh --setup --dry-run`, `oxsh --uninstall [--dry-run] [--purge] [--yes]`, and `install.sh --help`, `--dry-run`, `--uninstall`.
- `oxsh --init` under a very restrictive `umask` (for example `0777`) used to leave a `~/.oxshrc` with mode `0000`; the owner now always gets read and write on a new config. A backup made by `--init-force` is always mode `0600`.
- The hint printed when oxsh falls back to `~/.config/oxsh/config.toml` now says "copy" (it said "move" but the command is `cp`).

### Windows (PowerShell)

Not working yet: Windows does not currently compile ([#30](https://github.com/xhon4/oxsh/issues/30)). There is no supported install path until that is fixed. `install.ps1` remains in the repository as the intended script once the tree builds on Windows; do not run it expecting a working shell today.

### Running a single command

```bash
oxsh -c 'ls | wc -l'
oxsh -c 'echo "first: $1"' --init   # arguments after the script are $1, $2, ... (never options)
```

Options are read only before the script. `--init`, `--init-force`, `--setup` and `--uninstall` change
things, so each must be the only action (`oxsh --setup`); combined with anything else they are a usage
error (exit status 2) and change nothing. The only allowed companions are the modifiers
`--dry-run` (with `--setup` or `--uninstall`), and `--purge` and `--yes` (with `--uninstall`), each at most once and in any order.
`--doctor` only reads, but follows the same rule so that every action flag behaves alike: `oxsh --doctor x` is a usage error.
A modifier on its own (`oxsh --dry-run`) is a usage error too.

## ⚙️ Configuration

All settings live in a single TOML file at `~/.oxshrc` (Linux/macOS) or `%APPDATA%\oxsh\config.toml` (Windows). A config at the older location `~/.config/oxsh/config.toml` is still read when `~/.oxshrc` does not exist.

```bash
oxsh --init        # generate the default config if there is none (never overwrites)
oxsh --init-force  # replace it with the default; the old file is first saved as ~/.oxshrc.bak.<UTC time>
```

`--init-force` refuses to write anything if it cannot make that backup. It never overwrites an earlier backup (a second one in the same second gets a `.1`, `.2`, ... suffix). If you have only the older `~/.config/oxsh/config.toml`, both flags leave it alone and print the `cp` command to copy it to `~/.oxshrc`.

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
