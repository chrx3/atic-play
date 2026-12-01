#!/bin/bash
# Builds "Atic Play.app": the macOS bundle with the app's name and icon, so the menu bar, the Dock
# and the Finder show it as an app instead of as a bare executable.
#
#   scripts/bundle-macos.sh            # release build
#   scripts/bundle-macos.sh --debug    # the debug binary, for testing
#
# The bundle sits at the repository root; open it by double-clicking or with
# `open "Atic Play.app"`.
set -euo pipefail

cd "$(dirname "$0")/.."

PROFILE="release"
if [[ "${1:-}" == "--debug" ]]; then
    PROFILE="debug"
fi

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
BUILD=$(git rev-list --count HEAD 2>/dev/null || echo 1)
APP="Atic Play.app"
CONTENTS="$APP/Contents"
ICON_SOURCE="crates/app/assets/brand/atic-play.png"

# The oldest macOS the bundle supports. It is passed to the compiler through
# `MACOSX_DEPLOYMENT_TARGET` (rustc forwards it to the linker, which stamps it as the
# `minos` of the `LC_BUILD_VERSION`/`LC_VERSION_MIN_MACOSX` load command) and written
# into the bundle as `LSMinimumSystemVersion`, so both always agree.
MACOS_MIN="13.0"
export MACOSX_DEPLOYMENT_TARGET="$MACOS_MIN"

# The login window is a program of its own (`play-account`); the app looks for it next to itself.
if [[ "$PROFILE" == "release" ]]; then
    cargo build -j 4 --release -p atic-play -p play-account
else
    cargo build -j 4 -p atic-play -p play-account
fi

rm -rf "$APP"
mkdir -p "$CONTENTS/MacOS" "$CONTENTS/Resources"
cp "target/$PROFILE/atic-play" "$CONTENTS/MacOS/atic-play"
cp "target/$PROFILE/atic-play-login" "$CONTENTS/MacOS/atic-play-login"

# The icon: `iconutil` wants the exact sizes of the .iconset. The source PNG is 512 px, so the
# three 1024 px entries are upscaled (fine for the big Dock icon); a native 1024 px source would
# be sharper if one is added later.
ICONSET=$(mktemp -d)/atic-play.iconset
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
    sips -z $size $size "$ICON_SOURCE" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z $double $double "$ICON_SOURCE" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$CONTENTS/Resources/atic-play.icns"
rm -rf "$(dirname "$ICONSET")"

cat > "$CONTENTS/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Atic Play</string>
    <key>CFBundleDisplayName</key>
    <string>Atic Play</string>
    <key>CFBundleIdentifier</key>
    <string>com.chrx3.aticplay</string>
    <key>CFBundleExecutable</key>
    <string>atic-play</string>
    <key>CFBundleIconFile</key>
    <string>atic-play</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$BUILD</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.music</string>
    <key>LSMinimumSystemVersion</key>
    <string>$MACOS_MIN</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSMultipleInstancesProhibited</key>
    <true/>
</dict>
</plist>
PLIST

# No developer certificate here: an ad-hoc signature keeps Gatekeeper quiet about a local copy
# (distributing it would need notarization). The login helper is signed first, then the bundle.
plutil -lint "$CONTENTS/Info.plist" >/dev/null
codesign --force --sign - "$CONTENTS/MacOS/atic-play-login"
codesign --force --sign - "$CONTENTS/MacOS/atic-play"
codesign --force --sign - "$APP"
codesign --verify --strict "$APP"
plutil -lint "$CONTENTS/Info.plist"

echo "Built $APP ($VERSION, build $BUILD, $PROFILE). Open it with: open \"$APP\""
echo "This build is ad-hoc signed: to run it on another Mac, notarize it first (or delete the"
echo "quarantine attribute there with: xattr -d com.apple.quarantine \"Atic Play.app\")"
