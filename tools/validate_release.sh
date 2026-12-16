#!/bin/bash
# 全量发布验证（在 Linux/WSL 的项目根目录执行）
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo check --locked
cargo build --locked --release
X86="${CARGO_TARGET_DIR:-target}/release/feather"
FEATHER_TEST_BIN="$X86" bash tests/run_tests_wsl.sh
FEATHER_TEST_BIN="$X86" python3 tests/test_policy_regressions.py
FEATHER_BIN="$X86" python3 tests/test_adpf_regressions.py
FEATHER_BIN="$X86" python3 tests/test_cvchg_regressions.py
FEATHER_TEST_BIN="$X86" python3 tests/test_web_bridge.py
python3 tests/test_packaging.py
for script in module/*.sh module/bin/*.sh; do sh -n "$script"; done
command -v node >/dev/null 2>&1 && node --check module/webroot/app.js
bash tools/build_arm64.sh
# 在 x86 主机上用 qemu 执行真正打包的 AArch64 ELF
wrapper=$(mktemp /tmp/feather-arm64.XXXXXX)
trap 'rm -f "$wrapper"' EXIT
printf '#!/bin/sh\nexec /usr/bin/qemu-aarch64-static "%s/module/bin/feather" "$@"\n' "$PWD" > "$wrapper"
chmod 0755 "$wrapper"
"$wrapper" version
FEATHER_TEST_BIN="$wrapper" bash tests/run_tests_wsl.sh
FEATHER_BIN="$wrapper" python3 tests/test_adpf_regressions.py
FEATHER_BIN="$wrapper" python3 tests/test_cvchg_regressions.py
if [ -f module/bin/cvchg.ko ]; then
  python3 tools/verify_ko.py module/bin/cvchg.ko kmod/op15_6.12.symvers
fi
python3 -c 'from tools.build_info import verify; print(verify())'
