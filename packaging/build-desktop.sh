#!/usr/bin/env bash
# Build on a Linux x64 host. Run Windows tests on the destination computer.
set -euo pipefail
cd "$(dirname "$0")/.."
mode=${1:-all}
case "$mode" in
    linux|windows|all) ;;
    *) echo "Usage: $0 [linux|windows|all] [ui]" >&2; exit 2 ;;
esac
[[ $# -le 2 && ( $# -lt 2 || $2 == ui ) ]] || exit 2
ui_only=${2:-}
args=(build --release --locked)
out=${LANHUB_OUTPUT:-"$PWD/dist/desktop"}
mkdir -p "$out"
out=$(realpath "$out")
files=()

if [[ $mode != windows ]]; then
    if [[ -z $ui_only ]]; then
        cargo "${args[@]}" --target-dir target --bins
        cargo "${args[@]}" --target-dir nautilus/target --manifest-path nautilus/Cargo.toml
    fi
    cargo "${args[@]}" --target-dir desktop-ui/target --manifest-path desktop-ui/Cargo.toml
    install -Dm755 desktop-ui/target/release/lanhub-ui "$out/linux/ui/lanhub"
    files+=(linux/ui/lanhub)
    if [[ -z $ui_only ]]; then
        install -m755 target/release/{lanhub,lanhub-tray,lanhub-worker} "$out/linux/"
        install -m644 nautilus/target/release/liblanhub_nautilus.so "$out/linux/liblanhub-nautilus.so"
        files+=(linux/{lanhub,lanhub-tray,lanhub-worker,liblanhub-nautilus.so})
    fi
fi

if [[ $mode != linux ]]; then
    target=x86_64-pc-windows-gnu
    ui_target=${LANHUB_WINDOWS_TARGET:-"$PWD/desktop-ui/target"}
    : "${GPUI_SHADERS_DIR:?Set GPUI_SHADERS_DIR to the matching GPUI D3D11 shader directory}"
    if [[ -z $ui_only ]]; then
        cargo "${args[@]}" --target "$target" --target-dir target --bins
    fi
    cargo "${args[@]}" --manifest-path desktop-ui/Cargo.toml --target "$target" --target-dir "$ui_target"
    install -Dm644 "$ui_target/$target/release/lanhub-ui.exe" "$out/windows/ui/lanhub.exe"
    files+=(windows/ui/lanhub.exe)
    if [[ -z $ui_only ]]; then
        install -m644 "target/$target/release/lanhub.exe" "$out/windows/lanhub-agent.exe"
        install -m644 "target/$target/release/"lanhub-{tray,worker,ntfs,kvm}.exe "$out/windows/"
        files+=(windows/lanhub-{agent,tray,worker,ntfs,kvm}.exe)
    fi
fi

cd "$out"
sha256sum "${files[@]}" > SHA256SUMS
echo "$out"
