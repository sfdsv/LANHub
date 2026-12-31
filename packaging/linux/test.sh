#!/usr/bin/env bash
# Exercise extracted resources only. No maintainer scripts, system registration
# or user session are touched, even when testing the desktop executable.
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
out=$(realpath -- "${1:-$here/../../dist}")
version=$(awk -F'"' '/^version = "/ { print $2; exit }' "$here/../../desktop-ui/Cargo.toml")
deb=$out/LANHub-$version-ubuntu-amd64.deb
portable=${deb%.deb}-portable
deb_version=$(bash "$here/deb-version.sh")
[[ -f $deb && -f $portable.tar.gz && $(dpkg-deb -f "$deb" Version) == "$deb_version" ]] ||
    { echo "Expected LANHub $version .deb and portable archive under $out" >&2; exit 1; }
work=$(mktemp -d -- "$out/.test.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
umask 077
export HOME="$work/home 测试 & ' \$"
export XDG_CONFIG_HOME="$HOME/config" XDG_DATA_HOME="$HOME/data" XDG_CACHE_HOME="$HOME/cache"
export XDG_RUNTIME_DIR="$work/run" XDG_STATE_HOME="$HOME/state" TMPDIR="$work/tmp"
unset DBUS_SESSION_BUS_ADDRESS DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET LANHUB_HOME LANHUB_STANDALONE
mkdir -p "$HOME" "$XDG_DATA_HOME" "$XDG_RUNTIME_DIR" "$TMPDIR"
export GSETTINGS_BACKEND=keyfile
debian=$work/debian
unpacked="$work/便携版 & ' \$"
mkdir "$unpacked"
dpkg-deb -R "$deb" "$debian"
tar -xzf "$portable.tar.gz" -C "$unpacked"
portable=$unpacked/${portable##*/}
launcher=$debian/usr/bin/lanhub
lib=$debian/usr/lib/lanhub
profile=$XDG_CONFIG_HOME/lanhub
normal=$XDG_DATA_HOME/gnome-shell/extensions/lanclip@sfdsv.github.io
special=$XDG_DATA_HOME/gnome-shell/extensions/lanhub-portable@sfdsv.github.io
(cd "$debian"; md5sum -c --quiet DEBIAN/md5sums)
(cd "$lib"; sha256sum -c --quiet payload.sha256)
if find "$debian" "$portable" \( -type l -o -name '*.py*' -o -name '*.der' -o -name '*.key' -o -name '*.pem' -o -name 'devices.json' -o -name 'sent.json' -o -name '.ssh' \) -print | grep .; then exit 1; fi
[[ -x $portable/LANHub && -f $portable/app/portable.flag && -x $portable/app/ui/lanhub ]]
for ui in "$lib/app/ui" "$portable/app/ui"; do
    [[ $(find "$ui" -mindepth 1 -printf '%P\n' | LC_ALL=C sort) == $'GPUI-LICENSE.txt\nlanhub' ]]
    [[ -x $ui/lanhub ]]
    cmp "$ui/GPUI-LICENSE.txt" "$here/../../desktop-ui/GPUI-LICENSE.txt"
done
cmp "$lib/app/ui/lanhub" "$portable/app/ui/lanhub"
cmp "$lib/app/ui/GPUI-LICENSE.txt" "$debian/usr/share/doc/lanhub/GPUI-LICENSE.txt"
cmp "$here/../../LICENSE" "$debian/usr/share/doc/lanhub/copyright"
cmp "$here/../../LICENSE" "$portable/LICENSE"
[[ -f $debian/usr/lib/x86_64-linux-gnu/nautilus/extensions-4/liblanhub-nautilus.so ]]
[[ ! -e $profile ]]
reject() {
    if "$@" >"$work/refused" 2>&1; then
        echo "Unexpected success: $*" >&2
        exit 1
    fi
}
"$launcher" --prepare
[[ -s $profile/device.der && -s $profile/device.key && -s $normal/extension.js ]]
[[ $(stat -c %a "$profile/device.key") == 600 && -x $profile/ui/lanhub ]]
[[ -s $XDG_DATA_HOME/applications/io.github.sfdsv.lanhub.desktop ]]
printf '%s\n' '{"devices":[],"active":"","enabled":false}' >"$profile/devices.json"
(cd "$profile"; sha256sum device.der device.key devices.json) >"$work/identity"
"$launcher" --prepare
(cd "$profile"; sha256sum --quiet -c "$work/identity")
echo 'PASS Debian extraction, first launch, repeat launch and identity preservation'

# A prior package shipped a multi-file UI. A matching manifest authorizes
# replacement of the old executable only, never cleanup of private resources.
(
    cd "$profile"
    printf 'prior UI' >>ui/lanhub
    rm ui/GPUI-LICENSE.txt
    mkdir -p ui/lib ui/data
    printf 'prior library' >ui/lib/libapp.so
    printf 'user note' >ui/data/readme
    {
        awk '$2 !~ /^app\/ui\//' .lanhub-payload.sha256
        sha256sum ui/lanhub ui/lib/libapp.so | sed 's#  ui/#  app/ui/#'
    } >old-manifest
    mv old-manifest .lanhub-payload.sha256
    "$launcher" --prepare
    cmp ui/lanhub "$lib/app/ui/lanhub"
    cmp ui/GPUI-LICENSE.txt "$lib/app/ui/GPUI-LICENSE.txt"
    grep -qx 'prior library' ui/lib/libapp.so
    grep -qx 'user note' ui/data/readme
    sha256sum --quiet -c "$work/identity"
)
echo 'PASS upgrade from legacy desktop payload without removing private files'

# Simulate a software update in the extracted test copy.
printf '\n# package upgrade\n' >>"$lib/app/lanhub-tray"
(cd "$lib"; find app extension -type f -print0 | sort -z | xargs -0 sha256sum >payload.sha256)
for lock in native.lock agent.lock; do
    (
        exec 5>>"$profile/$lock"
        flock -n 5
        reject "$launcher" --prepare
        grep -q '退出当前' "$work/refused"
    )
done
"$launcher" --prepare
cmp "$lib/app/lanhub-tray" "$profile/lanhub-tray"
(cd "$profile"; sha256sum --quiet -c "$work/identity")
mv "$profile/device.key" "$work/hold.key"
reject "$launcher" --prepare
[[ ! -e $profile/device.key ]]
mv "$work/hold.key" "$profile/device.key"
cp "$profile/lanhub-worker" "$work/worker"
printf '\n# hand edit\n' >>"$profile/lanhub-worker"
printf '\n# package update\n' >>"$lib/app/lanhub-tray"
(cd "$lib"; find app extension -type f -print0 | sort -z | xargs -0 sha256sum >payload.sha256)
reject "$launcher" --prepare
grep -aq 'hand edit' "$profile/lanhub-worker"
mv "$work/worker" "$profile/lanhub-worker"
"$launcher" --prepare
(cd "$profile"; sha256sum --quiet -c "$work/identity")
echo 'PASS active lock, upgrade, custom file and incomplete identity protection'

(
    export XDG_CONFIG_HOME="$work/manual" XDG_DATA_HOME="$work/manual-data"
    old=$XDG_CONFIG_HOME/lanhub
    local_ext=$XDG_DATA_HOME/gnome-shell/extensions/lanclip@sfdsv.github.io
    mkdir -p "$old" "$local_ext"
    cp -a "$lib/app/." "$old/"
    mv -f "$old/lanhub-tray.bin" "$old/lanhub-tray"
    cp -- "$profile/device.key" "$profile/device.der" "$profile/devices.json" "$old/"
    rm "$old/ui/GPUI-LICENSE.txt"
    printf 'simulation' >>"$old/ui/lanhub"
    echo 'user file' >"$old/custom-notes.txt"
    printf '// existing extension' >"$local_ext/extension.js"
    reject "$launcher" --prepare
    reject "$launcher" --migrate-manual
    grep -q 'existing extension' "$local_ext/extension.js"
    rm "$local_ext/extension.js"
    (
        exec 5>>"$old/native.lock"
        flock -n 5
        reject "$launcher" --migrate-manual
    )
    "$launcher" --migrate-manual
    backup=("$old"/manual-backup.*)
    [[ -d ${backup[0]} && ! -e ${backup[0]}/app/device.key && ! -e ${backup[0]}/app/devices.json ]]
    (cd "${backup[0]}"; sha256sum --quiet -c previous.sha256)
    grep -aq simulation "${backup[0]}/app/ui/lanhub"
    cmp "$old/ui/lanhub" "$lib/app/ui/lanhub"
    cmp "$old/ui/GPUI-LICENSE.txt" "$lib/app/ui/GPUI-LICENSE.txt"
    grep -q 'user file' "$old/custom-notes.txt"
    (cd "$old"; sha256sum --quiet -c "$work/identity")
    reject "$launcher" --migrate-manual
)
echo 'PASS explicit manual migration, verified backup and custom extension protection'

[[ ! -e $special ]]
"$portable/install-clipboard.sh"
"$portable/install-clipboard.sh"
cmp "$normal/extension.js" "$lib/extension/extension.js"
grep -q 'lanhub-portable@sfdsv.github.io' "$special/metadata.json"
dir_line=$(grep 'const dir = new TextDecoder' "$special/extension.js")
if command -v gjs >/dev/null; then
    [[ $(gjs -c "const GLib=imports.gi.GLib; $dir_line print(dir);") == "$portable/app" ]]
fi
printf '\n// edited\n' >>"$special/extension.js"
reject "$portable/install-clipboard.sh"
grep -q '// edited' "$special/extension.js"
echo 'PASS opt-in extension isolated UUID, actual GJS path decoding and refusal to overwrite'
if [[ ${2:-} == --desktop ]]; then
    for style in installed portable; do
        if [[ $style == installed ]]; then
            entry=$launcher
            app=$profile
        else
            entry=$portable/LANHub
            app=$portable/app
        fi
        env -i PATH=/usr/bin:/bin LANG=C.UTF-8 HOME="$HOME" TMPDIR="$TMPDIR" \
            XDG_CONFIG_HOME="$HOME/config" XDG_DATA_HOME="$HOME/data" XDG_CACHE_HOME="$XDG_CACHE_HOME" \
            XDG_STATE_HOME="$XDG_STATE_HOME" XDG_RUNTIME_DIR="$XDG_RUNTIME_DIR" GSETTINGS_BACKEND=keyfile \
            XDG_SESSION_TYPE=x11 NO_AT_BRIDGE=1 LIBGL_ALWAYS_SOFTWARE=1 \
            xvfb-run -a -s '-screen 0 1280x900x24 -nolisten tcp' dbus-run-session -- \
            bash "$here/test-desktop.sh" "$entry" "$app" >"$work/$style.log" 2>&1 ||
            { tail -n 25 "$work/$style.log" >&2; exit 1; }
        echo "PASS $style GPUI window, identity, second launch and clean exit"
    done
    (cd "$profile"; sha256sum --quiet -c "$work/identity")
fi
