# Fork 维护说明（同步上游 v6.0.1 + 本地 v6.0.2 修复）

本仓库是 [mingzun09/FeatherTune](https://github.com/mingzun09/FeatherTune) 的个人 Fork，当前已同步至上游 **v6.0.1**（`050f8fe`，2026-12-31）。

- Fork：`https://github.com/fan2656226514fan/FeatherTune`
- 上游远端：`upstream = https://github.com/mingzun09/FeatherTune.git`
- 当前基线：`v6.0.2`（上游 `v6.0.1`/`050f8fe` + 本 Fork 元数据适配与 governor 重切修复）
- 旧版兼容基线：`compat/v3.3.2-legacy` 分支（tag `local-v3.3.2-compat` / `v3.3.2`，基于上游 `66e54ca`）

## 本地改动清单（v6.0.1 起）

自 v6.0.1 起本 Fork 与上游差异仅限元数据/文档；v6.0.2 起新增 1 处 Rust 修复（见下节）：

1. **更新源与发布切换至本 Fork**
   - `module/module.prop`：`updateJson=https://raw.githubusercontent.com/fan2656226514fan/FeatherTune/main/update.json`
   - `update.json`：`zipUrl` → 本 Fork `releases/download/v6.0.2/FeatherTune_v6.0.2.zip`；`changelog` → 本 Fork `main/CHANGELOG.md`
   - `tests/test_packaging.py`：同步 `updateJson` 断言
   - `README.md`：Fork 说明、Releases 徽章与安装链接
2. **文档**
   - `CHANGELOG.md` 顶部新增 `Fork v6.0.1` 适配记录
   - 本文件 `docs/FORK_MAINTENANCE.md`
3. **v6.0.2 Rust 修复**：`rust/scx.rs` 新增 `ensure_schedutil()` 调速器守护（见下节），`module/bin/feather` 由 CI 交叉编译重新生成；`module/bin/scx_feather` 仍沿用上游预编译二进制。
4. **CI**：`.github/workflows/ci.yml` 在 Ubuntu Runner 上执行 `cargo test --locked` / `cargo clippy -D warnings` / x86 回归 / ARM64 交叉编译（`aarch64-unknown-linux-gnu` 静态 `feather`）/ 打包与静态校验，并上传 zip 产物。

> 版本号 `v6.0.2` / `versionCode=60002`（6 处元数据由 `build.py check_version_sync` 校验）；`tools/build_info.py` 的源码摘要与二进制哈希绑定校验通过。

## v6.0.2 本地修复：ColorOS 冷启动后 schedutil 被重置

- **现象（PLK110 / ColorOS 17 真机冷启动实测）**：开机约 10s 内 `feather_scx` 已挂载、日志打印「已挂载并协同 schedutil 生效」，但随后 ColorOS 开机流程将 `policy0/policy6` 的 `scaling_governor` 重置回 `walt`（`scx_ops=feather_scx` 仍启用，但 `scx_bpf_cpuperf_set` 频率闭环失效，状态出现 `gov_perf=walt` 与 `scx_engine=scx_feather` 不一致），重启后必现。
- **修复（`rust/scx.rs::ensure_schedutil`）**：`scx` 挂载且已切换 schedutil 期间，每 2s 复核各 policy 的 `scaling_governor`；若被外部改回其它 governor，立即写回 `schedutil` 并在 `feather.md` 记录（30s 日志限频）。原始 governor 仍由 `.restore.journal` 保存，停用/退出时照常还原 `walt`。
- **验证**：运行中手工写 `walt` → 2s 内自动切回 `schedutil` 并记录日志；停止模块后 governor 恢复 `walt`。

## 与恒压充电模块（cvchg / OP15Charge）共存说明

本 Fork 的定位是**纯调度模块，与独立恒压充电模块零冲突共存**：本机充电控制由「恒压充电控制」模块 `cvchg`（`v2.6.0-beta.1`，[OP15Charge](https://github.com/mingzun09/OP15Charge) 系列）负责，FeatherTune 只负责 CPU 调度与核心分配，不写入任何充电节点。

- 上游自 **v4.0.0** 起将控充拆分至独立项目 OP15Charge，**v5.0.0** 移除 ADPF 并切换 `sched_ext`，**v6.0.0** 彻底移除硬限频/线程规则/充电控制与 WebUI 网络端口；因此 v6 不再触碰 `/proc/oplus-votable` 等充电/温控节点，不存在与恒压充电模块争抢节点的冲突面。
- 壳温/CPU 热裕量外环（`rust/scx.rs`）会自动跳过存在 `emul_temp>0` 注入的壳温区（恒压充电/温控模块在充电时可能注入伪壳温），避免热裕量致盲；实测 `scx_thermal_guard=1` 正常工作。
- 旧版（v3.3.2 Fork）的本地补丁主要针对 `rust/cvchg.rs` 的 120W 控充：

- 外部强控复位容错（`COOL_DOWN/UFCS_CURR/FV_MAX` 的 `force_active` 被 OPLUS 充电栈复位后重新补票、抑制电流凹陷型 `TIMER_RESET`、`fallback_to_ufcs` 放宽）；
- 自动伪插拔电源毛刺容错（9s 宽限窗、90s 会话保持窗、SVOOC→UFCS 受控回拉）；
- 删除重复的 `cvchg_shell_inject` / `charge_ctrl` 限流 / `cvchg_bypass_buck`。

这些补丁已随上游架构更替自然退役；完整历史实现与测试保留在 `compat/v3.3.2-legacy` 分支（tag `local-v3.3.2-compat` / `v3.3.2`），不要往 v6 纯调度主线回移植已删除模块。若上游未来重新引入控充代码，再评估是否恢复旧补丁。

## 上游更新后的重新适配流程

```bash
# 1) 取回上游（包含新 tag）
git fetch upstream --tags

# 2) 查看上游变化
git log --oneline v6.0.1..upstream/main

# 3) 以新上游 tag 为基线开分支，重放本 Fork 的适配提交（仅元数据/文档）
git switch -c adapt/vX.Y.Z upstream/vX.Y.Z
git cherry-pick <Fork 适配提交>        # 冲突时按“更新源/文档指向 Fork”保留本地语义

# 4) 更新版本与链接
#    - Cargo.toml / module/module.prop / update.json / rust/state.rs / customize.sh / webroot/index.html
#      的版本号与 versionCode 必须同步（build.py check_version_sync 校验 6 处）
#    - module.prop 的 updateJson、update.json 的 zipUrl/changelog、tests/test_packaging.py、
#      README 安装链接 → 指向 fan2656226514fan/FeatherTune
#    - 如上游更新了预编译二进制，确认 tools/build_info.py verify 通过

# 5) 验证
python -m unittest tests.test_packaging
python -m unittest discover -s tests -p 'test_*.py'   # 仅不需真机的测试
python -c "from tools.build_info import verify; print(verify())"
# 完整 Rust/设备模拟测试见 .github/workflows/ci.yml 或上游 tools/validate_release.sh

# 6) 生成 build-info 并打包
export PATH="$HOME/.cargo/bin:$PATH"   # 仅 tools/build_info.py 记录 rustc 版本需要
python tools/build_info.py
python build.py                       # 生成 dist/FeatherTune_<ver>.zip

# 7) 推送并发布
git push origin HEAD:main
git tag vX.Y.Z && git push origin vX.Y.Z
gh release create vX.Y.Z dist/FeatherTune_vX.Y.Z.zip \
  -R fan2656226514fan/FeatherTune \
  -t "FeatherTune vX.Y.Z（个人 Fork 同步）" -n "<变更说明>"
```

## 更新源正确性检查

- raw 文件地址格式必须为 `https://raw.githubusercontent.com/fan2656226514fan/FeatherTune/main/...`（**不要重复仓库名**）。
- Release 资产地址必须为 `https://github.com/fan2656226514fan/FeatherTune/releases/download/vX.Y.Z/FeatherTune_vX.Y.Z.zip`。
- `update.json` 的 `version` / `versionCode` 必须与 `module.prop` 完全一致，否则 KernelSU/Magisk 更新器不识别。

## 验证清单（每次同步后）

1. `python -c "from tools.build_info import verify; print(verify())"` 输出 `target=aarch64-unknown-linux-gnu`、`linkage=static`，源码/二进制摘要一致。
2. `python -m unittest tests.test_packaging` 全过（含 updateJson、版本同步、静态 ELF、零硬限频/零充电边界检查）。
3. `python build.py` 成功生成 `dist/FeatherTune_vX.Y.Z.zip`，zip 内 `module/bin/feather` 与 `module/bin/scx_feather` 为静态 AArch64 ELF、脚本为 LF。
4. 发布后访问 `https://raw.githubusercontent.com/fan2656226514fan/FeatherTune/main/update.json` 返回 200 且 `zipUrl` 可下载。
5. 真机（PLK110 / ColorOS 17 / KernelSU）刷入后确认 `feather.md` 日志出现 `daemon start`、`scx_feather` 已加载、`scx_thermal_guard` 跳过 `emul_temp>0` 壳温区；与 `cvchg`（恒压充电控制）/ OP15Charge 同时启用并插枪充电时无充电/调度冲突、无 `emul_temp>0` 热裕量致盲。
