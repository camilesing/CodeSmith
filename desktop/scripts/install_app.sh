#!/usr/bin/env bash
# Build the macOS app bundle and install it where a click finds it:
# /Applications/CodeSmith.app — the same slot the CLI's preset `all` looks
# in. The bundle embeds desktop/ui/dist and the release shell; the backend is
# whatever `codesmith` resolves to at launch (~/.cargo/bin/codesmith unless
# CODESMITH_DESKTOP_CODESMITH or [desktop] codesmith_path says otherwise), so
# a backend-only change needs just `cargo build --release` and a relaunch —
# this script is for shell and UI changes.
#
# Usage: desktop/scripts/install_app.sh [--no-build]
#   --no-build   install the bundle already in target/ without rebuilding
#
# The swap copies beside the installed app, then renames it into place (two
# renames: a directory cannot replace a directory in one), so a click never
# meets a half-copied bundle. A shell that is running keeps its old, now
# unlinked bundle — quit it (Cmd+Q) and reopen to run the new build.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
app_name="CodeSmith"
binary="codesmith-desktop"   # the cargo bin name; the bundle keeps it
built="$repo/desktop/src-tauri/target/release/bundle/macos/$app_name.app"
dest="/Applications/$app_name.app"

if [[ "${1:-}" == "--no-build" ]]; then
  shift
else
  command -v cargo >/dev/null || { echo "install_app: cargo not found on PATH" >&2; exit 1; }
  # `cargo tauri` is the tauri CLI: cargo install tauri-cli --locked
  cargo tauri --version >/dev/null 2>&1 || {
    echo "install_app: cargo tauri missing — cargo install tauri-cli --locked" >&2
    exit 1
  }
  # beforeBuildCommand runs `pnpm build` in desktop/ui: a fresh clone or a
  # worktree has no node_modules yet, and pnpm's store makes the install cheap.
  if [[ ! -x "$repo/desktop/ui/node_modules/.bin/vite" ]]; then
    pnpm --dir "$repo/desktop/ui" install --frozen-lockfile --prefer-offline
  fi
  # `--bundles app`: the .app alone — the default `all` also assembles a DMG
  # a local install never opens. beforeBuildCommand rebuilds desktop/ui/dist,
  # so the bundle embeds the current UI. From desktop/: the tauri CLI locates
  # src-tauri and the frontend from the cwd and takes no --manifest-path.
  (cd "$repo/desktop" && cargo tauri build --bundles app)
fi

[[ -d "$built" ]] || { echo "install_app: no bundle at $built" >&2; exit 1; }
[[ -x "$built/Contents/MacOS/$binary" ]] || {
  echo "install_app: $built has no Contents/MacOS/$binary executable" >&2
  exit 1
}

if pgrep -x "$binary" >/dev/null 2>&1; then
  echo "install_app: a desktop shell is running (codes ui or the installed app) — quit it and reopen to run the new build"
fi

rm -rf "$dest.new" "$dest.old"
cp -R "$built" "$dest.new"
if [[ -d "$dest" ]]; then
  mv "$dest" "$dest.old"
fi
mv "$dest.new" "$dest"
rm -rf "$dest.old"
echo "installed $dest"
