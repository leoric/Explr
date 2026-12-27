#!/usr/bin/env bash
# Tags and publishes a GitHub release with Explr.app in a DMG, and the Sparkle feed
# (appcast.xml on the gh-pages branch). Run on a Mac.
#   scripts/release.sh 1.1.0          # asks before publishing
#   scripts/release.sh 1.1.0 --yes
# The build number is the highest one in the feed plus the number of conventional
# commits since the last release tag (at least 1). The feed is the only source; for
# the first release, give it with --first-build=N.
# The first run also creates the gh-pages branch and turns on GitHub Pages.
# Builds for Apple Silicon only.
set -euo pipefail
cd "$(dirname "$0")/.."

REPO="leoric/Explr"
FEED_URL="https://leoric.github.io/Explr/appcast.xml"
export EXPLR_APPCAST_DIR="${EXPLR_APPCAST_DIR:-../explr-releases}"
PAGES="$EXPLR_APPCAST_DIR"
CONVENTIONAL='^(feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert)(\([^)]*\))?!?: '

die() { echo "error: $1" >&2; exit 1; }
step() { echo; echo "==> $1"; }

VERSION=""
YES=false
FIRST_BUILD=""
for arg in "$@"; do
  case "$arg" in
    --yes|-y) YES=true ;;
    --first-build=*) FIRST_BUILD="${arg#*=}" ;;
    -*) die "unknown option: $arg" ;;
    *) VERSION="${arg#v}" ;;
  esac
done
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "usage: $0 <major.minor.patch> [--yes] [--first-build=N]"
[[ -z "$FIRST_BUILD" || "$FIRST_BUILD" =~ ^[1-9][0-9]*$ ]] || die "--first-build needs a number"
TAG="v$VERSION"

# Checks, before anything is changed
for tool in cargo gh python3 create-dmg curl; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
done
gh auth status >/dev/null 2>&1 || die "not logged in: gh auth login"
[[ "$(git rev-parse --abbrev-ref HEAD)" == main ]] || die "switch to main first"
[[ -z "$(git status --porcelain --untracked-files=no)" ]] || die "commit your changes first"
git fetch -q --tags origin
[[ -z "$(git rev-list HEAD..origin/main)" ]] || die "main is behind origin: git pull"
git rev-parse -q --verify "refs/tags/$TAG" >/dev/null && die "tag $TAG already exists"
gh release view "$TAG" -R "$REPO" >/dev/null 2>&1 && die "release $TAG already exists"

[[ "$(uname -m)" == arm64 ]] || die "releases are built on an Apple Silicon Mac"

# A feed signed with any other key is rejected by installed copies
scripts/fetch-sparkle.sh
app_key=$(sed -n 's/^SPARKLE_PUBLIC_KEY="\(.*\)"$/\1/p' scripts/bundle-macos.sh)
keychain_key=$(target/sparkle/bin/generate_keys -p 2>/dev/null) || keychain_key=""
[[ -n "$app_key" && "$app_key" == "$keychain_key" ]] \
  || die "SPARKLE_PUBLIC_KEY in scripts/bundle-macos.sh does not match the key in your Keychain"

# The gh-pages checkout that holds appcast.xml
if [[ ! -e "$PAGES/.git" ]]; then
  step "Setting up $PAGES"
  [[ ! -e "$PAGES" ]] || die "$PAGES exists but is not a git checkout; move it away"
  git worktree prune
  if git rev-parse -q --verify refs/heads/gh-pages >/dev/null; then
    git worktree add "$PAGES" gh-pages
  elif git rev-parse -q --verify refs/remotes/origin/gh-pages >/dev/null; then
    git worktree add --track -b gh-pages "$PAGES" origin/gh-pages
  else
    git worktree add --detach "$PAGES"
    git -C "$PAGES" switch -q --orphan gh-pages
  fi
fi
[[ "$(git -C "$PAGES" symbolic-ref --short HEAD)" == gh-pages ]] || die "$PAGES is not on the gh-pages branch"
git -C "$PAGES" checkout -q -- appcast.xml 2>/dev/null || true   # left over from an aborted run
if git ls-remote --exit-code --heads origin gh-pages >/dev/null 2>&1; then
  git -C "$PAGES" pull -q --ff-only origin gh-pages
fi

