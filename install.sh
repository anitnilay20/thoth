#!/usr/bin/env bash
#
# Thoth installer / updater (macOS + Linux).
#
#   curl -fsSL https://raw.githubusercontent.com/anitnilay20/thoth/main/install.sh | bash
#
# Re-running installs the latest release, so the same command updates Thoth.
# Windows users: see install.ps1.
set -euo pipefail

REPO="anitnilay20/thoth"
APP_NAME="Thoth"
BIN_NAME="thoth"

# ── pretty logging ────────────────────────────────────────────────────────────
if [ -t 1 ]; then
  BOLD=$(printf '\033[1m'); DIM=$(printf '\033[2m'); RED=$(printf '\033[31m')
  GREEN=$(printf '\033[32m'); RESET=$(printf '\033[0m')
else
  BOLD=""; DIM=""; RED=""; GREEN=""; RESET=""
fi
info() { printf '%s==>%s %s\n' "$BOLD" "$RESET" "$1"; }
warn() { printf '%swarning:%s %s\n' "$RED" "$RESET" "$1" >&2; }
die()  { printf '%serror:%s %s\n' "$RED" "$RESET" "$1" >&2; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || die "'$1' is required but not installed."; }
need curl
need tar

# ── detect platform → release target triple ──────────────────────────────────
os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Darwin)
    case "$arch" in
      arm64|aarch64) target="aarch64-apple-darwin" ;;
      x86_64)        target="x86_64-apple-darwin" ;;
      *) die "unsupported macOS architecture: $arch" ;;
    esac ;;
  Linux)
    case "$arch" in
      x86_64) target="x86_64-unknown-linux-gnu" ;;
      *) die "no prebuilt Linux binary for '$arch' — build from source instead." ;;
    esac ;;
  *) die "unsupported OS: $os (use install.ps1 on Windows)." ;;
esac

# ── resolve the latest release tag ────────────────────────────────────────────
info "Finding the latest Thoth release…"
# Read the entire response so curl can finish writing under pipefail.
tag="$(curl -fsSL --connect-timeout 10 --max-time 30 "https://api.github.com/repos/$REPO/releases/latest" \
    | sed -nE 's/.*"tag_name"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/p' \
    | sed -n '1p')" || die "could not fetch the latest release metadata."
[ -n "$tag" ] || die "could not determine the latest release tag."
info "Latest release: ${BOLD}${tag}${RESET}"

asset="${BIN_NAME}-${target}.tar.gz"
url="https://github.com/$REPO/releases/download/$tag/$asset"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

info "Downloading ${DIM}${asset}${RESET}"
curl -fSL --connect-timeout 10 --max-time 300 --progress-bar "$url" -o "$tmp/$asset" \
  || die "download failed: $url"
tar -xzf "$tmp/$asset" -C "$tmp" || die "failed to extract $asset"

# ── install ───────────────────────────────────────────────────────────────────
if [ "$os" = "Darwin" ]; then
  src="$tmp/$APP_NAME.app"
  [ -d "$src" ] || die "archive did not contain $APP_NAME.app"
  # The app is unsigned; strip the quarantine flag so Gatekeeper allows launch.
  xattr -cr "$src" 2>/dev/null || true

  dest="/Applications/$APP_NAME.app"
  info "Installing to ${BOLD}${dest}${RESET}"
  # /Applications is usually writable by admins; only escalate if it isn't.
  if [ -w /Applications ]; then
    SUDO=""
  else
    warn "/Applications is not writable — using sudo (you may be prompted)."
    SUDO="sudo"
  fi
  # Stage onto the destination volume first, then swap, so an interrupted copy
  # across filesystems never leaves you without a working app.
  staged="/Applications/.$APP_NAME.install.$$"
  $SUDO rm -rf "$staged" 2>/dev/null || true
  if ! $SUDO cp -R "$src" "$staged"; then
    $SUDO rm -rf "$staged" 2>/dev/null || true
    die "failed to stage $APP_NAME.app in /Applications"
  fi
  $SUDO rm -rf "$dest"
  $SUDO mv "$staged" "$dest"
  printf '%s✓ Installed %s %s%s — open it from /Applications or run: %sopen -a %s%s\n' \
    "$GREEN" "$APP_NAME" "$tag" "$RESET" "$DIM" "$APP_NAME" "$RESET"
else
  src="$tmp/$BIN_NAME"
  [ -f "$src" ] || die "archive did not contain the '$BIN_NAME' binary"
  dest_dir="${THOTH_INSTALL_DIR:-$HOME/.local/bin}"
  mkdir -p "$dest_dir"
  info "Installing to ${BOLD}${dest_dir}/${BIN_NAME}${RESET}"
  # Stage inside the destination dir (same filesystem), then atomically rename
  # so a failed copy can't clobber an existing good binary.
  staged="$dest_dir/.$BIN_NAME.install.$$"
  if ! cp "$src" "$staged"; then
    rm -f "$staged" 2>/dev/null || true
    die "failed to install the '$BIN_NAME' binary to $dest_dir"
  fi
  chmod +x "$staged"
  mv -f "$staged" "$dest_dir/$BIN_NAME"

  # Install the bundled wasm plugins next to the binary — the app loads them
  # from `<bin dir>/assets/plugins`. Stage then swap so an interrupted copy
  # can't leave a half-written plugins dir. Older archives without them skip.
  if [ -d "$tmp/assets/plugins" ]; then
    info "Installing bundled plugins to ${BOLD}${dest_dir}/assets/plugins${RESET}"
    staged_plugins="$dest_dir/.assets-plugins.install.$$"
    rm -rf "$staged_plugins" 2>/dev/null || true
    if ! cp -R "$tmp/assets/plugins" "$staged_plugins"; then
      rm -rf "$staged_plugins" 2>/dev/null || true
      die "failed to stage bundled plugins in $dest_dir"
    fi
    mkdir -p "$dest_dir/assets"
    rm -rf "$dest_dir/assets/plugins"
    mv -f "$staged_plugins" "$dest_dir/assets/plugins"
  fi

  printf '%s✓ Installed %s %s%s\n' "$GREEN" "$BIN_NAME" "$tag" "$RESET"
  case ":$PATH:" in
    *":$dest_dir:"*) ;;
    *) warn "$dest_dir is not on your PATH. Add it, e.g.:"
       printf '    %sexport PATH="%s:$PATH"%s\n' "$DIM" "$dest_dir" "$RESET" ;;
  esac
fi
