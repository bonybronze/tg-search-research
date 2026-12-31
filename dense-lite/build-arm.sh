#!/bin/sh
set -eu
export TMPDIR=$HOME/.buildtmp/tmp CARGO_TARGET_DIR=$HOME/.buildtmp/tg-slim-1220/target
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar
cargo build --release --target aarch64-unknown-linux-gnu --manifest-path "$(dirname "$0")/Cargo.toml" "$@"
