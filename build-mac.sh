#!/bin/sh
# Build FastEdit and wrap it in a macOS app bundle.
# Usage: ./build-mac.sh [--debug|--universal] [--dist]
#   (default)    release build -> target/release/FastEdit.app
#   --debug      debug build   -> target/debug/FastEdit.app
#   --universal  arm64 + x86_64 -> target/universal/FastEdit.app
#   --dist       also write dist/FastEdit-macos-<arch>.zip and .dmg
#
# Signing is ad-hoc unless MACOS_SIGN_IDENTITY is set, e.g.
#   MACOS_SIGN_IDENTITY="Developer ID Application: Name (TEAMID)"
# which signs with the hardened runtime. With --dist the zip/dmg are then
# notarized and stapled if credentials are available, either:
#   MACOS_NOTARY_PROFILE   a `xcrun notarytool store-credentials` profile, or
#   ASC_KEY_ID + ASC_ISSUER_ID (+ ASC_KEY_PATH, default
#   ~/.appstoreconnect/private_keys/AuthKey_<ASC_KEY_ID>.p8)
set -eu
cd "$(dirname "$0")"

mode=release
dist=0
for arg in "$@"; do
  case $arg in
    --debug) mode=debug ;;
    --universal) mode=universal ;;
    --dist) dist=1 ;;
    *) echo "usage: $0 [--debug|--universal] [--dist]" >&2; exit 2 ;;
  esac
done

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)

case $mode in
  debug)
    cargo build -p fastedit
    out=target/debug; bin=target/debug/fastedit; arch=$(uname -m) ;;
  release)
    cargo build -p fastedit --release
    out=target/release; bin=target/release/fastedit; arch=$(uname -m) ;;
  universal)
    rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
    cargo build -p fastedit --release --target aarch64-apple-darwin
    cargo build -p fastedit --release --target x86_64-apple-darwin
    out=target/universal; mkdir -p "$out"; bin=$out/fastedit; arch=universal
    lipo -create -output "$bin" \
      target/aarch64-apple-darwin/release/fastedit \
      target/x86_64-apple-darwin/release/fastedit ;;
esac

app="$out/FastEdit.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/FastEdit"

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>FastEdit</string>
  <key>CFBundleDisplayName</key><string>FastEdit</string>
  <key>CFBundleIdentifier</key><string>org.fastedit.FastEdit</string>
  <key>CFBundleExecutable</key><string>FastEdit</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.music</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSPrincipalClass</key><string>NSApplication</string>
  <key>NSAppleEventsUsageDescription</key>
  <string>FastEdit speaks through VoiceOver, which needs permission to send it announcements.</string>
  <key>NSMicrophoneUsageDescription</key>
  <string>FastEdit records from your microphone or other inputs when you ask it to.</string>
  <key>NSAudioCaptureUsageDescription</key>
  <string>FastEdit records the sound your Mac or a chosen app is playing when you ask it to.</string>
  <key>CFBundleDocumentTypes</key>
  <array>
    <dict>
      <key>CFBundleTypeName</key><string>Audio</string>
      <key>CFBundleTypeRole</key><string>Editor</string>
      <key>LSHandlerRank</key><string>Alternate</string>
      <key>LSItemContentTypes</key>
      <array><string>public.audio</string></array>
    </dict>
  </array>
</dict>
</plist>
EOF
printf 'APPL????' > "$app/Contents/PkgInfo"

entitlements=app/macos/FastEdit.entitlements
if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  echo "Signing with $MACOS_SIGN_IDENTITY (hardened runtime)"
  codesign --force --options runtime --timestamp \
    --entitlements "$entitlements" --sign "$MACOS_SIGN_IDENTITY" "$app"
else
  # Ad-hoc: required for arm64 and fine locally; Gatekeeper warns elsewhere.
  codesign --force --entitlements "$entitlements" --sign - "$app"
fi
codesign --verify --strict --verbose=2 "$app"
echo "Built $app"

[ "$dist" = 1 ] || exit 0

# Notarization credentials, if any.
notarize=
if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  if [ -n "${MACOS_NOTARY_PROFILE:-}" ]; then
    notarize=profile
  elif [ -n "${ASC_KEY_ID:-}" ] && [ -n "${ASC_ISSUER_ID:-}" ]; then
    ASC_KEY_PATH="${ASC_KEY_PATH:-$HOME/.appstoreconnect/private_keys/AuthKey_$ASC_KEY_ID.p8}"
    notarize=key
  fi
fi
notary_submit() {
  if [ "$notarize" = profile ]; then
    xcrun notarytool submit "$1" --keychain-profile "$MACOS_NOTARY_PROFILE" --wait --timeout 30m --output-format plist > "$1.notary.plist" || true
  else
    xcrun notarytool submit "$1" --key "$ASC_KEY_PATH" --key-id "$ASC_KEY_ID" --issuer "$ASC_ISSUER_ID" --wait --timeout 30m --output-format plist > "$1.notary.plist" || true
  fi
  status=$(/usr/libexec/PlistBuddy -c "Print :status" "$1.notary.plist" 2>/dev/null || echo unknown)
  echo "Notarization of $1: $status"
  if [ "$status" != Accepted ]; then
    cat "$1.notary.plist"
    id=$(/usr/libexec/PlistBuddy -c "Print :id" "$1.notary.plist" 2>/dev/null || true)
    if [ -n "$id" ]; then
      if [ "$notarize" = profile ]; then
        xcrun notarytool log "$id" --keychain-profile "$MACOS_NOTARY_PROFILE" || true
      else
        xcrun notarytool log "$id" --key "$ASC_KEY_PATH" --key-id "$ASC_KEY_ID" --issuer "$ASC_ISSUER_ID" || true
      fi
    fi
    exit 1
  fi
  rm -f "$1.notary.plist"
}

mkdir -p dist
zip="dist/FastEdit-macos-$arch.zip"
dmg="dist/FastEdit-macos-$arch.dmg"
rm -f "$zip" "$dmg"

if [ -n "$notarize" ]; then
  # Notarize the app (via a zip), then staple the ticket into the bundle so it
  # opens offline, then package the stapled app.
  ditto -c -k --keepParent "$app" "$zip"
  notary_submit "$zip"
  xcrun stapler staple "$app"
  rm -f "$zip"
elif [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  echo "No notarization credentials: signed but not notarized" >&2
fi

ditto -c -k --keepParent "$app" "$zip"

staging=$(mktemp -d)
cp -R "$app" "$staging/"
ln -s /Applications "$staging/Applications"
hdiutil create -quiet -volname FastEdit -srcfolder "$staging" -ov -format UDZO "$dmg"
rm -rf "$staging"
if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  codesign --force --timestamp --sign "$MACOS_SIGN_IDENTITY" "$dmg"
fi
if [ -n "$notarize" ]; then
  notary_submit "$dmg"
  xcrun stapler staple "$dmg"
fi

if [ -n "$notarize" ]; then
  spctl --assess --type execute --verbose=2 "$app"
  spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"
fi
echo "Packaged $zip and $dmg"
