#!/bin/sh
# Fails when a macOS release, as an archive or as the app, lacks a file it should carry.
# For release.yml and pack-local.sh, in the folder that holds both archives.
#
# usage: scripts/check-macos-package.sh <release name, as in name.tar.gz and name-app.zip>
set -eu
name=$1
repo=$(cd "$(dirname "$0")/.." && pwd)
"$repo/scripts/check-package.sh" "$name.tar.gz" "$name" \
    proteus libgfxstream_backend.dylib lib64/vulkan/libvulkan.dylib lib64/vulkan/libMoltenVK.dylib \
    README.md hv.entitlements install-google.sh proteus.release kernel-arm64 kernel-arm64.config \
    kernel-arm64.source.txt KERNEL.md apps/aurora-store.apk licenses/Aurora-Store.txt \
    licenses/Aurora-Store-GPL-3.0.txt resize.f2fs shrink-f2fs licenses/f2fs-tools.txt \
    licenses/f2fs-tools-source.txt $(cd "$repo/assets/keymaps" && ls presets/*.toml | sed 's/^presets/keymaps/')
"$repo/scripts/check-package.sh" "$name-app.zip" Proteus.app/Contents \
    MacOS/proteus Resources/apps/aurora-store.apk Resources/install-google.sh \
    Resources/licenses/Aurora-Store-GPL-3.0.txt Resources/resize.f2fs Resources/shrink-f2fs \
    Resources/licenses/f2fs-tools.txt Resources/licenses/f2fs-tools-source.txt
