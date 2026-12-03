#!/bin/sh
# Builds the guest Vulkan layer (libVkLayer_proteus.so, Android arm64) without the NDK.
# usage: build.sh <guest libc.so dir> <out dir>
# The libc.so (and libdl.so) given are the guest's own, copied out of /system/lib64; the layer
# only links against them. Needs Homebrew LLVM's clang, the Vulkan headers, and an ld.lld
# (rustup ships one as rust-lld).
set -eu
libs=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
headers=${VULKAN_HEADERS:-/opt/homebrew/include}
lld=${LLD:-$(find "$HOME/.rustup/toolchains" -path '*gcc-ld/ld.lld' | head -1)}
mkdir -p "$out"
"$clang" --target=aarch64-linux-android29 -ffreestanding -fno-stack-protector -mno-outline-atomics -fPIC -O2 \
    -fvisibility=default -Wall -Wextra -Werror -I"$headers" \
    -c "$here/proteus_layer.c" -o "$out/proteus_layer.o"
"$lld" -shared -soname libVkLayer_proteus.so -z now -z noexecstack \
    --hash-style=both --no-undefined -o "$out/libVkLayer_proteus.so" "$out/proteus_layer.o" \
    "$libs/libc.so" "$libs/libdl.so"
ls -l "$out/libVkLayer_proteus.so"
