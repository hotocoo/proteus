#!/bin/sh
# Packs a macOS release on this Mac, for when GitHub Actions cannot run the release workflow: the
# v0.5.0-alpha.33 tarball as the base, a fresh proteus, and the guest kernel and GPU libraries
# given here. Signs the archives (scripts/sign-release.sh) so `proteus update` accepts them.
#
# usage: KERNEL_DIR=<dir> scripts/pack-local.sh <tag> <gfxstream dylib> <kosmickrisp dylib>
#   KERNEL_DIR holds kernel-arm64, kernel-arm64.config and kernel-arm64.source.txt from the newest
#   green "Guest kernel" run on main (gh run download <id> --name kernel-arm64). The base tarball's
#   kernel is older and lacks the balloon driver, so packing refuses to run without one that has it.
#   GFXSTREAM_LINK_DIR: the folder holding the libgfxstream_backend.dylib to link against
#   (default: the gfxstream dylib's folder). F2FS_OUT: the folder guest/f2fs-resize/build.sh made
#   (its resize.f2fs ships when present). Output: $OUT_ROOT/<tag> (default $TMPDIR/proteus-rel).
set -eu
tag=$1; gfx=$2; kk=$3
repo=$(cd "$(dirname "$0")/.." && pwd)
# The tag and the program's own version are one number: raise it in Cargo.toml first.
grep -qx "version = \"${tag#v}\"" "$repo/Cargo.toml" || {
    echo "pack-local: $tag is not the version in Cargo.toml" >&2; exit 1; }
: "${KERNEL_DIR:?KERNEL_DIR must name the guest kernel to ship}"
grep -qx 'CONFIG_VIRTIO_BALLOON=y' "$KERNEL_DIR/kernel-arm64.config" || {
    echo "pack-local: $KERNEL_DIR/kernel-arm64.config has no built-in balloon driver" >&2; exit 1; }
link=${GFXSTREAM_LINK_DIR:-$(dirname "$gfx")}
root=${OUT_ROOT:-${TMPDIR:-/tmp}/proteus-rel}
f2fs=${F2FS_OUT:-}
base=v0.5.0-alpha.33
out=$root/$tag
rm -rf "$out"; mkdir -p "$out/base"
cd "$out"
basetar=$root/base.tar.gz
[ -f "$basetar" ] || gh release download "$base" -R hotocoo/proteus \
    -p "proteus-$base-macos-arm64.tar.gz" -O "$basetar"
tar -xzf "$basetar" -C base
top=$(ls base); dir="proteus-$tag-macos-arm64"; mv "base/$top" "$dir"
(cd "$repo" && GFXSTREAM_PATH="$link" \
    cargo build --release --locked -p vmm --features gpu --target-dir target/rel >/dev/null)
cp "$repo/target/rel/release/proteus" "$dir/proteus"
install_name_tool -add_rpath @executable_path "$dir/proteus" 2>/dev/null || true
cp "$gfx" "$dir/libgfxstream_backend.dylib"
# The base tarball carries older ones.
cp "$repo/scripts/install-google.sh" "$repo/README.md" "$repo/packaging/macos/hv.entitlements" "$dir/"
cp "$repo/guest/kernel/README.md" "$dir/KERNEL.md"
cp "$repo"/assets/keymaps/presets/*.toml "$dir/keymaps/"   # game presets added since the base
# Homebrew's KosmicKrisp lacks this repository's patches and links X11 libraries no release
# carries: alpha.56 to .58 shipped it, it could not load, and every start fell back to MoltenVK.
if strings "$kk" | grep -q '/Cellar/mesa/'; then
    echo "pack-local: $kk is Homebrew's KosmicKrisp; build it with scripts/build-kosmickrisp.sh" >&2
    exit 1
fi
# A build with packaging/mesa/measure/ patches applied is for measuring, not for release.
if strings "$kk" | grep -q 'geometry heap peak'; then
    echo "pack-local: $kk carries a measurement patch; rebuild it without packaging/mesa/measure" >&2
    exit 1
fi
# The driver with every library it needs beside it (bundle-dylib.py), as bundle-macos.sh does.
python3 "$repo/scripts/bundle-dylib.py" "$kk" "$dir/lib64/vulkan" >/dev/null
# The guest's data grower (guest/f2fs-resize/build.sh) and its licence/source note.
if [ -n "$f2fs" ] && [ -f "$f2fs/resize.f2fs" ]; then
    cp "$f2fs/resize.f2fs" "$dir/resize.f2fs"
    cp "$f2fs/f2fs-tools-COPYING" "$dir/licenses/f2fs-tools.txt"
    printf '%s\n' "resize.f2fs is f2fs-tools (GNU General Public License, version 2) with Proteus's patch." \
        "Source: https://git.kernel.org/pub/scm/linux/kernel/git/jaegeuk/f2fs-tools.git at the commit named" \
        "in guest/f2fs-resize/build.sh, plus guest/f2fs-resize/proteus-resize.patch, both in" \
        "https://github.com/hotocoo/proteus." > "$dir/licenses/f2fs-tools-source.txt"
fi
# The interface's typefaces, embedded in proteus, are under the SIL Open Font License.
for licence in "$repo"/assets/fonts/OFL-*.txt; do
    cp "$licence" "$dir/licenses/font-$(basename "$licence")"
done
# The base tarball carries only the note about Aurora Store, not its licence's text.
cp "$repo"/packaging/licenses/Aurora-Store* "$dir/licenses/"
# The guest's in-place data shrinker (guest/f2fs-shrink), built here.
sh "$repo/guest/f2fs-shrink/build.sh" "$out/shrink" >/dev/null
cp "$out/shrink/shrink-f2fs" "$dir/shrink-f2fs"
# The guest kernel (the base tarball's is older).
cp "$KERNEL_DIR"/kernel-arm64 "$KERNEL_DIR"/kernel-arm64.config \
    "$KERNEL_DIR"/kernel-arm64.source.txt "$dir/"
echo "$tag" > "$dir/proteus.release"
find "$dir" -name '*.dylib' -exec codesign --sign - --force {} \;
codesign --sign - --force --entitlements "$repo/packaging/macos/hv.entitlements" "$dir/proteus"
# Every shipped library must load as packed: one that cannot is skipped at run time without a word
# beyond the log (the GPU check falls back to the next driver).
for lib in "$dir"/*.dylib "$dir"/lib64/vulkan/*.dylib; do
    python3 -c 'import ctypes, sys; ctypes.CDLL(sys.argv[1])' "$lib" || {
        echo "pack-local: $lib does not load" >&2; exit 1; }
done
COPYFILE_DISABLE=1 tar -czf "$dir.tar.gz" "$dir"
grep -qx 'CONFIG_VIRTIO_BALLOON=y' "$dir/kernel-arm64.config"
sh "$repo/scripts/make-app.sh" "$dir" "${tag#v}" "$out" >/dev/null
ditto -c -k --keepParent "$out/Proteus.app" "$dir-app.zip"
shasum -a 256 "$dir.tar.gz" > "$dir.tar.gz.sha256"
shasum -a 256 "$dir-app.zip" > "$dir-app.zip.sha256"
sh "$repo/scripts/sign-release.sh" "$dir.tar.gz" "$dir-app.zip"   # proteus update needs the .sig
ls -la "$out"
