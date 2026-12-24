#!/usr/bin/env bash
# Runs build-cef.yaml, next to this script, with another folder than the one
# written in it:
#
#   ./build-cef.sh <folder>
#
# Needs Docker with Compose. See build-cef.yaml for the rest.
set -euo pipefail

[[ $# == 1 ]] || { echo "usage: $0 <folder>" >&2; exit 1; }
mkdir -p "$1"
folder="$(cd "$1" && pwd)"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
sed "s|/mnt/tank/cef-build:|$folder:|" "$here/build-cef.yaml" |
    docker compose -p cef-build -f - up
