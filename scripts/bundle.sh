#!/bin/zsh
# 릴리스 빌드를 dist/Recosori.app 으로 묶는다. 마이크 권한 안내문은 Info.plist 에 있어야 한다.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release
app=dist/Recosori.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/recosori "$app/Contents/MacOS/Recosori"
cp assets/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Recosori</string>
    <key>CFBundleDisplayName</key><string>Recosori</string>
    <key>CFBundleIdentifier</key><string>app.recosori</string>
    <key>CFBundleExecutable</key><string>Recosori</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.1.0</string>
    <key>CFBundleVersion</key><string>1</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSMicrophoneUsageDescription</key><string>말소리를 실시간으로 받아쓰기 위해 마이크를 사용합니다.</string>
</dict>
</plist>
PLIST
codesign --force --sign - "$app"
echo "만들었습니다: $app"
