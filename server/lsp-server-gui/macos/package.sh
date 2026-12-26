#!/usr/bin/env bash
# Builds dist/Stable-Channels-mac.dmg. Usage: package.sh [aarch64] [x86_64], both when none is named.
# STEP=build only compiles and STEP=pack only does the rest, so no other project's build script runs beside the keys.
# CODESIGN_ID signs it. ASC_KEY_FILE, ASC_KEY_ID and ASC_ISSUER_ID have Apple check it. Without them it only runs
# on other Macs after its user has allowed it in the system settings.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$HERE/../../.."
ARCHS=("$@")
[[ $# -gt 0 ]] || ARCHS=(aarch64 x86_64)
export MACOSX_DEPLOYMENT_TARGET=11.0
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

DIST="$PWD/dist"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
APP="$WORK/image/Stable Channels.app"
DMG="$DIST/Stable-Channels-mac.dmg"

BUILT=()
for arch in "${ARCHS[@]}"; do
	[[ "${STEP:-}" == pack ]] || cargo build --locked --release -p lsp-server-gui --target "$arch-apple-darwin"
	BUILT+=("$CARGO_TARGET_DIR/$arch-apple-darwin/release/lsp-server-gui")
done
[[ "${STEP:-}" != build ]] || exit 0
lipo -create -output "$WORK/stable-channels" "${BUILT[@]}"
strip -x "$WORK/stable-channels"
mkdir -p "$WORK/image" "$DIST"
"$HERE/bundle.sh" "$WORK/stable-channels" "$APP"

# Apple's check of a file, kept with it so a Mac without a network knows about it.
notarise() {
	xcrun notarytool submit "$1" --key "$ASC_KEY_FILE" --key-id "$ASC_KEY_ID" --issuer "$ASC_ISSUER_ID" --wait --timeout 30m
	xcrun stapler staple "$2"
}

if [[ -n "${CODESIGN_ID:-}" ]]; then
	codesign --force --options runtime --timestamp --sign "$CODESIGN_ID" "$APP"
else
	echo "warning: no CODESIGN_ID, so the app is not signed for other Macs" >&2
	codesign --force --options runtime --sign - "$APP"
fi
codesign --verify --strict "$APP"
if [[ -n "${CODESIGN_ID:-}" && -n "${ASC_KEY_FILE:-}" ]]; then
	ditto -c -k --keepParent "$APP" "$WORK/app.zip"
	notarise "$WORK/app.zip" "$APP"
fi

ln -s /Applications "$WORK/image/Applications"
rm -f "$DMG"
hdiutil create -quiet -volname "Stable Channels" -srcfolder "$WORK/image" -fs HFS+ -format UDZO "$DMG"
if [[ -n "${CODESIGN_ID:-}" ]]; then
	codesign --force --timestamp --sign "$CODESIGN_ID" "$DMG"
	[[ -z "${ASC_KEY_FILE:-}" ]] || notarise "$DMG" "$DMG"
fi
echo "Built: $DMG"
