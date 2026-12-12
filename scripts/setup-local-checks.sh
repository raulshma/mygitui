#!/usr/bin/env bash
#
# setup-local-checks.sh — make the pre-push hook pass on a bare workstation.
#
# hooks/pre-push runs: cargo fmt --check, cargo clippy --all-targets
# (-D warnings), cargo test, a types-drift gate (git diff on
# src/lib/ipc/gen), npm run check (svelte-check) and npm run test
# (vitest). On a fresh Debian/Ubuntu/Mint machine three things usually
# block it, and this script fixes all of them (idempotent — safe to re-run):
#
#   1. cargo/rustc installed but ~/.cargo/bin not on PATH (the hook runs
#      under /bin/sh and inherits git's PATH), or Rust not installed at
#      all (rustup, non-interactively; rustfmt + clippy ensured).
#   2. Tauri's Linux system libraries / tools that CI installs in
#      .github/workflows/ci.yml: libgtk-3-dev, libwebkit2gtk-4.1-dev,
#      librsvg2-dev, libssl-dev, pkg-config, patchelf — plus cmake and
#      build-essential, which the vendored libgit2 (git2 crate) build
#      needs, and dbus + gnome-keyring for CI-parity keyring tests.
#   3. Root-owned files in src-tauri/target/ (from an earlier `sudo`
#      cargo run), which make every cargo invocation fail as your user.
#      Fixed by chown-ing the tree back to you (cache preserved).
#
# It also sets core.hooksPath=hooks, runs `npm ci` if node_modules is
# missing, regenerates test fixtures if any are missing, and finishes
# with a probe of every requirement. It does NOT run the full hook
# (clippy + both test suites take minutes) unless you pass --verify.
#
# Usage:
#   bash scripts/setup-local-checks.sh [options]
#
# Options:
#   --check           report only; change nothing (no sudo, no edits)
#   --verify          also run the full hook (sh hooks/pre-push) at the end
#   --yes, -y         don't prompt before chown-ing src-tauri/target
#   --skip-apt        skip the apt-get install step
#   --skip-target-fix don't touch a root-owned src-tauri/target
#   --skip-fixtures   don't regenerate missing test fixtures
#   --skip-node-deps  don't run npm ci when node_modules is missing
#   -h, --help        show this text
#
# Requires: an apt-based distro for step 2 (skipped with a warning
# elsewhere), sudo for apt/chown, git, and Node.js >= 20 (checked, not
# installed — see https://nodejs.org/ or nvm). Never run cargo with sudo.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET="$ROOT/src-tauri/target"
PATH_LINE='export PATH="$HOME/.cargo/bin:$PATH"'
REQUIRED_FIXTURES=(basic commits-100k conflicted detached files-scale signed submodules worktree)
APT_PACKAGES=(build-essential libgtk-3-dev libwebkit2gtk-4.1-dev librsvg2-dev libssl-dev pkg-config patchelf cmake)

# Safety: never chmod/chown/rm paths outside a recognizable mygitui checkout.
if [[ ! -f "$ROOT/package.json" || ! -d "$ROOT/src-tauri" ]]; then
  echo "ERROR: $ROOT does not look like the mygitui project root (package.json / src-tauri missing)." >&2
  echo "Refusing to touch anything." >&2
  exit 1
fi

CHECK_ONLY=0 VERIFY=0 ASSUME_YES=0 SKIP_APT=0 SKIP_TARGET_FIX=0 SKIP_FIXTURES=0 SKIP_NODE_DEPS=0

usage() {
  sed -n '3,39p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check) CHECK_ONLY=1; shift ;;
    --verify) VERIFY=1; shift ;;
    --yes|-y) ASSUME_YES=1; shift ;;
    --skip-apt) SKIP_APT=1; shift ;;
    --skip-target-fix) SKIP_TARGET_FIX=1; shift ;;
    --skip-fixtures) SKIP_FIXTURES=1; shift ;;
    --skip-node-deps) SKIP_NODE_DEPS=1; shift ;;
    --help|-h) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

