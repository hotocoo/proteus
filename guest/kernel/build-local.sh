#!/bin/sh
# Builds the ARM64 guest kernel on this Mac, inside Proteus: Ubuntu runs in a virtual machine of its
# own and compiles there, so no Docker, Linux machine or GitHub runner is needed. Same source, same
# configuration steps and same compiler as .github/workflows/kernel.yml.
#
# usage: guest/kernel/build-local.sh <proteus> <arm64 kernel to boot> <out folder> [<commit>]
#   commit: of https://android.googlesource.com/kernel/common; default, the one the kernel in the
#   newest release was built from (COMMIT below). The out folder gets kernel-arm64, its .config,
#   its source note, and build.log. WORK (default $TMPDIR/proteus-kernel) holds the disks.
set -eu
COMMIT=05ab65c329b2251e85210669d2a357a670b305a3
BASE=ubuntu-base-24.04.5-base-arm64.tar.gz
BASE_SHA256=a91d5a93010193712d346d761372b7c9db6dfcf093893161c64ca107f05914f2
BASE_URL=https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release
DISK_GB=40        # source, objects with debug information, and Ubuntu's packages
RESULT_MB=256     # the disk the results are handed back on, as a plain tar
RAM_MIB=16384
proteus=$1; boot=$2; out=$3; commit=${4:-$COMMIT}
here=$(cd "$(dirname "$0")" && pwd)
work=${WORK:-${TMPDIR:-/tmp}/proteus-kernel}
mkdir -p "$work" "$out"
[ -f "$work/$BASE" ] || curl -fsS -o "$work/$BASE" "$BASE_URL/$BASE"
[ "$(shasum -a 256 "$work/$BASE" | cut -d' ' -f1)" = "$BASE_SHA256" ] || {
    echo "build-local: $work/$BASE is not the file expected" >&2; exit 1; }

