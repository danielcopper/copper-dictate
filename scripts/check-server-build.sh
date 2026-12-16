#!/usr/bin/env bash
# Build the binary without the desktop feature, as for a server, and check that it needs none of
# the desktop's libraries. pkg-config is replaced by `false`, so a crate that still looks for a
# system library, as ALSA's does, fails the build. The Wayland, libei and D-Bus crates implement
# their protocol in Rust and link no library, so cargo tree must find none of the desktop crates
# and no -sys crate, and ldd nothing but the C runtime in the binary.
#
#   scripts/check-server-build.sh
set -euo pipefail

build=$(PKG_CONFIG=false CARGO_BUILD_WARNINGS=deny cargo build --no-default-features --locked \
    --message-format=json-render-diagnostics)
binary=$(sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' <<<"$build")
if [[ -z $binary || $binary == *$'\n'* ]]; then
    echo "check-server-build: cargo names no single binary: '$binary'" >&2
    exit 1
fi

crates=$(cargo tree --no-default-features --edges normal --locked --prefix none)
if desktop=$(grep -E '^(alsa|cpal|reis|smithay-client-toolkit|swash|wayland-[a-z-]+|zbus|zbus_[a-z]+) ' <<<"$crates"); then
    echo "check-server-build: the build without the desktop feature still has desktop crates:" >&2
    sort -u <<<"$desktop" >&2
    exit 1
fi
if bindings=$(grep -E '^[A-Za-z0-9_-]+-sys ' <<<"$crates"); then
    echo "check-server-build: the build without the desktop feature has crates that bind a system library:" >&2
    sort -u <<<"$bindings" >&2
    exit 1
fi

libraries=$(ldd "$binary")
runtime='linux-vdso\.so\.1|libc\.so\.6|libm\.so\.6|libgcc_s\.so\.1|libdl\.so\.2|libpthread\.so\.0|librt\.so\.1|ld-linux-[a-z0-9_-]+\.so\.[0-9]+|ld\.so'
if linked=$(awk '{ print $1 }' <<<"$libraries" | sed 's|.*/||' | grep -Ev "^($runtime)$"); then
    echo "check-server-build: $binary links libraries beyond the C runtime:" >&2
    echo "$linked" >&2
    exit 1
fi

echo "check-server-build: $binary needs no desktop library; it links:"
echo "$libraries"
