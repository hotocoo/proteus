#!/bin/bash
# Opens proteus's windows on virtual screens, as a Linux desktop would: the launcher on X11 and on
# Wayland, then Android on X11, where a real click, key press, resize and quit must all work, and
# so must a game controller that is there from the start, is unplugged, and is plugged in again.
# The picture must have the colours of Android's own screenshot.
# Needs xvfb, openbox, xdotool, weston, imagemagick, Mesa's software drivers, write access to
# /dev/uinput and read access to the /dev/input/event* it makes.
#
# usage: scripts/check-linux-window.sh <proteus> <kernel> <android image folder> <data folder> <output folder> [<proteus option>...]
set -euo pipefail
proteus=$1; kernel=$2; image=$3; data=$4; out=$5
shift 5
SCREEN=1600x1200x24
LAUNCHER_SECONDS=10
BOOT_SECONDS=900
QUIT_SECONDS=60
LISTEN_SECONDS=15
PAD_SECONDS=120
SETTLE_SECONDS=30
# How far a colour may be off, and how many of the picture's points may be further off than that.
COLOUR_FUZZ=3%
MOST_WRONG_PERCENT=5
# With red and blue swapped it must fail by far, or the screen shows too little colour to tell.
LEAST_SWAPPED_PERCENT=20
mkdir -p "$out"
work=$(mktemp -d "${TMPDIR:-/tmp}/proteus-window.XXXXXX")
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$work"' EXIT
fail() { echo "check-linux-window: $1" >&2; exit 1; }

launcher() {
    "$proteus" >"$out/launcher-$1.txt" 2>&1 & local pid=$!
    sleep "$LAUNCHER_SECONDS"
    kill -0 "$pid" 2>/dev/null || { cat "$out/launcher-$1.txt"; fail "the launcher ended on $1"; }
    if [ "$1" = x11 ]; then
        xdotool search --onlyvisible --name '^Proteus$' >/dev/null || fail "the launcher shows no window"
    fi
    kill "$pid"
    echo "launcher on $1: open"
}

export XDG_RUNTIME_DIR=$work
weston --backend=headless-backend.so --renderer=pixman --socket=proteus-check >"$out/weston.txt" 2>&1 &
sleep 3
WAYLAND_DISPLAY=proteus-check launcher wayland

Xvfb :7 -screen 0 "$SCREEN" >/dev/null 2>&1 &
export DISPLAY=:7
sleep 2
openbox >/dev/null 2>&1 &
sleep 1
launcher x11

ctl() { "$proteus" ctl "$work/ctl" "$@"; }
plug_in() { "$(dirname "$0")/virtual-pad.py" & pad=$!; }
# Waits until Android lists this many controllers.
expect_pads() {
    local listed until=$((SECONDS + PAD_SECONDS))
    while :; do
        ctl shell 'su 0 getevent -pl' >"$out/pads.txt" 2>&1 || true
        listed=$(grep -c 'proteus gamepad' "$out/pads.txt" || true)
        # No answer is not "none".
        if [ "$listed" = "$1" ] && grep -q '^add device' "$out/pads.txt"; then break; fi
        [ "$SECONDS" -lt "$until" ] || fail "Android lists $listed controllers, not $1, $2"
        sleep 2
    done
}
expect_press() {
    ctl shell "su 0 timeout $LISTEN_SECONDS getevent -l" >"$out/pad-events.txt" || true
    grep -q "BTN_.*DOWN" "$out/pad-events.txt" || fail "the controller's button did not reach Android $1"
}
plug_in
"$proteus" --kernel "$kernel" --android "$image" --data-dir "$data" --serial --ctl "$work/ctl" "$@" \
    </dev/null >"$out/window-console.txt" 2>&1 & pid=$!
SECONDS=0
until [ "$(ctl shell 'getprop sys.boot_completed' 2>/dev/null | tr -d '\r')" = 1 ]; do
    kill -0 "$pid" 2>/dev/null || { tail -20 "$out/window-console.txt"; fail "proteus stopped"; }
    [ "$SECONDS" -lt "$BOOT_SECONDS" ] || fail "Android did not finish booting"
    sleep 5
done
echo "Android in a window: booted in $SECONDS s"
expect_pads 1 "with one plugged in from the start"
expect_press "from the start"
kill "$pad"
expect_pads 0 "after it was unplugged"
plug_in
expect_pads 1 "after it was plugged in again"
expect_press "after it was plugged in again"
kill "$pad"
expect_pads 0 "after it was unplugged again"
ctl shell 'su 0 sh -c "grep virtio /proc/interrupts; dmesg | grep -i \"nobody cared\""' >"$out/interrupts.txt" || true
! grep -qi "nobody cared" "$out/interrupts.txt" || fail "an interrupt no device answers for"
echo "controller from the start, unplugged, plugged in again: ok"
window=$(xdotool search --onlyvisible --name '^Proteus$' | tail -1)
eval "$(xdotool getwindowgeometry --shell "$window")"
(
    sleep 5
    xdotool mousemove $((X + WIDTH / 2)) $((Y + HEIGHT / 2)) click 1
    sleep 1
    xdotool windowfocus "$window" key a
) &
ctl shell "su 0 timeout $LISTEN_SECONDS getevent -l" >"$out/window-events.txt" || true
grep -q "BTN_TOUCH.*DOWN" "$out/window-events.txt" || fail "the click did not reach Android"
grep -q "KEY_A.*DOWN" "$out/window-events.txt" || fail "the key did not reach Android"
ctl window-screenshot "$out/window.png"

# The share of points, in percent, where the two pictures differ.
wrong() {
    local points; points=$(identify -format '%[fx:w*h]' "$1")
    { compare -alpha off -metric AE -fuzz "$COLOUR_FUZZ" "$1" "$2" null: 2>&1 || true; } |
        awk -v points="$points" '{ printf "%d", $1 * 100 / points }'
}
ctl shell 'input keyevent KEYCODE_HOME'
sleep "$SETTLE_SECONDS"
ctl screenshot "$out/screen.png"
ctl shell 'screencap -p /data/local/tmp/s.png; base64 /data/local/tmp/s.png' | base64 -di >"$out/android.png"
convert "$out/android.png" -alpha off -separate -swap 0,2 -combine "$work/swapped.png"
off=$(wrong "$out/screen.png" "$out/android.png")
swapped=$(wrong "$out/screen.png" "$work/swapped.png")
echo "colours: $off% of the picture is off, $swapped% with red and blue swapped"
[ "$swapped" -ge "$LEAST_SWAPPED_PERCENT" ] || fail "the screen has too little colour to check"
[ "$off" -le "$MOST_WRONG_PERCENT" ] || fail "the colours are not Android's"

ctl window-resize 900 700
sleep 3
xdotool getwindowgeometry "$window" | grep -q "Geometry: 900x700" || fail "the window did not resize"
ctl window-quit
SECONDS=0
while kill -0 "$pid" 2>/dev/null; do
    [ "$SECONDS" -lt "$QUIT_SECONDS" ] || fail "proteus did not quit"
    sleep 1
done
echo "click, key, resize and quit: ok"
