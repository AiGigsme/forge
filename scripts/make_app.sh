#!/usr/bin/env bash
# Build Forge.app (macOS zip when --zip is passed).
#
# Signing:
#   - Ad-hoc by default (CI-safe; Gatekeeper warns on other Macs).
#   - Auto-detects a sole Developer ID identity in the login keychain
#     (same behavior as FileMap's packaging) and signs with the hardened
#     runtime + timestamp.
#   - NOTARIZE=1 submits to Apple for notarization, staples the ticket
#     into the app, re-zips, and verifies with spctl (needs a Developer
#     ID identity; credentials via NOTARY_PROFILE keychain profile
#     preferred, else APPLE_ID/TEAM_ID/APP_PASSWORD env):
#       NOTARIZE=1 NOTARY_PROFILE=filemap-notary ./scripts/make_app.sh --zip
#       (one-time: xcrun notarytool store-credentials <profile> ...)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
APP="dist/Forge.app"
CONTENTS="$APP/Contents"
MACOS="$CONTENTS/MacOS"
ZIP="dist/Forge-$VERSION.zip"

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

IDENTITY="${CODESIGN_IDENTITY:--}"
if [ "$IDENTITY" = "-" ]; then
    DETECTED="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/.*"\([^"]*Developer ID Application[^"]*\)".*/\1/p' | head -1)"
    if [ -n "$DETECTED" ]; then
        IDENTITY="$DETECTED"
        echo "Auto-detected Developer ID identity: $IDENTITY"
    fi
fi

if [ "$IDENTITY" = "-" ]; then
    echo "Signing ad-hoc (not notarized — Gatekeeper will warn on other Macs)"
    codesign --force --deep --sign - "$APP"
else
    echo "Signing with: $IDENTITY"
    codesign --force --deep --options runtime --timestamp --sign "$IDENTITY" "$APP"
fi
codesign --verify --deep --strict "$APP" && echo "signature OK"
plutil -lint "$CONTENTS/Info.plist" >/dev/null

make_zip() {
  rm -f "$ZIP"
  ditto -c -k --keepParent "$APP" "$ZIP"
  echo "Created $ZIP"
}

if [ "${1:-}" = "--zip" ]; then
  make_zip
fi

if [ "${NOTARIZE:-0}" = "1" ]; then
    if [ "$IDENTITY" = "-" ]; then
        echo "NOTARIZE=1 requires a Developer ID identity (none found)." >&2
        echo "Enroll in the Apple Developer Program, install a 'Developer ID Application' cert," >&2
        echo "then re-run with NOTARIZE=1 NOTARY_PROFILE=<profile>." >&2
        exit 1
    fi
    SUBMIT_ZIP="$ZIP"
    if [ "${1:-}" != "--zip" ]; then
        SUBMIT_ZIP="dist/Forge-$VERSION-notarize.zip"
        rm -f "$SUBMIT_ZIP"
        ditto -c -k --keepParent "$APP" "$SUBMIT_ZIP"
        echo "Created $SUBMIT_ZIP (for submission)"
    fi
    echo "Submitting for notarization (this can take minutes)…"
    if [ -n "${NOTARY_PROFILE:-}" ]; then
        # Preferred: credentials in the login keychain via
        # `xcrun notarytool store-credentials "$NOTARY_PROFILE" ...` —
        # no password in env vars, shell history, or CI logs.
        xcrun notarytool submit "$SUBMIT_ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
    else
        : "${APPLE_ID:?set APPLE_ID (or NOTARY_PROFILE)} ${TEAM_ID:?set TEAM_ID} ${APP_PASSWORD:?set APP_PASSWORD (app-specific password)}"
        xcrun notarytool submit "$SUBMIT_ZIP" --apple-id "$APPLE_ID" --team-id "$TEAM_ID" --password "$APP_PASSWORD" --wait
    fi
    xcrun stapler staple "$APP"
    xcrun stapler validate "$APP"
    if [ "${1:-}" = "--zip" ]; then
        # Re-zip so the stapled ticket travels inside the .app.
        make_zip
    fi
    spctl --assess --type execute --verbose "$APP"
    echo "Notarized + stapled: Gatekeeper should accept silently."
elif [ "$IDENTITY" != "-" ]; then
    echo "NOTE: signed with Developer ID but NOT notarized. For a Gatekeeper-silent build:"
    echo "  NOTARIZE=1 NOTARY_PROFILE=filemap-notary ./scripts/make_app.sh --zip"
fi

echo "Built $APP"
ls -lh "$APP" ${ZIP:+$ZIP} 2>/dev/null || true
