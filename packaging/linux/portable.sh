#!/usr/bin/env bash
set -euo pipefail
umask 077
fail() { printf 'LANHub: %s\n' "$1" >&2; exit 1; }
(( EUID != 0 )) || fail '请使用普通用户启动便携版。'
root=$(cd -- "$(dirname -- "$(realpath -- "$0")")" && pwd -P)
app=$root/app
[[ -d $app && -O $app && ! -L $app && -w $app ]] || fail '请将完整压缩包解压到本人的可写目录。'
mode=$(stat -c %a -- "$app")
(( (8#$mode & 077) == 0 )) || fail '请先运行 chmod 700 app，保护此目录中的设备密钥。'
[[ -f $app/portable.flag && ! -L $app/portable.flag && -x $app/lanhub-tray &&
   -x $app/ui/lanhub && -s $app/ui/GPUI-LICENSE.txt ]] || fail '便携版缺少运行文件，请重新解压到新的空目录。'
for file in "$app/device.der" "$app/device.key"; do
    [[ ! -L $file && ( ! -e $file || ( -s $file && -f $file && -O $file ) ) ]] || fail '设备身份文件无效，已保留原文件。'
done
if [[ -e $app/device.der || -e $app/device.key ]]; then
    [[ -s $app/device.der && -s $app/device.key ]] || fail '设备身份不完整，请先从备份恢复 device.key 与 device.der。'
fi
unset LANHUB_HOME LANHUB_STANDALONE
exec "$app/lanhub-tray" settings
