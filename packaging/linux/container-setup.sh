#!/bin/sh
# Installs what a Linux build needs inside a bare distribution container, so CI can build against
# that distribution's glibc. Run as root. Knows Ubuntu and Rocky Linux.
#
# FROG loads its windowing, font and D-Bus libraries at run time, so the build needs only a C
# toolchain (for ring, zstd and SQLite) and the tools the CI actions use.
#
# On GitHub Actions it also puts the C compiler on PATH for later steps, through GITHUB_PATH.
set -eu

. /etc/os-release
case "$ID" in
ubuntu | debian)
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -q
    apt-get install -y -q --no-install-recommends \
        bash build-essential binutils ca-certificates curl git tar zstd xz-utils
    ;;
rocky | rhel | almalinux)
    # The minimal image has no bash, which the Rust toolchain action runs.
    # The system gcc (11 on Rocky 9) can't target znver4, so the build uses gcc-toolset-13.
    # The base gcc is still installed, for the cc that rustc links with.
    dnf install -y -q bash gcc gcc-toolset-13-gcc binutils curl-minimal git-core tar zstd xz
    toolset=/opt/rh/gcc-toolset-13/root/usr/bin
    if [ -n "${GITHUB_PATH:-}" ]; then
        echo "$toolset" >> "$GITHUB_PATH"
    fi
    echo "Put $toolset first on PATH to build with gcc 13."
    ;;
*)
    echo "Don't know how to set up $ID." >&2
    exit 1
    ;;
esac
