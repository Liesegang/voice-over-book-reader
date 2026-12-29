#!/bin/sh
# Regenerate the checked-in ICNS on macOS with librsvg and iconutil.
set -eu
cd "$(dirname "$0")"
source_svg=../../windows/assets/voice-over-book-reader.svg
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
icons="$tmp/voice-over-book-reader.iconset"
mkdir "$icons"
for points in 16 32 128 256 512; do
    for scale in 1 2; do
        suffix=''
        if [ "$scale" = 2 ]; then suffix=@2x; fi
        pixels=$((points * scale))
        # The SVG already has a 1/32 inset. Fit its blue tile to ~824/1024.
        inset=$(((pixels * 9 + 64) / 128))
        rsvg-convert --width "$((pixels - inset * 2))" \
            --page-width "$pixels" --page-height "$pixels" --left "$inset" --top "$inset" \
            -o "$icons/icon_${points}x${points}${suffix}.png" "$source_svg"
    done
done
iconutil -c icns -o voice-over-book-reader.icns "$icons"
