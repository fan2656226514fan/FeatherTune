# 构建与测试

## 环境

Linux / WSL：
- Rust（含 `aarch64-unknown-linux-gnu` target，零第三方 crate，可离线构建）
- `aarch64-linux-gnu-gcc`、`qemu-aarch64-static`、Python 3、curl、zip/unzip、可选 Node.js（WebUI VM 测试）
- 构建 `scx/` BPF 调度器时另需：`clang >= 17`（支持 `-target bpf`，如系统 `clang` 或 Android NDK 27 `clang.exe`）、设备/GKI 6.12 `vmlinux.h` 与 AArch64 静态 `libbpf.a` / `libelf.a` / `libz.a` / `libzstd.a`（见 `tools/build_scx.sh`）

产物均为 AArch64 静态 ELF（`module/bin/feather` 与 `module/bin/scx_feather`，无 `PT_INTERP`）。

## 构建模块

```sh
bash tools/build_scx.sh              # CO-RE BPF + 静态 AArch64 加载器 → module/bin/scx_feather
cargo build --locked                 # 本机 Rust 检查
bash tools/build_arm64.sh            # AArch64 静态 ELF → module/bin/feather，并更新 build-info.json
python3 build.py                     # dist/ 下生成模块 ZIP、GPL 源码 ZIP 与 SHA-256
```

`tools/build_info.py` 与 `build.py` 双向校验 `rust/` → `bin/feather` 及 `scx/` → `bin/scx_feather` 的 SHA-256、AArch64 静态 ELF（无 `PT_INTERP`）、必需文件、LF 换行、Unix 权限与 6 处元数据版本同步。

## 测试

```sh
bash tools/validate_release.sh       # 全量：clippy、Rust 单测、x86 回归、ARM64 构建、qemu-aarch64 全套回归、打包自检
```

分项：

```sh
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
FEATHER_TEST_BIN=target/release/feather bash tests/run_tests_wsl.sh
FEATHER_TEST_BIN=target/release/feather python3 tests/test_policy_regressions.py
FEATHER_BIN=target/release/feather python3 tests/test_scx_regressions.py
FEATHER_BIN=target/release/feather python3 tests/test_corealloc_regressions.py
FEATHER_TEST_BIN=target/release/feather python3 tests/test_web_bridge.py
python3 tests/test_packaging.py
qemu-aarch64-static module/bin/scx_feather --probe
node --check module/webroot/app.js
```

## 真机 A/B 基准复测

推送 `module/bin/{feather,scx_feather}`、`module/etc/*` 与 `tools/bench_scx_ab.sh` 至 `/data/local/tmp/ft_bench`（零分区写入，结束后 `trap` 自动恢复 `walt`）：

```sh
su -c 'sh /data/local/tmp/ft_bench/bench_scx_ab.sh stock'
sleep 5
su -c 'sh /data/local/tmp/ft_bench/bench_scx_ab.sh scx'
```

拉回 `out_stock` 与 `out_scx` 后在主机执行 `python3 tools/parse_bench_ab.py <目录>` 输出全量 `time_in_state`、`cpuidle`、`gfxinfo`、`ftrace` 唤醒/迁移/调频与冷启动/重载汇总表（实测记录见 [SCHED_EXT_v5.md §7](SCHED_EXT_v5.md)）。
