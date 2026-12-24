# 构建与测试

## 环境

Linux / WSL：Rust（`aarch64-unknown-linux-gnu` target）、`aarch64-linux-gnu-gcc`、Python 3、curl、zip/unzip、`qemu-aarch64-static`，可选 Node.js（WebUI VM 测试）。零第三方 crate，可离线构建。

产物是 AArch64 静态 ELF（glibc static），不是 NDK target；链接器会提示 std 中 `getaddrinfo`/`getpwuid_r` 的静态 glibc 警告——守护进程只绑定数值回环地址、不做 DNS，这两个函数在运行时不会被调用。

## 构建模块

~~~sh
cargo build --locked                 # 本机检查
bash tools/build_arm64.sh            # AArch64 静态 ELF → module/bin/feather，并写 build-info.json
python3 build.py                     # dist/ 下生成模块 ZIP、源码 ZIP 与 SHA-256
~~~

打包器校验 AArch64 ELF、无 PT_INTERP、必需文件、LF 换行、Unix 权限，以及源码摘要与二进制摘要是否匹配（改了 Rust 源码必须重新构建）。

## 测试

~~~sh
bash tools/validate_release.sh       # 全量：check、x86 回归、ARM64 构建、qemu 下跑真模块二进制
~~~

分项：

~~~sh
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
FEATHER_TEST_BIN=target/release/feather bash tests/run_tests_wsl.sh        # 端到端 62 项
FEATHER_TEST_BIN=target/release/feather python3 tests/test_policy_regressions.py
FEATHER_BIN=target/release/feather python3 tests/test_adpf_regressions.py
FEATHER_BIN=target/release/feather python3 tests/test_corealloc_regressions.py
FEATHER_TEST_BIN=target/release/feather python3 tests/test_web_bridge.py
python3 tests/test_packaging.py
node --check module/webroot/app.js
~~~

> 调度版（`sched-only`）已移除 `cvchg.rs`/`chglog.rs`/`charge.rs`、`kmod/cvchg.c`、`module/bin/cvchg.ko` 与 `tests/test_cvchg_regressions.py`，因此不再有 `.ko` 构建/校验步骤与控充回归；`tests/run_tests_wsl.sh` 第 14 节图标抠取需要系统安装 `zip`（同时具备 `unzip`）。

端到端测试在 Linux 临时目录构造假 sysfs/procfs/cgroup 树（含 `oom_score_adj`、输入设备 FIFO），覆盖 inotify、触控事件、温控读回语义、漂移、崩溃回放等路径。临时目录必须在 Linux 文件系统上（Windows 挂载目录不支持 AF_UNIX / FIFO）。

这些测试验证状态机、写入与还原、控制协议与安全边界，不能证明续航或帧时间收益；真机验收方法见 [RESEARCH_2026-12-04.md §6](RESEARCH_2026-12-04.md)。
