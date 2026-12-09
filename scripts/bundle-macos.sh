#!/usr/bin/env bash
# Builds an ad-hoc signed universal Mulphine.app and packs it into a disk image.
#
# Usage: scripts/bundle-macos.sh <version> <output.dmg> <binary>...
#
# Every <binary> is a `mulphine` executable for one architecture; they are merged with lipo.

set -euo pipefail

if [ "$#" -lt 3 ]; then
	echo "usage: $0 <version> <output.dmg> <binary>..." >&2
	exit 2
fi

version=$1
dmg=$2
shift 2

# CFBundleShortVersionString only allows dot-separated integers, so drop pre-release suffixes.
short_version=${version%%-*}

staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT

app="$staging/Mulphine.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

lipo -create -output "$app/Contents/MacOS/mulphine" "$@"
chmod +x "$app/Contents/MacOS/mulphine"

cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>ja</string>
	<key>CFBundleDisplayName</key>
	<string>Mulphine</string>
	<key>CFBundleExecutable</key>
	<string>mulphine</string>
	<key>CFBundleIdentifier</key>
	<string>com.potistudio.Mulphine</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Mulphine</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${short_version}</string>
	<key>CFBundleVersion</key>
	<string>${short_version}</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.music</string>
	<key>LSMinimumSystemVersion</key>
	<string>11.0</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist"

# lipo invalidates the linker's ad-hoc signature, so sign the finished bundle again. Without a
# valid signature, macOS reports the app as damaged and hides the "Open Anyway" button.
codesign --force --sign - "$app"
codesign --verify --deep --strict --verbose=2 "$app"

ln -s /Applications "$staging/Applications"

mkdir -p "$(dirname "$dmg")"
rm -f "$dmg"
# hdiutil occasionally fails with "Resource busy" on CI runners, so retry a few times.
for attempt in 1 2 3 4 5; do
	if hdiutil create -volname Mulphine -srcfolder "$staging" -fs HFS+ -format UDZO -ov "$dmg"; then
		exit 0
	fi
	echo "hdiutil create failed (attempt ${attempt}), retrying..." >&2
	sleep $((attempt * 5))
done
exit 1
