#!/bin/sh
# Package "target/Rusty Studio.app" into target/Rusty-Studio-<version>-arm64.dmg for testers.
# KILN_SIGN_ID: "Developer ID Application: …" identity (default: ad hoc).
# KILN_NOTARY_PROFILE: a `xcrun notarytool store-credentials` profile; when set, the DMG is
# notarized and stapled so other Macs open it without a Gatekeeper prompt.
set -eu
cd "$(dirname "$0")/.."
crates/kiln-app/bundle.sh
# KILN_VERSION (set by the release workflow from the tag) wins over Cargo.toml's version.
VERSION=${KILN_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}
DMG="target/Rusty-Studio-$VERSION-arm64.dmg"
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
cp -R "target/Rusty Studio.app" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
hdiutil create -quiet -volname "Rusty Studio $VERSION" -srcfolder "$STAGE" -fs HFS+ -format UDZO -ov "$DMG"
if [ "${KILN_SIGN_ID:--}" != "-" ]; then
  codesign --force -s "$KILN_SIGN_ID" "$DMG"
fi
if [ -n "${KILN_NOTARY_PROFILE:-}" ]; then
  xcrun notarytool submit "$DMG" --keychain-profile "$KILN_NOTARY_PROFILE" --wait
  xcrun stapler staple "$DMG"
fi
echo "$DMG"
