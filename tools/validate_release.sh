#!/bin/bash
# 全量发布验证（在 Linux/WSL 的项目根目录执行）
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
X86="${CARGO_TARGET_DIR:-$PWD/target}/release/feather"
FEATHER_TEST_BIN="$X86" bash tests/run_tests_wsl.sh
FEATHER_TEST_BIN="$X86" python3 tests/test_policy_regressions.py
FEATHER_BIN="$X86" python3 tests/test_scx_regressions.py
FEATHER_BIN="$X86" python3 tests/test_corealloc_regressions.py
FEATHER_TEST_BIN="$X86" python3 tests/test_web_bridge.py
python3 tests/test_packaging.py
for script in module/*.sh module/bin/*.sh tools/sample.sh; do
  [ -f "$script" ] && sh -n "$script"
done
for bscript in tools/build_arm64.sh tools/build_scx.sh tools/validate_release.sh; do
  [ -f "$bscript" ] && bash -n "$bscript"
done
NODE_BIN=$(command -v node || command -v node.exe || true)
[ -n "$NODE_BIN" ] && "$NODE_BIN" --check module/webroot/app.js
qemu-aarch64-static module/bin/scx_feather --probe | grep -q 'scx_feather_loader=1'
bash tools/build_arm64.sh
# 在 x86 主机上用 qemu 执行真正打包的 AArch64 ELF
wrapper=$(mktemp /tmp/feather-arm64.XXXXXX)
trap 'rm -f "$wrapper"' EXIT
printf '#!/bin/sh\nexec /usr/bin/qemu-aarch64-static "%s/module/bin/feather" "$@"\n' "$PWD" > "$wrapper"
chmod 0755 "$wrapper"
"$wrapper" version
FEATHER_TEST_BIN="$wrapper" bash tests/run_tests_wsl.sh
FEATHER_TEST_BIN="$wrapper" python3 tests/test_policy_regressions.py
FEATHER_BIN="$wrapper" python3 tests/test_scx_regressions.py
FEATHER_BIN="$wrapper" python3 tests/test_corealloc_regressions.py
FEATHER_TEST_BIN="$wrapper" python3 tests/test_web_bridge.py
python3 -c 'from tools.build_info import verify; print(verify())'
python3 build.py