# Build number
published=0
if [[ -f "$PAGES/appcast.xml" ]]; then
  published=$({ echo 0; grep -oE 'sparkle:version(>|=")[0-9]+' "$PAGES/appcast.xml" \
    | grep -oE '[0-9]+$' || true; } | sort -n | tail -1)
fi
range=HEAD
if last_tag=$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null); then
  range="$last_tag..HEAD"
fi
count=$(git log --format=%s "$range" | grep -v '^chore(release): ' | grep -cE "$CONVENTIONAL" || true)
if [[ "$published" -gt 0 ]]; then
  [[ -z "$FIRST_BUILD" ]] || die "the feed already has builds: drop --first-build"
  BUILD=$((published + (count > 0 ? count : 1)))
else
  [[ -n "$FIRST_BUILD" ]] || die "no build in $PAGES/appcast.xml. Restore the feed, or for the first release add --first-build=1"
  BUILD=$FIRST_BUILD
fi

# Until the release is committed, any exit undoes the version bump
COMMITTED=false
FEED_COMMITTED=false
STAGE=""
cleanup() {
  [[ "$COMMITTED" == true ]] || git checkout -q -- Cargo.toml Cargo.lock
  if [[ "$FEED_COMMITTED" == false ]]; then
    git -C "$PAGES" checkout -q -- appcast.xml 2>/dev/null || rm -f "$PAGES/appcast.xml"
  fi
  [[ -z "$STAGE" ]] || rm -rf "$STAGE"
}
trap cleanup EXIT

step "Setting version $VERSION (build $BUILD)"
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
scripts/bundle-macos.sh --build "$BUILD"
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

step "Signing the appcast"
# Only the existing feed and this DMG, so the download prefix is not applied to older releases
mkdir "$STAGE/feed"
[[ ! -f "$PAGES/appcast.xml" ]] || cp "$PAGES/appcast.xml" "$STAGE/feed/"
cp "$DMG" "$STAGE/feed/"
target/sparkle/bin/generate_appcast \
  --download-url-prefix "https://github.com/$REPO/releases/download/$TAG/" "$STAGE/feed"
grep -q "$(basename "$DMG")" "$STAGE/feed/appcast.xml" || die "the new DMG is not in appcast.xml"
cp "$STAGE/feed/appcast.xml" "$PAGES/appcast.xml"

if [[ "$YES" == false ]]; then
  echo
  echo "Test $DMG now if you like."
  read -r -p "Publish $TAG? [y/N] " answer
  [[ "$answer" == [yY] ]] || die "not published"
fi

step "Publishing"
# Nothing to commit when Cargo.toml already had this version
git diff --quiet -- Cargo.toml Cargo.lock || git commit -q -m "chore(release): $TAG" -- Cargo.toml Cargo.lock
COMMITTED=true
git tag "$TAG"
git push --atomic origin main "$TAG" \
  || { git tag -d "$TAG" >/dev/null; die "push failed; fix it and run again"; }
# Committed now so a failed upload can be finished by hand; pushed only after the upload
touch "$PAGES/.nojekyll"
git -C "$PAGES" add appcast.xml .nojekyll
git -C "$PAGES" commit -q -m "Appcast for $VERSION"
FEED_COMMITTED=true
gh release create "$TAG" "$DMG" "$DMG.sha256" -R "$REPO" --verify-tag --title "Explr $VERSION" \
  --notes "Not notarized: if macOS blocks the first launch, open System Settings > Privacy & Security and click Open Anyway." \
  --generate-notes \
  || die "$TAG is pushed but has no release. Run: gh release create $TAG $DMG $DMG.sha256 -R $REPO --generate-notes && git -C $PAGES push -u origin gh-pages"

# Only after the upload, so the feed never points at a missing file
step "Publishing the appcast"
git -C "$PAGES" push -q -u origin gh-pages \
  || die "the release is up but the feed is not. Run: git -C $PAGES push -u origin gh-pages"
if ! gh api "repos/$REPO/pages" >/dev/null 2>&1; then
  gh api -X POST "repos/$REPO/pages" -f 'source[branch]=gh-pages' -f 'source[path]=/' >/dev/null \
    || echo "Turn Pages on by hand: Settings > Pages > gh-pages, / (root)"
fi

echo
echo "Released $VERSION: https://github.com/$REPO/releases/tag/$TAG"
echo "The feed updates in a minute or two: $FEED_URL"
