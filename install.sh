#!/bin/sh
# Installs the latest booba.app and the `booba` command:
#   curl -fsSL https://raw.githubusercontent.com/ZeroNerodaHero/booba/main/install.sh | sh
# BOOBA_APP_DIR and BOOBA_BIN_DIR override where they go.
set -eu

repo=ZeroNerodaHero/booba
[ "$(uname -s)" = Darwin ] || {
  echo "booba's app runs on macOS only" >&2
  exit 1
}

apps="${BOOBA_APP_DIR:-/Applications}"
if [ -z "${BOOBA_APP_DIR:-}" ] && [ ! -w "$apps" ]; then
  apps="$HOME/Applications"
fi
bin="${BOOBA_BIN_DIR:-/usr/local/bin}"
mkdir -p "$apps"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "Downloading booba..."
curl -fsSL "https://github.com/$repo/releases/latest/download/booba.app.tar.gz" | tar -xzf - -C "$tmp"
rm -rf "$apps/booba.app"
mv "$tmp/booba.app" "$apps/booba.app"

cli="$apps/booba.app/Contents/MacOS/booba-cli"
if ! { mkdir -p "$bin" && ln -sf "$cli" "$bin/booba"; } 2>/dev/null; then
  echo "Linking $bin/booba needs your password."
  sudo mkdir -p "$bin"
  sudo ln -sf "$cli" "$bin/booba"
fi

echo "Installed $("$cli" --version) to $apps/booba.app, and the booba command to $bin/booba."
echo "Open booba from Spotlight, drop a folder on its Dock icon, or run: booba ~/your/projects"
