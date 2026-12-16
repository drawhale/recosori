#!/bin/zsh
# assets/icon.svg 로 assets/AppIcon.icns 를 만든다. 아이콘을 고쳤을 때만 돌리면 된다. (rsvg-convert 필요)
set -euo pipefail
cd "$(dirname "$0")/.."

set=$(mktemp -d)/AppIcon.iconset
mkdir -p "$set"
for size in 16 32 128 256 512; do
    rsvg-convert -w $size assets/icon.svg -o "$set/icon_${size}x${size}.png"
    rsvg-convert -w $((size * 2)) assets/icon.svg -o "$set/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$set" -o assets/AppIcon.icns
echo "만들었습니다: assets/AppIcon.icns"
