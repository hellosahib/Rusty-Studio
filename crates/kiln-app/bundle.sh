#!/bin/sh
# Build kiln-app in release and wrap it in target/Kiln.app, so it has a bundle id.
set -eu
cd "$(dirname "$0")/../.."
TARGET="${CARGO_TARGET_DIR:-target}"
cargo build --release -p kiln-app
APP=target/Kiln.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "$TARGET/release/kiln-app" "$APP/Contents/MacOS/kiln-app"
cat > "$APP/Contents/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.kiln.Kiln</string>
  <key>CFBundleName</key><string>Kiln</string>
  <key>CFBundleExecutable</key><string>kiln-app</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
echo "$APP"
