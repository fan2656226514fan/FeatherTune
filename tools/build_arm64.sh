#!/bin/bash
# ============================================================================
#  编译 aarch64 静态二进制（Rust 版守护进程）
#    bash tools/build_arm64.sh
#  依赖：rustup + target aarch64-unknown-linux-gnu + gcc-aarch64-linux-gnu
# ============================================================================
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --locked --release --target aarch64-unknown-linux-gnu
BIN="${CARGO_TARGET_DIR:-target}/aarch64-unknown-linux-gnu/release/feather"
# Fail before touching the packaged binary if the target or linkage is wrong.
readelf -h "$BIN" | grep -q 'Machine:.*AArch64'
if readelf -l "$BIN" | grep -q INTERP; then
  echo 'error: dynamically linked executable is not supported' >&2
  exit 1
fi
cp -f "$BIN" module/bin/feather
chmod 0755 module/bin/feather
python3 tools/build_info.py
echo "built $(stat -c %s module/bin/feather) bytes"