# dbus/gnome-keyring give the Linux keyring tests real coverage (CI parity);
# without them those tests skip rather than fail, so they're opt-out.
if [[ "$SKIP_APT" -eq 0 ]]; then
  APT_PACKAGES+=(dbus gnome-keyring)
fi

SUDO=""
if [[ "$EUID" -ne 0 ]]; then
  SUDO="sudo"
fi

# Make cargo reachable for this script's own probes even before the rc
# files are updated (the persisted-PATH check happens in verification).
if [[ -d "$HOME/.cargo/bin" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

step() { printf '\n==> %s\n' "$1"; }
info() { printf '    %s\n' "$1"; }
warn() { printf '    WARNING: %s\n' "$1" >&2; }

root_owned_count() {
  if [[ -d "$TARGET" ]]; then
    find "$TARGET" -user root -print 2>/dev/null | wc -l | tr -d ' '
  else
    echo 0
  fi
}

any_root_owned() {
  [[ -d "$TARGET" && -n "$(find "$TARGET" -user root -print -quit 2>/dev/null)" ]]
}

fixtures_ok() {
  local f
  for f in "${REQUIRED_FIXTURES[@]}"; do
    [[ -d "$ROOT/fixtures/$f" ]] || return 1
  done
  return 0
}

echo "mygitui local-checks setup -> $ROOT"
if [[ "$CHECK_ONLY" -eq 1 ]]; then
  echo "(--check: report only, nothing will be changed)"
fi

# ------------------------------------------------------------ 1. Rust ----
step "Rust toolchain (cargo on PATH, rustfmt + clippy)"

if ! command -v cargo >/dev/null 2>&1; then
  if [[ "$CHECK_ONLY" -eq 1 ]]; then
    warn "cargo not found and ~/.cargo/bin/cargo doesn't exist either — Rust is not installed."
    warn "Install with: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
  elif ! command -v curl >/dev/null 2>&1; then
    warn "cargo not found and curl is missing — install Rust manually: https://rustup.rs"
  else
    info "cargo not found — installing Rust via rustup (non-interactive, no PATH edit; this script adds it below)"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
fi

if command -v cargo >/dev/null 2>&1; then
  info "$(cargo --version 2>/dev/null || echo 'cargo present but --version failed')"
  # Persist PATH for shells that launch git/the hook (login + interactive).
  for rc in "$HOME/.bashrc" "$HOME/.profile"; do
    if [[ "$CHECK_ONLY" -eq 1 ]]; then
      if grep -qxF "$PATH_LINE" "$rc" 2>/dev/null; then
        info "$rc already exports ~/.cargo/bin"
      else
        info "$rc does not export ~/.cargo/bin yet (would add: $PATH_LINE)"
      fi
    elif grep -qxF "$PATH_LINE" "$rc" 2>/dev/null; then
      info "$rc already exports ~/.cargo/bin"
    else
      printf '\n# Added by mygitui scripts/setup-local-checks.sh\n%s\n' "$PATH_LINE" >> "$rc"
      info "added ~/.cargo/bin to PATH in $rc"
    fi
  done

  if command -v rustup >/dev/null 2>&1; then
    if [[ "$CHECK_ONLY" -eq 1 ]]; then
      info "(--check: would run 'rustup component add rustfmt clippy')"
    else
      rustup component add rustfmt clippy >/dev/null
      info "rustfmt + clippy components ensured via rustup"
    fi
  else
    warn "rustup not found — cannot auto-ensure rustfmt/clippy; verification below will report them."
  fi
fi

# -------------------------------------------------------------- 2. apt ---
step "System libraries / tools (Tauri Linux deps)"

if [[ "$SKIP_APT" -eq 1 ]]; then
  info "skipped (--skip-apt)"
elif ! command -v apt-get >/dev/null 2>&1 || ! command -v dpkg-query >/dev/null 2>&1; then
  warn "apt-get/dpkg-query not found — not a Debian/Ubuntu/Mint system; install the equivalents of: ${APT_PACKAGES[*]}"
else
  MISSING_PACKAGES=()
  for pkg in "${APT_PACKAGES[@]}"; do
    dpkg-query -W -f='${Status}' "$pkg" 2>/dev/null | grep -q 'install ok installed' || MISSING_PACKAGES+=("$pkg")
  done

  if [[ ${#MISSING_PACKAGES[@]} -eq 0 ]]; then
    info "all ${#APT_PACKAGES[@]} packages already installed"
  elif [[ "$CHECK_ONLY" -eq 1 ]]; then
    info "missing packages (--check: would install): ${MISSING_PACKAGES[*]}"
  else
    info "installing: ${MISSING_PACKAGES[*]}"
    $SUDO apt-get update
    $SUDO apt-get install -y "${MISSING_PACKAGES[@]}"
  fi
fi

# ------------------------------------------- 3. root-owned target cache --
step "src-tauri/target ownership"

if [[ ! -d "$TARGET" ]]; then
  info "no target dir yet — cargo will create it owned by you"
elif ! any_root_owned; then
  info "no root-owned files"
else
  COUNT="$(root_owned_count)"
  info "$COUNT root-owned file(s) in src-tauri/target (from an earlier sudo cargo run)"
  if [[ "$CHECK_ONLY" -eq 1 ]]; then
    info "(--check: would fix with: sudo chown -R $(id -un) \"$TARGET\")"
  elif [[ "$SKIP_TARGET_FIX" -eq 1 ]]; then
    warn "skipped (--skip-target-fix) — cargo will fail as your user until you run:"
    warn "  sudo chown -R $(id -un) \"$TARGET\""
    warn "  (or delete it: sudo rm -rf \"$TARGET\"; or sidestep with CARGO_TARGET_DIR=/tmp/mygitui-target)"
  elif [[ "$EUID" -eq 0 ]]; then
    warn "running as root — re-run this script as your normal user so the cache lands owned by you."
  else
    GO=0
    if [[ "$ASSUME_YES" -eq 1 ]]; then
      GO=1
    elif [[ -t 0 ]]; then
      read -r -p "    chown -R $(id -un) src-tauri/target back to you? [y/N] " REPLY
      [[ "$REPLY" == [yY]* ]] && GO=1
    else
      warn "not a terminal and no --yes given — skipping; re-run with --yes or fix manually:"
      warn "  sudo chown -R $(id -un) \"$TARGET\""
    fi
    if [[ "$GO" -eq 1 ]]; then
      info "chown-ing target back to $(id -un) (cache preserved; never run cargo with sudo again)"
      $SUDO chown -R "$(id -un):$(id -gn)" "$TARGET"
    fi
  fi
fi

# ---------------------------------------------- 4. hooks, node, fixtures -
step "Git hooks path"

CURRENT_HOOKS_PATH="$(git -C "$ROOT" config --get core.hooksPath 2>/dev/null || true)"
if [[ "$CHECK_ONLY" -eq 1 ]]; then
  info "core.hooksPath = ${CURRENT_HOOKS_PATH:-<unset>} (would set to 'hooks')"
else
  git -C "$ROOT" config core.hooksPath hooks
  info "core.hooksPath = hooks"
fi

step "Node.js dependencies"

if ! command -v node >/dev/null 2>&1 || ! command -v npm >/dev/null 2>&1; then
  warn "node/npm not found — install Node.js >= 20 (CI uses 22): https://nodejs.org/ or via nvm. Not auto-installed."
elif [[ ! -d "$ROOT/node_modules" ]]; then
  if [[ "$CHECK_ONLY" -eq 1 ]]; then
    info "node_modules missing (--check: would run 'npm ci')"
  elif [[ "$SKIP_NODE_DEPS" -eq 1 ]]; then
    warn "node_modules missing and --skip-node-deps given — run 'npm ci' yourself (it also sets hooksPath via 'prepare')."
  else
    info "node_modules missing — running npm ci"
    npm ci --prefix "$ROOT"
  fi
else
  info "node $(node --version 2>/dev/null), npm $(npm --version 2>/dev/null), node_modules present"
fi

step "Test fixtures (fixtures/)"

if fixtures_ok; then
  info "all ${#REQUIRED_FIXTURES[@]} fixtures present"
elif [[ "$CHECK_ONLY" -eq 1 ]]; then
  info "some fixtures missing (--check: would run scripts/make-fixtures.sh)"
elif [[ "$SKIP_FIXTURES" -eq 1 ]]; then
  warn "fixtures missing and --skip-fixtures given — cargo test needs them; run:"
  warn "  bash scripts/make-fixtures.sh"
else
  info "regenerating fixtures (quick mode)"
  bash "$ROOT/scripts/make-fixtures.sh"
fi

# ------------------------------------------------------- verification ----
step "Verification (probes only — full hook runs with --verify)"

FAILURES=0
pass() { printf '    ok   %s\n' "$1"; }
fail() { printf '    FAIL %s\n' "$1" >&2; FAILURES=$((FAILURES + 1)); }
probe() { # probe <description> <command...>
  local desc="$1"; shift
  if "$@" >/dev/null 2>&1; then pass "$desc"; else fail "$desc"; fi
}

probe "cargo --version" cargo --version
probe "rustfmt (cargo fmt)" cargo fmt --version
probe "clippy (cargo clippy)" cargo clippy --version
probe "pkg-config: glib-2.0 (libglib2.0-dev, pulled in by libgtk-3-dev)" pkg-config --exists glib-2.0
probe "pkg-config: gtk+-3.0 (libgtk-3-dev)" pkg-config --exists gtk+-3.0
probe "pkg-config: webkit2gtk-4.1 (libwebkit2gtk-4.1-dev)" pkg-config --exists webkit2gtk-4.1
probe "pkg-config: librsvg-2.0 (librsvg2-dev)" pkg-config --exists librsvg-2.0
probe "pkg-config: openssl (libssl-dev)" pkg-config --exists openssl
probe "cmake (vendored libgit2 build)" cmake --version
probe "patchelf" patchelf --version
probe "C compiler (cc, for *-sys build scripts)" cc --version
probe "node" node --version
probe "npm" npm --version
if grep -qxF "$PATH_LINE" "$HOME/.bashrc" 2>/dev/null || grep -qxF "$PATH_LINE" "$HOME/.profile" 2>/dev/null; then
  pass "~/.cargo/bin persisted on PATH (~/.bashrc or ~/.profile)"
else
  fail "~/.cargo/bin persisted on PATH (~/.bashrc or ~/.profile) — open a new terminal after setup, or export it before pushing"
fi
if [[ "$(git -C "$ROOT" config --get core.hooksPath 2>/dev/null || true)" == "hooks" ]]; then
  pass "core.hooksPath = hooks"
else
  fail "core.hooksPath = hooks"
fi
if any_root_owned; then
  fail "no root-owned files in src-tauri/target"
else
  pass "no root-owned files in src-tauri/target"
fi
if fixtures_ok; then
  pass "test fixtures present in fixtures/"
else
  fail "test fixtures present in fixtures/ (run: bash scripts/make-fixtures.sh)"
fi

if [[ "$FAILURES" -gt 0 ]]; then
  echo >&2
  echo "FAILED: $FAILURES probe(s) failing — see above." >&2
  if [[ "$CHECK_ONLY" -eq 1 ]]; then
    echo "(--check made no changes; re-run without --check to fix.)" >&2
  fi
  exit 1
fi

echo
echo "All probes passed. The pre-push hook should now run locally."
echo "Note: hooks launched from an already-open terminal/agent shell that"
echo "predates the PATH change still won't see cargo — reopen it first."

if [[ "$VERIFY" -eq 1 ]]; then
  step "Full verification: sh hooks/pre-push (clippy + cargo test + vitest — this takes a while)"
  (cd "$ROOT" && sh hooks/pre-push)
  echo "Pre-push hook passed end to end."
fi
