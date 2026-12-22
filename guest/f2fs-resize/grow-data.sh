#!/system/bin/sh
# Proteus: grows /data's f2fs to fill its partition after the data image was made bigger.
# Run by grow-data.rc at late-fs: after /data is mounted, before anything opens it.
# The patched resize.f2fs (guest/f2fs-resize) moves nothing unless every block finds a place,
# and copies encrypted file contents on the disk under dm-default-key, where they live.
tool=/product/etc/proteus/resize.f2fs
log=/metadata/proteus-grow.log
# The partition size (in blocks) a grow was refused at: not tried again until it changes.
refused=/metadata/proteus-grow.refused
# The partition size (in blocks) /data was shrunk inside: left as it is until the host has cut
# the partition down at its next start (proteus-shrink in setup.rs).
hold=/metadata/proteus-shrink.hold
# Inode numbers of the files whose blocks moved, with how they were copied.
moved=/metadata/proteus-grow.moved
# Present: check the whole filesystem after growing (slow; for testing).
verify=/metadata/proteus-grow.verify
# Most the log may hold, in bytes, before it is cut back to its end.
log_max=65536
note() { echo "proteus-grow: $*" > /dev/kmsg; echo "$*" >> $log; }
[ -x $tool ] || exit 0
line=$(grep " /data f2fs " /proc/mounts) || exit 0
dev=${line%% *}
name=${dev##*/}
partition=$(( $(cat /sys/class/block/$name/size) / 8 ))
filesystem=$(dd if=$dev bs=1 skip=1060 count=8 2>/dev/null | od -An -tu8 | tr -d ' ')
# Under 16 MiB to gain: nothing to do.
[ $((partition - filesystem)) -gt 4096 ] || exit 0
[ "$(cat $refused 2>/dev/null)" = "$partition" ] && exit 0
[ "$(cat $hold 2>/dev/null)" = "$partition" ] && exit 0
if [ "$(stat -c %s $log 2>/dev/null || echo 0)" -gt $log_max ]; then
    tail -c $((log_max / 2)) $log > $log.new && mv $log.new $log
fi
note "$dev: partition $partition blocks, filesystem $filesystem blocks; growing"
# The disk under dm-default-key, which must map it from sector 0 (same block numbers).
raw=/dev/block/$(ls /sys/class/block/$name/slaves)
case "$(dmctl table userdata)" in
    *"default-key"*" 0 "*" 0 "*) ;;
    *) note "unexpected dm table; not growing"; echo $partition > $refused; exit 0 ;;
esac
opts=$(echo "$line" | cut -d' ' -f4)
# The raw copy is right only when file contents skip dm-default-key, which inline crypto does.
case ",$opts," in
    *,inlinecrypt,*) ;;
    *) note "/data is not mounted with inlinecrypt; not growing"; echo $partition > $refused; exit 0 ;;
esac
umount /data || { note "umount failed; not growing"; exit 0; }
if [ -e $verify ]; then
    /system/bin/fsck.f2fs -f --dry-run $dev >> $log 2>&1
    note "fsck.f2fs -f before growing exit $?"
fi
echo y | F2FS_RAW_DEVICE=$raw F2FS_MOVED_LIST=$moved $tool $dev >> $log 2>&1
status=$?
note "resize.f2fs exit $status"
[ $status = 0 ] || echo $partition > $refused
if [ -e $verify ]; then
    /system/bin/fsck.f2fs -f --dry-run $dev >> $log 2>&1
    note "fsck.f2fs -f exit $?"
fi
mount -t f2fs -o "$opts" $dev /data && note "remounted" || note "REMOUNT FAILED"
