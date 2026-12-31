#!/usr/bin/env bash
set -euo pipefail
if [[ ${GITHUB_REF_TYPE:-} == tag ]]; then set -- "${GITHUB_REF_NAME:?}"; fi
version=$(bash "$(dirname "$0")/../release-version.sh" "$@")
if [[ $# -eq 0 || $1 == "v$version" ]]; then
    printf '%s-2\n' "$version"
else
    # Upgrade existing -1 and -1+beta.N installs while sorting below stable.
    printf '%s-1+%s\n' "$version" "${1#v"$version"-}"
fi
