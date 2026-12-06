#!/bin/sh
# Builds the booba CLI that the app bundles as Contents/MacOS/booba-cli. Tauri runs this before
# every app build; universal builds need both architectures plus the lipo'd pair.
set -eu
cd "$(dirname "$0")/.."

target="${TAURI_ENV_TARGET_TRIPLE:-$(rustc -vV | sed -n 's/^host: //p')}"
profile=release
[ "${TAURI_ENV_DEBUG:-false}" = true ] && profile=debug
out=app/src-tauri/binaries
mkdir -p "$out"

build() {
  if [ "$profile" = release ]; then
    cargo build --release -p booba --target "$1"
  else
    cargo build -p booba --target "$1"
  fi
  cp "target/$1/$profile/booba" "$out/booba-cli-$1"
}

if [ "$target" = universal-apple-darwin ]; then
  build aarch64-apple-darwin
  build x86_64-apple-darwin
  lipo -create -output "$out/booba-cli-$target" "$out/booba-cli-aarch64-apple-darwin" "$out/booba-cli-x86_64-apple-darwin"
else
  build "$target"
fi
