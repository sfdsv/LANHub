#!/usr/bin/env bash
# Package existing release builds. No build, installation, or sudo occurs here.
set -euo pipefail
export LC_ALL=C
umask 022
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
repo=$(cd -- "$here/../.." && pwd -P)
output=$(realpath -m -- "${1:-$repo/dist}")
mkdir -p -- "$output"
work=$(mktemp -d -- "$output/.pack.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
cd "$repo"
version=$(awk -F'"' '/^version = "/ { print $2; exit }' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo 'Invalid Cargo version' >&2; exit 1; }
ui_version=$(awk -F'"' '/^version = "/ { print $2; exit }' desktop-ui/Cargo.toml)
[[ $ui_version == "$version" ]] || { echo 'Tray and desktop-ui versions differ' >&2; exit 1; }
deb_version=$(bash "$here/deb-version.sh")
prefix=LANHub-$version-ubuntu-amd64
ui=desktop-ui/target/release/lanhub-ui
license=desktop-ui/GPUI-LICENSE.txt
module=nautilus/target/release/liblanhub_nautilus.so
export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || echo 1700000000)}"
deb=$work/package
lib=$deb/usr/lib/lanhub
app=$lib/app
portable=$work/$prefix-portable

binary() {
    local source=$1 destination=$2 arch
    [[ -f $source && ! -L $source ]] || { echo "Missing release build: $source" >&2; exit 1; }
    arch=$(readelf -h "$source")
    [[ $arch == *'Advanced Micro Devices X86-64'* && $arch == *ELF64* ]] || {
        echo "Not a Linux x86_64 release: $source" >&2
        exit 1
    }
    if [[ $HOME == /home/* || $HOME == /root ]] && grep -aFq -- "$HOME/" "$source"; then
        echo "Private build paths found in $source. Rebuild with --remap-path-prefix before packaging." >&2
        exit 1
    fi
    install -Dm755 "$source" "$destination"
}

# Never copy a working profile, build cache, test fixture or repository tree.
for name in lanhub lanhub-worker lanhub-tray; do
    binary "target/release/$name" "$app/$name"
done
for icon in lanhub tray-busy tray-connected tray-disconnected tray-stopped tray-waiting; do
    install -Dm644 "desktop/$icon.png" "$app/desktop/$icon.png"
done
# Keep the tray's entry point stable. GPUI embeds the UI assets in the executable.
binary "$ui" "$app/ui/lanhub"
[[ -s $license && ! -L $license ]] || { echo 'Missing GPUI license' >&2; exit 1; }
install -Dm644 "$license" "$app/ui/GPUI-LICENSE.txt"
install -Dm644 "$license" "$deb/usr/share/doc/lanhub/GPUI-LICENSE.txt"
install -Dm644 LICENSE "$deb/usr/share/doc/lanhub/copyright"
for name in extension.js metadata.json; do
    install -Dm644 "extension/$name" "$lib/extension/$name"
done
binary "$module" "$deb/usr/lib/x86_64-linux-gnu/nautilus/extensions-4/liblanhub-nautilus.so"

# The portable archive has a conventional executable name. Its flag is
# detected by the tray even when the launcher is bypassed.
mkdir -m755 "$portable"
cp -a -- "$app" "$lib/extension" "$portable/"
chmod 700 "$portable/app"
touch "$portable/app/portable.flag"
install -m755 "$here/portable.sh" "$portable/LANHub"
install -m755 "$here/install-clipboard.sh" "$portable/install-clipboard.sh"
install -m644 "$here/PORTABLE.md" "$portable/README.md"
install -m644 LICENSE "$portable/LICENSE"
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$SOURCE_DATE_EPOCH" \
    -C "$work" -cf - "$prefix-portable" | gzip -n -6 >"$work/$prefix-portable.tar.gz"

# The private desktop entry and login action also reach the version guard.
mv "$app/lanhub-tray" "$app/lanhub-tray.bin"
install -m755 "$here/user-tray.sh" "$app/lanhub-tray"
(cd "$lib"; find app extension -type f -print0 | sort -z | xargs -0 sha256sum) >"$lib/payload.sha256"
install -Dm755 "$here/installed.sh" "$deb/usr/bin/lanhub"
install -Dm644 "$here/lanhub.desktop" "$deb/usr/share/applications/io.github.sfdsv.lanhub.desktop"
install -Dm644 desktop/lanhub.png "$deb/usr/share/icons/hicolor/256x256/apps/io.github.sfdsv.lanhub.png"
install -Dm644 "$here/README.md" "$deb/usr/share/doc/lanhub/README.md"
if command -v desktop-file-validate >/dev/null; then desktop-file-validate "$here/lanhub.desktop"; fi
mkdir "$deb/DEBIAN"
cat >"$deb/DEBIAN/control" <<EOF
Package: lanhub
Version: $deb_version
Architecture: amd64
Section: net
Priority: optional
Maintainer: LANHub <sfdsv@users.noreply.github.com>
Installed-Size: $(du -sk "$deb/usr" | cut -f1)
Depends: bash, coreutils, util-linux, libc6 (>= 2.43), libgcc-s1, libgtk-3-0t64, libglib2.0-0t64, libglib2.0-bin, libdbusmenu-glib4, libnautilus-extension4, libwayland-client0, libwayland-egl1, libxcb1, libxkbcommon0, libxkbcommon-x11-0, libfontconfig1, libfreetype6, libegl1, libvulkan1, openssh-client, xdg-utils
Recommends: curl, x-terminal-emulator, mesa-vulkan-drivers | vulkan-icd, fonts-noto-cjk, xdg-desktop-portal, libnotify-bin, sshfs, gvfs-backends, systemd, acl, gnome-shell-extension-appindicator
Description: LAN clipboard, file transfer and network disks
 A Rust and GPUI desktop window manages SSH hosts, FTP and SFTP transfers, disk usage,
 SSHFS and SMB connections, and clipboard synchronization.
 A separate per-user profile is prepared on first launch.
EOF
(cd "$deb"; find usr -type f -print0 | sort -z | xargs -0 md5sum) >"$deb/DEBIAN/md5sums"
DPKG_DEB_THREADS_MAX=2 dpkg-deb --root-owner-group -Zxz -z5 --build "$deb" "$work/$prefix.deb"
for name in "$prefix.deb" "$prefix-portable.tar.gz"; do
    mv -T -- "$work/$name" "$output/$name"
    printf '%s\n' "$output/$name"
done
