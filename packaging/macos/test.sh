#!/bin/bash
# Run in a logged-in macOS GUI session after build.sh.
set -euo pipefail
cd "$(dirname "$0")/../.."
app="$PWD/target/macos/LANHub.app"
bin="$app/Contents/MacOS"
codesign --verify --strict --deep "$app"
test -x "$bin/lanhub-kvm"
test -s "$app/Contents/Resources/LAN-MOUSE-LICENSE.txt"
cmp desktop-ui/GPUI-LICENSE.txt "$app/Contents/Resources/GPUI-LICENSE.txt"
# GPUI silently uses NoopTextSystem without font-kit, even in a working window.
features=$(cargo tree --locked --manifest-path desktop-ui/Cargo.toml -p gpui_platform_macos --depth 0 -f '{f}')
case ",$features," in
  *,font-kit,*) ;;
  *) echo "Missing GPUI font-kit. macOS windows would have no text." >&2; exit 1 ;;
esac
tmp=$(mktemp -d)
export LANHUB_HOME="$tmp/profile"
export HOME="$tmp/home"
mkdir -m 700 "$LANHUB_HOME" "$HOME"
pid=
cleanup() {
  if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT
xcrun clang -Wall -Werror -fobjc-arc -framework AppKit packaging/macos/clipboard-test.m -o "$tmp/clipboard-test"
"$tmp/clipboard-test"
"$bin/lanhub-tray" settings &
pid=$!
for _ in {1..40}; do
  if [[ -f "$LANHUB_HOME/tray.state" ]] && pgrep -P "$pid" -x lanhub >/dev/null; then break; fi
  sleep 0.25
done
test -s "$LANHUB_HOME/device.key"
test -s "$LANHUB_HOME/device.der"
"$bin/lanhub-worker" tasks
sleep 2
pgrep -P "$pid" -x lanhub >/dev/null
"$bin/lanhub-worker" status
input_status=$("$bin/lanhub-worker" input-status)
[[ "$input_status" == *'"enabled":false'* && "$input_status" == *'"running":false'* ]]
test ! -e "$LANHUB_HOME/input-share.json"
"$bin/lanhub-worker" quit
for _ in {1..40}; do
  if ! kill -0 "$pid" 2>/dev/null; then break; fi
  sleep 0.25
done
if kill -0 "$pid" 2>/dev/null; then echo 'Tray did not exit' >&2; exit 1; fi
wait "$pid"
pid=
test ! -e "$LANHUB_HOME/native.pid"
codesign --verify --strict --deep "$app"
echo 'LANHub.app smoke test passed'
