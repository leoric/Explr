#!/usr/bin/env bash
# Builds Explr.app (ad-hoc signed) from the current checkout. Run on a Mac.
#   scripts/bundle-macos.sh                # native architecture
#   UNIVERSAL=1 scripts/bundle-macos.sh    # Apple Silicon + Intel (needs both rustup targets)
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]=="explr"))')
APP="target/Explr.app"

INSTALL=false
for arg in "$@"; do
  case "$arg" in
    --install)
      INSTALL=true
      ;;
    *)
      echo "Unknown option: $arg" >&2
      echo "Usage: $0 [--install]" >&2
      exit 1
      ;;
  esac
done

if [[ "${UNIVERSAL:-0}" == "1" ]]; then
  rustup target add aarch64-apple-darwin x86_64-apple-darwin
  cargo build --release -p explr --target aarch64-apple-darwin
  cargo build --release -p explr --target x86_64-apple-darwin
  BIN=target/explr-universal
  lipo -create -output "$BIN" target/aarch64-apple-darwin/release/explr target/x86_64-apple-darwin/release/explr
else
  cargo build --release -p explr
  BIN=target/release/explr
fi

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/explr"
# app icon: assets/Explr.png (1024x1024) -> Explr.icns with the tools that ship with macOS
if [[ -f assets/Explr.png ]]; then
  ICONSET="$(mktemp -d)/Explr.iconset"
  mkdir -p "$ICONSET"
  for s in 16 32 128 256 512; do
    sips -z "$s" "$s" assets/Explr.png --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
    sips -z "$((s * 2))" "$((s * 2))" assets/Explr.png --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
  done
  iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Explr.icns"
fi

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Explr</string>
  <key>CFBundleDisplayName</key><string>Explr</string>
  <key>CFBundleIdentifier</key><string>com.explr.app</string>
  <key>CFBundleExecutable</key><string>explr</string>
  <key>CFBundleIconFile</key><string>Explr</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

codesign --force --deep --sign - "$APP"
echo
echo "Built $APP"

if [[ "$INSTALL" == true ]]; then
  APP=/Applications/Explr.app
  if [[ -e "$APP" ]]; then
    trash /Applications/Explr.app
  fi
  mv target/Explr.app/ /Applications/
  echo "Installed Explr.app to /Applications/"
else
  echo "Move it to /Applications BEFORE installing the weekly schedule (the schedule remembers this path)."
  echo "First launch: right-click > Open, since it is not notarized."
fi
