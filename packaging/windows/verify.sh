#!/usr/bin/env bash
# Inspect packages on Linux without executing a Windows installer or application.
set -euo pipefail
export LC_ALL=C
here=$(cd "$(dirname "$0")" && pwd)
base=$(cd "$here/../../.planning/pack-win" && pwd)
archive="${1:-$base/release}"
version=$(awk -F'"' '/^version = / {print $2;exit}' "$here/../../Cargo.toml")
name="LANHub-$version-windows-x64"
setup="$archive/$name-setup.exe"
portable="$archive/$name-portable.zip"
seven=7z
if [[ -x $base/local/usr/lib/7zip/7z ]]; then seven="$base/local/usr/lib/7zip/7z"; fi
tmp=$(mktemp -d "$base/verify.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
"$seven" x -y "-o$tmp/installer" "$setup" >/dev/null
unzip -q "$portable" -d "$tmp/portable"
plugin="$tmp/installer/\$PLUGINSDIR"
payload="$plugin/payload"
cmp "$here/maintenance.ps1" "$plugin/maintenance.ps1"
diff -u <(sort "$here/runtime.list") <(cd "$payload"; find . -type f -printf '%P\n' | sort)
diff -u <(sort "$here/runtime.list") <(cut -c67- "$plugin/files.sha256" | sort)
diff -u <(printf 'LANHub.exe\nportable.flag\n' | cat - "$here/runtime.list" | sort) \
  <(unzip -Z1 "$portable" | sort)
test -f "$tmp/portable/portable.flag" && test ! -s "$tmp/portable/portable.flag"
for dir in "$payload" "$tmp/portable"; do
  (cd "$dir"; sha256sum --quiet -c "$plugin/files.sha256")
done
for exe in "$setup" "$tmp/portable/LANHub.exe"; do
  file -b "$exe" | grep -Eq 'PE32\+.*x86-64'
  grep -aq 'requestedExecutionLevel level="asInvoker"' "$exe"
done
for exe in "$payload"/*.exe "$payload"/ui/lanhub.exe; do
  if grep -aEq '(/home/[^/[:space:]]+/|[A-Za-z]:[\\/]Users[\\/][^\\/[:space:]]+[\\/])' "$exe"; then
    echo "Found a build-machine home directory in $(basename "$exe"). Rebuild with path remapping." >&2
    exit 1
  fi
done
echo "Verified Windows x64 payloads, manifests, portable marker, and user privileges."
