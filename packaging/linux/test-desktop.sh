#!/usr/bin/env bash
# Called by test.sh under a private D-Bus session and Xvfb.
set -euo pipefail
[[ $XDG_RUNTIME_DIR == */.test.*/run && $DISPLAY == :* && -n $DBUS_SESSION_BUS_ADDRESS ]]
"$1" &
pid=$!
trap 'kill "$pid" 2>/dev/null || :' EXIT
for _ in {1..240}; do
    kill -0 "$pid"
    if [[ -s $2/native.pid ]] && xdotool search --onlyvisible --name '^LANHub$' >/dev/null; then break; fi
    sleep .1
done
[[ -s $2/device.key && -s $2/device.der && $(cat "$2/native.pid") == "$pid" ]]
window=$(xdotool search --onlyvisible --name '^LANHub$')
ui_pid=$(xdotool getwindowpid "$window")
[[ $ui_pid =~ ^[0-9]+$ && /proc/$ui_pid/exe -ef $2/ui/lanhub ]]
# A second launch should activate the authenticated GPUI child in place.
"$1"
for _ in {1..50}; do
    [[ -e $2/tray.action ]] || break
    sleep .1
done
[[ ! -e $2/tray.action && $(xdotool search --onlyvisible --name '^LANHub$') == "$window" ]]
[[ /proc/$ui_pid/exe -ef $2/ui/lanhub ]]
"$2/lanhub-worker" quit
for _ in {1..100}; do
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    sleep .1
done
! kill -0 "$pid" 2>/dev/null || exit 1
wait "$pid"
for _ in {1..50}; do
    [[ /proc/$ui_pid/exe -ef $2/ui/lanhub ]] || break
    sleep .1
done
[[ ! /proc/$ui_pid/exe -ef $2/ui/lanhub ]]
trap - EXIT
