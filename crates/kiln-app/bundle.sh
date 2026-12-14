#!/bin/sh
# Build kiln-app and the kiln CLI in release, wrap them in target/Kiln.app and sign it.
# KILN_SIGN_ID: a "Developer ID Application" identity; default "-" signs ad hoc (this Mac only
# trusts it without a prompt).
set -eu
cd "$(dirname "$0")/../.."
TARGET="${CARGO_TARGET_DIR:-target}"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cargo build --release -p kiln-app -p kiln-cli
APP=target/Kiln.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "$TARGET/release/kiln-app" "$TARGET/release/kiln" "$APP/Contents/MacOS/"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.kiln.Kiln</string>
  <key>CFBundleName</key><string>Kiln</string>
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
codesign --force --options runtime --timestamp=none -s "$SIGN_ID" "$APP/Contents/MacOS/kiln"
codesign --force --options runtime --timestamp=none -s "$SIGN_ID" "$APP"
codesign --verify --strict "$APP"
echo "$APP"
