#!/bin/sh
set -eu

project=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$project"

: "${APPIMAGETOOL:?set APPIMAGETOOL to the official appimagetool executable}"
: "${APPIMAGE_RUNTIME:?set APPIMAGE_RUNTIME to the official Type 2 x86_64 runtime}"
if [ "$(uname -m)" != x86_64 ]; then
    printf '%s\n' 'This packaging script targets x86_64.' >&2
    exit 1
fi

if [ -n "${SOUNDBOARDD_LINKER:-}" ]; then
    cargo rustc --release --locked "$@" -- -C "linker=$SOUNDBOARDD_LINKER"
else
    cargo build --release --locked "$@"
fi
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT
appdir="$build/soundboardd.AppDir"
mkdir -p "$appdir/usr/bin" "$appdir/usr/share/doc/soundboardd" dist
install -m 755 "${CARGO_TARGET_DIR:-target}/release/soundboardd" "$appdir/usr/bin/soundboardd"
install -m 755 packaging/AppRun "$appdir/AppRun"
install -m 644 packaging/io.github.soundboardd.desktop "$appdir/io.github.soundboardd.desktop"
install -m 644 packaging/soundboardd.png "$appdir/soundboardd.png"
install -m 644 protocols/hyprland-global-shortcuts-v1.xml "$appdir/usr/share/doc/soundboardd/"
install -m 644 LICENSE "$appdir/usr/share/doc/soundboardd/"
install -m 644 packaging/AppImage-Runtime-LICENSE "$appdir/usr/share/doc/soundboardd/"
ln -s soundboardd.png "$appdir/.DirIcon"

TMPDIR="$build" ARCH=x86_64 "$APPIMAGETOOL" --appimage-extract-and-run --no-appstream \
    --runtime-file "$APPIMAGE_RUNTIME" \
    "$appdir" "$build/soundboardd-x86_64.AppImage"
TMPDIR="$build/nonexistent" "$build/soundboardd-x86_64.AppImage" --version
TMPDIR="$build/nonexistent" "$build/soundboardd-x86_64.AppImage" --appimage-extract-and-run --version
install -m 755 "$build/soundboardd-x86_64.AppImage" dist/soundboardd-x86_64.AppImage
