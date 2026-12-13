#!/bin/sh
# Build the unsigned macOS distribution: a universal Posthaste.app inside a
# zip, ready for a GitHub Release.
#
#   scripts/build-macos-dist.sh
#
# The app is ad-hoc signed, not Developer ID signed or notarized. Gatekeeper
# warns on first launch after download; the release notes explain the bypass.
#
# Pass `--package-only <binary>` to skip the universal build and package an
# existing executable (used to verify the bundle layout locally).
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

VERSION=$(cargo metadata --no-deps --format-version 1 |
    python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "posthaste-app"))')

DIST="$ROOT/dist"
STAGE="$ROOT/target/macos-dist"
APP="$STAGE/Posthaste.app"
mkdir -p "$DIST" "$APP/Contents/MacOS" "$APP/Contents/Resources"

if [ "${1:-}" = "--package-only" ]; then
    if [ -z "${2:-}" ]; then
        echo "usage: $0 [--package-only <binary>]" >&2
        exit 2
    fi
    cp "$2" "$APP/Contents/MacOS/posthaste"
else
    rustup target add aarch64-apple-darwin x86_64-apple-darwin
    cargo build --profile dist --target aarch64-apple-darwin -p posthaste-app
    cargo build --profile dist --target x86_64-apple-darwin -p posthaste-app
    lipo -create \
        target/aarch64-apple-darwin/dist/posthaste \
        target/x86_64-apple-darwin/dist/posthaste \
        -output "$APP/Contents/MacOS/posthaste"
fi
chmod +x "$APP/Contents/MacOS/posthaste"

# The Dock icon follows the brand ladder: the character-only cut below 128 px,
# the detailed seal at 128 px and above.
ICONSET="$STAGE/AppIcon.iconset"
rm -rf "$ICONSET"
mkdir -p "$ICONSET"
SMALL="$ROOT/resources/brand/brand-mark/seal-small.png"
SEAL="$ROOT/resources/brand/brand-mark/seal.png"
sips -z 16 16 "$SMALL" --out "$ICONSET/icon_16x16.png" >/dev/null
sips -z 32 32 "$SMALL" --out "$ICONSET/icon_16x16@2x.png" >/dev/null
sips -z 32 32 "$SMALL" --out "$ICONSET/icon_32x32.png" >/dev/null
sips -z 64 64 "$SMALL" --out "$ICONSET/icon_32x32@2x.png" >/dev/null
sips -z 128 128 "$SEAL" --out "$ICONSET/icon_128x128.png" >/dev/null
sips -z 256 256 "$SEAL" --out "$ICONSET/icon_128x128@2x.png" >/dev/null
sips -z 256 256 "$SEAL" --out "$ICONSET/icon_256x256.png" >/dev/null
sips -z 512 512 "$SEAL" --out "$ICONSET/icon_256x256@2x.png" >/dev/null
sips -z 512 512 "$SEAL" --out "$ICONSET/icon_512x512.png" >/dev/null
sips -z 1024 1024 "$SEAL" --out "$ICONSET/icon_512x512@2x.png" >/dev/null
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Posthaste</string>
    <key>CFBundleDisplayName</key><string>Posthaste</string>
    <key>CFBundleIdentifier</key><string>io.github.moler1995.posthaste</string>
    <key>CFBundleExecutable</key><string>posthaste</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSHumanReadableCopyright</key><string>MIT</string>
</dict>
</plist>
EOF

# Ad-hoc signing is required on Apple Silicon and keeps the bundle intact when
# zipped. It is not a Developer ID signature, so Gatekeeper still warns.
codesign --force --deep --sign - "$APP"
codesign --verify --deep --strict "$APP"

ASSET="$DIST/posthaste-$VERSION-macos-universal.zip"
rm -f "$ASSET"
ditto -c -k --keepParent "$APP" "$ASSET"
echo "built $ASSET"
