#!/bin/sh
# Builds dist/Resumo-Beta-windows-x64.zip and dist/Resumo-Beta-Setup-<version>.exe (also zipped)
# from Linux. Needs: rustup target x86_64-pc-windows-gnu, mingw-w64, lld, nsis, zip,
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

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
# Older MinGW ld.bfd emits PE base relocations for section-relative TLS
# offsets. ASLR then breaks Rust thread initialization before main(). Keep
# GCC's CRT and library search paths but use LLVM's MinGW linker for the EXE.
LLD=$(command -v ld.lld) || { echo "Install lld to build Resumo for Windows" >&2; exit 1; }
export LLD STAGE
# Put the driver override before rustc's own -B options. Some MinGW GCC
# packages ignore -fuse-ld and unconditionally search for "ld".
cat > "$STAGE/linker" <<'DRIVER'
#!/bin/sh
exec x86_64-w64-mingw32-gcc -B"$STAGE/" "$@"
DRIVER
cat > "$STAGE/ld" <<'LINK'
#!/bin/sh
set -eu
"$LLD" --version > "$STAGE/linker-used"
exec "$LLD" "$@"
LINK
chmod +x "$STAGE/linker" "$STAGE/ld"
ln -s ld "$STAGE/x86_64-w64-mingw32-ld"
cargo rustc --locked --release --target x86_64-pc-windows-gnu --bin resumo -- \
    -C linker="$STAGE/linker" -C linker-flavor=gcc
cat "$STAGE/linker-used"
EXE="$TARGET_DIR/x86_64-pc-windows-gnu/release/resumo.exe"
x86_64-w64-mingw32-objdump -p "$EXE" > "$STAGE/pe.txt"
# This x64 image needs DIR64 relocations only, with ASLR left enabled.
grep -q DYNAMIC_BASE "$STAGE/pe.txt"
grep -q DIR64 "$STAGE/pe.txt"
if grep -q HIGHLOW "$STAGE/pe.txt"; then
    echo "Unexpected 32-bit base relocation in the x64 player" >&2
    exit 1
fi
mkdir "$STAGE/Resumo-Beta"
cp "$EXE" "$STAGE/Resumo-Beta/resumo-beta.exe"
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
