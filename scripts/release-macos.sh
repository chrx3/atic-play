#!/bin/bash
# Releases Atic Play for macOS: builds "Atic Play.app", signs it with hardened runtime,
# packs it in a .dmg with a link to Applications, notarizes it and staples the ticket.
#
#   ATIC_SIGN_IDENTITY="Developer ID Application: Tu Nombre (TEAMID)" \
#   ATIC_NOTARY_PROFILE="atic-play" \
#       scripts/release-macos.sh [--universal]
#
# This script is only WRITTEN here, never executed: a real run compiles the app, talks
# to Apple and needs the credentials below. It creates nothing outside its own
# artifacts ("Atic Play.app", the versioned .dmg and a temporary staging directory).
#
# Prerequisites, once per machine (all in Spanish in the errors below):
#
#   1. Paid Apple Developer Program membership (https://developer.apple.com/programs/).
#   2. A "Developer ID Application" certificate: create it at
#      https://developer.apple.com/account/resources/certificates, download it and
#      double-click it so it lands in the "login" keychain. Its full name
#      ("Developer ID Application: ...") goes in ATIC_SIGN_IDENTITY.
#   3. Notarization credentials stored in the keychain (no passwords in the shell):
#        xcrun notarytool store-credentials "atic-play" \
#            --apple-id "tu@correo.cl" --team-id "TEAMID" --password "xxxx-xxxx-xxxx-xxxx"
#      (the password is an app-specific password from https://appleid.apple.com).
#      The profile name goes in ATIC_NOTARY_PROFILE.
#   4. Xcode command line tools (for codesign, xcrun, hdiutil, spctl).
#   5. Only for --universal: the Intel target, installed once with
#        rustup target add x86_64-apple-darwin
#
# Modes:
#   scripts/release-macos.sh              # Apple Silicon only (this machine)
#   scripts/release-macos.sh --universal  # arm64 + x86_64 joined with lipo
set -euo pipefail

cd "$(dirname "$0")/.."

fail() {
    echo "release-macos.sh: $*" >&2
    exit 1
}

UNIVERSAL=0
if [[ "${1:-}" == "--universal" ]]; then
    UNIVERSAL=1
elif [[ $# -gt 0 ]]; then
    fail "uso: ATIC_SIGN_IDENTITY=... ATIC_NOTARY_PROFILE=... scripts/release-macos.sh [--universal]"
fi

[[ -n "${ATIC_SIGN_IDENTITY:-}" ]] || fail "falta ATIC_SIGN_IDENTITY: exporta el nombre del certificado «Developer ID Application: ...» (ver el comentario inicial)."
[[ -n "${ATIC_NOTARY_PROFILE:-}" ]] || fail "falta ATIC_NOTARY_PROFILE: exporta el perfil guardado con «xcrun notarytool store-credentials» (ver el comentario inicial)."

for tool in codesign xcrun hdiutil spctl plutil; do
    command -v "$tool" >/dev/null 2>&1 || fail "falta la herramienta «$tool»: instala las Xcode command line tools."
done

# Same floor as scripts/bundle-macos.sh so both binaries agree with the bundle.
export MACOSX_DEPLOYMENT_TARGET="13.0"

ENTITLEMENTS="scripts/entitlements.plist"
plutil -lint "$ENTITLEMENTS" >/dev/null || fail "«$ENTITLEMENTS» no es un plist válido."

# The signed bundle: the helper first, then the app, then the bundle itself.
APP="Atic Play.app"
CONTENTS="$APP/Contents"

if [[ "$UNIVERSAL" == "1" ]]; then
    command -v lipo >/dev/null 2>&1 || fail "falta «lipo»: instala las Xcode command line tools."
    command -v rustup >/dev/null 2>&1 || fail "falta «rustup»: se necesita para comprobar el target Intel."
    rustup target list --installed 2>/dev/null | grep -q "^x86_64-apple-darwin$" \
        || fail "falta el target «x86_64-apple-darwin»: instálalo con «rustup target add x86_64-apple-darwin»."
fi

scripts/bundle-macos.sh

if [[ "$UNIVERSAL" == "1" ]]; then
    cargo build -j 4 --release --target x86_64-apple-darwin -p atic-play -p play-account
    lipo -create "$CONTENTS/MacOS/atic-play" "target/x86_64-apple-darwin/release/atic-play" \
        -output "$CONTENTS/MacOS/atic-play"
    lipo -create "$CONTENTS/MacOS/atic-play-login" "target/x86_64-apple-darwin/release/atic-play-login" \
        -output "$CONTENTS/MacOS/atic-play-login"
fi

codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$ATIC_SIGN_IDENTITY" "$CONTENTS/MacOS/atic-play-login"
codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$ATIC_SIGN_IDENTITY" "$CONTENTS/MacOS/atic-play"
codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$ATIC_SIGN_IDENTITY" "$APP"
codesign --verify --strict --verbose=2 "$APP"

# The .dmg: the app plus a link to Applications, in a staging directory.
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
DMG="Atic Play-$VERSION.dmg"
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
hdiutil create -volname "Atic Play" -srcfolder "$STAGE" -ov -format UDZO "$DMG"

xcrun notarytool submit "$DMG" --keychain-profile "$ATIC_NOTARY_PROFILE" --wait
xcrun stapler staple "$DMG"
xcrun stapler validate "$DMG"
spctl --assess --type open --context context:primary-signature -v "$DMG"

echo "Listo: $DMG firmado, notarizado y con el sello adjunto."
