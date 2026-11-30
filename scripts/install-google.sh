#!/bin/sh
# Installs Google Play services, the Play Store and Google Services Framework into a running
# Android instance, so Google sign-in works. The image is AOSP and has none of them.
#
# usage: scripts/install-google.sh <instance> [MindTheGapps zip]
#
# The instance must have been started with --writable-system (its own copy of the system
# partitions); the shared image is never changed. Without a zip, the MindTheGapps release for
# Android 17 arm64 is downloaded from GitHub and its checksum checked. Only what sign-in
# needs is installed: no Google app, TalkBack, speech services, Family Link, Wellbeing, setup
# wizard or sync adapters. The instance reboots up to three times.
set -eu
instance=$1
zip=${2:-}
repo=MindTheGapps/17.0.0-arm64
# Most reboots the overlay setup may ask for.
reboots=3
# How long to wait for Android to boot, in 3-second steps.
boot_steps=120
proteus=${PROTEUS:-proteus}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

shell() { "$proteus" ctl "$instance" shell "$1"; }
booted() {
    sleep 10
    i=0
    while [ "$(shell 'getprop sys.boot_completed' 2>/dev/null)" != 1 ]; do
        i=$((i + 1))
        [ "$i" -lt "$boot_steps" ] || { echo "Android did not finish booting" >&2; exit 1; }
        sleep 3
    done
}

if [ -z "$zip" ]; then
    # The newest release's package and checksum, with curl alone (no GitHub CLI needed).
    urls=$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" |
        grep -o '"browser_download_url": *"[^"]*"' | sed 's/.*"\(https[^"]*\)"/\1/' |
        grep -E '\.zip$|\.sha256sum$')
    [ -n "$urls" ] || { echo "could not find the MindTheGapps release (no internet?)" >&2; exit 1; }
    for url in $urls; do
        (cd "$work" && curl -fsSL --retry 3 -O "$url")
    done
    (cd "$work" && shasum -a 256 -c ./*.sha256sum)
    zip=$(ls "$work"/*.zip)
fi
mkdir "$work/unpacked"
unzip -q "$zip" 'system/*' -d "$work/unpacked"
cd "$work/unpacked/system"
rm -rf product/app/talkback product/app/SpeechServicesByGoogle product/app/GoogleTTS \
    product/app/GoogleCalendarSyncAdapter product/app/GoogleContactsSyncAdapter \
    product/app/PrebuiltExchange3Google product/priv-app/Velvet product/priv-app/VelvetTitan \
    product/priv-app/Wellbeing product/priv-app/FamilyLinkParentalControls \
    product/priv-app/AndroidAutoStub product/priv-app/GooglePartnerSetup \
    product/priv-app/GoogleRestore system_ext/priv-app/SetupWizard \
    system_ext/priv-app/GoogleFeedback addon.d
COPYFILE_DISABLE=1 tar --no-xattrs -cf "$work/google.tar" product system_ext
paths=$(find product system_ext -mindepth 1 -maxdepth 2 | tr '\n' ' ')

# Overlays over the system partitions: the first remount turns verity off and wants a reboot,
# the next sets the overlays up and may want another.
# Android keeps the overlays in a file on the data partition as big as the system disk (8 GiB)
# unless data has less room, then 85% of what is free. A file fills data for the remounts so the
# overlay gets about overlay_mib, which holds Google's apps with room to spare, then goes.
overlay_mib=2048
# fallocate refuses one very large file here, so the filler is several of this many MiB.
filler_mib=512
filler=/data/local/tmp/proteus-overlay-filler
fill() {
    shell "su 0 sh -c 'free=\$(( \$(df -k /data | tail -1 | tr -s \" \" | cut -d\" \" -f4) / 1024 )); \
        need=\$(( free - $overlay_mib * 100 / 85 )); i=0; \
        while [ \$need -gt 0 ]; do \
            n=\$(( need < $filler_mib ? need : $filler_mib )); \
            fallocate -l \${n}M $filler.\$i || break; need=\$(( need - n )); i=\$(( i + 1 )); \
        done'" >/dev/null 2>&1 || true
}
unfill() { shell "su 0 sh -c 'rm -f $filler.*'" >/dev/null 2>&1 || true; }
trap 'unfill; rm -rf "$work"' EXIT
n=0
until fill; shell "su 0 remount" 2>&1 | grep -q 'Remount succeeded'; do
    unfill
    n=$((n + 1))
    [ "$n" -le "$reboots" ] || { echo "the system partitions could not be made writable; was the instance started with --writable-system?" >&2; exit 1; }
    shell "su 0 reboot" >/dev/null 2>&1 || true
    booted
done

unfill

sum=$(shasum -a 256 "$work/google.tar" | cut -d' ' -f1)
received=/data/local/tmp/proteus-google.tar
# Over adb: the guest cannot reach the Mac's own addresses.
"$proteus" ctl "$instance" push "$work/google.tar" "$received"
# Unpacked only when what arrived is the whole package.
shell "su 0 sh -c 'echo \"$sum  $received\" | sha256sum -c - >/dev/null && cd / && tar -xf $received && echo unpacked; rm -f $received'" | grep -q unpacked ||
    { echo "the package did not arrive whole; run the script again" >&2; exit 1; }
# What the MindTheGapps installer does: root-owned, 0755 folders, 0644 files, system labels.
shell "su 0 sh -c 'for p in $paths; do chown -R root:root /\$p; find /\$p -type d -exec chmod 0755 {} +; find /\$p -type f -exec chmod 0644 {} +; restorecon -R /\$p >/dev/null 2>&1; done; sync'"
shell "su 0 reboot" >/dev/null 2>&1 || true
booted
shell "pm list packages com.google.android.gms; pm list packages com.android.vending"
echo "Google apps installed. Before signing in, register the device at"
echo "https://www.google.com/android/uncertified (launcher: Play Protect shows the device ID),"
echo "or the Play Store says the device isn't Play Protect certified."
