#!/bin/sh
# Builds and installs pahole, which writes the kernel's BTF. Ubuntu 24.04's (1.25) stops at 4096
# per-CPU variables, fewer than this kernel has. Run as root, on Ubuntu; needs cmake, a C compiler,
# libdw-dev, libelf-dev, zlib1g-dev and curl.
set -eu
VERSION=1.30
SHA256=1c89f47dc4f127c4b9d3fb46c8386a40be45c36ef82e8df472418de9423fc5bb
work=$(mktemp -d)
curl -fsSL --retry 3 -o "$work/dwarves.tar.xz" \
    "https://fedorapeople.org/~acme/dwarves/dwarves-$VERSION.tar.xz"
echo "$SHA256  $work/dwarves.tar.xz" | sha256sum -c --quiet
tar -xJf "$work/dwarves.tar.xz" -C "$work"
cmake -S "$work/dwarves-$VERSION" -B "$work/build" -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_SHARED_LIBS=OFF -D__LIB=lib > "$work/log" 2>&1 &&
    make -C "$work/build" -j"$(nproc)" pahole >> "$work/log" 2>&1 || { tail -40 "$work/log"; exit 1; }
install -m 755 "$work/build/pahole" /usr/local/bin/pahole
rm -rf "$work"
pahole --version
