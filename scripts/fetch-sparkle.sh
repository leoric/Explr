#!/usr/bin/env bash
# Downloads the pinned Sparkle release to target/sparkle (the framework and its signing tools).
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=2.11.1
SHA256=d1ab0b72bb04127d1bc3c530a65521a69399149c772d18937e4b5a18a73ade98
DIR=target/sparkle

[[ -f "$DIR/.version-$VERSION" ]] && exit 0
rm -rf "$DIR"
mkdir -p "$DIR"
curl -fsSL -o "$DIR/sparkle.tar.xz" \
  "https://github.com/sparkle-project/Sparkle/releases/download/$VERSION/Sparkle-$VERSION.tar.xz"
echo "$SHA256  $DIR/sparkle.tar.xz" | shasum -a 256 -c - >/dev/null
tar -xf "$DIR/sparkle.tar.xz" -C "$DIR"
rm "$DIR/sparkle.tar.xz"
touch "$DIR/.version-$VERSION"
