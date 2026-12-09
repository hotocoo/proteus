#!/bin/sh
# Builds shrink-f2fs for the guest (Linux arm64, static, no dependencies) with rustup's
# aarch64-unknown-linux-musl target and its own linker, so no Docker or cross compiler is needed.
# usage: guest/f2fs-shrink/build.sh <out folder>       (makes <out folder>/shrink-f2fs)
set -eu
out=$(mkdir -p "$1" && cd "$1" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
toolchain=$(rustup which rustc | xargs dirname | xargs dirname)
rustup target add aarch64-unknown-linux-musl >/dev/null
# rustup's cargo and rustc (a Homebrew Rust earlier on PATH has no musl target); rust-lld is
# linked against the toolchain's own LLVM library.
(cd "$here" && PATH="$toolchain/bin:$PATH" DYLD_FALLBACK_LIBRARY_PATH="$toolchain/lib" \
    RUSTFLAGS="-C linker=rust-lld -C target-feature=+crt-static" \
    cargo build --release --target aarch64-unknown-linux-musl >&2)
cp "$here/target/aarch64-unknown-linux-musl/release/f2fs-shrink" "$out/shrink-f2fs"
ls -l "$out/shrink-f2fs"
