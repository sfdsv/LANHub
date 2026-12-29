#!/usr/bin/env bash
# /usr/bin/lanhub. No per-user changes happen during the dpkg transaction.
set -euo pipefail
umask 077
fail() {
    printf 'LANHub: %s\n' "$1" >&2
    if [[ -n ${DBUS_SESSION_BUS_ADDRESS:-} ]] && command -v notify-send >/dev/null; then
        notify-send -a LANHub -- LANHub "$1" 2>/dev/null || :
    fi
    exit 1
}
(( EUID != 0 )) || fail '请在普通用户的桌面会话中打开 LANHub。'
lib=$(cd -- "$(dirname -- "$(realpath -- "$0")")/../lib/lanhub" && pwd -P)
profile=${XDG_CONFIG_HOME:-$HOME/.config}/lanhub
data=${XDG_DATA_HOME:-$HOME/.local/share}
extension=$data/gnome-shell/extensions/lanclip@sfdsv.github.io
manifest=$profile/.lanhub-payload.sha256
[[ $profile == /* && $data == /* && $HOME == /* ]] || fail '配置目录必须使用绝对路径。'
unset LANHUB_HOME LANHUB_STANDALONE
migrate=0
case ${1:-} in
    --migrate-manual) prepare_only=1; migrate=1; shift ;;
    --prepare) prepare_only=1; shift ;;
    --tray) prepare_only=0; shift ;;
    *) prepare_only=0; if (( $# == 0 )); then set -- settings; fi ;;
esac

safe_file() {
    [[ ! -L $1 && ( ! -e $1 || ( -f $1 && -O $1 ) ) ]] || fail "拒绝覆盖特殊文件、链接或他人文件 $1"
}

private() {
    [[ ! -L $1 ]] || fail "拒绝使用链接目录 $1"
    mkdir -p -- "$1"
    [[ -d $1 && -O $1 ]] || fail "非当前用户的目录 $1"
}

if (( migrate )) && [[ ! -d $profile || -e $manifest ]]; then
    fail '此命令仅用于尚未迁移的手动安装。已有安装包的用户请运行 lanhub。'
fi
private "$profile"
[[ ! -e $profile/portable.flag && ! -L $profile/portable.flag ]] || fail '便携版目录不能用作安装版配置目录。'
for item in "$profile"/{.package.lock,device.key,device.der} "$manifest"; do safe_file "$item"; done
exec 9>>"$profile/.package.lock"
flock -w 15 9 || fail '已有其他 LANHub 安装操作正在进行。'
if [[ -e $profile/device.key || -e $profile/device.der ]]; then
    [[ -s $profile/device.key && -s $profile/device.der ]] || fail '现有身份不完整，请从备份恢复 device.key 和 device.der。已保留原文件。'
fi

# A user manifest can prove a file is unmodified, never dictate a destination.
check_item() {
    local src=$1 dest=$2 rel=$3 previous actual
    safe_file "$dest"
    if [[ -f $dest ]] && ! cmp -s -- "$src" "$dest"; then
        if (( migrate )); then
            case $rel in
                app/lanhub|app/lanhub-tray|app/lanhub-worker|app/ui/lanhub) return ;;
                *) fail "扩展、图标或其他文件曾被手工修改，请先核对 $dest" ;;
            esac
        fi
        [[ -s $manifest ]] || fail "已保留现有文件 $dest。手动部署的旧版本请退出后执行 lanhub --migrate-manual。"
        previous=$(awk -v key="$rel" '$2==key { print $1 }' "$manifest")
        actual=$(sha256sum <"$dest")
        [[ $previous == "${actual%% *}" ]] || fail "文件曾被手工修改，已保留 $dest"
    fi
}

publish() {
    local src=$1 dest=$2 mode=$3 tmp
    if [[ -f $dest ]] && cmp -s -- "$src" "$dest"; then return; fi
    tmp=$(mktemp -- "${dest%/*}/.pkg.XXXXXXXX")
    if ! install -m "$mode" -- "$src" "$tmp" || ! mv -fT -- "$tmp" "$dest"; then
        rm -f -- "$tmp"
        fail "无法写入 $dest"
    fi
}

# Only the four executables are required to recognize a manual installation.
# Resources no longer in the payload are never read, replaced or deleted.
archive_manual() {
    local rel dest backup
    for rel in lanhub lanhub-tray lanhub-worker ui/lanhub; do
        dest=$profile/$rel
        [[ -f $dest && ! -L $dest && $(head -c4 -- "$dest") == $'\x7fELF' ]] ||
            fail "未找到可识别的 LANHub ELF 文件 $dest，已取消迁移。"
    done
    backup=$(mktemp -d -- "$profile/manual-backup.XXXXXXXX")
    while read -r _ rel; do
        [[ $rel == app/* ]] || continue
        dest=$profile/${rel#app/}
        if [[ -f $dest ]]; then
            mkdir -p -- "$backup/${rel%/*}"
            cp --preserve=mode,timestamps -- "$dest" "$backup/$rel"
            cmp -s "$dest" "$backup/$rel" || fail '备份校验失败，已取消迁移。'
        fi
    done <"$lib/payload.sha256"
    (cd "$backup"; find app -type f -print0 | sort -z | xargs -0 sha256sum >previous.sha256)
    # A failed or interrupted migration can resume via a normal launch.
    publish "$backup/previous.sha256" "$manifest" 600
    printf '原程序文件已备份到 %s。设备身份和设置仍留在原目录。\n' "$backup"
}

prepare_profile() {
    local rel entry path part mode file current
    local -a files=() destinations=() parts
    local busy='请先退出当前 LANHub、关闭传输窗口并停止剪贴板同步，再重新打开安装版。'
    for entry in native.lock agent.lock tray.lock; do safe_file "$profile/$entry"; done
    exec 6>>"$profile/native.lock" 7>>"$profile/agent.lock"
    flock -n 6 || fail "$busy"
    flock -n 7 || fail "$busy"
    if [[ -e $profile/tray.lock ]]; then
        exec 8>>"$profile/tray.lock"
        flock -n 8 || fail "$busy"
    fi
    # CLI uploads and detached windows can outlive the original tray.
    for file in /proc/[0-9]*/exe; do
        if [[ $file -ef $profile/lanhub || $file -ef $profile/lanhub-tray ||
              $file -ef $profile/lanhub-tray.bin || $file -ef $profile/lanhub-worker ||
              $file -ef $profile/ui/lanhub ]]; then fail "$busy"; fi
    done
    (cd "$lib" && sha256sum --strict --quiet --check payload.sha256) || fail '安装资源不完整，请重新安装软件包。'
    private "$extension"
    while read -r _ rel; do
        [[ -n $rel && $rel != *..* ]] || fail '安装文件清单无效。'
        case $rel in
            app/*) path=$profile/${rel#app/} ;;
            extension/extension.js|extension/metadata.json) path=$extension/${rel#extension/} ;;
            *) fail '安装文件清单无效。' ;;
        esac
        if [[ $rel == app/*/* ]]; then
            current=$profile
            IFS=/ read -ra parts <<<"${rel%/*}"
            for part in "${parts[@]:1}"; do current+=/$part; private "$current"; done
        fi
        check_item "$lib/$rel" "$path" "$rel"
        files+=("$lib/$rel")
        destinations+=("$path")
    done <"$lib/payload.sha256"
    if (( migrate )); then archive_manual; fi
    for entry in "${!files[@]}"; do
        mode=600
        if [[ -x ${files[entry]} ]]; then mode=700; fi
        publish "${files[entry]}" "${destinations[entry]}" "$mode"
    done
    if [[ ! -e $profile/device.key && ! -e $profile/device.der ]]; then
        (cd "$profile" && ./lanhub init >/dev/null) || fail '初始化设备身份失败，未覆盖已有密钥。'
    fi
    # Do not replace customized user applications or icon files.
    local desktop=$data/applications/io.github.sfdsv.lanhub.desktop
    local icon=$data/icons/hicolor/256x256/apps/io.github.sfdsv.lanhub.png
    if [[ -e $desktop || -L $desktop || -e $icon || -L $icon ]]; then
        "$profile/lanhub-worker" menus
    else
        "$profile/lanhub-worker" integrate
    fi
    publish "$lib/payload.sha256" "$manifest" 600
    exec 6>&- 7>&- 8>&-
}

if ! cmp -s -- "$lib/payload.sha256" "$manifest" ||
   [[ ! -s $profile/device.der || ! -x $profile/lanhub-tray.bin ||
      ! -x $profile/lanhub-worker || ! -x $profile/ui/lanhub || ! -s $profile/ui/GPUI-LICENSE.txt ||
      ! -s $extension/extension.js || ! -s $extension/metadata.json ]]; then
    prepare_profile
fi
exec 9>&-
if (( prepare_only )); then exit 0; fi
exec "$profile/lanhub-tray.bin" "$@"
