#!/usr/bin/env bash
# Builds dist/Stable-Channels-linux-<x86_64|arm64>.deb and .tar.gz for the computer it runs on.
# Needs libwebkit2gtk-4.1-dev, libgtk-3-dev, libxdo-dev, pkg-config and dpkg-deb.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$HERE/../../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$HERE/../Cargo.toml" | head -1)"
case "$(uname -m)" in
	x86_64) DEB=amd64 NAME=x86_64 ;;
	aarch64) DEB=arm64 NAME=arm64 ;;
	*) echo "no package for $(uname -m)" >&2 && exit 1 ;;
esac
DIST="$PWD/dist"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$DIST"

cargo build --locked --release -p lsp-server-gui

# What a system gets, below / in the .deb and below /usr/local or ~/.local for everyone else.
ROOT="$WORK/deb"
install -Dm755 "$CARGO_TARGET_DIR/release/lsp-server-gui" "$ROOT/usr/bin/stable-channels"
strip "$ROOT/usr/bin/stable-channels"
install -Dm644 "$HERE/stable-channels.desktop" "$ROOT/usr/share/applications/stable-channels.desktop"
install -Dm644 "$HERE/../assets/icon.png" "$ROOT/usr/share/icons/hicolor/512x512/apps/stable-channels.png"
install -Dm644 COPYING "$ROOT/usr/share/doc/stable-channels/copyright"

mkdir "$WORK/tar"
cp -R "$ROOT/usr" "$WORK/tar/Stable Channels"
cat >"$WORK/tar/Stable Channels/README.txt" <<'TEXT'
Stable Channels

Needs GTK 3, WebKitGTK 4.1, libxdo.so.3 and the Ayatana app indicator library from your distribution,
and a keyring such as GNOME Keyring or KWallet. A distribution that has only libxdo.so.4 can't run it.

Try it:      ./bin/stable-channels
Install it:  cp -R bin share ~/.local/
TEXT
tar -C "$WORK/tar" --owner=0 --group=0 -czf "$DIST/Stable-Channels-linux-$NAME.tar.gz" "Stable Channels"

mkdir "$ROOT/DEBIAN"
cat >"$ROOT/DEBIAN/control" <<TEXT
Package: stable-channels
Version: $VERSION
Architecture: $DEB
Maintainer: Stable Channels <support@stablechannels.com>
Installed-Size: $(du -sk "$ROOT/usr" | cut -f1)
Depends: libc6 (>= 2.35), libgtk-3-0, libwebkit2gtk-4.1-0, libxdo3, libayatana-appindicator3-1
Recommends: gnome-keyring | kwalletmanager, xdg-desktop-portal
Section: utils
Priority: optional
Homepage: https://stablechannels.com
Description: Bitcoin wallet with a steady dollar balance
 A self-custodial Lightning wallet that keeps part of your bitcoin at a fixed
 dollar value, and the dashboard for people who run a Stable Channels LSP.
TEXT
dpkg-deb --root-owner-group --build "$ROOT" "$DIST/Stable-Channels-linux-$NAME.deb"
echo "Built: $DIST/Stable-Channels-linux-$NAME.deb and .tar.gz"
