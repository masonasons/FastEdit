#!/bin/sh
# Build FastEdit and wrap it in a macOS app bundle.
# Usage: ./build-mac.sh            release build -> target/release/FastEdit.app
#        ./build-mac.sh --debug    debug build   -> target/debug/FastEdit.app
#        ./build-mac.sh --universal  arm64 + x86_64 -> target/universal/FastEdit.app
set -eu
cd "$(dirname "$0")"

mode=release
case "${1:-}" in
  --debug) mode=debug ;;
  --universal) mode=universal ;;
  "") ;;
  *) echo "usage: $0 [--debug|--universal]" >&2; exit 2 ;;
esac

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)

case $mode in
  debug)
    cargo build -p fastedit
    out=target/debug; bin=target/debug/fastedit ;;
  release)
    cargo build -p fastedit --release
    out=target/release; bin=target/release/fastedit ;;
  universal)
    rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
    cargo build -p fastedit --release --target aarch64-apple-darwin
    cargo build -p fastedit --release --target x86_64-apple-darwin
    out=target/universal; mkdir -p "$out"; bin=$out/fastedit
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

# Ad-hoc signature: required for arm64, and keeps Gatekeeper/TCC happy locally.
codesign --force --deep --sign - "$app"

echo "Built $app"
