#!/usr/bin/env bash
# Build Forge.app (macOS). Ad-hoc signed by default; set CODESIGN_IDENTITY
# to a Developer ID identity string for distribution signing:
#   CODESIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" scripts/make_app.sh --zip
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
SIGN_IDENTITY="${CODESIGN_IDENTITY:--}"
APP="dist/Forge.app"
CONTENTS="$APP/Contents"
MACOS="$CONTENTS/MacOS"

echo "Building Forge $VERSION (release)…"
cargo build --release

rm -rf "$APP"
mkdir -p "$MACOS" "$CONTENTS/Resources"
cp target/release/forge "$MACOS/forge"
chmod +x "$MACOS/forge"

ICON_NAME=""
if [ -d "assets/Forge.iconset" ]; then
  iconutil -c icns "assets/Forge.iconset" -o "$CONTENTS/Resources/Forge.icns"
  ICON_NAME="Forge"
fi

cat > "$CONTENTS/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Forge</string>
    <key>CFBundleDisplayName</key>
    <string>Forge</string>
    <key>CFBundleIdentifier</key>
    <string>dev.forge.editor</string>
    <key>CFBundleExecutable</key>
    <string>forge</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
$(if [ -n "$ICON_NAME" ]; then echo "    <key>CFBundleIconFile</key>
    <string>$ICON_NAME</string>"; fi)
</dict>
</plist>
PLIST

echo "Signing with identity: $SIGN_IDENTITY"
codesign --force --deep --sign "$SIGN_IDENTITY" "$APP"
codesign --verify --strict "$APP"

echo "Built $APP"
plutil -lint "$CONTENTS/Info.plist"

if [ "${1:-}" = "--zip" ]; then
  ZIP="dist/Forge-$VERSION.zip"
  rm -f "$ZIP"
  ditto -c -k --keepParent "$APP" "$ZIP"
  echo "Created $ZIP"
fi
