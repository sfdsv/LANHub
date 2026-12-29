#!/usr/bin/env bash
# Build both x64 packages from clean release outputs. Never copy a whole profile.
set -euo pipefail
export LC_ALL=C
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
base="$repo/.planning/pack-win"
runtime=$(realpath "${1:-$repo/.planning/win-runtime}")
crt=$(realpath "${2:-$base/redist}")
out="${3:-$base/release}"
version=$(awk -F'"' '/^version = / {print $2;exit}' "$repo/Cargo.toml")
[[ $(awk -F'"' '/^version = / {print $2;exit}' "$repo/desktop-ui/Cargo.toml") == "$version" ]] || {
  echo "Backend and GPUI versions differ" >&2
  exit 1
}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
name="LANHub-$version-windows-x64"
mkdir -p "$base" "$out"
if [[ -x "$base/local/usr/bin/makensis" ]]; then
  export NSISDIR="$base/local/usr/share/nsis"
  export PATH="$base/local/usr/bin:$PATH"
fi
work=$(mktemp -d "$base/build.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
stage="$work/stage"
mkdir "$stage"
[[ $work != *'$'* && $work != *'"'* ]] || { echo 'Unsupported build path' >&2; exit 1; }
if [[ $crt == "$base/redist" && -f "$base/redist.sha256" ]]; then
  (cd "$crt"; grep '  vcruntime140\.dll$' "$base/redist.sha256" | sha256sum -c -)
fi
mapfile -t files < "$here/runtime.list"
for path in "${files[@]}"; do
  [[ $path =~ ^[a-zA-Z0-9_./-]+$ && $path != *..* && $path != /* ]]
  case "$path" in
    ui/vcruntime140.dll)
      src="$crt/${path##*/}" ;;
    *) src="$runtime/$path" ;;
  esac
  if [[ ! -s "$src" || ! -f "$src" || $(realpath "$src") != "$src" ]]; then
    echo "Missing, empty or linked runtime file: $src" >&2
    exit 1
  fi
  case "$path" in
    *.exe|*.dll) file -b "$src" | grep -Eq 'PE32\+.*x86-64' || { echo "Expected Windows x64: $src" >&2; exit 1; } ;;
  esac
  install -D -m 644 "$src" "$stage/$path"
  # Check the same files at startup that we actually put into the ZIP.
  printf 'IfFileExists "$EXEDIR\\%s" 0 incomplete\n' "${path//\//\\}" >> "$work/portable-files.nsh"
  dir=$(dirname "$path")
  if [[ $dir == . ]]; then dir=''; else dir="/$dir"; fi
  printf 'SetOutPath "%s\\payload%s"\nFile "%s/%s"\n' \
    "\$PLUGINSDIR" "${dir//\//\\}" "$stage" "$path" >> "$work/payload.nsh"
done
(cd "$stage"; sha256sum "${files[@]}") > "$work/files.sha256"
digest=$(sha256sum "$work/files.sha256" | cut -d' ' -f1)
nsis=(-V2 -WX "-DSTAGE=$stage" "-DVERSION=$version" "-DWORK=$work")
makensis "${nsis[@]}" "-DOUTPUT=$work/$name-setup.exe" "-DDIGEST=$digest" "$here/installer.nsi"
makensis "${nsis[@]}" "$here/portable.nsi"
touch "$stage/portable.flag"
(cd "$stage"; zip -q -9 -X "$work/$name-portable.zip" LANHub.exe portable.flag "${files[@]}")
unzip -tq "$work/$name-portable.zip"
diff -u <(printf '%s\n' LANHub.exe portable.flag "${files[@]}" | sort) \
  <(unzip -Z1 "$work/$name-portable.zip" | sort)
for f in "$work/$name-setup.exe" "$stage/LANHub.exe"; do
  file -b "$f" | grep -Eq 'PE32\+.*x86-64'
done
install -m 644 "$work/$name-setup.exe" "$work/$name-portable.zip" "$out/"
(cd "$out"; sha256sum "$name-setup.exe" "$name-portable.zip")
