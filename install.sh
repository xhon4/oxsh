#!/usr/bin/env bash
# oxsh installer for Linux and macOS (run it from a clone of the repository).
#
#   ./install.sh                      build, install to /usr/local/bin, run `oxsh --setup`
#   INSTALL_DIR=~/.local/bin ./install.sh
#                                     build, install without sudo, run `oxsh --init`
#
# Run it with bash (`./install.sh` or `bash install.sh`), not `sh install.sh`.
# A relative INSTALL_DIR is taken relative to the directory you run the script
# from (not the repository); a literal leading `~` (your shell did not expand
# it) is refused.
#
# What it will and will not do:
#   - never runs as root and never builds as root (run it as your normal user);
#   - refuses to build with a Rust older than the `rust-version` in Cargo.toml;
#   - uses sudo only to copy the binary into a directory you cannot write to;
#   - never changes your login shell: `oxsh --setup` may add oxsh to /etc/shells
#     (through sudo, and only for a root-owned binary), and prints what to do next.
# POSIX-only on purpose: under dash/sh the bash-only syntax below would be
# misread (the root check would silently not run), so stop here with a message.
if [ -z "${BASH_VERSION:-}" ]; then
    echo "install.sh needs bash. Run it as:  bash install.sh   (or ./install.sh)" >&2
    exit 1
fi

set -euo pipefail

bold='\033[1m'
green='\033[0;32m'
yellow='\033[0;33m'
red='\033[0;31m'
reset='\033[0m'

info()  { echo -e "${bold}==> $1${reset}"; }
ok()    { echo -e "${green} ✓  $1${reset}"; }
warn()  { echo -e "${yellow} !  $1${reset}"; }
fail()  { echo -e "${red} ✗  $1${reset}"; }

# Never build or install as root: it leaves root-owned files in the checkout
# and runs the compiler and every build script with full privileges.
if [[ "$(id -u)" -eq 0 ]]; then
    fail "Do not run this script as root or with sudo."
    echo "  Run it as your normal user:  ./install.sh"
    echo "  It asks for sudo itself, only for the copy into a system directory."
    exit 1
fi

# Resolve INSTALL_DIR against the directory the script was started from,
# BEFORE moving to the repository root below.
INSTALL_DIR="${INSTALL_DIR:-/usr/local/bin}"
case "$INSTALL_DIR" in
    "~"|"~/"*)
        fail "INSTALL_DIR starts with a literal '~' (your shell did not expand it): $INSTALL_DIR"
        rest="${INSTALL_DIR#"~"}"
        rest="${rest#/}"
        echo "  Use \$HOME instead:  INSTALL_DIR=\$HOME${rest:+/$rest} ./install.sh"
        exit 1
        ;;
    /*) ;;
    *)  INSTALL_DIR="$PWD/$INSTALL_DIR" ;;
esac

# Work from the repository root, wherever the script was started from.
cd "$(dirname "${BASH_SOURCE[0]}")"
if [[ ! -f Cargo.toml ]] || ! grep -q '^name = "oxsh"' Cargo.toml; then
    fail "Cargo.toml for oxsh not found next to install.sh. Run it from a clone of https://github.com/xhon4/oxsh"
    exit 1
fi

BINARY_NAME="oxsh"

# Check for the Rust toolchain, and for a new enough one, BEFORE building.
RUSTC_BIN="${RUSTC:-rustc}"
if ! command -v cargo &>/dev/null || ! command -v "$RUSTC_BIN" &>/dev/null; then
    fail "cargo/rustc not found. Install Rust first: https://rustup.rs"
    exit 1
fi

MSRV="$(sed -n 's/^rust-version *= *"\([0-9][0-9.]*\)".*/\1/p' Cargo.toml | head -n 1)"
MSRV="${MSRV:-1.88}"
found="$("$RUSTC_BIN" --version 2>/dev/null | awk '{print $2}')"
found_core="${found%%-*}"           # 1.89.0-nightly -> 1.89.0
f_major="${found_core%%.*}"
f_rest="${found_core#*.}"
f_minor="${f_rest%%.*}"
m_major="${MSRV%%.*}"
m_rest="${MSRV#*.}"
m_minor="${m_rest%%.*}"
for n in "$f_major" "$f_minor" "$m_major" "$m_minor"; do
    if ! [[ "$n" =~ ^[0-9]+$ ]]; then
        fail "Could not read the Rust version from '$RUSTC_BIN --version' (got '${found:-nothing}')."
        echo "  oxsh needs Rust $MSRV or newer: https://rustup.rs"
        exit 1
    fi
