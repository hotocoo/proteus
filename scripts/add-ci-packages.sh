#!/bin/sh
# Adds the Linux and Windows packages to a release that was published from this Mac: takes them
# from the "Release" workflow's run for the tag, checks them, signs them and uploads them.
#
# usage: scripts/add-ci-packages.sh <tag>
set -eu
tag=$1
repo=$(cd "$(dirname "$0")/.." && pwd)
commit=$(git -C "$repo" rev-list -n 1 "$tag")
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
run=$(gh run list -R hotocoo/proteus --workflow Release --branch "$tag" --commit "$commit" --limit 1 \
    --json databaseId --jq '.[0].databaseId')
[ -n "$run" ] || { echo "add-ci-packages: no Release run for $tag" >&2; exit 1; }
gh run download "$run" -R hotocoo/proteus --name release-linux --name release-windows --dir "$work"
cd "$work"
set -- $(find . -name "proteus-$tag-linux-x86_64.tar.gz" -o -name "proteus-$tag-windows-x86_64.zip")
[ $# = 2 ] || { echo "add-ci-packages: the run does not have both packages" >&2; exit 1; }
for package; do
    # Windows writes the checksum file with its own line ending.
    [ "$(shasum -a 256 "$package" | cut -d' ' -f1)" = "$(cut -d' ' -f1 "$package.sha256")" ] || {
        echo "add-ci-packages: $package is not the file that was built" >&2; exit 1; }
done
"$repo/scripts/sign-release.sh" "$@"
for package; do
    gh release upload "$tag" -R hotocoo/proteus "$package" "$package.sha256" "$package.sig"
done
