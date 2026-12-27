#!/usr/bin/env bash
# Builds Explr.app (ad-hoc signed) from the current checkout. Run on a Mac.
#   scripts/bundle-macos.sh                # native architecture
#   UNIVERSAL=1 scripts/bundle-macos.sh    # Apple Silicon + Intel (needs both rustup targets)
#   --build <number>  CFBundleVersion, which Sparkle compares (release.sh passes it);
#                     otherwise the highest build in the local feed, or 1
#   --install         move the app to /Applications
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]=="explr"))')
APP="target/Explr.app"
FEED_URL="https://leoric.github.io/Explr/appcast.xml"
# The private half is in the Keychain (Sparkle's generate_keys); Aelita uses the same key
SPARKLE_PUBLIC_KEY="+12s4Db5hekDDQmPWMPgZ1lh9yAWczN5xeehENZFP/w="
APPCAST_DIR="${EXPLR_APPCAST_DIR:-../explr-releases}"

INSTALL=false
BUILD=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --install)
      INSTALL=true
      shift
      ;;
    --build)
      BUILD="${2:-}"
      shift 2
      ;;
    *)
      echo "Unknown option: $1" >&2
      echo "Usage: $0 [--build <number>] [--install]" >&2
      exit 1
      ;;
  esac
done
if [[ -z "$BUILD" ]]; then
  BUILD=$(grep -oE 'sparkle:version(>|=")[0-9]+' "$APPCAST_DIR/appcast.xml" 2>/dev/null \
    | grep -oE '[0-9]+$' | sort -n | tail -1) || true
  BUILD="${BUILD:-1}"
fi
[[ "$BUILD" =~ ^[0-9]+$ ]] || { echo "--build needs a number" >&2; exit 1; }

scripts/fetch-sparkle.sh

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
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Frameworks"
ditto target/sparkle/Sparkle.framework "$APP/Contents/Frameworks/Sparkle.framework"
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
  <key>CFBundleVersion</key><string>${BUILD}</string>
  <key>SUFeedURL</key><string>${FEED_URL}</string>
  <key>SUPublicEDKey</key><string>${SPARKLE_PUBLIC_KEY}</string>
  <key>SUEnableAutomaticChecks</key><true/>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

# Inside out, so Sparkle's helpers and the app are signed consistently
SPARKLE="$APP/Contents/Frameworks/Sparkle.framework"
for item in "$SPARKLE"/Versions/B/XPCServices/*.xpc "$SPARKLE/Versions/B/Updater.app" \
    "$SPARKLE/Versions/B/Autoupdate"; do
  codesign --force --sign - --preserve-metadata=entitlements "$item"
done
codesign --force --sign - "$SPARKLE"
codesign --force --sign - "$APP"
codesign --verify --deep --strict "$APP"
echo
echo "Built $APP $VERSION (build $BUILD)"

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
