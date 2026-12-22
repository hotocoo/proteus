#!/bin/sh
# Fails when a release archive lacks a file it should carry.
#
# usage: scripts/check-package.sh <.tar.gz or .zip> <top folder inside it> <file>...
set -eu
archive=$1 top=$2
shift 2
list=$(mktemp "${TMPDIR:-/tmp}/check-package.XXXXXX")
trap 'rm -f "$list"' EXIT
case $archive in
    *.zip) unzip -Z1 "$archive" ;;
    *) tar -tzf "$archive" ;;
esac | tr '\\' '/' | tr -d '\r' > "$list"
missing=0
for file; do
    grep -qxF "$top/$file" "$list" || { echo "$archive: $top/$file is missing" >&2; missing=1; }
done
exit "$missing"
