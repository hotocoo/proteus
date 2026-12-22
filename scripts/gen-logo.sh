#!/bin/sh
# Makes the logo's built forms from assets/logo.svg: Proteus.icns (the Mac app's icon: the coin on a
# dark tile, as macOS lays icons out), logo-192.rgba and icon-64.rgba (the coin the windows draw), and
# the README's logo.png. They are committed, so building Proteus does not need this. The small ones
# get a plainer coin: its trident larger and brighter on a darker field, without the rim's pattern
# and lettering, which only blur there. Needs rsvg-convert (`brew install librsvg`).
#
# usage: scripts/gen-logo.sh
set -eu
cd "$(dirname "$0")/../assets"
work=$(mktemp -d "${TMPDIR:-/tmp}/proteus-logo.XXXXXX"); trap 'rm -rf "$work"' EXIT
python3 - logo.svg "$work/small.svg" <<'PY'
import re, sys
svg = open(sys.argv[1], encoding='utf-8').read()
for what, plain in [
    (r'<!-- Greek key band. -->.*?</g>', ''),
    (r'<g id="legend".*?</g>', ''),
    (r'<circle cx="256" cy="256" r="2(36|08)"[^>]*/>', ''),
    (r'r="204"', 'r="222"'),
    (r'transform="translate\(0 22\)"', 'transform="translate(256 238) scale(1.2) translate(-256 -233)"'),
    (r'#b98234', '#6f4718'), (r'#5e3c15', '#2c1b08'),
    (r'<g filter="url\(#emboss\)" fill="url\(#relief\)"', '<g fill="#ffe3a1"'),
    (r'stroke="#5a3a12" stroke-width="2"', 'stroke="#ffe3a1" stroke-width="6"'),
    (r'stroke="url\(#relief\)" stroke-width="9"', 'stroke="#ffe3a1" stroke-width="11"'),
    (r'opacity="0.55"/>', 'opacity="0.15"/>'),
]:
    svg, found = re.subn(what, plain, svg, flags=re.S)
    assert found, what
open(sys.argv[2], 'w', encoding='utf-8').write(svg)
PY
# Apple's icon grid: an 824-pixel tile with 185-pixel corners in a 1024-pixel picture.
tile() {   # <coin picture> <out>
cat > "$2" <<SVG
<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 1024 1024">
  <defs><linearGradient id="g" x1="0" y1="0" x2="0" y2="1">
    <stop offset="0" stop-color="#2b2822"/><stop offset="1" stop-color="#0c0b09"/></linearGradient></defs>
  <rect x="100" y="100" width="824" height="824" rx="185" fill="url(#g)"/>
  <rect x="103" y="103" width="818" height="818" rx="182" fill="none" stroke="#d9bc7c" stroke-opacity="0.35" stroke-width="6"/>
  <image x="172" y="172" width="680" height="680" xlink:href="$1"/>
</svg>
SVG
}
rsvg-convert -w 1360 logo.svg -o "$work/coin.png"
rsvg-convert -w 1360 "$work/small.svg" -o "$work/small.png"
tile coin.png "$work/tile.svg"
tile small.png "$work/tile-small.svg"
SMALL=64   # pixels, the largest picture that gets the plainer coin
set="$work/Proteus.iconset"; mkdir "$set"
for side in 16 32 128 256 512; do
    from="$work/tile.svg"; [ $((side * 2)) -gt $SMALL ] || from="$work/tile-small.svg"
    rsvg-convert -w $side "$from" -o "$set/icon_${side}x${side}.png"
    rsvg-convert -w $((side * 2)) "$from" -o "$set/icon_${side}x${side}@2x.png"
done
iconutil -c icns "$set" -o Proteus.icns
rsvg-convert -w 256 logo.svg -o logo.png
rsvg-convert -w 192 logo.svg -o "$work/192.png"
rsvg-convert -w $SMALL "$work/small.svg" -o "$work/64.png"
cat > "$work/rgba.py" <<'PY'
import struct, sys, zlib
data = open(sys.argv[1], 'rb').read()
at, packed = 8, b''
while at < len(data):
    length, kind = struct.unpack('>I4s', data[at:at + 8])
    body = data[at + 8:at + 8 + length]
    if kind == b'IHDR':
        width, height, *form = struct.unpack('>IIBBBBB', body)
        assert form == [8, 6, 0, 0, 0], 'not plain 8-bit RGBA'
    packed += body if kind == b'IDAT' else b''
    at += 12 + length
rows, stride, out, above = zlib.decompress(packed), width * 4, bytearray(), bytes(width * 4)
for y in range(height):
    start = y * (stride + 1)
    how, row = rows[start], bytearray(rows[start + 1:start + 1 + stride])
    for x in range(stride):
        a, b = row[x - 4] if x > 3 else 0, above[x]
        c = above[x - 4] if x > 3 else 0
        nearest = min((abs(b - c), 0, a), (abs(a - c), 1, b), (abs(a + b - 2 * c), 2, c))[2]
        row[x] = (row[x] + (0, a, b, (a + b) // 2, nearest)[how]) & 255
    out += row
    above = row
open(sys.argv[2], 'wb').write(out)
PY
python3 "$work/rgba.py" "$work/192.png" logo-192.rgba
python3 "$work/rgba.py" "$work/64.png" icon-64.rgba
