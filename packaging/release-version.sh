#!/usr/bin/env bash
# stdout is the plain version used in file names. Reject inconsistent release tags.
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(awk -F'"' '/^version = "/ {print $2; exit}' Cargo.toml)
ui=$(awk -F'"' '/^version = "/ {print $2; exit}' desktop-ui/Cargo.toml)
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ || $ui != "$version" ]]; then
    echo "Check the application and desktop-ui versions" >&2
    exit 1
fi
if (( $# )); then
    suffix=${1#"v$version"}
    if [[ $1 != "v$version"* || ( -n $suffix && ! $suffix =~ ^-(alpha|beta|rc)\.[1-9][0-9]*$ ) ]]; then
        echo "Expected v$version or e.g. v$version-beta.1" >&2
        exit 1
    fi
fi
printf '%s\n' "$version"
