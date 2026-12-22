#!/bin/sh
# Builds shrink-f2fs for the guest (Linux, static, no dependencies) with rustup's
# <arch>-unknown-linux-musl target (arm64 for Macs, x86_64 for Linux and Windows) and its own linker, so no Docker or cross compiler is needed.
# usage: guest/f2fs-shrink/build.sh <out folder> [aarch64|x86_64]   (makes <out folder>/shrink-f2fs)
set -eu
out=$(mkdir -p "$1" && cd "$1" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
target=${2:-aarch64}-unknown-linux-musl
toolchain=$(rustup which rustc | xargs dirname | xargs dirname)
rustup target add "$target" >/dev/null
# rustup's cargo and rustc (a Homebrew Rust earlier on PATH has no musl target); rust-lld is
# linked against the toolchain's own LLVM library.
(cd "$here" && PATH="$toolchain/bin:$PATH" DYLD_FALLBACK_LIBRARY_PATH="$toolchain/lib" \
    RUSTFLAGS="-C linker=rust-lld -C target-feature=+crt-static" \
    cargo build --release --target "$target" >&2)
cp "$here/target/$target/release/f2fs-shrink" "$out/shrink-f2fs"
ls -l "$out/shrink-f2fs"
