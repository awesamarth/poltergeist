#!/usr/bin/env bash
# Build Poltergeist.app (this fork of Cua Driver) for Apple Silicon and pack it for a GitHub release.
#
#   scripts/poltergeist-release.sh <version>        e.g. 0.1.0
#   POLTERGEIST_FAST=1 scripts/poltergeist-release.sh <version>
#       local test build: no whole-program optimization, parallel and incremental codegen (seconds
#       instead of minutes for a small change; a little slower at runtime). Never for a release.
#
# Signs with the "Poltergeist (awesamarth)" certificate from the login keychain (override with
# POLTERGEIST_SIGN_IDENTITY=<sha1>). Every release signed with the same certificate keeps users' macOS
# permissions across updates. Output: dist/Poltergeist-<version>-macos-arm64.zip and its .sha256.
set -euo pipefail

VERSION="${1:?usage: poltergeist-release.sh <version>}"
HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
RUST="$HERE/../rust"
DIST="$HERE/../dist"
TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/Library/Caches/jevbuild/poltergeist}"
CN="Poltergeist (awesamarth)"

[ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ] || { echo "Apple Silicon macOS only" >&2; exit 1; }
IDENTITY="${POLTERGEIST_SIGN_IDENTITY:-$(security find-identity -p codesigning | awk -v cn="$CN" 'index($0, "\"" cn "\"") { print $2; exit }')}"
[ -n "$IDENTITY" ] || { echo "no \"$CN\" code-signing certificate in the keychain" >&2; exit 1; }

SHA="$(git -C "$RUST" rev-parse HEAD)"
git -C "$RUST" diff --quiet HEAD -- . || SHA="$SHA-dirty"
if [ -n "${POLTERGEIST_FAST:-}" ]; then
  TARGET_DIR="$TARGET_DIR-fast"
  (cd "$RUST" && CUA_DRIVER_SOURCE_SHA="$SHA" CARGO_TARGET_DIR="$TARGET_DIR" CARGO_PROFILE_RELEASE_LTO=off \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_PROFILE_RELEASE_INCREMENTAL=true cargo build --release -p cua-driver)
  VERSION="$VERSION-fast"
else
  (cd "$RUST" && CUA_DRIVER_SOURCE_SHA="$SHA" CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release -p cua-driver)
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
APP="$STAGE/Poltergeist.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$RUST/scripts/PoltergeistBundle/Contents/Info.plist" "$APP/Contents/Info.plist"
cp "$TARGET_DIR/release/cua-driver" "$APP/Contents/MacOS/poltergeist-driver"
cp "$HERE/../../../LICENSE.md" "$APP/Contents/Resources/LICENSE.md"
cp "$RUST/THIRD_PARTY_NOTICES.md" "$APP/Contents/Resources/THIRD_PARTY_NOTICES.md"
cp "$HERE/../POLTERGEIST-NOTICE.md" "$APP/Contents/Resources/NOTICE.md"
plutil -replace CFBundleShortVersionString -string "$VERSION" "$APP/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$VERSION" "$APP/Contents/Info.plist"

codesign --force --deep --timestamp=none --sign "$IDENTITY" "$APP"
codesign --verify --deep --strict "$APP"
codesign -dr - "$APP" 2>&1 | tail -1

mkdir -p "$DIST"
ZIP="$DIST/Poltergeist-$VERSION-macos-arm64.zip"
rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"
(cd "$DIST" && shasum -a 256 "$(basename "$ZIP")" | tee "$(basename "$ZIP").sha256")
echo "built $ZIP from $SHA"
