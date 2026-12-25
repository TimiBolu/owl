#!/usr/bin/env bash
# Build owl-server and owl-admin guided by a recorded profile.
#
# The compiler lays out and optimises what a run of the gauntlet and the
# storefront used, so queries like theirs get faster. Code the run never
# reached is treated as rarely used and may get slower. A plain
# `cargo build --release` is not affected.
#
# Needs the merging tool once: rustup component add llvm-tools
# The binaries are left in target/pgo/release.
set -euo pipefail
cd "$(dirname "$0")/.."

host=$(rustc -vV | sed -n 's/^host: //p')
profdata="$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata"
if [ ! -x "$profdata" ]; then
    echo "llvm-profdata is missing: run 'rustup component add llvm-tools'" >&2
    exit 1
fi

# One invocation for both builds: a profile is matched to a function by its
# symbol name, which changes with the features the packages ask for.
packages=(-p owl_db -p owl-server -p gauntlet -p storefront --bins)
export CARGO_TARGET_DIR="$PWD/target/pgo"
raw="$CARGO_TARGET_DIR/profiles"
flags="${RUSTFLAGS:-}"
rm -rf "$raw"

echo "== building with instrumentation"
RUSTFLAGS="$flags -Cprofile-generate=$raw" cargo build --release "${packages[@]}"

echo "== recording a profile"
export LLVM_PROFILE_FILE="$raw/%m-%p.profraw"
"$CARGO_TARGET_DIR/release/gauntlet" bench --people 2000 --samples 3 >/dev/null
"$CARGO_TARGET_DIR/release/storefront" bench --orders 10000 --samples 3 >/dev/null
unset LLVM_PROFILE_FILE
"$profdata" merge -o "$raw/merged.profdata" "$raw"/*.profraw

echo "== building with the profile"
RUSTFLAGS="$flags -Cprofile-use=$raw/merged.profdata" cargo build --release "${packages[@]}"

echo "built $CARGO_TARGET_DIR/release/owl-server and $CARGO_TARGET_DIR/release/owl-admin"
