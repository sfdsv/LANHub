# This script runs as the chosen remote account under its ordinary login.
set -eu
umask 077
dir="$HOME/.ssh"
keys="$dir/authorized_keys"
if [ -L "$dir" ] || [ -L "$keys" ]; then exit 42; fi
if [ ! -d "$dir" ]; then mkdir -m 700 "$dir"; fi
case "$(uname -s)" in
    Darwin)
        owner() { stat -f %u "$1"; }
        mode() { stat -f %Lp "$1"; }
        links() { stat -f %l "$1"; }
        # macOS does not ship flock. Serialize the check and append.
        lock="$dir/.lanhub-authorize.lock"
        attempts=0
        until mkdir -m 700 "$lock" 2>/dev/null; do
            attempts=$((attempts+1))
            [ "$attempts" -lt 50 ] || exit 42
            sleep 0.1
        done
        trap 'rmdir "$lock"' EXIT
        ;;
    Linux)
        owner() { stat -c %u -- "$1"; }
        mode() { stat -c %a -- "$1"; }
        links() { stat -c %h -- "$1"; }
        ;;
    *) exit 42 ;;
esac
safe_owner() {
    [ "$(owner "$1")" = "$(id -u)" ] &&
        [ "$((0$(mode "$1") & 022))" -eq 0 ]
}
safe_owner "$dir" || exit 42
if [ -e "$keys" ]; then
    [ -f "$keys" ] || exit 42
    [ "$(links "$keys")" = 1 ] && safe_owner "$keys" || exit 42
fi
exec 9>> "$keys"
if command -v flock >/dev/null; then flock -w 10 9 || exit 42; fi
# Preserve options such as a pre-existing forced SFTP command.
if grep -Fq -- '@KEY@' "$keys"; then exit 0; else [ "$?" -eq 1 ] || exit 42; fi
printf '\nssh-ed25519 @KEY@ LANHub\n' >&9
