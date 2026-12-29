#!/bin/sh
# Build in the user's account. Only the final module belongs to the system.
set -eu
cd "$(dirname "$0")"
if [ "$(id -u)" -eq 0 ]; then
    echo '请以普通用户运行，安装系统模块时脚本会调用 sudo。' >&2
    exit 1
fi
if pkg-config --exists libnautilus-extension-4 2>/dev/null; then
    directory=$(pkg-config --variable=extensiondir libnautilus-extension-4)
else
    directory="/usr/lib/$(dpkg-architecture -qDEB_HOST_MULTIARCH)/nautilus/extensions-4"
fi
case "$directory" in
    /usr/lib*/nautilus/extensions-4) test -d "$directory" ;;
    *) echo '找不到 Nautilus 4 扩展目录。' >&2; exit 1 ;;
esac
target="$directory/liblanhub-nautilus.so"
module=target/release/liblanhub_nautilus.so
legacy="${XDG_DATA_HOME:-$HOME/.local/share}/nautilus-python/extensions/lanhub_send.py"
config="${XDG_CONFIG_HOME:-$HOME/.config}/lanhub"
if [ -f "$legacy" ]; then
    # Migrate only known LANHub scripts, leaving custom code untouched.
    case "$(sha256sum "$legacy" | cut -d ' ' -f1)" in
        4a5e2cfe657aa68f1e8fd45ac3af6d15ec68a41e796714b11a85a248094dc02d|39c21760cf5ba54f9002fe3751f0de1eb61c7d7851248b1a3229e5dd3f4ee39a) ;;
        *) echo "旧扩展已被修改，请先备份并移出 $legacy" >&2; exit 1 ;;
    esac
fi
cargo build --locked --release --target-dir target
if ! cmp -s "$module" "$target"; then
    # Never truncate a shared library already mapped into the file manager.
    stage=$(sudo mktemp "$directory/.lanhub.XXXXXXXX")
    trap 'sudo rm -f -- "$stage"' EXIT
    sudo install -o root -g root -m 0644 -T "$module" "$stage"
    sudo mv -fT "$stage" "$target"
    trap - EXIT
fi
if [ -f "$legacy" ]; then
    mkdir -p "$config"
    backup=$(mktemp -d "$config/nautilus-backup.XXXXXXXX")
    mv "$legacy" "$backup/"
    for cache in "$(dirname "$legacy")"/__pycache__/lanhub_send.*.pyc; do
        if [ -f "$cache" ]; then mv "$cache" "$backup/"; fi
    done
    printf '旧菜单已备份到 %s\n' "$backup"
fi
printf '已安装 %s。Nautilus 下次启动时加载。\n' "$target"
