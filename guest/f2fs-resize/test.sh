#!/system/bin/sh
# Grows and shrinks a throwaway f2fs image with this release's tools, as root in a running
# Android: files must read back the same and fsck.f2fs must pass after each step. It never touches
# /data's own filesystem. CI runs it on x86_64.
# It does not cover encrypted files (grow-data.sh's raw copy).
#
# usage: test.sh <folder with resize.f2fs and shrink-f2fs>
tools=$1
work=/data/local/tmp/resize-test
img=$work/img
mnt=$work/mnt
loop=
fail() { echo "resize test FAILED: $*"; cleanup; exit 1; }
# toybox umount also frees the loop device unless told not to (-D).
cleanup() {
    umount -D $mnt 2>/dev/null
    [ -n "$loop" ] && losetup -d $loop
    rm -rf $work
}
attach() {
    loop=$(losetup -s -f $img) || fail "no loop device"
}
detach() { losetup -d $loop && loop=; }
check() {
    fsck.f2fs -f --dry-run $loop > $work/fsck.log 2>&1 || { cat $work/fsck.log; fail "fsck $1"; }
    mount -t f2fs $loop $mnt || fail "mount $1"
    (cd $mnt && sha256sum -c $work/sums >/dev/null) || fail "files differ $1"
    echo "ok: $1"
}

rm -rf $work
mkdir -p $mnt || exit 1
chmod 755 $tools/resize.f2fs $tools/shrink-f2fs
truncate -s 512M $img
attach
make_f2fs -q $loop >/dev/null || fail "make_f2fs"
mount -t f2fs $loop $mnt || fail "first mount"
i=0
while [ $i -lt 24 ]; do
    dd if=/dev/urandom of=$mnt/f$i bs=1M count=8 2>/dev/null || fail "write"
    i=$((i + 1))
done
(cd $mnt && sha256sum f*) > $work/sums
umount -D $mnt || fail "umount"
detach

# Big enough that the metadata grows over the first files, which then have to move.
truncate -s 32G $img
attach
echo y | $tools/resize.f2fs $loop > $work/resize.log 2>&1 || { cat $work/resize.log; fail "resize.f2fs"; }
grep "moved [1-9][0-9]* blocks" $work/resize.log || { cat $work/resize.log; fail "no block moved"; }
check "after growing"
before=$(df -k $mnt | tail -n 1 | awk '{print $2}')
# 16 GiB in 4 KiB blocks.
$tools/shrink-f2fs $mnt 4194304 || fail "shrink-f2fs"
after=$(df -k $mnt | tail -n 1 | awk '{print $2}')
[ $after -lt $before ] || fail "not smaller: $before to $after KiB"
umount -D $mnt || fail "umount after shrinking"
check "after shrinking ($before to $after KiB)"
cleanup
echo "resize test passed"
