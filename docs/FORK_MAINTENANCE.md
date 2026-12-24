# Fork 维护说明（AaTempSpoof 兼容版）

本仓库是 [mingzun09/FeatherTune](https://github.com/mingzun09/FeatherTune) 的个人 Fork，在上游 **v3.3.2**（`66e54ca`）基础上加入了与 **AaTempSpoof v16.0** 共存所需的本地补丁、重复功能删减与更新源替换。

- Fork：`https://github.com/fan2656226514fan/FeatherTune`
- 适配基线 tag：`local-v3.3.2-compat`（对应上游 `v3.3.2` + 本地补丁）
- 上游远端：`upstream = https://github.com/mingzun09/FeatherTune.git`

## 分支策略（`main` / `sched-only`）

- **`main`**：上游 v3.3.2 + 本地 `AaTempSpoof v16` 兼容补丁 + 内置多协议恒压控充（`cvchg.rs`/`chglog.rs`/`charge.rs`/`kmod/cvchg.c`），适用于单刷 FeatherTune 控充的组合；保持原样，不删除任何充电代码。
- **`sched-only`（调度版）**：自 `main`（`959cc72`）分出，**删除全部充电控制**（`cvchg.rs`、`chglog.rs`、`charge.rs`、`kmod/`、`module/bin/cvchg.ko`、`cvchg_*`/`charge_*`/`battery_cells` 配置键与 CLI/HTTP 路由、WebUI「充电」页与充电曲线/会话弹层），仅保留 ADPF 主调度、核心分配、场景策略、`tune`/诊断、`props`/`journal` 与只读 `power.rs`（`battery/{capacity,temp,status}`）。与 `AaTempSpoof v16`（温度伪装）+ `aapplle/op13-cvchg v2.4.0`（独立充电模块，自带 `cvchg.ko`）组合安装，互不写充电节点、互不加载内核钩子。
- 版本号与 `update.json`/更新源保持 `v3.3.2` / `30302` 并仍指向 `main`，普通用户在线更新不会误收到调度版；两个分支均不推送对方提交。
- 维护约定：`main` 上的上游同步与兼容补丁流程照旧；若要把上游修复合入 `sched-only`，用 `git rebase --onto sched-only` 或 cherry-pick 后删除新增的充电引用（`grep -rn -i "cvchg\|charge\|chglog\|votable\|UFCS\|PPS_CURR\|COOL_DOWN\|FV_MAX\|CHG_DISABLE\|ucomm\|oplus_chg\|充电\|kmod" rust module tools tests` 应只剩说明性文案/测试断言）；`build.py` 的 `check_version_sync` 仍要求 6 处版本一致，故修改版本需同步 `Cargo.toml`、`module/module.prop`、`update.json`、`rust/state.rs`、`module/customize.sh`、`module/webroot/index.html`。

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
- `CvChgState`：`pwr_glitch_active`、`pwr_glitch_until_ms`、`pwr_glitch_log_ms`、`pwr_prev_vbus_mv`、`pwr_prev_ibat_ma`、`pwr_last_glitch_ms`、`glitch_fallback_tried`、`tr_fallback_to_ufcs`（`release_session`/`reset_plug_session` 同步清零；`pwr_last_glitch_ms` 仅真实拔线/会话复位清零）。
- 纯函数：`pwr_glitch_eligible/detect/recovered/transient_sample/step`、`PwrGlitchGate`。
- **进入条件与保持条件分离（真机两轮实测后修正）**：`pwr_glitch_step(cv, now, s, can_enter, hard_unplug)`。
  - 进入条件（`can_enter = pwr_glitch_eligible(engaged, online, chgtype, tr_idle)`：engaged + online + chgtype∈{8,15} + tr_phase==Idle），**不再要求 `!discharging`**：`Sample.discharging` 只是 `ibat_raw>50` 的派生标志，伪插拔断充时 `ibat_raw` 变正/0 会被当成放电（真机 15:11:40 那次 vbus 仍 8746mV 未塌、只有 ibat 4995→93mA 骤降，旧条件漏判导致 CV_UNLATCH 复发）；触发由 `pwr_glitch_detect` 保证（上一拍 vbus≥7000→本拍≤6500，或 上一拍 ibat≥1200→本拍≤500，正常 CV 尾段缓慢降到几百 mA 不满足），真实拔枪（online=false / wired_online=false）仍在进入前排除；
  - 一旦 `active`（或处于宽限窗内），遇到 `!online` / `discharging==true`（断充期间 `ibat_raw` 变正/0）/ `chgtype==0`（协议重协商中）**不再清状态**：保持 `active=true` 并每拍续期 `until=now+9000` + 刷新 `pwr_last_glitch_ms`，不再因 `can_enter=false` 丢失宽限窗；
  - 只有 `hard_unplug`（`wired_online()==Some(false)`，或 `handle_unplug()` 的 `reset_plug_session`）才立即清空 `active/until`；
  - 恢复判定 `pwr_glitch_recovered(online, chgtype, vbus, ibat)`：`online && chgtype∈{8,15} && vbus≥7000 && ibat≥800` 才返回 `Recover`；电源未回来（vbus<7000 或 ibat<800）时协议号即使抖成 0/DCP(2)/SVOOC(14) 也保持 `active`；只有电源已回来且协议落定为非 UFCS/PPS（SVOOC 14 / QC2 11 等）才结束 `active` 并保留 9s 宽限窗，交协议分支处理。
- **断充瞬态不丢会话（`cvchg_tick`）+ 90s 毛刺后会话保持窗（第三轮实测后修正）**：
  - 真机 00:18:58 实测：第 3 次伪插拔恢复 27s 后才出现 `type=0`（延迟重协商）——已超出 9s 容错宽限窗，旧逻辑走了 `if !s.online → PROTO_LOST + release_session`，随后协议落 SVOOC 并回拉失败；新增常量 `PWR_GLITCH_HOLD_MS=90_000` 与纯函数 `pwr_glitch_hold_active(now, pwr_last_glitch_ms)`（`0` 视为无毛刺、恒 false，不影响正常场景）；tick 内 `post_glitch_hold = pwr_glitch_hold_active(now, pwr_last_glitch_ms)`，只保护 `!online`/`chgtype==0` 的会话保持，不冻结控制（`pwr_guard` 不变）；
  - `if !s.online` 分支（`wired_online()` 已先判真拔线）：若 `(pwr_guard.any() || post_glitch_hold) && engaged && tr_phase==Idle && !hard_unplug` → 保持 `engaged`/强控/钩子，`sync_kernel_hooks + update_phase_label + next_due=now+500ms` 并 return，**绝不 `release_session` / 不打 `PROTO_LOST`**；
  - 协议号瞬态掉 0：`sync_kernel_hooks` 之后，若 `((pwr_guard.any() || post_glitch_hold) && engaged && s.chgtype==0 && !hard_unplug)`（或毛刺活跃且电源未回来时协议号抖动成非 8/15）→ 保持会话等待 500ms 复查（不清 `last_chgtype` / 旧协议电流票，不当作「非 UFCS/PPS」交还原厂）；真拔线（`wired_online()==Some(false)`）仍立即 `handle_unplug`。
- **毛刺后 SVOOC(14) → UFCS 回拉**：
  - 常量 `GLITCH_FALLBACK_WINDOW_MS=120_000`、`GLITCH_FALLBACK_MAX_TRIES=2`、`GLITCH_FALLBACK_PULSE_MS=4_000`、`GLITCH_FALLBACK_RENEGO_WAIT_MS=15_000`；纯函数 `glitch_fallback_wanted()`（候选：曾是 UFCS 会话 + 120s 内有毛刺 + 次数未用尽 + timer_reset/ufcs 开关）、`glitch_fallback_allowed()`（候选 + 安全门禁：温度 ≤42℃、SOC<80、vbat<setpoint-50、亮屏静默、冷却 20s、无高温/PLC/failsafe/done_full/drop 上限）；
  - `cvchg_tick` 第 7 节：`chgtype==14` 且 `glitch_fallback_allowed` → `glitch_fallback_tried += 1`、`fallback_since_ms=now`，保持 `engaged` 不释放，调用 `start_timer_reset("glitch_fallback_to_ufcs", ...)`；`glitch_fallback_wanted` 但冷却/安全门禁暂未满足 → 500ms 轮询等待、不立刻交还原厂；次数用尽或超 120s 窗 → 按原逻辑 `release_session` 交还原厂 SVOOC（已知降级：原厂 SVOOC 会自行升流，约需 20–40s）；
  - `start_timer_reset` 对 `fallback_to_ufcs` / `glitch_fallback_to_ufcs` 置 `tr_fallback_to_ufcs=true`：显式 `set_disable_node("UFCS_DISABLE", false)` / `set_disable_node("PPS_DISABLE", false)` 确保 UFCS/PPS 未禁用，并无条件临时 `VOOC_DISABLE=1`；`glitch_fallback_to_ufcs` 的 `mmi=0` 断充脉冲加长 2s→4s（真机 2s 脉冲 + 12s 等待仍停在 5.1V 协商中，时间不够且过早恢复 VOOC 让 SVOOC 抢回）；`step_timer_reset` WaitRenego 仅在非 fallback 用途下遇 `chgtype==14` 立即 done，fallback 用途等待 15s（普通 Timer Reset 仍 12s）内重协商回 UFCS/PPS（`renego_ok`），超时打日志并恢复 `VOOC_DISABLE`。
- `cvchg_tick` 门控集成（在 FAILSAFE/CV_ONLY/PID/TimerReset 判定之前）：
  - 毛刺活跃期：冻结 `compute_cap`、`update_cv_only`、FAILSAFE、PID/HARD_RED/EMERG/`write_current`、Timer Reset、peak/tr_eval，500ms 快速复查；
  - 恢复：重置 PID 积分/误差与 failsafe 计数，保持 `cv_only` 与原 `target_current`；
  - 恢复后 9s 宽限窗：仍冻结 `update_cv_only`/FAILSAFE 块/Timer Reset/peak/BUS_DROP/满充终止/`compute_cap`，允许 PID 降流与 HARD_RED/EMERG 收敛；到期恢复原逻辑。
- 单测：`pwr_glitch_state_machine_enters_holds_recovers_and_expires_grace`、`pwr_glitch_ignores_real_unplug_non_managed_and_normal_cv_tail`、`pwr_glitch_grace_suppresses_unlatch_failsafe_and_timer_reset_until_expiry`、`pwr_glitch_keeps_state_across_offline_discharging_and_type0_transient`、`pwr_glitch_enters_on_ibat_collapse_even_when_discharging_flag_set`、`pwr_glitch_post_hold_window_lasts_90s_after_glitch`、`glitch_fallback_gate_requires_recent_glitch_for_svooc_only`；端到端 `tests/test_cvchg_regressions.py::test_23_glitch_offline_transient_keeps_session_and_svoc_fallback`（4s 脉冲回拉）、`test_24_delayed_proto_lost_within_post_glitch_hold_keeps_session`（宽限过期后 90s 保持窗内 `!online`/`type=0` 不丢会话）。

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
CARGO_TARGET_DIR=/root/ft-target cargo test --locked        # 当前 24 项（含 9 项本地新增）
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
- `rust/cvchg.rs`：`CvChgState`、`release_session`、`reset_plug_session`、`rearm_active_forces`、`force_external_clear_active`、`force_reset_nodes`、`eval_timer_reset_need`、`TrEvalInput`、`PWR_GLITCH_*`、`GLITCH_FALLBACK_*`、`pwr_glitch_eligible/detect/recovered/transient_sample/step`、`PwrGlitchGate`、`GlitchFallbackInput`、`glitch_fallback_wanted/allowed`、`start_timer_reset`/`step_timer_reset` 的 `tr_fallback_to_ufcs` 分支、`cvchg_tick` 中的毛刺 gate（必须在 FAILSAFE/CV_ONLY/PID/TimerReset 之前）、`!s.online` 分支的毛刺瞬态等待、`chgtype==0` 瞬态等待、第 7 节 SVOOC 毛刺回拉、`fallback_to_ufcs` 条件。
- 已删三项涉及文件：`rust/cvchg.rs`、`rust/charge.rs`、`rust/adpf.rs`、`rust/state.rs`、`rust/cfg.rs`、`rust/policy.rs`、`rust/cmd.rs`、`rust/main.rs`、`module/etc/config.ini`、`module/customize.sh`、`module/webroot/app.js`、`module/webroot/index.html`。上游若重新加入这些代码，评估是否仍需删除。
- 更新链接：`module/module.prop`、`update.json`、`README.md`、`tests/test_packaging.py`。

## 真机验证清单（每次发版后）
1. 文件 sha256、`/proc/<daemon_pid>/exe` sha256 与构建产物一致；启动日志 `daemon start`、`cvchg.ko` 加载、`/dev/cvchg_ctl` 看门狗绑定正常。
2. 插原装 120W 充电器，从 ≤55% 充到 80% 以上，等待 AaTempSpoof 自动伪插拔（`tempspoof.log` 出现 `执行伪插拔 … MMI断充 2000ms`）。
3. `feather.log` 应出现 `检测到电源毛刺…` / `电源恢复…`（CC 与 CV 段均应出现，且不应出现 `PROTO_LOST`，包括恢复后 90s 内延迟出现的 `type=0` 瞬态），**不应**出现 `CV_UNLATCH`（毛刺窗口内）、`FAILSAFE vbat≥4550`、`TIMER_RESET (adapter_throttle)`、`协议切换 15 -> 11`、`交还原厂`；协议保持 UFCS，电流平滑恢复。若重协商意外落到 `SVOOC(14)`，应看到 `毛刺后协议落到 SVOOC(14)，第 1/2 次受控重握手拉回 UFCS`（4s mmi 脉冲 + VOOC_DISABLE=1 + WaitRenego 最长 15s），脉冲后协议回到 UFCS 且 `VOOC_DISABLE` 恢复 0；最多 2 次失败后交还原厂 SVOOC（已知降级，约 20–40s 恢复原厂快充）。
4. 拔枪后 `检测到拔线，释放全部强控与钩子`，状态 `plugged=0 / cvchg_phase=unplugged`。
5. 旧配置键 `cvchg_shell_inject` 等被忽略（`feather set ...` 返回 `unknown_key`）。


## 真机实测记录

### 2026-12-24 · v3.3.2 本地补丁最终版（`0e6f7bbc…`）通过
- 环境：PLK110 / ColorOS 17 / KernelSU，AaTempSpoof v16.0（`cb.txt=2`、`dl=80`、`sj=180`、温度伪装 36.0℃、热控配置覆盖开启）。
- 两段测试：8%→56%（00:09–00:21）、56%→99%（00:32–00:47），原装 120W 充电器。
- 通过项：起充 UFCS 满流 10.5A；每次自动伪插拔均 `检测到电源毛刺` → `电源恢复 … 宽限 9s`，电流 14–55s 平滑恢复；全程无 `CV_UNLATCH`（毛刺/宽限期）/`FAILSAFE`/`TIMER_RESET(adapter_throttle)`/`PROTO_LOST`/掉 QC2 或 SVOOC；`tr_count=0`、`drops=0`、协议保持 UFCS；模块读数 ≥80% 后停止触发；拔枪干净释放。
- 历史修复轨迹：v1（外部复位容错）→ 删减三项 → 毛刺容错首版 → A/B（进入条件、保持/续期、断充不丢会话、SVOOC 回拉）→ 毛刺进入条件放宽（去掉 `!discharging` 门槛）→ 90s 会话保持窗 + SVOOC 回拉时序改进（4s 脉冲/15s 等待/显式协议票）。
- 已知遗留：高 SOC（~73%）直接插枪起步偶发数次 `FAILSAFE↔CV_UNLATCH` 自收敛震荡（与伪插拔无关，未修）；SVOOC 回拉本轮未触发。
