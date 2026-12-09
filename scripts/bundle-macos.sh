#!/bin/sh
# Lays out a macOS folder that draws with the GPU and needs no setup: proteus, gfxstream's renderer
# beside it, and the Vulkan loader and MoltenVK in lib64/vulkan, where gfxstream looks for them
# (proteus --gpu then picks MoltenVK by itself). Keep the folder together; a symbolic link to proteus
# elsewhere works.
#
# usage: scripts/bundle-macos.sh <proteus built with --features gpu> <gfxstream out folder> <out folder>
#                                [<apps folder>]
#
# <apps folder> (scripts/fetch-apps.sh) holds APKs installed when a data folder first boots.
#
# <gfxstream out folder> is the second argument given to scripts/build-gfxstream.sh. The loader and
# MoltenVK come from Homebrew: brew install vulkan-loader molten-vk.
set -eu

proteus=$1
gfx=$2
out=$3
apps=${4:-}
brew=$(brew --prefix)
repo=$(cd "$(dirname "$0")/.." && pwd)

mkdir -p "$out/lib64/vulkan" "$out/licenses"
cp "$proteus" "$gfx/libgfxstream_backend.dylib" "$out/"
cp -R "$gfx/licenses/." "$out/licenses/"
# The interface's typefaces (embedded in proteus) are under the SIL Open Font License.
for licence in "$repo"/assets/fonts/OFL-*.txt; do
    cp "$licence" "$out/licenses/font-$(basename "$licence")"
done
# The loader: one built for older Macs when VULKAN_LOADER names it, else Homebrew's.
loader=${VULKAN_LOADER:-$brew/opt/vulkan-loader/lib/libvulkan.dylib}
cp -L "$loader" "$out/lib64/vulkan/libvulkan.dylib"
cp -L "$brew/opt/molten-vk/lib/libMoltenVK.dylib" "$out/lib64/vulkan/"
chmod u+w "$out/lib64/vulkan/"*.dylib
cp "$repo/packaging/macos/MoltenVK_icd.json" "$out/lib64/vulkan/"
# KosmicKrisp (Mesa), the preferred driver, with the Homebrew libraries it links, when this Mac's
# Mesa has it (macOS 26 builds do).
# KOSMICKRISP names a patched build (scripts/build-kosmickrisp.sh), which releases use.
kk_icd="$brew/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json"
if [ -n "${KOSMICKRISP:-}" ] || [ -f "$kk_icd" ]; then
    kk=${KOSMICKRISP:-$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["ICD"]["library_path"])' "$kk_icd")}
    # Its own line, so a failure stops the script (a failing $(...) in a for list would not).
    packages=$(python3 "$repo/scripts/bundle-dylib.py" "$kk" "$out/lib64/vulkan")
    for package in $packages; do
        for licence in "$brew/opt/$package"/LICENSE* "$brew/opt/$package"/COPYING* "$brew/opt/$package"/license*; do
            [ -f "$licence" ] && cp "$licence" "$out/licenses/$package-$(basename "$licence")"
        done
    done
    cp "$repo/packaging/macos/libkosmickrisp_icd.json" "$out/lib64/vulkan/"
    # A patched build is Mesa too; its licence is the same as Homebrew's copy of it.
    if [ -n "${KOSMICKRISP:-}" ]; then
        for licence in "$brew/opt/mesa"/LICENSE* "$brew/opt/mesa"/COPYING* "$brew/opt/mesa"/license*; do
            [ -f "$licence" ] && cp "$licence" "$out/licenses/mesa-$(basename "$licence")"
        done
    fi
fi
# Key maps for particular games, copied into an instance's key map folder when it has none.
mkdir -p "$out/keymaps"
cp "$repo/assets/keymaps/presets/"*.toml "$out/keymaps/"
# The guest's in-place data shrinker (guest/f2fs-shrink/build.sh), when SHRINK_F2FS names it.
if [ -n "${SHRINK_F2FS:-}" ]; then
    cp "$SHRINK_F2FS" "$out/shrink-f2fs"
fi
# The guest's data grower (guest/f2fs-resize/build.sh), when RESIZE_F2FS names it.
if [ -n "${RESIZE_F2FS:-}" ]; then
    cp "$RESIZE_F2FS" "$out/resize.f2fs"
    cp "$(dirname "$RESIZE_F2FS")/f2fs-tools-COPYING" "$out/licenses/f2fs-tools.txt"
    cat > "$out/licenses/f2fs-tools-source.txt" <<'NOTE'
resize.f2fs is f2fs-tools (GNU General Public License, version 2) with Proteus's patch.
Source: https://git.kernel.org/pub/scm/linux/kernel/git/jaegeuk/f2fs-tools.git at the commit named in
guest/f2fs-resize/build.sh, plus guest/f2fs-resize/proteus-resize.patch, both in
https://github.com/hotocoo/proteus.
NOTE
fi
cp "$brew/opt/vulkan-loader/LICENSE.txt" "$out/licenses/Vulkan-Loader.txt"
cp "$brew/opt/molten-vk/LICENSE" "$out/licenses/MoltenVK.txt"
if [ -n "$apps" ]; then
    mkdir -p "$out/apps"
    cp "$apps"/*.apk "$out/apps/"
    cat > "$out/licenses/Aurora-Store.txt" <<'NOTE'
Aurora Store is free software under the GNU General Public License, version 3.
Source code: https://gitlab.com/AuroraOSS/AuroraStore (the APK is F-Droid's build of it,
https://f-droid.org/packages/com.aurora.store/, where the matching source tarball is kept).
NOTE
fi
# proteus finds the renderer beside itself; signing comes last, as changing the file breaks it.
otool -l "$out/proteus" | grep -q @executable_path || install_name_tool -add_rpath @executable_path "$out/proteus"
codesign --sign - --force --entitlements "$repo/packaging/macos/hv.entitlements" "$out/proteus"
ls -l "$out" "$out/lib64/vulkan"
