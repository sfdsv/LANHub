#!/usr/bin/env bash
# Explicit, per-user opt-in. Never enable, disable or replace another extension.
set -euo pipefail
umask 077
fail() { printf 'LANHub: %s\n' "$1" >&2; exit 1; }
(( EUID != 0 )) || fail '请在当前桌面账号下安装，不能使用 sudo。'
root=$(cd -- "$(dirname -- "$(realpath -- "$0")")" && pwd -P)
app=$root/app
base=${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions
dest=$base/lanhub-portable@sfdsv.github.io
[[ $base == /* && ! -L $base && ! -L $dest ]] || fail '请检查 GNOME 用户扩展目录。'
[[ -d $app && -O $app && ! -L $app && -f $app/portable.flag && -x $app/lanhub ]] || fail '请先完整解压便携版。'
mode=$(stat -c %a -- "$app")
(( (8#$mode & 077) == 0 )) || fail '请先运行 chmod 700 app，保护此目录中的设备密钥。'
ordinary=${XDG_CONFIG_HOME:-$HOME/.config}/lanhub/agent.lock
if [[ -f $ordinary && ! -L $ordinary ]]; then
    exec 8<"$ordinary"
    flock -n 8 || fail '请先在常规版中停止剪贴板同步。'
fi
mkdir -p -- "$base"
tmp=$(mktemp -d -- "$base/.lanhub-portable.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
encoded=$(printf '%s' "$app" | base64 -w0)
# The only dynamic text interpolated in JS is base64, never a shell or JS path.
sed -e 's/lanclip@sfdsv\.github\.io/lanhub-portable@sfdsv.github.io/' \
    -e 's/"name":.*/"name": "LANHub Portable",/' \
    "$root/extension/metadata.json" >"$tmp/metadata.json"
grep -Fq '"lanhub-portable@sfdsv.github.io"' "$tmp/metadata.json" || fail '扩展标识不匹配。'
awk -v encoded="$encoded" '
    /const dir = GLib.build_filenamev\(\[GLib.get_user_config_dir\(\),/ {
        print "        const dir = new TextDecoder().decode(GLib.base64_decode(\"" encoded "\"));"
        print "        const ordinary = new Gio.Settings({schema_id: \"org.gnome.shell\"});"
        print "        if (ordinary.get_strv(\"enabled-extensions\").includes(\"lanclip@sfdsv.github.io\"))"
        print "            throw new Error(\"Please disable the regular LANHub clipboard first\");"
        print "        if (!GLib.file_test(GLib.build_filenamev([dir, \"portable.flag\"]), GLib.FileTest.IS_REGULAR))"
        print "            throw new Error(\"Portable LANHub was moved or removed\");"
        found++
        next
    }
    {print}
    END { if (found != 1) exit 1 }
' "$root/extension/extension.js" >"$tmp/extension.js" || fail '扩展模板版本不匹配。'
if [[ -e $dest ]]; then
    for file in extension.js metadata.json; do
        if [[ ! -f $dest/$file || -L $dest/$file ]] || ! cmp -s "$tmp/$file" "$dest/$file"; then
            fail '已有其他便携版扩展，请先停用并移除原扩展。'
        fi
    done
else
    mv -nT -- "$tmp" "$dest"
    [[ ! -e $tmp ]] || fail '其他进程已安装此扩展，请重新检查。'
fi
printf '%s\n' '已准备当前用户的 LANHub Portable 扩展，尚未启用。请注销并重新登录，再从便携版开启同步。'