# The ramdisk: Ubuntu's base system, and over it the build's own files.
rm -rf "$work/top"; mkdir -p "$work/top/guest"
cp "$here"/*.fragment "$here/required.config" "$here/pahole.sh" "$work/top/guest/"
echo "$commit" > "$work/top/guest/commit"
cat > "$work/top/init" <<'INIT'
#!/bin/bash
export PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin HOME=/root DEBIAN_FRONTEND=noninteractive
if [ "${1:-}" != inside ]; then
    mount -t proc proc /proc; mount -t sysfs sys /sys
    for disk in vda vdb; do IFS=: read -r major minor < /sys/block/$disk/dev
        mknod /dev/$disk b "$major" "$minor"; done
    mke2fs -q -t ext4 /dev/vda && mount /dev/vda /mnt || exec sleep 5
    cp -ax /bin /etc /guest /home /init /lib /opt /root /sbin /srv /usr /var /mnt/
    mkdir -p /mnt/{dev,proc,sys,tmp,run}; chmod 1777 /mnt/tmp
    mount --bind /dev /mnt/dev; mount --bind /proc /mnt/proc; mount --bind /sys /mnt/sys
    exec chroot /mnt /init inside
fi
finish() {   # whatever there is goes back, the log at least
    cd /result && tar -cf /dev/vdb . && sync
    echo "BUILD ENDED: $1"
    echo 1 > /proc/sys/kernel/sysrq; echo o > /proc/sysrq-trigger; sleep 60
}
for node in null:1:3 zero:1:5 random:1:8 urandom:1:9 tty:5:0; do IFS=: read -r name major minor <<< "$node"
    [ -e /dev/$name ] || mknod -m 666 /dev/$name c "$major" "$minor"; done
ln -sf /proc/self/fd /dev/fd
mkdir -p /result; exec > >(tee /result/build.log) 2>&1
trap 'finish "failed at line $LINENO"' ERR
set -eE -o pipefail
# The base system has no tool to set an address, so the ioctls directly (see linux/sockios.h).
perl -e '
    socket(my $s, 2, 2, 0) or die $!;
    sub in { pack("S n C4 x8", 2, 0, split /\./, $_[0]) }
    for my $if (["lo", "127.0.0.1", "255.0.0.0"], ["eth0", "10.0.2.15", "255.255.255.0"]) {
        ioctl($s, 0x8916, pack("a16 a16 x8", $if->[0], in($if->[1]))) or die "address: $!";
        ioctl($s, 0x891c, pack("a16 a16 x8", $if->[0], in($if->[2]))) or die "mask: $!";
        ioctl($s, 0x8914, pack("a16 S x22", $if->[0], 0x41)) or die "up: $!";
    }
    ioctl($s, 0x890b, pack("x8 a16 a16 a16 S x62", in("0.0.0.0"), in("10.0.2.2"), in("0.0.0.0"), 3))
        or die "route: $!";'
echo nameserver 10.0.2.2 > /etc/resolv.conf
apt-get -qq update
apt-get -qq install -y --no-install-recommends clang lld llvm bc bison flex libssl-dev \
    libelf-dev libdw-dev zlib1g-dev cmake xz-utils make python3 perl rsync cpio kmod ca-certificates curl gcc libc6-dev > /dev/null
sh /guest/pahole.sh
commit=$(cat /guest/commit); repo=https://android.googlesource.com/kernel/common
mkdir -p /src; curl -fsS --retry 3 "$repo/+archive/$commit.tar.gz" | tar -xzm -C /src
cd /src
# The archive has no history, so the version says which commit it is by this file.
echo "-g${commit:0:12}" > localversion-proteus
build() { make ARCH=arm64 LLVM=1 O=out "$@"; }
build -s gki_defconfig
KCONFIG_CONFIG=out/.config scripts/kconfig/merge_config.sh -m out/.config \
    /guest/emu.fragment /guest/emu-arm64.fragment > /dev/null
build -s olddefconfig
while read -r first second; do
    case "$first" in CONFIG_*) option=$first ;; arm64) option=$second ;; *) continue ;; esac
    grep -qx "$option=y" out/.config || { echo "$option is not built in"; false; }
done < /guest/required.config
echo "compiling on $(nproc) CPUs"
build -s -j"$(nproc)" Image
cp out/arch/arm64/boot/Image /result/kernel-arm64
cp out/.config /result/kernel-arm64.config
echo "$repo $commit" > /result/kernel-arm64.source.txt
finish ok
INIT
chmod 755 "$work/top/init"
python3 - "$work" "$BASE" <<'PY'
import subprocess, sys
work, base = sys.argv[1:]
own = ["--uid", "0", "--gid", "0"]
with open(f"{work}/initrd", "wb") as ramdisk:
    for command in (["bsdtar", "-cf", "-", "--format=newc", f"@{work}/{base}"],
                    ["bsdtar", "-cf", "-", "--format=newc", *own, "-C", f"{work}/top", "init", "guest"]):
        archive = subprocess.run(command, check=True, capture_output=True).stdout
        ramdisk.write(archive + bytes(-len(archive) % 512))
PY
rm -f "$work/disk" "$work/result"
truncate -s "${DISK_GB}G" "$work/disk"; truncate -s "${RESULT_MB}M" "$work/result"
"$proteus" --kernel "$boot" --initrd "$work/initrd" --cmdline "console=ttyS0 rdinit=/init panic=5" \
    --disk "$work/disk" --disk "$work/result" --serial --headless --no-display --no-sound \
    --no-gamepad --adb-port 0 --ram-mib "$RAM_MIB" --vcpus "${VCPUS:-$(sysctl -n hw.perflevel0.logicalcpu)}" \
    < /dev/null || true
tar -xf "$work/result" -C "$out"
rm -f "$work/disk" "$work/result" "$work/initrd"
grep -q . "$out/kernel-arm64" || { echo "build-local: no kernel was built; see $out/build.log" >&2; exit 1; }
ls -l "$out"
