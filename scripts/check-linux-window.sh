#!/bin/bash
# Opens proteus's windows on virtual screens, as a Linux desktop would: the launcher on X11 and on
# Wayland, then Android on X11, where a real click, key press, resize and quit must all work.
# Needs xvfb, openbox, xdotool, weston and Mesa's software drivers.
#
# usage: scripts/check-linux-window.sh <proteus> <kernel> <android image folder> <data folder> <output folder>
set -euo pipefail
proteus=$1; kernel=$2; image=$3; data=$4; out=$5
SCREEN=1600x1200x24
LAUNCHER_SECONDS=10
BOOT_SECONDS=900
QUIT_SECONDS=60
LISTEN_SECONDS=15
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
"$proteus" --kernel "$kernel" --android "$image" --data-dir "$data" --serial --ctl "$work/ctl" \
    </dev/null >"$out/window-console.txt" 2>&1 & pid=$!
SECONDS=0
until [ "$(ctl shell 'getprop sys.boot_completed' 2>/dev/null | tr -d '\r')" = 1 ]; do
    kill -0 "$pid" 2>/dev/null || { tail -20 "$out/window-console.txt"; fail "proteus stopped"; }
    [ "$SECONDS" -lt "$BOOT_SECONDS" ] || fail "Android did not finish booting"
    sleep 5
done
echo "Android in a window: booted in $SECONDS s"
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
