#!/bin/sh
# Builds a release binary tuned for one CPU level and copies it to target/variants/NAME.
#
#   sh packaging/linux/build-variant.sh CPU NAME [MAX_GLIBC]
#
# CPU is what rustc's -C target-cpu and gcc's -march take: x86-64 (v1), x86-64-v3, x86-64-v4,
# znver4, or "generic" for the target's default (used for aarch64). The C code in ring, zstd and
# SQLite gets the same level, so a benchmark compares like with like.
#
# With MAX_GLIBC (such as 2.34), the build fails if the binary needs a newer glibc than that.
# The glibc a binary needs is the one it was built against, so build in the oldest distribution
# the binary should run on.
set -eu
cpu=$1
name=$2
max_glibc=${3:-}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

# Rocky 9's own gcc 11 can't target znver4; container-setup.sh installs gcc 13 there.
if [ -d /opt/rh/gcc-toolset-13/root/usr/bin ]; then
    export PATH="/opt/rh/gcc-toolset-13/root/usr/bin:$PATH"
fi

if [ "$cpu" != generic ]; then
    export RUSTFLAGS="${RUSTFLAGS:-} -C target-cpu=$cpu"
    export CFLAGS="${CFLAGS:-} -march=$cpu"
fi
echo "Building $name with RUSTFLAGS='${RUSTFLAGS:-}' CFLAGS='${CFLAGS:-}'"
ldd --version | head -n 1
cc --version | head -n 1
gcc --version | head -n 1
# Naming the target, even though it's this machine's, keeps RUSTFLAGS off build scripts and
# proc macros. They run during the build, and the build machine may lack the CPU level (CI
# runners often have no AVX-512, which v4 and znver4 use).
triple=$(rustc -vV | sed -n 's/^host: //p')
cargo build --release --locked --target "$triple"

mkdir -p target/variants
cp "target/$triple/release/frog" "target/variants/$name"

# The newest glibc symbol version the binary asks for.
needs=$(objdump -T "target/variants/$name" | sed -n 's/.*GLIBC_\([0-9.]*\).*/\1/p' | sort -uV | tail -n 1)
echo "$name needs glibc $needs or newer."
if [ -n "$max_glibc" ]; then
    newest=$(printf '%s\n%s\n' "$needs" "$max_glibc" | sort -V | tail -n 1)
    if [ "$newest" != "$max_glibc" ]; then
        echo "$name needs glibc $needs, newer than the $max_glibc it should run on." >&2
        exit 1
    fi
fi
