#!/bin/sh
# Builds resize.f2fs for the guest (Android, static; arm64 for Macs, x86_64 for Linux and Windows): f2fs-tools with proteus-resize.patch,
# which grows an Android data partition in place without garbling its encrypted files.
# Needs Docker. f2fs-tools is GPL-2.0; its source is the pinned commit plus the patch beside this.
#
# usage: guest/f2fs-resize/build.sh <out folder> [aarch64|x86_64]   (makes <out folder>/resize.f2fs)
# The architecture not this machine's needs Docker's emulation (QEMU binfmt).
set -eu
out=$(mkdir -p "$1" && cd "$1" && pwd)
case ${2:-aarch64} in
    aarch64) platform=linux/arm64 ;;
    x86_64) platform=linux/amd64 ;;
    *) echo "build.sh: unknown architecture $2" >&2; exit 2 ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
# The f2fs-tools commit the patch applies to (tag v1.17.0 and later fixes).
repo=https://git.kernel.org/pub/scm/linux/kernel/git/jaegeuk/f2fs-tools.git
commit=83fd39a184df96db5def895ddc55bf68e720ef76
image=debian:trixie
docker run --rm --platform "$platform" -v "$here:/patch:ro" -v "$out:/out" "$image" sh -euc "
    apt-get update -qq >/dev/null
    apt-get install -y -qq git build-essential autoconf automake libtool pkg-config uuid-dev >/dev/null
    git clone -q $repo /src && cd /src && git checkout -q $commit
    git apply /patch/proteus-resize.patch
    ./autogen.sh >/dev/null
    ./configure --without-selinux --without-blkid --without-lzo2 --without-lz4 >/dev/null
    make -j\"\$(nproc)\" -C lib >/dev/null
    make -j\"\$(nproc)\" -C fsck fsck.f2fs LDFLAGS=-all-static >/dev/null
    strip -o /out/resize.f2fs fsck/fsck.f2fs
    cp COPYING /out/f2fs-tools-COPYING
"
ls -l "$out/resize.f2fs"
