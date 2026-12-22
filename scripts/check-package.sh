#!/bin/sh
# Fails when a release archive lacks a file it should carry.
#
# usage: scripts/check-package.sh <.tar.gz or .zip> <top folder inside it> <file>...
set -eu
archive=$1 top=$2
shift 2
list=$(mktemp "${TMPDIR:-/tmp}/check-package.XXXXXX")
trap 'rm -f "$list" "$list.raw"' EXIT
# Not piped: a listing that fails must end the script, not look like an empty archive.
case $archive in
    *.zip)
        # Git Bash on Windows has no unzip, and its own tar reads no zip; Windows' tar does.
        if command -v unzip >/dev/null; then unzip -Z1 "$archive"
        else "$SYSTEMROOT/System32/tar.exe" -tf "$archive"; fi ;;
    *) tar -tzf "$archive" ;;
esac > "$list.raw"
tr '\\' '/' < "$list.raw" | tr -d '\r' > "$list"
missing=0
for file; do
    grep -qxF "$top/$file" "$list" || { echo "$archive: $top/$file is missing" >&2; missing=1; }
done
exit "$missing"
