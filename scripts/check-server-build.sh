#!/usr/bin/env bash
# Build the binary without the desktop feature, as for a server, and check that it needs none
# of the desktop's libraries. pkg-config is replaced by `false`, so a crate that still looks
# for a system library, as ALSA's does, fails the build. Some desktop crates bind their library
# only at run time or implement the protocol themselves, so cargo tree must find none of them,
# and ldd none of their libraries in the binary.
#
#   scripts/check-server-build.sh
set -euo pipefail

PKG_CONFIG=false CARGO_BUILD_WARNINGS=deny cargo build --no-default-features --locked

crates=$(cargo tree --no-default-features --edges normal --locked --prefix none)
if desktop=$(grep -E '^(alsa|alsa-sys|cpal|reis|smithay-client-toolkit|swash|wayland-[a-z-]+|zbus|zbus_[a-z]+) ' <<<"$crates"); then
    echo "check-server-build: the build without the desktop feature still has desktop crates:" >&2
    sort -u <<<"$desktop" >&2
    exit 1
fi

binary=${CARGO_TARGET_DIR:-target}/debug/copper-dictate
libraries=$(ldd "$binary")
if linked=$(grep -E 'lib(asound|wayland-[a-z]+|dbus-1|xkbcommon|fontconfig|freetype)\.so' <<<"$libraries"); then
    echo "check-server-build: $binary links desktop libraries:" >&2
    echo "$linked" >&2
    exit 1
fi

echo "check-server-build: $binary needs no desktop library; it links:"
echo "$libraries"
