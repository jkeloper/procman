#!/usr/bin/env bash
# install.sh — build procman and install to /Applications
#
# Usage:
#   ./scripts/install.sh           # release build + install + launch
#   ./scripts/install.sh --no-run  # build + install, don't launch
#   ./scripts/install.sh --debug   # faster debug build (not optimized)
#
# After first install, subsequent runs replace the .app in-place so
# Dock/Spotlight/Launchpad references stay valid.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
APP_DIR="$REPO_ROOT/app"

# shellcheck source=scripts/lib-build.sh
source "$SCRIPT_DIR/lib-build.sh"
INSTALL_DIR="/Applications"
APP_NAME="procman.app"
INSTALLED_PATH="$INSTALL_DIR/$APP_NAME"

MODE="release"
LAUNCH=1
for arg in "$@"; do
  case "$arg" in
    --debug)  MODE="debug" ;;
    --no-run) LAUNCH=0 ;;
    *) echo "unknown arg: $arg"; exit 1 ;;
  esac
done

# Ensure cargo is on PATH
if ! command -v cargo >/dev/null 2>&1; then
  if [[ -f "$HOME/.cargo/env" ]]; then
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env"
  fi
fi

echo "▶ Building procman ($MODE)..."
cd "$APP_DIR"

# Tauri 2 with createUpdaterArtifacts=true needs TAURI_SIGNING_PRIVATE_KEY
# to produce the .app.tar.gz.sig sidecar. CI injects it from secrets;
# locally we read the key file the developer generated once via
# `pnpm tauri signer generate -w ~/.tauri/procman.key`.
if [[ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" && -f "$HOME/.tauri/procman.key" ]]; then
  export TAURI_SIGNING_PRIVATE_KEY="$(cat "$HOME/.tauri/procman.key")"
  export TAURI_SIGNING_PRIVATE_KEY_PASSWORD="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}"
fi

if [[ "$MODE" == "debug" ]]; then
  # mobile/dist is rust-embedded into the binary; without it LAN/mobile/QR
  # pairing 404s. Skip the rebuild on --debug if a build already exists to
  # keep the fast iteration loop fast.
  build_mobile_pwa_if_missing
  pnpm tauri build --debug --bundles app
  BUILT="$APP_DIR/src-tauri/target/debug/bundle/macos/$APP_NAME"
else
  # Always rebuild the embedded mobile PWA for release installs so the
  # shipped binary never embeds a stale/empty SPA.
  build_mobile_pwa
  pnpm tauri build --bundles app
  BUILT="$APP_DIR/src-tauri/target/release/bundle/macos/$APP_NAME"
fi

if [[ ! -d "$BUILT" ]]; then
  echo "✗ build output not found: $BUILT" >&2
  exit 1
fi

echo "▶ Installing to $INSTALLED_PATH..."
# Quit a running procman first. It asks before it stops running scripts, so the
# answer can be no. Never force it: its scripts would run on without an owner.
# `-a` finds it even if this script was started from its own script list.
is_running() { pgrep -a -f "$INSTALLED_PATH/Contents/MacOS/" >/dev/null; }
if is_running; then
  osascript -e 'quit app "procman"' 2>/dev/null || true
  for _ in 1 2 3 4 5 6; do
    is_running || break
    sleep 0.5
  done
  if is_running; then
    echo "✗ procman is still running — nothing was installed" >&2
    exit 1
  fi
fi

rm -rf "$INSTALLED_PATH"
cp -R "$BUILT" "$INSTALLED_PATH"

# Remove quarantine so macOS lets it run without "unidentified developer" prompt.
xattr -cr "$INSTALLED_PATH" 2>/dev/null || true

echo "✓ Installed $INSTALLED_PATH"

if [[ "$LAUNCH" == "1" ]]; then
  echo "▶ Launching..."
  open "$INSTALLED_PATH"
fi