done
# Decimal, even with leading zeros ("08" would be an invalid octal number).
f_major=$((10#$f_major)); f_minor=$((10#$f_minor))
m_major=$((10#$m_major)); m_minor=$((10#$m_minor))
if (( f_major < m_major || (f_major == m_major && f_minor < m_minor) )); then
    fail "oxsh needs Rust $MSRV or newer, but $RUSTC_BIN is $found ($(command -v "$RUSTC_BIN"))."
    echo "  Distribution packages are often older. Install or update with rustup:"
    if command -v rustup &>/dev/null; then
        echo "    rustup update stable"
    else
        echo "    https://rustup.rs"
    fi
    exit 1
fi
ok "Rust $found (needs $MSRV or newer)"

info "Building oxsh (release)..."
cargo build --release --locked

BINARY="${CARGO_TARGET_DIR:-target}/release/$BINARY_NAME"
if [[ ! -f "$BINARY" ]]; then
    fail "Build failed — $BINARY not found"
    exit 1
fi
ok "Build successful ($(du -h "$BINARY" | cut -f1) binary)"

# sudo only when the install directory (or its nearest existing parent) is not
# writable by the current user.
probe_dir="$INSTALL_DIR"
while [[ ! -d "$probe_dir" && "$probe_dir" != "/" && "$probe_dir" != "." ]]; do
    probe_dir="$(dirname "$probe_dir")"
done
use_sudo=0
if [[ ! -w "$probe_dir" ]]; then
    use_sudo=1
    if ! command -v sudo &>/dev/null; then
        fail "$INSTALL_DIR is not writable by you and sudo is not available."
        echo "  Choose a directory you own:  INSTALL_DIR=\$HOME/.local/bin ./install.sh"
        exit 1
    fi
fi

DEST="$INSTALL_DIR/$BINARY_NAME"
info "Installing to $INSTALL_DIR..."
if (( use_sudo )); then
    sudo mkdir -p "$INSTALL_DIR"
    sudo install -m 755 "$BINARY" "$DEST"
else
    mkdir -p "$INSTALL_DIR"
    install -m 755 "$BINARY" "$DEST"
fi
ok "Installed $DEST"

if ! "$DEST" --version >/dev/null 2>&1; then
    fail "The installed binary does not run: $DEST --version failed."
    exit 1
fi

setup_rc=0
if (( use_sudo )); then
    # A root-owned binary: it can be offered as a login shell.
    info "Running first-time setup..."
    "$DEST" --setup || setup_rc=$?
else
    # A binary your user can modify is never registered as a login shell.
    info "Writing the default config (if there is none)..."
    "$DEST" --init || setup_rc=$?
fi

echo ""
if (( setup_rc != 0 )); then
    warn "oxsh was installed to $DEST, but setup did not finish (see the messages above)."
    echo "  oxsh works without it: run  $DEST"
    exit 1
fi

echo -e "${green}${bold}oxsh installed successfully!${reset}"
echo ""
echo "  Binary:  $DEST"
echo "  Config:  ~/.oxshrc"
echo ""
if (( ! use_sudo )); then
    echo "Run it from your current shell:  $DEST"
    case ":$PATH:" in
        *":$INSTALL_DIR:"*) ;;
        *) warn "$INSTALL_DIR is not on your PATH; add it to start oxsh by name." ;;
    esac
    echo "Because $DEST is writable by your user, it is not offered as a login shell."
    echo "To use oxsh as a login shell, install it into a directory only root can"
    echo "write to (for example /usr/local/bin, if it is not owned by your user)."
fi
