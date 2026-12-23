# Fork 维护说明（AaTempSpoof 兼容版）

本仓库是 [mingzun09/FeatherTune](https://github.com/mingzun09/FeatherTune) 的个人 Fork，在上游 **v3.3.2**（`66e54ca`）基础上加入了与 **AaTempSpoof v16.0** 共存所需的本地补丁、重复功能删减与更新源替换。

- Fork：`https://github.com/fan2656226514fan/FeatherTune`
- 适配基线 tag：`local-v3.3.2-compat`（对应上游 `v3.3.2` + 本地补丁）
- 上游远端：`upstream = https://github.com/mingzun09/FeatherTune.git`

## 本地补丁清单（上游更新后需保留/重新适配）

### 1. 外部强控复位容错（`rust/cvchg.rs`）
实测 AaTempSpoof 运行时，OPLUS 充电栈会周期性复位 `/proc/oplus-votable/COOL_DOWN/force_active`（`UFCS_CURR`/`FV_MAX` 通常保持 1），FeatherTune 原实现把三节点绑在一起判定，导致每 ~2s 重投一次、旧版还会误触发 `TIMER_RESET(adapter_throttle)` 掉 QC2。本地改动：
- `CvChgState`：`force_external_clear_ms`、`force_clear_streak`、`force_clear_log_ms`（`release_session`/`reset_plug_session` 复位）。
- `rearm_active_forces()`：外部复位活跃期巡检 5s→2s；日志 30s 限频并点名实际被复位节点（`force_reset_nodes`，如 `COOL_DOWN`）；补票动作保留。
- `eval_timer_reset_need()`：`TrEvalInput.force_external_clear_ms` 在 45s 窗口内抑制电流凹陷型 Timer Reset（`adapter_throttle` / `cap_collapse_recover` / `post_thermal_recover` / `peak_burst_hold`），`timeout180m` 保留。
- `fallback_to_ufcs` 重试放宽：最多 3 次、冷却 20s、距上次 reset 60s。
- 单测：`external_force_clear_suppresses_dip_based_timer_reset_only_within_window`、`force_reset_nodes_lists_only_actually_reset_votables`。

### 2. 自动伪插拔电源毛刺容错（`rust/cvchg.rs`）
保留 AaTempSpoof 自动伪插拔（UFCS/SVOOC 且电量 <80% 时每 180s MMI 断充 2s）用于拉高充电功率；FeatherTune 需把断充/回升当"电源毛刺"平滑容忍：
- 常量 `PWR_GLITCH_*`：`SETTLE_MS=9000`、`PREV_VBUS=7000`/`LOW_VBUS=6500`、`PREV_IBAT=1200`/`LOW_IBAT=500`、`RECOVER_VBUS=7000`/`RECOVER_IBAT=800`、`TICK_MS=500`。
- `CvChgState`：`pwr_glitch_active`、`pwr_glitch_until_ms`、`pwr_glitch_log_ms`、`pwr_prev_vbus_mv`、`pwr_prev_ibat_ma`（会话复位处同步清零）。
- 纯函数：`pwr_glitch_eligible/detect/recovered/step`、`PwrGlitchGate`。
- `cvchg_tick` 集成（在 FAILSAFE/CV_ONLY/PID/TimerReset 判定之前）：
  - 毛刺活跃期：冻结 `compute_cap`、`update_cv_only`、FAILSAFE、PID/HARD_RED/EMERG/`write_current`、Timer Reset、peak/tr_eval，500ms 快速复查；
  - 恢复：重置 PID 积分/误差与 failsafe 计数，保持 `cv_only` 与原 `target_current`；
  - 恢复后 9s 宽限窗：仍冻结 `update_cv_only`/FAILSAFE 块/Timer Reset/peak/BUS_DROP/满充终止/`compute_cap`，允许 PID 降流与 HARD_RED/EMERG 收敛；到期恢复原逻辑。
- 单测：`pwr_glitch_state_machine_enters_holds_recovers_and_expires_grace`、`pwr_glitch_ignores_real_unplug_non_managed_and_normal_cv_tail`、`pwr_glitch_grace_suppresses_unlatch_failsafe_and_timer_reset_until_expiry`。

### 3. 删除与 AaTempSpoof 重复的边缘功能
- 壳温注入 `cvchg_shell_inject` / `cvchg_shell_val`（`cvchg.rs`、`adpf.rs`、`cfg.rs`、`config.ini`、WebUI）。
- 兼容充电限流 `charge_ctrl`（`rust/charge.rs` 仅删限流段，保留只读遥测采样）。
- `cvchg_bypass_buck` 小开关（保留 `plc_bypass_active()` 旁路让渡检测）。
- 旧配置键被 `cfg_load` 的 `_ => {}` 静默忽略，`feather set <旧键>` 返回 `err=unknown_key`。

### 4. 更新源指向本 Fork
- `module/module.prop`：`updateJson=https://raw.githubusercontent.com/fan2656226514fan/FeatherTune/main/update.json`
- `update.json`：`zipUrl` → 本 Fork Release 资产 `releases/download/v3.3.2/FeatherTune_v3.3.2.zip`；`changelog` → 本 Fork `main/CHANGELOG.md`
- `tests/test_packaging.py` 同步断言；`README.md` 安装链接同步。
- 发新版时：同时升级 `Cargo.toml` / `module/module.prop` / `update.json` 的 version 与 versionCode（`build.py` 的 `check_version_sync` 会校验），重新 `python build.py` 并上传 Release 资产。

## 上游更新后的重新适配流程

```bash
# 1) 取回上游
git fetch upstream --tags
git log --oneline local-v3.3.2-compat..upstream/vX.Y.Z   # 看上游改了什么
# 2) 以新上游为基线开分支，重放本地补丁
git switch -c compat/vX.Y.Z upstream/vX.Y.Z
git cherry-pick local-v3.3.2-compat          # 或 git rebase --onto upstream/vX.Y.Z local-v3.3.2-compat compat/vX.Y.Z
# 若冲突：按下面“补丁锚点”处理，优先保留本地语义
# 3) 构建（WSL，需要 rustup stable + aarch64-unknown-linux-gnu + gcc-aarch64-linux-gnu）
source ~/.cargo/env
CARGO_TARGET_DIR=/root/ft-target bash tools/build_arm64.sh
# 4) 测试
CARGO_TARGET_DIR=/root/ft-target cargo test --locked        # 当前 20 项（含 4 项本地新增）
python3 -m unittest discover -s tests                        # 或 tests/run_tests_wsl.sh（需 x86 release 二进制）
python3 -c "from tools.build_info import verify; print(verify())"
# 5) 打包 zip 并发布
python3 build.py                                             # 生成 dist/FeatherTune_<ver>.zip
# 6) 部署到手机（保留 inode/权限/context）
adb push dist/FeatherTune_<ver>.zip ...                      # 或在 KernelSU 管理器刷入
# 手动替换单文件二进制：
adb shell "su -c 'sh /data/adb/modules/feather_tune/service.sh stop'"
adb shell "su -c 'cat /data/local/tmp/feather.new > /data/adb/modules/feather_tune/bin/feather && chmod 0755 /data/adb/modules/feather_tune/bin/feather && chcon u:object_r:system_file:s0 /data/adb/modules/feather_tune/bin/feather'"
adb shell "su -c 'sh /data/adb/modules/feather_tune/service.sh start'"
```

## 补丁锚点（按函数名/常量定位，行号会随上游漂移）
- `rust/cvchg.rs`：`CvChgState`、`release_session`、`reset_plug_session`、`rearm_active_forces`、`force_external_clear_active`、`force_reset_nodes`、`eval_timer_reset_need`、`TrEvalInput`、`PWR_GLITCH_*`、`pwr_glitch_eligible/detect/recovered/step`、`PwrGlitchGate`、`cvchg_tick` 中的毛刺 gate（必须在 FAILSAFE/CV_ONLY/PID/TimerReset 之前）、`fallback_to_ufcs` 条件。
- 已删三项涉及文件：`rust/cvchg.rs`、`rust/charge.rs`、`rust/adpf.rs`、`rust/state.rs`、`rust/cfg.rs`、`rust/policy.rs`、`rust/cmd.rs`、`rust/main.rs`、`module/etc/config.ini`、`module/customize.sh`、`module/webroot/app.js`、`module/webroot/index.html`。上游若重新加入这些代码，评估是否仍需删除。
- 更新链接：`module/module.prop`、`update.json`、`README.md`、`tests/test_packaging.py`。

## 真机验证清单（每次发版后）
1. 文件 sha256、`/proc/<daemon_pid>/exe` sha256 与构建产物一致；启动日志 `daemon start`、`cvchg.ko` 加载、`/dev/cvchg_ctl` 看门狗绑定正常。
2. 插原装 120W 充电器，从 ≤55% 充到 80% 以上，等待 AaTempSpoof 自动伪插拔（`tempspoof.log` 出现 `执行伪插拔 … MMI断充 2000ms`）。
3. `feather.log` 应出现 `检测到电源毛刺…` / `电源恢复…`，**不应**出现 `CV_UNLATCH`（毛刺窗口内）、`FAILSAFE vbat≥4550`、`TIMER_RESET (adapter_throttle)`、`协议切换 15 -> 11`、`交还原厂`；协议保持 UFCS，电流平滑恢复。
4. 拔枪后 `检测到拔线，释放全部强控与钩子`，状态 `plugged=0 / cvchg_phase=unplugged`。
5. 旧配置键 `cvchg_shell_inject` 等被忽略（`feather set ...` 返回 `unknown_key`）。
