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

if [ "$cpu" != generic ]; then
    export RUSTFLAGS="${RUSTFLAGS:-} -C target-cpu=$cpu"
    export CFLAGS="${CFLAGS:-} -march=$cpu"
fi
echo "Building $name with RUSTFLAGS='${RUSTFLAGS:-}' CFLAGS='${CFLAGS:-}'"
ldd --version | head -n 1
cc --version | head -n 1
gcc --version | head -n 1
cargo build --release --locked

mkdir -p target/variants
cp target/release/frog "target/variants/$name"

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
