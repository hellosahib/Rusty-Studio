#!/bin/sh
# Build kiln-app and the rusty CLI in release, wrap them in "target/Rusty Studio.app" and sign it.
# KILN_SIGN_ID: a "Developer ID Application" identity; default "-" signs ad hoc (this Mac only
# trusts it without a prompt).
set -eu
cd "$(dirname "$0")/../.."
# A separate target dir, so the remap flags don't invalidate the everyday release build.
# The remap keeps the builder's home path out of binaries that leave this Mac.
TARGET=target-dist
# KILN_VERSION (set by the release workflow from the tag) wins over Cargo.toml's version.
VERSION=${KILN_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}
RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$PWD=." \
  CARGO_TARGET_DIR=$TARGET cargo build --release -p kiln-app -p kiln-cli
APP="target/Rusty Studio.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "$TARGET/release/kiln-app" "$TARGET/release/rusty" "$APP/Contents/MacOS/"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.kiln.Kiln</string>
  <key>CFBundleName</key><string>Rusty Studio</string>
  <key>CFBundleDisplayName</key><string>Rusty Studio</string>
  <key>CFBundleExecutable</key><string>kiln-app</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSArchitecturePriority</key><array><string>arm64</string></array>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
SIGN_ID="${KILN_SIGN_ID:--}"
# Notarization needs a secure timestamp; an ad hoc signature can't have one.
if [ "$SIGN_ID" = "-" ]; then TS=--timestamp=none; else TS=--timestamp; fi
codesign --force --options runtime $TS -s "$SIGN_ID" "$APP/Contents/MacOS/rusty"
codesign --force --options runtime $TS -s "$SIGN_ID" "$APP"
codesign --verify --strict "$APP"
echo "$APP"
