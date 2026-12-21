#!/bin/sh
# Builds dist/Resumo-Beta-windows-x64.zip and dist/Resumo-Beta-Setup-<version>.exe (also zipped)
# from Linux. Needs: rustup target x86_64-pc-windows-gnu, mingw-w64, nsis, zip,
# and VLC_LIB_DIR pointing at the x64 folder of the VideoLAN.LibVLC.Windows
# NuGet package (libvlc.dll, libvlccore.dll, libvlc.lib, plugins/).
# VERSION overrides the version from Cargo.toml (the release workflow passes
# the release tag, e.g. 1.0 or v1.2.3).
set -eu
cd "$(dirname "$0")/.."
: "${VLC_LIB_DIR:?set VLC_LIB_DIR to the libVLC x64 folder}"
VERSION=${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)}
VERSION=${VERSION#v}
# The installer's file version must be four numbers: 1.0 -> 1.0.0.0.
VI_VERSION=$(echo "$VERSION" | sed 's/[^0-9.].*//' | awk -F. '{for (i = 1; i <= 4; i++) printf "%s%d", (i > 1 ? "." : ""), $i}')
TARGET_DIR=${CARGO_TARGET_DIR:-target}

cargo build --release --target x86_64-pc-windows-gnu

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
mkdir "$STAGE/Resumo-Beta"
cp "$TARGET_DIR/x86_64-pc-windows-gnu/release/resumo.exe" "$STAGE/Resumo-Beta/resumo-beta.exe"
cp "$VLC_LIB_DIR/libvlc.dll" "$VLC_LIB_DIR/libvlccore.dll" "$STAGE/Resumo-Beta/"
cp -r "$VLC_LIB_DIR/plugins" "$STAGE/Resumo-Beta/"

mkdir -p dist
rm -f dist/Resumo-Beta-windows-x64.zip
(cd "$STAGE" && zip -qr9 - Resumo-Beta) > dist/Resumo-Beta-windows-x64.zip
makensis -V2 -DSRC="$STAGE/Resumo-Beta" -DVERSION="$VERSION" -DVI_VERSION="$VI_VERSION" \
  -DOUTFILE="$PWD/dist/Resumo-Beta-Setup-$VERSION.exe" installer/resumo.nsi
# Some browsers and mail services refuse bare .exe downloads.
rm -f "dist/Resumo-Beta-Setup-$VERSION.zip"
(cd dist && zip -q9 "Resumo-Beta-Setup-$VERSION.zip" "Resumo-Beta-Setup-$VERSION.exe")
echo "dist/Resumo-Beta-windows-x64.zip and dist/Resumo-Beta-Setup-$VERSION.exe (.zip) are ready"
