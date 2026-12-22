#!/bin/sh
# Puts the guest programs that change the size of Android's storage into a package, beside the
# program, with f2fs-tools' licence and source note.
#
# usage: scripts/add-guest-tools.sh <folder with resize.f2fs and/or shrink-f2fs> <package folder>
set -eu
from=$1 to=$2
repo=$(cd "$(dirname "$0")/.." && pwd)
[ -f "$from/resize.f2fs" ] || [ -f "$from/shrink-f2fs" ] || {
    echo "add-guest-tools: $from holds neither resize.f2fs nor shrink-f2fs" >&2; exit 1; }
mkdir -p "$to/licenses"
if [ -f "$from/resize.f2fs" ]; then
    cp "$from/resize.f2fs" "$to/resize.f2fs"
    cp "$from/f2fs-tools-COPYING" "$to/licenses/f2fs-tools.txt"
    cp "$repo/packaging/licenses/f2fs-tools-source.txt" "$to/licenses/"
fi
if [ -f "$from/shrink-f2fs" ]; then
    cp "$from/shrink-f2fs" "$to/shrink-f2fs"
fi
