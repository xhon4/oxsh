# oxsh

[![CI](https://github.com/xhon4/oxsh/actions/workflows/ci.yml/badge.svg)](https://github.com/xhon4/oxsh/actions/workflows/ci.yml)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange)](Cargo.toml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

An interactive shell written in Rust that runs your usual commands and also understands JSON: filter, sort and print structured data in the same pipeline, without `jq` or `awk`.

![oxsh filtering a JSON file into a table, explaining a command with ?? and marking an unknown command in red while typing](assets/demo.svg)

## Highlights

- **Structured pipelines.** `from-json`, `where`, `select`, `sort-by` and `to-table` run inside the shell and mix freely with external programs.
- **Feedback while you type.** Unknown commands turn red before you press Enter, with fuzzy completion and suggestions from your history.
- **Data never becomes syntax.** The lexer runs before any expansion, so a `>` or `|` that comes from a variable or from quotes cannot write a file or start a command.
- **Refuses instead of guessing.** Unsupported syntax is reported as an error wherever oxsh recognises it, rather than half-running a line.
- **Safe to try.** It runs inside your current shell. Nothing touches your login shell unless you ask for it.

## Quick start

You need Linux, [Rust](https://rustup.rs) 1.88 or later and a C toolchain.

```bash
cargo install --git https://github.com/xhon4/oxsh --locked
oxsh --init     # writes ~/.oxshrc if there is none
oxsh            # start it; `exit` or Ctrl-D goes back to your shell
```

Then try it on any JSON source:

```bash
curl -s https://api.github.com/repos/rust-lang/rust/releases \
  | from-json | first 5 | select name published_at | to-table
```

Login shell setup, the `--doctor` health check, importing settings from zsh and uninstalling are covered in the [installation reference](docs/installation.md).

## Structured pipeline commands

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

`where` accepts `eq`/`==`, `ne`/`!=`, `gt`, `lt`, `ge`, `le`, `=~` (contains) and `^=` (starts with). Use the word forms to compare order: an unquoted `>` or `<` is a redirection.

## Shell features

```bash
for f in app.log db.log; do grep -c ERROR "$f"; done
if cargo build; then cargo test; else echo "build failed"; fi
echo "editor: ${EDITOR:-vi}"
sudo !!         # repeat the previous command
?? where        # explain a command without running it
```

It supports `for`/`while`/`if`, `&&`/`||`, `!`, pipes, redirections of external commands, command substitution, globs, brace expansion, `VAR=value cmd` and a trailing `&`. The prompt shows the directory, git branch, project type and last command's duration.

<details>
<summary>Built-in commands</summary>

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

</details>

## Limitations

oxsh is a pre-1.0 interactive shell, not a replacement for bash in scripts.

- It does not run script files; use `oxsh -c '...'`.
- `case`, functions, heredocs and job control (`fg`, `bg`, `jobs`) are not supported.
- Builtins and control-flow blocks cannot be piped or redirected ([#11](https://github.com/xhon4/oxsh/issues/11)).
- A failed `&&`/`||` chain also skips the commands after `;` ([#12](https://github.com/xhon4/oxsh/issues/12)).
- `cmd > file 2>&1` does not send errors to the file ([#16](https://github.com/xhon4/oxsh/issues/16)).
- A glob in a `for` list (`for f in *.log`) is passed as a single item.
- `${VAR}` and `${VAR:-default}` are the only braced parameter forms.
- With `oxsh -c SCRIPT ARG`, the first argument is `$1`, where bash makes it `$0`.

| Platform | Status |
|---|---|
| Linux | Built and tested in CI, on stable Rust and 1.88 |
| macOS | Type-checked in CI; never run |
| Windows | Type-checks, but not in CI; never run |

## How it works

A line goes through separate stages, and each one can only produce its own kind of value:

| Stage | Code | Role |
|---|---|---|
| Lex and parse | [`src/syntax/`](src/syntax) | Pure: no variables, files or processes. The only place operators are created |
| Expand | [`src/expand/`](src/expand) | Variables, substitution, globs and braces. Returns data that cannot turn back into operators |
| Execute | [`src/executor.rs`](src/executor.rs) | Connects external processes and in-process stages |
| Structured data | [`src/structured.rs`](src/structured.rs) | The JSON pipeline commands |

The reasoning, invariants and rejected options are in the [expansion design document](docs/design/expansion.md).

## Development

```bash
git clone https://github.com/xhon4/oxsh.git && cd oxsh
cargo test --locked
```

CI runs 684 tests on Linux, plus Clippy with warnings as errors. They include a [corpus of shell cases](tests/corpus/README.md), property tests, fuzzing, and interactive tests on a real pseudo-terminal.

I build oxsh with the help of AI agents: I set the direction and decide what gets merged, and the tests and design document hold the code to it.

Ideas and known bugs are in the [issues](https://github.com/xhon4/oxsh/issues). Contributions are welcome.

## Configuration

Settings live in `~/.oxshrc` (TOML); run `reload` after editing. `oxsh --init-force` restores the default and keeps a backup of your file.

Available prompt tokens: `{cwd}`, `{cwd:short}`, `{cwd:full}`, `{git}` (alias `{git:branch}`), `{project}`, `{context}`, `{status}`, `{duration}`, `{venv}`, `{k8s}`, `{ssh}`, `{user}`, `{host}`

<details>
<summary>Default configuration</summary>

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

</details>

## License

[MIT](LICENSE)
