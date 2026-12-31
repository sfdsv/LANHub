#!/bin/bash
# Native build for the current Mac. No writes to user settings or /Applications.
set -euo pipefail
cd "$(dirname "$0")/../.."
profile=release
flags=(--locked --release)
if [[ ${1:-} == --debug ]]; then profile=debug; flags=(--locked); fi
unset CARGO_TARGET_DIR
cargo build "${flags[@]}" --bins
cargo build "${flags[@]}" --manifest-path desktop-ui/Cargo.toml
mkdir -p target/macos
stage=$(mktemp -d "$PWD/target/macos/build.XXXXXX")
trap 'rm -rf "$stage"' EXIT
app="$stage/LANHub.app"
bin="$app/Contents/MacOS"
mkdir -p "$bin/ui" "$app/Contents/Resources"
cp target/"$profile"/{lanhub,lanhub-tray,lanhub-worker,lanhub-kvm} "$bin/"
cp desktop-ui/target/"$profile"/lanhub-ui "$bin/ui/lanhub"
cp vendor/input-capture/LICENSE "$app/Contents/Resources/LAN-MOUSE-LICENSE.txt"
cp desktop-ui/GPUI-LICENSE.txt "$app/Contents/Resources/"
cp packaging/macos/Info.plist "$app/Contents/"
icons="$stage/LANHub.iconset"
mkdir -p "$icons"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" desktop/lanhub.png --out "$icons/icon_${size}x${size}.png" >/dev/null
  twice=$((size*2))
  sips -z "$twice" "$twice" desktop/lanhub.png --out "$icons/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/LANHub.icns"
for exe in "$bin"/{lanhub,lanhub-worker,lanhub-kvm,ui/lanhub}; do
  codesign -f -s - "$exe"
done
codesign -f -s - "$app"
codesign --verify --deep --strict "$app"
ditto -c -k --keepParent "$app" "$stage/LANHub.zip"
if [[ -d target/macos/LANHub.app ]]; then mv target/macos/LANHub.app "$stage/previous.app"; fi
mv "$app" target/macos/
mv "$stage/LANHub.zip" "target/macos/LANHub-$(uname -m).zip"
echo "Built $PWD/target/macos/LANHub.app"
