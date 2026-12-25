#!/usr/bin/env bash
# Tags and publishes a GitHub release with Explr.app in a DMG. Run on a Mac.
#   scripts/release.sh 1.1.0          # asks before publishing
#   scripts/release.sh 1.1.0 --yes
# Builds for Apple Silicon only.
set -euo pipefail
cd "$(dirname "$0")/.."

REPO="leoric/Explr"

die() { echo "error: $1" >&2; exit 1; }
step() { echo; echo "==> $1"; }

VERSION=""
YES=false
for arg in "$@"; do
  case "$arg" in
    --yes|-y) YES=true ;;
    -*) die "unknown option: $arg" ;;
    *) VERSION="${arg#v}" ;;
  esac
done
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "usage: $0 <major.minor.patch> [--yes]"
TAG="v$VERSION"

# Checks, before anything is changed
for tool in cargo gh python3 create-dmg; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
done
gh auth status >/dev/null 2>&1 || die "not logged in: gh auth login"
[[ "$(git rev-parse --abbrev-ref HEAD)" == main ]] || die "switch to main first"
[[ -z "$(git status --porcelain --untracked-files=no)" ]] || die "commit your changes first"
git fetch -q --tags origin
[[ -z "$(git rev-list HEAD..origin/main)" ]] || die "main is behind origin: git pull"
git rev-parse -q --verify "refs/tags/$TAG" >/dev/null && die "tag $TAG already exists"
gh release view "$TAG" -R "$REPO" >/dev/null 2>&1 && die "release $TAG already exists"

# Until the release is committed, any exit undoes the version bump
COMMITTED=false
STAGE=""
cleanup() {
  [[ "$COMMITTED" == true ]] || git checkout -q -- Cargo.toml Cargo.lock
  [[ -z "$STAGE" ]] || rm -rf "$STAGE"
}
trap cleanup EXIT

step "Setting version $VERSION"
python3 - "$VERSION" <<'PY'
import re, sys
text = open("Cargo.toml").read()
text, count = re.subn(r'(\[workspace\.package\][^\[]*?\nversion = ")[^"]*(")',
                      lambda m: m[1] + sys.argv[1] + m[2], text)
if count != 1:
    sys.exit("error: no [workspace.package] version in Cargo.toml")
open("Cargo.toml", "w").write(text)
PY
cargo update --workspace   # only the workspace's own entries in Cargo.lock

step "Testing"
cargo test --workspace --locked

step "Bundling"
[[ "$(uname -m)" == arm64 ]] || die "releases are built on an Apple Silicon Mac"
scripts/bundle-macos.sh
ARCH=AppleSilicon

step "Packaging the DMG"
DMG="target/Explr-$VERSION-$ARCH.dmg"
rm -f "$DMG" "$DMG.sha256"
STAGE=$(mktemp -d)
mkdir "$STAGE/app"
ditto target/Explr.app "$STAGE/app/Explr.app"
tiffutil -cathidpicheck assets/dmg-background.png assets/dmg-background@2x.png \
  -out "$STAGE/background.tiff"
# positions match scripts/make-dmg-background.py
create-dmg --volname "Explr $VERSION" --background "$STAGE/background.tiff" \
  --window-pos 200 120 --window-size 600 580 --icon-size 128 --text-size 16 \
  --icon Explr.app 150 236 --hide-extension Explr.app --app-drop-link 450 236 \
  "$DMG" "$STAGE/app"
(cd target && shasum -a 256 "$(basename "$DMG")" > "$(basename "$DMG").sha256")

if [[ "$YES" == false ]]; then
  echo
  echo "Test $DMG now if you like."
  read -r -p "Publish $TAG? [y/N] " answer
  [[ "$answer" == [yY] ]] || die "not published"
fi

step "Publishing"
# Nothing to commit when Cargo.toml already had this version
git diff --quiet -- Cargo.toml Cargo.lock || git commit -q -m "Release $VERSION" -- Cargo.toml Cargo.lock
COMMITTED=true
git tag "$TAG"
git push --atomic origin main "$TAG" \
  || { git tag -d "$TAG" >/dev/null; die "push failed; fix it and run again"; }
gh release create "$TAG" "$DMG" "$DMG.sha256" -R "$REPO" --verify-tag --title "Explr $VERSION" \
  --notes "Not notarized: if macOS blocks the first launch, open System Settings > Privacy & Security and click Open Anyway." \
  --generate-notes \
  || die "$TAG is pushed but has no release. Run: gh release create $TAG $DMG $DMG.sha256 -R $REPO --generate-notes"

echo
echo "Released $VERSION: https://github.com/$REPO/releases/tag/$TAG"
