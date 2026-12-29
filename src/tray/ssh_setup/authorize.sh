# This script runs as the chosen remote account under its ordinary login.
set -eu
umask 077
dir="$HOME/.ssh"
keys="$dir/authorized_keys"
if [ -L "$dir" ] || [ -L "$keys" ]; then exit 42; fi
if [ ! -d "$dir" ]; then mkdir -m 700 "$dir"; fi
safe_owner() {
    [ "$(stat -c %u -- "$1")" = "$(id -u)" ] &&
        [ "$((0$(stat -c %a -- "$1") & 022))" -eq 0 ]
}
safe_owner "$dir" || exit 42
if [ -e "$keys" ]; then
    [ -f "$keys" ] || exit 42
    [ "$(stat -c %h -- "$keys")" = 1 ] && safe_owner "$keys" || exit 42
fi
exec 9>> "$keys"
if command -v flock >/dev/null; then flock -w 10 9 || exit 42; fi
# Preserve options such as a pre-existing forced SFTP command.
if grep -Fq -- '@KEY@' "$keys"; then exit 0; else [ "$?" -eq 1 ] || exit 42; fi
printf '\nssh-ed25519 @KEY@ LANHub\n' >&9
