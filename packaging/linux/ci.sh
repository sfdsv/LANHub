#!/usr/bin/env bash
# Run on an ephemeral GitHub-hosted runner. Package smoke tests require a normal user.
set -euo pipefail
cd "$(dirname "$0")/../.."
if (( EUID == 0 )) || [[ ${GITHUB_ACTIONS:-} != true || $(dpkg --print-architecture) != amd64 ]] ||
   ! grep -qx 'VERSION_ID="26.04"' /etc/os-release; then
    echo 'Run this job on a fresh Ubuntu 26.04 amd64 GitHub Actions runner.' >&2
    exit 1
fi
version=$(awk -F'"' '/^version = "/ {print $2; exit}' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
out="dist/$version"

sudo apt-get -o Acquire::Retries=3 update
sudo env DEBIAN_FRONTEND=noninteractive apt-get -o Acquire::Retries=3 install -y --no-install-recommends \
    build-essential binutils pkg-config ca-certificates curl git xz-utils \
    libx11-dev libxcb1-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libfontconfig1-dev libfreetype-dev libdbusmenu-glib4 libnautilus-extension4 \
    libglib2.0-bin openssh-client openssh-sftp-server acl desktop-file-utils

# Keep the release dependency graph shared between each binary and its tests.
unset CARGO_TARGET_DIR CARGO_ENCODED_RUSTFLAGS
export RUSTUP_TOOLCHAIN=1.100.0 CARGO_BUILD_JOBS=2 CARGO_NET_RETRY=5
export RUSTFLAGS="--remap-path-prefix=$PWD=/lanhub-build --remap-path-prefix=$HOME=/builder"
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --no-self-update
cargo build --release --locked --bins
cargo test --release --locked
for project in nautilus desktop-ui; do
    cargo build --release --locked --manifest-path "$project/Cargo.toml"
    cargo test --release --locked --manifest-path "$project/Cargo.toml"
done

packaging/linux/build.sh "$out"
packaging/linux/test.sh "$out"
