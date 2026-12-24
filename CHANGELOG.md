# 变更说明

版本更新、修复和行为变化集中记录于此。安装与日常操作见[使用说明](docs/USAGE.md)，ADPF 主调度设计见 [ADPF_v3.md](docs/ADPF_v3.md)，v2 重构依据见 [REFACTOR_v2.md](docs/REFACTOR_v2.md)。

## sched-only 调度版分支（2026-12-24）

基于 `main`（v3.3.2 + 本地兼容补丁 `959cc72`）新建 `sched-only` 分支：**彻底移除全部充电控制，仅保留调度能力**，供与 `AaTempSpoof v16`（温度伪装）+ 独立充电模块 `aapplle/op13-cvchg v2.4.0` 组合使用。版本号保持 `v3.3.2` / `30302` 不变。

- **删除充电内核模块与构建链**：移除 `kmod/cvchg.c`、`kmod/op15_6.12.symvers`、`module/bin/cvchg.ko`、`tools/build_ko.sh`、`tools/verify_ko.py`、`docs/CVCHG_OP15.md`；`build.py` 源码包不再收录 `kmod/` 与 `.ko` 校验；`tools/build_info.py` 去掉 kmod 摘要字段；`tools/validate_release.sh` 去掉 cvchg 回归；`module/uninstall.sh` 去掉 `rmmod cvchg`。
- **删除 Rust 充电模块**：移除 `rust/cvchg.rs`、`rust/chglog.rs`、`rust/charge.rs`（约 5,700 行），新增只读 `rust/power.rs`（仅 `battery/{capacity,temp,status}`，供 ADPF 热裕量与场景判定）；`main.rs`/`state.rs`/`cfg.rs`/`cmd.rs`/`net.rs`/`policy.rs`/`adpf.rs`/`journal.rs` 同步清理状态字段、配置键、CLI/HTTP 路由与调用，删去仅被充电代码使用的死代码；`restore_all` 不再调用 `cvchg_restore_all` 与 `CHG_DISABLE` 特判。
- **CLI/HTTP 接口变更**：移除 `charge` / `chglog` / `power` 命令与 `/charge`、`/chglog*`、`/power` 路由（带令牌返回 404），`status` 去掉 `chg_*`/`plugged`/`charging`/`cells`/`chglog_*`/`cvchg_*` 键；`config.ini` 旧键（`cvchg_*`/`charge_*`/`battery_cells`）静默忽略，`set` 返回 `err=unknown_key`。
- **WebUI 去充电**：删除「充电」tab（充电 Hero、120Hz 曲线画布、恒压闭环开关、历史会话/删除弹层、充电云胶囊、充电读数卡）与「充电期安全还原」分流，导航缩为「概览 / 调度 / 应用 / 设置」4 栏；概览电量/温度卡片改为纯只读；`app.js` 删除全部 `chg*`/`cvchg*`/`cvt*` 逻辑与 `MOCK_STATE` 充电键。
- **模块元信息与脚本**：`module/module.prop` 名称改为「羽量调校 · FeatherTune（调度版）」并重写 description，`id`/版本/`updateJson` 保持不变；`module/etc/config.ini` 删除充电采样与 `cvchg_*` 配置段；`module/customize.sh` 去掉 `cvchg.ko` 权限处理与 cvchg 配置补全，安装提示注明调度版；`module/etc/build-info.json` 重新生成（无 kmod 字段）。
- **保留**：ADPF 主调度、核心分配双引擎、场景策略、`tune`/诊断（`doctor` 仍在 `battery=...` 行输出只读电量/温度/状态）、`props`/`journal`、`hmbird`/`topo`/`fg`/`event`/`uevent`（电源事件唤醒）/`icon`。
- **回归**：删除 `tests/test_cvchg_regressions.py`；调整 `tests/run_tests_wsl.sh` 第 12 节为断言旧键被拒绝、`charge`/`chglog`/`power` 返回 `unknown_cmd`、充电限流节点不被触碰；调整 `tests/test_web_bridge.py`（移除 `/charge`、`/chglog*` 鉴权/遍历用例，改为 404 断言；WebUI 回归改为 4 栏导航与减重后的概览/还原弹层）。`cargo test --locked` 8/8 通过（原 24 项中 16 项为已删除的 cvchg 单测），`python3 -m unittest discover -s tests` 64/64 通过（不含依赖 WSL `zip` 的图标抠取断言）；AArch64 静态 ELF 重新构建并打包 `dist/FeatherTune_v3.3.2.zip`（无 `bin/cvchg.ko`）。

## 真机实测通过 · 2026-12-24


- **测试环境**：一加 15 PLK110（ColorOS 17 / GKI 6.12.69）、KernelSU、AaTempSpoof v16.0（`cb.txt=2 / dl=80 / sj=180`，温度伪装 36.0℃、热控配置覆盖开启）、FeatherTune 本地补丁最终版 `module/bin/feather` sha256 `0e6f7bbc4e70949fad7c2c7fa34eebb63b3ce84e9b92df58dc154ae3020503ba`（2,115,680 B）。
- **测试过程**：超低电量 8% → 56%（第三轮，00:09–00:21）与 56% → 99%（第四轮，00:32–00:47），原装 120W 充电器，触发多次 AaTempSpoof 自动伪插拔。
- **结果：通过**
  - 起充 `ENGAGE type=15(UFCS) cap=10900mA`，低电量满流 10.5A；
  - 每次伪插拔均记录 `检测到电源毛刺(断充/重协商瞬态)` → `电源恢复 … 保持原目标 …mA，容错宽限 9s`；断充 2s 后 14–55s 平滑回到断充前电流水平；
  - **无** `CV_UNLATCH`（毛刺/宽限期）、**无** `FAILSAFE`、**无** `TIMER_RESET(adapter_throttle)`、**无** `PROTO_LOST`（含恢复后 90s 迟发瞬态，90s 会话保持窗生效）、**无** 掉 QC2/SVOOC；全程 `cvchg_proto=UFCS`、`cvchg_tr_count=0`、`cvchg_drops=0`；
  - 模块读数 ≥80%（系统约 84–85%）后自动伪插拔按截止逻辑停止；拔枪 `检测到拔线，释放全部强控与钩子` 干净释放；
  - 外部复位日志新文案 `检测到外部复位 COOL_DOWN 强控 … (连续 N 次)` 30s 限频正常。
- **已知遗留**：73% 等高 SOC 直接插枪起步时偶发数次 `FAILSAFE ↔ CV_UNLATCH` 自收敛震荡（与伪插拔无关，既有起步过冲问题，未修）；SVOOC→UFCS 回拉改进（4s 脉冲/15s 等待/显式协议票）保留作兜底，本轮未落到 SVOOC 故未实战触发。

## v3.3.2 本地补丁 · 与 AaTempSpoof 共存（2026-12-23）

基于 v3.3.2（66e54ca）的本地定制补丁，未改版本号：

- **规避外部温度伪装模块周期性清零 UFCS_CURR 强控的冲突**（`rust/cvchg.rs`）：
  - `rearm_active_forces()` 新增外部清零追踪（`force_external_clear_ms` / `force_clear_streak` / `force_clear_log_ms`）：活跃期巡检 5s→2s，日志每 30s 限频一条，补票动作不变；
  - `eval_timer_reset_need()` 新增 `force_external_clear_ms`：最近 45s 内检测到外部清零时抑制依赖电流凹陷的 `adapter_throttle` / `cap_collapse_recover` / `post_thermal_recover` / `peak_burst_hold` 误判（`timeout180m` 保留）；
  - `fallback_to_ufcs` 重试放宽：最多 3 次、冷却 30s→20s、定时器重置冷却 120s→60s。
  - **电源毛刺容错（自动伪插拔断充瞬态）**：`cvchg_tick` 靠前新增毛刺状态机（`pwr_glitch_active/until_ms/log_ms/prev_vbus_mv/prev_ibat_ma`）。进入条件为 `engaged + online + chgtype∈{8,15} + tr_phase==Idle`（**不要求 `!discharging`**：`discharging` 只是 `ibat_raw>50` 的派生标志，断充时 `ibat_raw` 变正/0 会被误当放电；15:11:40 真机 vbus 仍 8746mV、仅 ibat 4995→93mA 骤降即靠此进入），且上一拍 vbus≥7.0V→本拍≤6.5V 或 上一拍 ibat≥1200mA→本拍≤500mA（正常 CV 尾段缓慢降流不误判）。冻结功率上限重算、CV_ONLY（防 vbat 瞬降误解锁 CV_UNLATCH）、FAILSAFE 计数与压制、Timer Reset / peak / BUS_DROP / 满充终止与 PID/温度外环/HARD_RED/EMERG 输出，保持断充前 `cv_only` 与 `target_current` 不变，500ms 快速复查；vbus 回到 ≥7.0V 且 ibat ≥800mA 后进入 9s 恢复宽限窗，重置 PID 积分/微分与 FAILSAFE 计数，宽限内仍抑制 CV_UNLATCH/FAILSAFE/Timer Reset 等但放行 PID/HARD_RED/EMERG 的安全降流；宽限到期后一切恢复正常。真实拔枪/协议掉线/TimerReset 中不进入毛刺。
  - **毛刺状态机抗断充瞬态抖动 + 断充不丢会话 + SVOOC 回拉**：`pwr_glitch_step(can_enter, hard_unplug)` 将「进入条件」与「毛刺保持」分离——一旦 active 或处于宽限窗，遇到 `!online`/`discharging`/`chgtype==0` 保持 active 并续期，仅 `wired_online()==false` 真拔线才清空；恢复必须 `online && chgtype∈{8,15} && vbus≥7000 && ibat≥800`；`!s.online` 分支与 `chgtype==0` 分支在毛刺/宽限窗内保持 `engaged` 与强控不 `release_session`/不打 `PROTO_LOST`，500ms 复查；新增 `glitch_fallback_wanted/allowed`（120s 毛刺窗、最多 2 次、20s 冷却与温度/SOC/电压/亮屏安全门禁）：毛刺后协商落到 SVOOC(14) 时以 `VOOC_DISABLE` + `mmi=0` 脉冲回拉 UFCS（`tr_fallback_to_ufcs` 让 `WaitRenego` 不把 SVOOC 当立即失败），失败冷却重试，次数用尽/超窗即放手交还原厂 SVOOC。**第三轮真机修正**：`PWR_GLITCH_HOLD_MS=90_000` 毛刺后会话保持窗——最近一次毛刺后 90s 内（即使 9s 宽限已过期）遇 `!online`（非真拔线）或 `chgtype==0` 仍保持 `engaged`、不 `release_session`/不打 `PROTO_LOST`（实测第 3 次伪插拔恢复 27s 后出现延迟 `type=0`）；SVOOC 回拉脉冲加长 `mmi=0` 2s→4s（`GLITCH_FALLBACK_PULSE_MS`）、WaitRenego 等待 12s→15s（`GLITCH_FALLBACK_RENEGO_WAIT_MS`）、回拉前显式清 `UFCS_DISABLE`/`PPS_DISABLE` 并无条件临时 `VOOC_DISABLE=1`。
  - `rearm_active_forces()` 日志改为列出实际被复位的节点名：`cvchg: 检测到外部复位 COOL_DOWN 强控，重新补票 target=…mA (连续 N 次)`（实测被反复复位的是 `COOL_DOWN/force_active`；三节点仍全部必检并补票）。
- **移除 3 项与 AaTempSpoof 重叠/冲突的边缘功能**：
  - `cvchg_shell_inject` / `cvchg_shell_val` 壳温注入（`rust/cvchg.rs`、`rust/adpf.rs` 的跳过分支、WebUI、`config.ini`、`customize.sh`）；
  - `charge_ctrl` 兼容充电限流及其 `charge_knee_soc` / `charge_temp_wall` / `charge_resume_temp` / `charge_curve`（`rust/charge.rs` 仅保留只读采样与电源状态；`main.rs` / `policy.rs` / `cmd.rs` / WebUI / `config.ini` 同步清理）；
  - `cvchg_bypass_buck`（`PLC_FORCE_BUCK` 强制 Buck 投票；保留 `plc_bypass_active()` 旁路让渡检测）。
  - 旧配置残留键在 `config.ini` 中会被静默忽略，`set` 返回 `err=unknown_key`。
- **回归**：`rust/cvchg.rs` 新增外部清零抑制、毛刺状态机/门控/复位节点文案、断充瞬态保持、discharging=true 下 ibat 骤降进入、90s 毛刺后保持窗、SVOOC 回拉门禁等单测（共 16 项 cvchg 单测，整套 `cargo test` 24 项）；`tests/test_cvchg_regressions.py` 新增端到端 `test_23_glitch_offline_transient_keeps_session_and_svoc_fallback`（4s 脉冲回拉）与 `test_24_delayed_proto_lost_within_post_glitch_hold_keeps_session`（宽限过期后保持窗内 `!online`/`type=0` 不丢会话）；`tests/test_policy_regressions.py` / `tests/test_cvchg_regressions.py` / `tests/run_tests_wsl.sh` 移除旧限流与壳温注入用例，改为断言旧键被拒绝且不写节点。

## v3.3.2 · 2026-12-21

基于一加 15（ColorOS 17）实机 `/proc/oplus_freqreq_monitor/fqm_dump` 采样与 `oplus_bsp_game_opt.ko` 静态反汇编，新增 **只读 `freq_qos` 限频归因诊断** 与 **3 项默认关闭的 OPLUS 原厂内核按场景协同选项**（全部严格 Fail-Closed 记入 `.restore.journal`，切场景/息屏/停用/卸载/`SIGKILL` 崩溃均 100% 原子还原，非一加机型静默跳过）：

- **P0 · 只读内核限频归因诊断（零常驻开销）**（[`rust/tune.rs`](rust/tune.rs)、[`rust/cmd.rs`](rust/cmd.rs)）：
  - `feather doctor` 与 WebUI「环境诊断」按需解析 `/proc/oplus_freqreq_monitor/fqm_dump`、`/sys/kernel/msm_performance/parameters/cpu_max_freq`、`cpufreq_bouncing` 与 `/proc/game_opt/game_pid`，直接按集群定位当前实际限频发起者（如 `URCC/msm_performance`、`cpufreq_bouncing`、`thermal_cdev`、`scmi_limit`、`game_opt` 或 `sysfs(...)`）。
- **P1 · `cpufreq_bouncing` 场景感知协同（`bouncing_guard=0/1`，默认关闭）**（[`rust/tune.rs`](rust/tune.rs)、[`rust/policy.rs`](rust/policy.rs)）：
  - 日常/省电/熄屏及游戏 `official` 风驰档始终保留原厂 `cpufreq_bouncing` 50ms 瞬时抑峰；仅在用户开启开关并切至 `perf`（满速）或 `game_mode=adpf/aggressive` 时暂设 `/sys/module/cpufreq_bouncing/parameters/enable=0` 防重负载掉频，退出/息屏即刻还原原值（绝不触碰任何温控节点）。
- **P2 · 非风驰游戏档与核心分配可选内核协同（默认关闭）**（[`rust/tune.rs`](rust/tune.rs)、[`rust/policy.rs`](rust/policy.rs)、[`rust/corealloc.rs`](rust/corealloc.rs)）：
  - `game_opt_unlimit=0/1`：仅在 `game_mode=adpf/aggressive` 期间暂设 `/proc/game_opt/disable_cpufreq_limit=1`（反汇编确认仅清零 `game_opt` 自身限频，不碰温控与 URCC），退出写回 `0` 触发内核 `__freq_qos_request_restore`；
  - `core_alloc_skip_self=0/1`：仅在核心分配已持有游戏线程租约期间启用 `/proc/game_opt/skip_gameself_setaffinity=1`（反汇编 `sched_setaffinity_early_hook` 确认仅拦截游戏进程自身覆写亲和性，外部 root 守护完全放行），退出/清空租约立即还原。
- **WebUI、配置迁移与回归验证**：[`module/webroot/index.html`](module/webroot/index.html) / [`app.js`](module/webroot/app.js)「调度」页新增 3 项开关与实时节点存在/激活回显；[`module/customize.sh`](module/customize.sh) 无损补全缺失配置键；[`rust/tune.rs`](rust/tune.rs) 新增 `fqm_dump` 解析单元测试，[`tests/test_policy_regressions.py`](tests/test_policy_regressions.py)（第 20 项）、[`tests/test_corealloc_regressions.py`](tests/test_corealloc_regressions.py)（第 9 项）与 [`tests/test_web_bridge.py`](tests/test_web_bridge.py)（第 13 项）新增完整端到端与崩溃恢复回归。

## v3.3.1 · 2026-12-20

新增**可选游戏/日常核心分配一键预设模板**与 **FD LRU 零重开低开销 `/proc` 采样优化**（默认零侵入、100% 可还原）：

- **FD LRU 有界句柄缓存零重开采样**（[`rust/util.rs`](rust/util.rs)、[`rust/adpf.rs`](rust/adpf.rs)、[`rust/corealloc.rs`](rust/corealloc.rs)）：
  - 新增 `FdLru`（`open(O_RDONLY|O_CLOEXEC)` + `pread(fd, buf, len, 0)`），分别以 `cap=96`（ADPF）与 `cap=520`（核心分配，完整覆盖 `MAX_SCAN_TIDS=256` 双文件且总量安全低于 `RLIMIT_NOFILE`）复用高频 `/proc/<pid>/task/<tid>/{stat,schedstat,comm}` 与 `/proc/stat` 句柄，单行采样由 `openat+fstat+read+read+close` 降至单次 `pread`，显著削减高频热路径系统调用与 dentry 查找开销；
  - 具备 `EMFILE`/`ENFILE` 自动缩容退让、死线程读取失败即刻 `close` 剔除、切前台/停用/还原/崩溃回放/`Drop` 全量 `close_all()` 零泄漏保护；`feather adpf` / `feather corealloc status` 遥测新增 `fd_lru=hits/misses(open)` 观测项。
- **可选游戏/日常核心分配一键预设模板**（[`rust/corealloc.rs`](rust/corealloc.rs)、[`rust/cmd.rs`](rust/cmd.rs)、[`rust/net.rs`](rust/net.rs)、[`module/webroot/`](module/webroot/)）：
  - 内置 8 组经 SM8850 与主流游戏引擎验证的可选模板（`unity_dual`、`unity_single`、`ue_game`、`ue_render`、`ue_rhi`、`ue_game_rhi`、`anon_top2`、`daily_eco`）及一键 `clear` 清空规则，100% 按需点选生效（默认不写入任何规则，风驰游戏仍保持原厂让渡）；
  - 新增 `corealloc presets` / `corealloc preset <pkg> <id|clear>` CLI 与强鉴权 HTTP 接口（`/corealloc/presets`、`/corealloc/preset`），并在 `corealloc app <pkg>` 中返回包名推荐标识 `suggested=` 与当前命中预设 `preset=`；
  - WebUI 单应用弹层新增零 `innerHTML` 预设芯片栏，自动标星推荐引擎预设并支持一键套用与清空。
- **回归验证**：[`rust/util.rs`](rust/util.rs) 与 [`rust/corealloc.rs`](rust/corealloc.rs) 新增单元测试，[`tests/test_corealloc_regressions.py`](tests/test_corealloc_regressions.py) 新增第 8 项预设与 FD LRU 回归、[`tests/test_adpf_regressions.py`](tests/test_adpf_regressions.py) 新增第 15 项 ADPF FD LRU 零泄漏回归、[`tests/test_web_bridge.py`](tests/test_web_bridge.py) 新增第 12 项预设 UI 回归。

## v3.3.0 · 2026-12-20

新增面向 Android 15–17 的**三层核心分配双引擎（Core Allocation）**，并整合一加 15 **UFCS 120W 峰值充电极速爬坡与短时维持优化**：

- **核心分配双引擎（默认关闭，零侵入、100% 可还原）**（[`rust/corealloc.rs`](rust/corealloc.rs)、[`module/etc/corealloc.conf`](module/etc/corealloc.conf)）：
  - **三层统一规则引擎**（`corealloc.conf` `inotify` 热重载，兼容语义核名 `prime/hp-core`、`prime1/2`、`perf/p-core`、`mid`、`low/e-core`、`bg`、`all` 与数字范围）：
    - **层 1（静态规则）**：包级兜底 `pkg=perf` + 线程级多分支通配 `pkg{RenderThread|UIThread}=prime`（多条命中按位 OR 合并）；
    - **层 2（动态 Top-N）**：`pkg{top1:Thread-}=prime1` / `pkg{top2:Thread-}=prime1|prime2` 实时揪出匿名重负载线程（专治国产游戏 `Thread-xxxx`）分置独立大核；
    - **层 3（单应用 Auto 负载分配）**：`pkg=auto` / `pkg=auto(5:low|25:perf|60:prime)`，采用 6 秒时间加权滑窗、核容量归一化、自身负载扣除、连续 2 轮确认 + 8 秒迁移驻留防抖，自动豁免音频/IPC 线程；
  - **隔离 `cpuset` + 双基线 Fail-Closed 租约 + `core_ctl` 停核避让**：
    - 非风驰场景采用隔离 `/dev/cpuset/feathertune/<mask>` + `sched_setaffinity` 双写（提供 `core_alloc_cpuset` 开关可随时平滑退回纯亲和），写入前自动过滤离线核与高通 `core_ctl_isolated` 停放核；
    - 严禁触碰 RT (`SCHED_FIFO`/`SCHED_RR`) 与 `SCHED_DEADLINE` 线程；首次接管前将 `(pid, tid, starttime, orig_aff, orig_cpuset)` 写入 `$DATA/.corealloc.journal`（防子线程继承受控目录污染基线），切出前台/关闭/还原/崩溃后 `journal-restore` 原子迁回原 Android cgroup 并清理空目录；
    - 切前台后在 `0s / 1.5s / 5s` 零 eBPF 增量补扫捕获 `prctl(PR_SET_NAME)` 晚改名线程；
  - **一加风驰（`hmbird_II`）智能协同**：`game_mode=official` 下默认自动让渡给官方风驰（`core_alloc_game_yield=1`），避免拆解官方绑核；对显式配置了独立规则的游戏自动切换 `hmbird` 后端（单核走 `prefer_cpu+affinity`，多核走 `prefer_cluster`）；
  - **WebUI 全链路融入**（[`module/webroot/`](module/webroot/)）：「调度」页新增核心分配控制卡片、「应用」页单应用弹层新增 5 档核心分配选择器与 `corealloc.conf` 规则增删编辑器、「设置」页新增核心分配遥测入口；所有 `/corealloc*` 接口强制 `X-Feather-Token` 鉴权。
- **UFCS 120W 安全峰值充电优化与诚实功率遥测**（[`rust/cvchg.rs`](rust/cvchg.rs)、[`rust/charge.rs`](rust/charge.rs)、[`rust/cmd.rs`](rust/cmd.rs)）：

- **UFCS 电压×温度×双芯压差感知极速爬坡（默认生效，零额外弹窗）**（[`rust/cvchg.rs`](rust/cvchg.rs)）：
  - 根治原版 46–47 秒慢爬坡错过 120W 适配器前 30 秒 `10.9A` 峰值窗口的问题：`ENGAGE` 阶段按电压裕量、温度与双芯压差（新增 `vbat_min_mv` 监测，`diff < 60mV`）分层起步（`80% / 60% / 40%`），并在 `vbat < eff.warn` 时移除 `85%` 粗步进断崖、切换 `500ms` 爬坡节拍，~1.5 秒锁满 `10900mA`（物理斜率由内核 `oplus_ufcs_current_work` `+200mA/200ms` 平滑约束），近恒压段自动退回原精细 `+1%` / 半频保护；
  - **修复 `TIMER_RESET` 后高电量过冲撞 `4548mV HARD_RED` 的实机缺陷**：`WaitRenego` 结束瞬间按当前电量、电压裕量与双芯均衡状态计算安全重入电流（高 SOC `>=72%` 收敛至 `(pre_ibat + 800).min(60% cap)`）并立即补票，消除 5 秒空窗与盲目写回 `10900mA` 过冲。
- **可选「120W 峰值短时维持」(`cvchg_peak_boost=0/1`，默认关闭)**（[`rust/cvchg.rs`](rust/cvchg.rs)、[`rust/state.rs`](rust/state.rs)、[`rust/cfg.rs`](rust/cfg.rs)、[`module/webroot/`](module/webroot/)）：
  - 13 道刚性门禁全通过时才允许在低电量期续接 120W 30 秒峰值窗口：仅 120W 级 UFCS（`cap >= 10000mA`）、**仅熄屏且静默 ≥15s（零亮屏弹窗）**、`<=41.5℃` 且低于温控目标 `>=3℃`、`SOC < 60%`、单芯 `<4.39V`、双芯压差 `<60mV`、无温控降流、每轮插线限 **3 次**；重协商后 18s 核验是否恢复 `>=9800mA`，适配器过热未达满载即单次熔断收束至稳态档；
  - 充电曲线新增 `PEAK_HOLD` 事件标记并计入重协商统计。
- **诚实功率遥测与 WebUI 充电页更新**（[`rust/charge.rs`](rust/charge.rs)、[`rust/cmd.rs`](rust/cmd.rs)、[`module/webroot/`](module/webroot/)）：
  - 新增 `chg_in_w`（USB 端口输入功率，带能量守恒校验：1:1 直充期若 `wired_ibus_ma` 仅计量 buck 支路则不输出失真值）、`cvchg_vbat_diff_mv`（双芯压差）与 `cvchg_peak_active`（满载冲刺态），全部纳入 `volatile()` 免高频刷盘；
  - WebUI「充电」页新增「120W 峰值短时维持」独立开关，透明同时展示电池包实充功率与端口输入功率（绝不虚标 120W）。
- **回归验证**：[`rust/cvchg.rs`](rust/cvchg.rs) 新增 3 项单元测试，[`tests/test_cvchg_regressions.py`](tests/test_cvchg_regressions.py) 新增第 21–22 项 120W 极速爬坡、端口输入功率与双芯压差保护回归，[`tests/test_web_bridge.py`](tests/test_web_bridge.py) 新增第 10 项 WebUI 渲染回归。

## v3.2.0 · 2026-12-17

面向全项目完成 4 路并行深度审计与架构加固，覆盖内核模块安全边界、两线程零阻塞解耦、ADPF 与快充高危缺陷修复、WebUI 竞态消除与冗余清理：

- **内核模块 `cvchg.ko` 安全边界与按需注册重构**（[`kmod/cvchg.c`](kmod/cvchg.c)、[`tools/verify_ko.py`](tools/verify_ko.py)）：
  - **全量容错访存**：全部跨模块内存读取统一经 `copy_from_kernel_nofault()` 执行，彻底杜绝驱动热卸载或地址偏移异常时的内核 Oops；
  - **进程保活看门狗 `/dev/cvchg_ctl`**：新增 `miscdevice` 看门狗，守护进程加载模块后持有 fd，若守护被 `SIGKILL` / OOM 强杀，内核 `.release()` 回调原子归零全部 4 处钩子并还原改写内存；
  - **Hook B (`full_hook`) 按需动态注册**：仅当 `full_hook=1` 时才 `register_kprobe(&vote_kp)`，默认关闭态零热路径 `BRK` 陷阱开销；
  - **内核原语与 6 道离线门禁**：改用标准 `DEFINE_SPINLOCK`/`DEFINE_MUTEX` 与 `atomic_t cvchg_exiting`，移除 7 个未用 sysfs 调试参数与死符号；`verify_ko.py` 扩展至 6 道门禁（新增 Dynamic SCS `.init.eh_frame` + `.rela.init.eh_frame` 与 `cvchg_ctl_fops` 严格 kCFI 哈希 `0x9829071d` 校验）。
- **守护进程两线程解耦与核心调度高危修复**（[`rust/net.rs`](rust/net.rs)、[`rust/icon.rs`](rust/icon.rs)、[`rust/adpf.rs`](rust/adpf.rs)、[`rust/main.rs`](rust/main.rs)）：
  - **两线程解耦架构**：将 HTTP/UNIX 控制面拆入独立 `feather-srv` 监听线程与有界工作池（`MAX_WORKERS=8`），以不可变 `ServerCtx` + `mpsc::SyncSender` + `wake_pipe` 与主循环通信，静态文件、`/rules`、`/log`、`/icon`、`pm list` 与 Slowloris 慢连接不再阻塞核心调度/快充控制环；
  - **图标提取重构**：[`rust/icon.rs`](rust/icon.rs) 改用 `OnceLock<Mutex<IconCache>>` + 有界后台线程（`MAX_EXTRACT_WORKERS=2`），根治 `fork()` 缓存丢失、fd 泄漏与孤儿进程；
  - **修复 ADPF `apply_critical_min()` 单向棘轮锁高（P0-D1）**：当 `cur_min > want` 且内核现值确由本模块写入（`prev_owned == Some(cur_min)`）时主动下调至 `want`（封顶 `cur_max`），彻底根治 `game-adpf` / 高频刷新下 boost 到期后 `uclamp.min` 永久锁死在峰值；同时扩充 `cpu_zones` 上限至 24（完整纳入一加 15 4 颗大核温区）、修复 `shell_back` 壳温注入互踩、收紧空闲判定并豁免 `RenderWorker`/`CompositorTile`；
  - **系统可靠性加固**：修复 AArch64 `O_NOFOLLOW=0x8000`、跨处 Rust 2024 `st()` 重叠可变借用、子进程 `oom_score_adj=0` 复位、`CLOCK_BOOTTIME` 单调时钟、`POLLERR/POLLHUP/POLLNVAL` 监听恢复、`.daemon.lock` Fail-Closed、`props.rs`/`journal.rs` 失败项保留与 `fg.rs` 双开多用户 `u999` 识别。
- **快充闭环安全补强与按需加载**（[`rust/cvchg.rs`](rust/cvchg.rs)、[`rust/charge.rs`](rust/charge.rs)、[`rust/chglog.rs`](rust/chglog.rs)）：
  - **P0 过压与脉冲安全修复**：`FAILSAFE` 锁存严格先置 `CHG_DISABLE=1` 再释放其余强控，且 `write_fail` 下 300ms 急速重试；`ENGAGE` 前新增过压刚性护栏（`>=failsafe` 拒接、`>=instant_fs` 直接锁存）；`TIMER_RESET` 2s 脉冲期持 `feathertune_tr` wakelock 且 `mmi_restore()` 失败持续 500ms 重试；修复离线态 `failsafe_latched` 回落 `<4200mV` 解锁与 `vot_clear` 失败禁清 `force_val=0`；
  - **按需延迟加载与体验优化**：`cvchg.ko` 仅在 `enable=1 && cvchg_enable=1 && cvchg_kmod_enable=1` 时按需加载（关闭态零内核常驻），插线期关闭仅清钩子延后拔线再 `rmmod`；新增 `wired_online()` 区分有线拔线与无线充切换；修复 `high_temp_hold` 拔线循环、PPS `FV_MAX` 越界与 `chglog` 保护事件即时落盘。
- **WebUI、脚本、打包与仓库清理**（[`module/webroot/`](module/webroot/)、[`module/service.sh`](module/service.sh)、[`build.py`](build.py)）：
  - 修复 `#appSheet` 静默覆盖自定义应用规则（新增 `/apprule` 端点回填真实参数与显式「取消/保存」分离）、`exec` 下 `loadRules()` 调错 `doctor`、`.cloud-bolt` 白底白字不可见、滑条拖拽/轮询竞态与画布指针捕获卡死；
  - 修复 `service.sh restart` 锁释放竞态（等待 `.supervisor.lock`/`.daemon.lock` 空闲）、强化 `customize.sh` 逐键无损迁移、`action.sh` 就绪校验与 `uninstall.sh` 白名单前缀清理；
  - 移除遗留死脚本 `module/bin/featherd-daemon.sh`、迁移并零 fork 重写 `tools/sample.sh`、清理 10 份 v1.x 过时文档与 11 张旧版截图（`shots/`），并在 `build.py` 补齐 6 处跨文件版本同步强校验。

## v3.1.4 · 2026-12-16

基于一加 15 ColorOS 17 实机快充日志、充电曲线与 `oplus_chg_v2.ko` 反汇编，彻底修复 UFCS 快充期 **每 ~156 秒误触 `TIMER_RESET` 导致锁屏亮屏弹快充动画、`0.0W` V 字掉功率、以及 45℃ 误断重握手撞上内核 `oplus_spec,ufcs_high_temp` 准入墙跌至 18W QC2 永不恢复** 的连锁问题，并引入 **温度 × 电压耦合动态恒压保护**：

- **UFCS `TIMER_RESET` 全链路重构与误触根治**（[`rust/cvchg.rs`](rust/cvchg.rs)）：
  - **跳过冷冲峰**：接管与重协商后前 45 秒不刷新 `adapter_peak_ibat`，避免把 15 秒冷启动冲峰（~10900mA）当作稳态基准去误判健康的 75–82W（8800–9170mA）稳态平台；
  - **相对占比 + 8 拍防抖 + 亮灭屏静默期**：仅当实测电流相对目标与稳态峰值双双深度塌陷（熄屏 `≤68%/72%`、亮屏 `≤58%/62%` 且绝对缺口 `≥2200mA`）并持续 8 拍、且距最近亮灭屏切换 `≥15s` 时才判定适配器降档；重协商后 45 秒评估稳态收益，连续 2 次无显著增益（`< +600mA`）自动熔断；
  - **`<43.5℃` 与电压 `<eff.stop` 双刚性门禁**：温度 `≥43.5℃` 绝不中断 UFCS（规避重进 `oplus_ufcs_switch_run_flow` 撞上原厂 `45.0℃` 准入上限投 `BATT_TEMP_VOTER=1` 跌回 `QC2`），电芯电压逼近 `4.50V` 时同样禁止重握手；
  - **退档 `QC2/PD` 与协议掉档（如 120W → 55W）低温自愈**：会话级追踪原 UFCS 协议与峰值功率上限（拔线清空），若因意外跌回 `QC2/QC3/PD/DCP` 或功率上限塌陷，在降温至 `≤42.0℃` 且电芯电压安全（`< setpoint - 50mV`）时自动发起受控重握手恢复快充（限 2 次，免拔插线）。
- **温度 × 电压耦合动态恒压保护与电压优先防抖**（[`rust/cvchg.rs`](rust/cvchg.rs)）：
  - 新增 `calc_tv_derate()`：电池温度达 `45.0℃ / 47.0℃ / 48.5℃` 时同步平滑收紧有效恒压点与 `FV_MAX`（`-15 / -30 / -45 mV`，保护高温高压硅碳电芯），带 `1.0℃` 降温滞回平滑恢复，同时保持硬件过压红线 `failsafe / instant_fs` 与阶梯表锚点稳定不误停充；
  - 修复恒压段 `CV_UNLATCH` 误解锁反冲撞 `HARD_RED 4541mV`：正常恒压降流恢复严格 `40mV` 滞回（6 拍），仅真实温控降流后回落至安全低温区（`≤44.0℃`）低电流才放宽至 `setpoint - 20mV`（3 拍），全程遵循「电压优先、安全第一」。
- **WebUI 充电页与协议表对齐**（[`module/webroot/index.html`](module/webroot/index.html)、[`module/webroot/app.js`](module/webroot/app.js)）：
  - 对齐一加 15 `oplus_wired_chg_type_text` 协议枚举（补齐 `QC2`/`QC3`/`VOOC`/`DCP`/`CDP`）；
  - 暴露「UFCS 掉档自动重协商」与「壳温 45℃ 墙保护（`shell_back`，默认关闭，≥50℃/拔线/退出自动归零）」开关，并实时展示温压耦合恒压衰减读数。
- **回归测试**：[`rust/cvchg.rs`](rust/cvchg.rs) 新增 4 项原生单元测试，[`tests/test_cvchg_regressions.py`](tests/test_cvchg_regressions.py) 新增第 17、18 项温压耦合滞回、`CV_ONLY` 零误解锁、`shell_back` 保护与 `QC2` 协议识别回归。

## v3.1.3 · 2026-12-16

新增 3 项可选的**纯内存一次性渲染与原生 ADPF 属性调优**（默认全关，严格白名单、不写 `persist.*`、不改分区、还原与卸载 100% 自动恢复）：

- **纯内存一次性属性引擎**（[`rust/props.rs`](rust/props.rs) + [`module/post-fs-data.sh`](module/post-fs-data.sh)）：
  - 仅白名单支持 3 项经一加 15 ColorOS 17 实机 `getprop` 核对原厂未开启且具备真实作用的属性：
    - `prop_sf_adpf` → `debug.sf.enable_adpf_cpu_hint=true`（SurfaceFlinger 原生 ADPF 提示，经 `post-fs-data.sh` 开机早期注入生效）
    - `prop_hwui_hint` → `debug.hwui.use_hint_manager=true`（应用层 HWUI 原生 ADPF HintManager，新开应用立即生效）
    - `prop_adreno_no_aff` → `debug.adreno.disable_backend_affinity=true`（Adreno 取消后端核心亲和，新开应用/游戏生效）
  - 全部通过内存态 `resetprop -n` 写入 `/dev/__properties__`（绝不使用 `-p` 或触碰任何分区），写入前先记入绑定 `boot_id` 的 Fail-Closed 日志 `$DATA/.prop.journal`（区分原值与 `__UNSET__`）；关闭开关、点击「还原频率与参数」（含 `restore-sched`）、守护退出或卸载回放 `journal-restore` 时精准还原原值或经 `resetprop -n -d` 彻底删除。
  - `customize.sh` 覆盖升级无损补全 3 项配置键（默认 `0`）；`module/webroot/`「调度」页新增独立卡片与实时读回状态展示。
- **ADPF 主调度针对虚幻引擎（UE4/UE5）线程细化增强**（[`rust/adpf.rs`](rust/adpf.rs)）：
  - 关键渲染链补齐 Linux 15 字符 `comm` 截断名：`RHISubmissionTh`、`RHIInterruptThr`、`ForegroundWorke`、`TaskGraphHP`，并将前台关键线程容量上限从 8 扩至 12（完整覆盖 UE5 渲染提交与高优任务图链）；
  - 后台能效压顶补齐 `BackgroundWorke`、`AsyncLoading`（含 `AsyncLoadingThr` / `FAsyncLoading`）、`ShaderCompile`、`PoolThread`、`HTTPThread`、`HttpManager`；
  - 新增显式豁免表 `is_exempt_comm()` 保护 `Audio`/`FMOD`/`Wwise`/`AkSound`/`AAudio`/`oboe`/`MediaCodec`/`ExoPlayer`/`Binder`，杜绝 `AudioWorker`/`FMOD_Worker` 被误压。
- **回归验证**：[`tests/test_policy_regressions.py`](tests/test_policy_regressions.py) 新增属性全生命周期回归，[`tests/test_adpf_regressions.py`](tests/test_adpf_regressions.py) 新增第 13 项 UE5 线程分层与音频豁免回归。

## v3.1.2 · 2026-12-16

接入 Linux 内核 `NETLINK_KOBJECT_UEVENT` 实时电源插拔监听，修复连接电脑 USB（5V/0.5A 亮屏净耗或 `battery_log_content` 尚未刷新）时 WebUI 误显示「未充电 / 未插线」的问题，并升级充电脉冲流光动效与主场景卡片视觉：

- **内核 `NETLINK_KOBJECT_UEVENT` 实时事件监听**（[`rust/uevent.rs`](rust/uevent.rs)、[`rust/main.rs`](rust/main.rs)）：
  - 非阻塞 `AF_NETLINK / NETLINK_KOBJECT_UEVENT` 直接挂载到守护进程单线程 `poll()` 循环（严格校验 `nl_pid == 0` 内核多播），毫秒级响应 `SUBSYSTEM=power_supply` 插拔与状态切换，空闲零额外唤醒。
- **统一三态电源真源模型**（[`rust/charge.rs`](rust/charge.rs)、[`rust/chglog.rs`](rust/chglog.rs)、[`rust/cmd.rs`](rust/cmd.rs)）：
  - 新增 `charge::read_power_state()` 统一判别 **未插电** / **插电充电中** / **插电慢充净耗**（如电脑 USB 2.5W 亮屏时机身耗电大于输入），以内核 `power_supply`（`usb/online` + `battery/status` + `usb/type`）为硬真源：拔线时依然零容忍拦截陈旧 `battery_log_content` 与放电功耗，连电脑 USB 时不再被陈旧快照或轻度净耗否决，WebUI 准确展示「USB 慢充 / 净耗 X.XW」且绝不把净放电记作充电功率。
- **充电卡片流动脉冲动效 & 主场景卡片创意视觉**（[`module/webroot/`](module/webroot/)）：
  - 首页电量条与充电 Hero 进度轨新增 GPU 合成层流式充电脉冲动画，充电 Hero 背景新增快充（翠绿/青）与慢充（海蓝/琥珀）双色液态极光浮动层；
  - 首页主调度 Hero 卡新增随当前模式切换的动态光环徽章（均衡涟漪、游戏旋转涡轮环、省电生态微光、满速电光环、熄屏静谧月环）与双簇实时频率占比微条；全部动效仅动画 `transform`/`opacity` 并遵循 `prefers-reduced-motion`，保持 120Hz 零掉帧。

## v3.1.1 · 2026-12-16

修复充电记录与状态展示未严格区分「充电」与「放电功耗」导致未插电时误记录功耗曲线的问题：

- **后端三道严格充电门禁**（[`rust/chglog.rs`](rust/chglog.rs)、[`rust/cmd.rs`](rust/cmd.rs)、[`rust/main.rs`](rust/main.rs)）：
  - `chglog.rs` 强制以实时 `/sys/class/power_supply/{usb,ac,wireless,dc}/online` 与精确 `battery/status == "Charging"` 交叉校验 `oplus_chg/battery/battery_log_content`（拦截拔线后一加日志节点短时滞留旧快照，并拦截 `vbus < 3500mV` 噪点与插线净放电场景）；移除 `charging_hint` 绕过路径，未插线或净放电期间绝不新建会话或写入放电样本。
  - `main.rs` 每轮 housekeeping 实时刷新 `battery/status`（消除旧版最长 10–20 秒状态滞后）；`cmd.rs` `core_status()` 实时判定 `charging`，非充电态强制输出 `charging=0`、`chg_w=0`、`chg_ma=0`，彻底隔离放电功耗。
- **前端移除功率绝对值误判**（[`module/webroot/app.js`](module/webroot/app.js)）：
  - 移除 `|| w10 >= 15` 判定，严格仅以 `state.charging === '1' || state.cvchg_engaged === '1'` 识别充电态，未插电时流体云自动隐藏、电量卡显示「未充电」、充电页显示「未插线 / 0.0W」。
- **专项回归验证**：[`tests/test_cvchg_regressions.py`](tests/test_cvchg_regressions.py) 新增第 16 项（模拟未插电 10W 放电叠加陈旧 `battery_log_content`、插线净放电与拔线即停），[`tests/test_web_bridge.py`](tests/test_web_bridge.py) 新增第 8 项前端防误判断言。

## v3.1.0 · 2026-12-16

彻底放弃旧版布局，从零按最新 **ColorOS 17 Living Flow（光场水生）** 设计体系重构整个 WebUI 架构与组件，移植 [`op13-cvchg`](https://github.com/aapplle/op13-cvchg) 的多维充电曲线记录与分析能力，并面向 Android WebView 做全链路 120Hz 防卡顿优化：

- **全新 ColorOS 17 Living Flow 界面重构**（[`module/webroot/`](module/webroot/)）：
  - **5 栏独立合成层悬浮胶囊底栏**：重构为「概览 · 充电 · 调度 · 应用 · 设置」五栏布局，配备 GPU `translateX` 滑动指示胶囊与独立固定合成层，页面滚动零底栏重绘。
  - **概览 Bento 仪表盘与流体云胶囊**：顶部新增 ColorOS 17 流体云状态胶囊（停用/调度暂停一键恢复、充电中实时功率与采样点提示一键直达曲线）；Hero 光场卡内嵌快捷 5 模式切换条与三格实时频率托盘；下方重构为 2×2 Bento 遥测瓷砖（电量/实时功率、温区进度条、ADPF 闭环/热裕量条、前台应用/风驰状态）与核心策略卡。
  - **原生组件体系**：全新 ColorOS 17 滑动分段选择器（GPU `translateX` 滑块）、粗胶囊滑条、柔光开关与 4 组底部弹层（单应用策略、充电期安全还原确认、历史充电会话选择、删除记录确认，支持 `Esc` 关闭与防穿透滚动）。
- **移植 `op13-cvchg` 充电曲线记录与交互分析**（[`rust/chglog.rs`](rust/chglog.rs) + 独立「充电」页）：
  - **全协议自动记录**：无论是否开启 `cvchg` 闭环（含原厂 SVOOC / PD / USB 与 UFCS / PPS），只要处于充电态即按 9 列 CSV（`ts,soc,vbat_mv,ibat_ma,temp01,vbus_mv,chgtype,target_ma,note`）自动 3 秒采样，内存缓冲 30 秒合并落盘，拔线 15 秒优雅收尾，自动保留最近 20 个会话并随卸载一起清理；关键控充事件（`ENGAGE` / `CV_ONLY` / `TIMER_DONE` / `HIGH_TEMP_RELEASE` / `FAILSAFE` / `BUS_DROP` / `TERMINATE`）即时落盘标注。
  - **服务端 KPI 计算与极值保真降采样**：新增 `chglog list/read/del` CLI 与全令牌鉴权 `/chglog`、`/chglog/read`、`/chglog/del` 接口，自动计算梯形积分充入容量（Ah / Wh）、等效电池容量（`EST_FCC_AH`）、峰值/最低功率电流温区与事件次数，并在服务端保真降采样至 `≤180` 点（保留首尾、8 项极值与全部事件点）。
  - **120Hz 双缓冲 `<canvas>` 交互曲线**：支持「功率 W / 电流 mA / 温度 ℃ / SOC % / 电压 V」5 维指标自由开关、多量纲自适应坐标与防碰撞极值标注；背景层离屏缓存，单指左右滑查仅做单次位图合成 + 十字线与圆点重绘（`<0.3ms`/帧），`touch-action: pan-y` 保证上下浏览页面与左右滑查零冲突；支持切换/刷新/删除历史会话（保护正在记录的会话不可误删）。
- **全链路流畅不掉帧优化**：
  - 滚动区域彻底移除高开销 `backdrop-filter`，全部卡片启用 `contain: layout style paint` 隔离局部重绘；
  - 3 秒状态轮询改为 DOM 差量更新（`setText`/`setWidth`/`setSegIdx`），未变化节点零写入零回流；
  - 应用列表采用 `content-visibility: auto; contain-intrinsic-size: auto 66px`（附 `@supports` 回退）+ `scheduler.yield()` 分片渲染，200+ 应用秒开顺滑；
  - 曲线画布监听 `contentvisibilityautostatechange` 离屏自动停绘，延续零 `innerHTML` 与严格 CSP。

## v3.0.1 · 2026-12-16

针对真机反馈集中修复 4 项核心问题并新增充电期安全还原防护，同时以 ColorOS 17 水生设计语言翻新 WebUI：

- **修复点击「还原频率与参数」后重启守护进程报 `flock: flock: Bad file descriptor` 且无法重新启用**：
  - 根因：Android `mksh` 对 `exec 8>`/`exec 9>` 打开的高位 FD 默认置 `FD_CLOEXEC`，且 `toybox flock` 仅接受数字 FD；同时 `restore` 会落盘 `enable=0`，但 `service.sh restart` 从未将其改回 `enable=1`。
  - 修复：在静态 Rust 二进制内新增跨环境独占文件锁 `feather _lock [-n] <lockfile> <cmd...>` 与进程核验 `feather _pid-is <pid> <role> [moddir]`，彻底取代 `service.sh` 中对外部 `flock`、高位 FD 与 `tr '\000' ' ' < /proc/$pid/cmdline` 的依赖（一并消除覆盖升级停进程时 Android `toybox tr` 遇 `ESRCH` 引发 100% CPU 卡死安装器的隐患）；手动执行 `service.sh start/restart` 与 `feather start/restart` 时自动将 `enable=0` 恢复为 `1`（开机 `boot`/`ensure` 保持尊重 `enable=0`）；WebUI 顶部状态胶囊与状态栏新增一键「恢复启用」入口。
- **修复卸载模块未清理配置目录 `/data/adb/feather/`**：
  - `module/uninstall.sh` 在停守护进程、回放还原日志并卸载 `cvchg.ko` 后，带路径防误删护栏彻底清理 `$DATA`（`/data/adb/feather/`），避免重装模块后自动继承旧配置。
- **修复自定义温度墙（如 49℃）触发降功率后，回温至安全区间（如 43℃ @ 80% 电量）功率卡死 ~10W 不恢复**：
  - `rust/cvchg.rs`：放宽 `cv_only` 解锁电压迟滞（`setpoint-15mV`，回温低流时 3 次即解锁，解决 80% 电量轻载 `~4505mV` 永久卡在 `cv_only` 的死锁）；温控外环新增明显回温快恢复档（较目标低 `≥2.0℃` 时放宽至 `+80mA/s`、容忍 `slope60<=5` 并解除低电流 Anti-Windup 误拦截）；恒压 PID 新增回温安全区允许上调并保证 UFCS 50mA 步进不被截断；`TIMER_RESET` 新增温控后卡低流自愈触发（60s 后主动重协商，不再需要拔插线）。
  - `rust/charge.rs`：兼容限流模式降温至 `<= charge_resume_temp` 时不再被温控曲线锁在低挡，`set_pct(100)` 完整撤销 `battery/current_now` 限流投票，且基准电流优先读取 `oplus_chg/common/adapter_power` 避开 500mA `usb/current_max` 误判。
- **新增充电期「还原频率与参数」全链路安全防护**：
  - **WebUI 二次分流确认**：检测到正在执行 UFCS/PPS 快充闭环、兼容限流、过压保护或插线加载 `cvchg.ko` 时，点击「还原频率与参数」弹出底部确认弹层，提供「仅还原调度，保留当前充电」（新增 `restore-sched` / `/restore-sched`，暂停调度与 ADPF 但不中断当前充电会话，可一键恢复）与「全部停用并软移交原厂充电」双路径。
  - **后端安全软移交**：`release_session()` 严格按 `mmi_restore()`（防打断 2s `TIMER_RESET`）→ 先归还 `VOT_NODES` 给原厂 → 再清零 4 处内核钩子顺序执行；插线期 `restore` 仅归零钩子 `0000` 旁路并延后至拔线/退出时再 `rmmod cvchg`；若正处于 `FAILSAFE` 电芯过压锁存且插线高压（`≥4200mV`），`restore` 强制保留 `CHG_DISABLE=1`（同时避免 `journal::restore_all` 误撤）直至拔线或电芯回落安全电压，杜绝裸奔。
- **ColorOS 17 水生风格 WebUI 全面翻新**：
  - 采用 CSS `@layer`、Squircle 超椭圆卡片、随场景流动的 Hero 光晕与数值托盘、柔色图标瓷砖、悬浮液态玻璃胶囊底栏、自适应滑条进度轨道、`color-scheme` 深浅色精准联动及完整无障碍焦点与降动效支持；设置页补齐「ADPF 闭环遥测」快捷入口；延续零 `innerHTML` 与严格 CSP。

## v3.0.0 · 2026-12-16

将 Google ADPF（Android Dynamic Performance Framework）核心范式全面改造为 FeatherTune 主调度引擎（纯静态 Rust 用户态，默认开启 `adpf_enable=1`，零第三方依赖、伪回锁安全），并通过独立安全与性能代码审计（全部 4 P0 + 8 P1 + 6 P2 修复）与一加 15 ColorOS 17 真机系统调用实测。

### Google ADPF 范式主调度闭环（`rust/adpf.rs`）
- **单轴 `sched_setattr` 线程级主控**：直接调用 Linux 6.12 `sched_setattr` / `sched_getattr`（AArch64 `274/275`、x86_64 `314/315`，`SCHED_FLAG_KEEP_ALL` 不改调度策略与优先级）。关键渲染线程（前台主线程、`RenderThread`、`hwuiTask`、游戏渲染链及 `SurfaceFlinger`/`RenderEngine`）仅写 `MIN` 轴按需保底；后台纯吞吐 worker 线程仅写 `MAX` 轴施加 `POWER_EFFICIENCY` 压顶（钉在能效簇，绝不压音频/视频/Binder 同步 IPC，严禁触碰 `SCHED_FIFO`/`SCHED_RR`/`SCHED_DEADLINE`）；释放强制传 `UCLAMP_RESET_NONE (-1)` 清除内核 `user_defined` 标志位。
- **多票 TTL 仲裁与归一化非对称 PID**：复刻 Google `UClampVoter` + `SessionRecords` 三级掉帧分级（`LIGHT`/`MODERATE`/`SEVERE`），融合 `evdev` 触摸瞬态票（`CPU_LOAD_UP` 260ms）、应用切换首帧票（`CPU_LOAD_RESET` 600ms，遵循 `launch_boost`）与基于无锁 `/proc/<pid>/task/<tid>/schedstat` `run_delay` 增量的归一化速度式非对称 PID（过滤 C-state 微唤醒假延迟，跨 60–240Hz 增益恒定）；仅在确有保帧需求时自动放开全局 `scaling_max_freq` 空闲护栏。
- **Thermal Headroom 热裕量外环**：自动发现并监测壳温（`shell_back`/`shell_front`/`shell_frame`）与 CPU 温区，逼近温控墙前提前平滑收紧 worker 上限与 PID 天花板。
- **原生 ADPF 防踩协同与崩溃恢复**：只追踪我方写入轴，内核当前值更高时零冗余写入（杜绝 TOCTOU 锁高与还原诈尸）；校验 `stat` 第 22 字段 `starttime` 防 TID 复用；重扫淘汰线程差集即时还原；新增 `$DATA/.adpf.journal`（绑定 `boot_id`）并在 `journal-restore` 回放，保证 `SIGKILL` 崩溃零残留；熄屏强制释放，亮屏空闲归 1Hz 低唤醒。
- **游戏档新增 `game_mode=adpf`**：`official`（默认）继续完整交还一加风驰（`hmbird_II`）；新增 `adpf` 档供无风驰机型或真机 A/B 对照由 ADPF 全面接管游戏线程。
- **CLI / HTTP / WebUI / 升级迁移**：新增 `ctl.sh adpf` 命令与 `/adpf` 鉴权接口；WebUI 概览页新增「ADPF 主调度闭环」开关、实时状态行（`uclamp.min` / `worker≤max` / 抖动等级 / 热裕量 / 线程数）与游戏档 `ADPF` 选项；`customize.sh` 从 v2.x 升级自动备份 `config.ini.v2.bak` 并无损补全 `adpf_*` 配置段。

### 审计与回归验证
- 独立代码审计检出的 18 项问题（4 P0 / 8 P1 / 6 P2）全部修复，详见 [docs/ADPF_v3.md](docs/ADPF_v3.md)。
- 新增 12 项 ADPF 专项回归（`tests/test_adpf_regressions.py`），x86_64（117 项）+ AArch64（85 项）共 202 项全过，`verify_ko.py` 5 关全过；在一加 15 ColorOS 17 真机完成真实 `sched_setattr`/`sched_getattr`、`.adpf.journal` 与 TTL 归零实测。

## v2.1.2 · 2026-12-15

对照官方 `tiann/KernelSU`（`WebViewInterface.kt` / `WebViewHelper.kt` / `WebUIState.kt` / `FileInputStreamInterface.kt`）源码与一加 15（SukiSU-Nova）实机现场日志，修复 WebUI 首次加载偏慢及退出重进偶发空白卡死的问题：

- **修复退出重进 WebUI 偶发「未知机型 / 均衡 · 本机端口 / 全横杠 `/—`」永久卡死**：
  - 根因：官方 `ksu.exec` 在 WebView 单线程 `JavaBridge` 上同步执行 `withNewRootShell(true)`；旧版每 3 秒反复 `fork` root shell，退出重进瞬间撞上 `JavaBridge` 排队或回调丢弃导致 `ksu.exec` 超时后，`probe()` 用免鉴权 `/version` 误切入 `http` 通道，且 `refresh()` 未校验 `'err=missing_token\n'` 直接 `parseKV()` 覆盖 `state` 并永久锁死。
  - 修复：新增严格 `isValidStatus()` 校验，禁止无合法 64 位 `WEB_TOKEN` 时切入 `http` 通道；`probe()` 失败不再永久缓存 `probePromise`；`refresh()` 增加 `refreshInFlight` 防重入锁与 1–2 次瞬时抖动容忍（不清空已有正常画面）；监听 `visibilitychange` / `pagehide` / `beforeunload` 及时停启轮询；修复 `gov_perf` 为空时渲染出 `/—` 的拼接缺陷；修复「重新连接」按钮未重置 `probePromise` 的问题。
- **WebUI 启动与轮询速度大幅优化（对齐官方 KSU 接口）**：
  - 支持官方 KernelSU v2 `ksu.io().FileInputStream()` 免 shell 毫秒级读取 `webui.token` 直连回环 HTTP（0 次 root shell）。
  - 兼容未开放 `ksu.io()` 的 KSU / SukiSU / APatch：将原本串行 3 次 root shell（`version` → `labels` → `status`）合并为 **1 次** `ksu.exec`（直调 `bin/feather status` 省去 `sh ctl.sh` 壳层，实机仅 20ms）并同步带回 `webui.token`，立即渲染首屏后无缝升级至 1–3ms 回环 HTTP（`内核直连`，后续每 3 秒轮询与按钮操作不再 `fork` root shell，不再阻塞 `JavaBridge` 线程，也不再堆积 `PhantomProcessRecord sh`）；`loadLabels()` 移至首屏后后台异步拉取；`btnRestart` 在 `内核直连` 下仍保留通过 `ksu.exec` 重启的能力。
  - `rust/net.rs` 预检响应补充 `Access-Control-Max-Age: 600`（10 分钟免重复 `OPTIONS` 预检），并放行 AndroidX `WebViewAssetLoader` 合成域 `https://appassets.androidplatform.net`。
  - `module/webroot/index.html` 补充 `<link rel="icon" href="data:,">`，消除 `SuFilePathHandler` 每次打开 WebUI 的 `favicon.ico` 找不到报错。
- **在线更新支持**：`module/module.prop` 新增 `updateJson`，仓库根目录新增标准 `update.json`（KernelSU / SukiSU / APatch / Magisk 可直接检测并在线更新），`build.py` 与 `tests/test_packaging.py` 自动校验 `update.json` 与 `module.prop` 版本一致性。
- **回归验证**：`tests/test_web_bridge.py` 补充 5 项针对性回归（无令牌防误切、`exec` 瞬时失败保现场、`ksu.io()` 零 shell 启动、合并单次 `ksu.exec` 首屏与 `/—` 修复），x86_64 与 AArch64 全量 177 项通过。

## v2.1.1 · 2026-12-15

针对一加 15 ColorOS 17 真机安装 `v2.1.0` 后的实机诊断结果，修复内核模块生命周期管理、报错透出与 WebUI 电压显示问题：

- **修复 `cvchg.ko` 启动/未插线/仅开内核协同开关时不加载的问题**：
  - 将 `cvchg.ko` 加载条件从「仅 `cvchg_enable=1` 且已插线」解耦为 `sync_kmod_lifecycle()` 独立生命周期管理：只要 `enable=1`、`cvchg_kmod_enable=1` 且检测到一加充电节点（`check_nodes()==true`），守护进程启动或热切换配置时立即预加载 `cvchg.ko`（4 处 kprobe 钩子默认全 `0` 旁路不干预原厂充电；非一加设备永不尝试 `insmod`）。
  - 移除单次 `kmod_tried` 永久锁死：改为最多 3 次、30 秒退避重试（防开机早期 `oplus_chg_v2.ko` 尚未就绪竞态），并在切换开关时立即重置重试计数。
  - 新增 `run_argv_merged()` 捕获 `insmod`/`rmmod` 的 `stderr` 真实报错，新增 `cvchg_nodes_ok`、`cvchg_kmod_err` 与 `ko_exists` 诊断字段，WebUI 与 `ctl.sh doctor`/`charge` 精准区分「已就绪 / 已关闭 / 缺节点 / 加载失败原因」。
  - 关闭 `cvchg_kmod_enable=0`、关闭总开关 `enable=0`、执行 `restore` 或守护进程退出时，先将全部 4 处钩子归零再安全执行 `rmmod cvchg`，确保零内核残留。
- **修复 WebUI 充电功率卡片电压放大 1000 倍（显示 `4209.00V×2S`）**：`core_status()` 此前直接输出 `battery/voltage_now` 原始 µV 到 `chg_mv` 且未对 `chg_ma` 归一化；新增 `charge::voltage_mv()` 与 `current_ma()` 统一归一化至 mV/mA，并在 WebUI 侧追加防御性换算。
- **升级配置迁移**：`customize.sh` 从 v2.0.x 覆盖升级至 v2.1.x 时自动无损补全缺失的 `cvchg_*` 配置段（保留用户已有键值）。
- **真机与自动化回归**：在已连接一加 15 ColorOS 17（`6.12.69-android16-6`，SELinux Enforcing、`u:r:ksu:s0`）完成隔离守护进程实测（启动自动预加载、热切 `0`/`1` 即时 `rmmod`/`insmod`、退出干净卸载、7/7 kprobe 全就绪、零内核告警、`chg_mv=4267` 正常）；新增第 12 项控充回归测试，x86_64 与 AArch64 共 177 项全过。

## v2.1.0 · 2026-12-15

新增移植自 `op13-cvchg` 并针对一加 15（SM8850 / 7300mAh 硅碳 2S 电芯 / ColorOS 17 / GKI 6.12）深度适配的多协议恒压充电加速与速度型 PI 温控闭环系统（默认关闭 `cvchg_enable=0`）。

### 多协议恒压控充与温控闭环
- 新增 `rust/cvchg.rs`：单线程事件循环原生集成，支持 `UFCS (15)` / `PPS (8)` 恒压 PID 控制 + 临界阻尼速度型 PI 温控外环（30s 滑动窗口、$I^2 R$ 电流缩放、非对称死区、余数累加防低频截断、Anti-Windup）、非阻塞按需 `TIMER_RESET`、`BUS_DROP` 3.5s 防抖与衰减恢复、50mA UFCS 对齐去重与电量计新鲜度追踪。
- 设备树自适应电芯标定：自动读取 `oplus_spec,vbatt-ov-thr-mv` / `fv-mv` / `ufcs_full_normal_hw_vbat` / `curr_max_ma`；在一加 15（HW OV `4600mV` / FV `4530mV`）上自动收敛至 UFCS `4530mV`、PPS `4520mV`、`FAILSAFE 4550mV`、`ladder_vbat 4545mV`，杜绝照搬一加 13 `4560/4575mV` 导致过压。
- 严格安全与让渡边界：默认关闭；`SVOOC (14)`、`PD (6)` 与 ColorOS 旁路充电（`common/plc status=3/4`）全量交还原厂；`>=50.0℃` 强制释放全部强控与钩子（降至 `<=48.0℃` 恢复）；`FAILSAFE` 过压先释放全部电流/电压强控再锁存 `CHG_DISABLE=1`；还原日志支持 `0444` procfs 节点临时权限回放，强杀（`SIGKILL`）后 `journal-restore` 亦可完整清理。
- WebUI「概览 → 充电」卡片新增多协议恒压闭环开关、内核可逆钩子开关、闭环目标温度条（35.0–49.0℃）与实时协议/阶段/目标电流/温控天花板/预测温度展示。

### ColorOS 17（Linux 6.12 GKI）可逆内核辅助模块 `cvchg.ko`
- 新增 `kmod/cvchg.c`（独立 GPL-2.0）、`kmod/op15_6.12.symvers`、`tools/build_ko.sh`、`tools/verify_ko.py`：零硬编码适配 ColorOS 17 `oplus_chg_v2.ko` 4 处变更（`desc+0x40`/`desc_off=0x448`、`set_current_temp_normal_range` 拆分温区 + `normal_high_pre_temp=-22`、`allow_check` 精确匹配避开 `over_high_temp`、Clang 19 `cmp #1; b.eq`/`tbnz #0`），同时向下兼容 ColorOS 15/16。
- 通过 7 项离线门禁（`vermagic`、`this_module=0x640/+0x188/+0x5f8`、`struct kprobe=0x80`、Dynamic SCS `.init.eh_frame`、11/11 双份 MODVERSIONS CRC、20/20 严格 kCFI 哈希、20/20 PAC/BTI 序言），并在真机一加 15 ColorOS 17（`6.12.69-android16-6`）完成纯内存 `insmod`/`rmmod` 验证（7/7 kprobe 全命中、零告警、卸载全归零）。

### 审计与回归
- 独立代码审计发现并全部修复 5 项 P0、7 项 P1、7 项 P2（详述见 [docs/CVCHG_OP15.md](docs/CVCHG_OP15.md)）。
- 新增 11 项控充专项回归（`tests/test_cvchg_regressions.py`），x86_64 与 AArch64（`qemu-aarch64-static`）全量验证通过。

## v2.0.0 · 2026-12-15（候选版）

全面重构守护进程与调度策略。尚未完成一加 15 真机功耗/帧时间验收。

### 调度策略

- 日常改为「触控感知上限」：手指在屏幕上或切换应用后 3 秒内不压频，空闲时只裁掉频率表顶端（perf 72% / prime 62%，受 intensity 调整）。
- 熄屏档从 30%/25% + top-app uclamp 30% 放宽为 60%/50%，熄屏 3 秒后进入；监听电源键，亮屏立即退出，避免解锁动画与指纹计算被压。
- 相机应用不压频（厂商有专门的 hmbird 相机场景）。
- 游戏 official 保持「清理模块全部修改、交还风驰」；激进档退出时清除自己写过的线程属性（`<tid> 0`）。
- 新安装默认保留厂商触控加速（`kill_boost=0`）：输入加速是 freq QoS 下限，本就受日常上限约束。
- 删除无效或有害的旧策略：游戏 background cpuset 收窄（SCX 下多核掩码被扩开，无效）、hmbird `target_loads`（默认 `mul_tl` 已启用，不参与计算）、`cpus_reserved`（内核写入路径有未初始化高位）、GPU 空操作、瞬态 `sched_boost` 快照/还原。
- 游戏名单合并 AsoulOpt 公开清单（175 个完整包名，精确匹配）。

### 守护进程

- 单线程事件循环同时等待 socket / HTTP / inotify（top-app、配置、停止标记、背光）/ 触摸屏与电源键；应用切换毫秒级响应。
- 前台识别改为 top-app cgroup + `oom_score_adj`，不再每 10 秒 `dumpsys window`（持有 WindowManager 全局锁，可致游戏周期性卡顿），不再每秒扫描整个 `/proc`。
- 状态由守护进程内存实时生成；state 文件只在内容变化时落盘。
- 自身固定在最低容量簇前两核，50ms timer slack；外部命令子进程不继承该亲和。
- 开机等待 `sys.boot_completed` 再接管。

### 安全与稳定

- 修复：释放上限依赖「读回 == 写入」，温控降频后永远不释放，导致游戏仍被压在日常上限。现在释放写回 `cpuinfo_max/min_freq`。
- 修复：启动时把读回的 min/max 当基线，可能把开机加速或温控期间的临时值写成永久请求。
- 新增持久化还原日志（按 boot_id 绑定）：守护进程被强杀后，下一次启动 / `journal-restore` / 卸载脚本回放；不再把被改过的值误当成原值。
- 移除「充电加速」（伪造电池/机身温度，绕过充电温度保护）。
- 修复图标抠取的 root 命令注入（APK 条目名拼进 shell）：外部命令全部 `fork+execvp` 参数数组执行，路径与条目名白名单校验；浏览器模式的图标改为后台子进程抠取，不再阻塞调度循环。
- WebUI 移除全部 `innerHTML` 写入（改用 DOM API + `textContent`），新增严格 CSP 与 `X-Frame-Options: DENY`，彻底消除恶意 `appLabel` 触发的 XSS → root RCE。
- HTTP：除静态页面与版本号外全部要求 token；查询参数禁止空白与控制字符；每轮最多处理 2 个连接（250ms 预算），读超时 250ms / 写超时 500ms，防止本机慢连接阻塞调度循环。
- 修复充电过温暂停（`input_suspend=1`）下的 `Not charging` 振荡、`enable=0` 未阻断 `charge_tick`、拔线探测冻结原值、`screen_off_saver=0` 熄屏不收回上限、`/status` 轮询吞掉外部配置变更、`aggressive→light` 残留 hmbird 参数、崩溃退避期未立即回放还原日志等审计问题。
- `set` 只接受白名单配置键与合法取值；包名、应用模式全部校验。
- 日志按大小轮转；时间戳按系统时区换算（静态 glibc 读不到 Android 时区库）。

### 工程

- 删除旧 C 实现、shell 守护进程与指向旧路径的测试脚本（历史保留在 git）。
- 新增端到端回归 61 项、策略定向回归 14 项、WebUI/控制桥 10 项、打包校验 7 项（x86_64 与 ARM64 `qemu-aarch64-static` 均已通过）。

## v1.5.1-rc1 · 2026-12-04

此版本为候选版，尚未完成一加 15 真机功耗、帧时间及各管理器组合的验收。

### 调度与场景

- 策略 tick 改用单调时钟，WebUI 与控制请求不再加快场景计数或迟滞判断。
- 应用启动加速到期后重新应用当前场景，修复临时上限长期残留。
- 日常切入游戏或性能档时释放模块仍持有的频率上限；外部后来设置的更低上限会保留。
- official 游戏档恢复此前修改的 uclamp 与输入 boost；退出游戏后按配置重新应用日常策略。
- uclamp 写入根据读回格式区分百分比和兼容 raw 接口，增加原值快照、读回校验与失败回滚。
- disable、remove 和 stop 标记触发 daemon 还原后退出。

### 守护进程与安装

- 生命周期入口统一为 start / stop / restart / ensure，监督进程以 flock 保证单实例，正常运行阻塞等待，不额外周期轮询。
- stop / restore 由存活 daemon 使用其持有的快照处理；无 daemon 时不盲目写入硬件最高频率，不凭复用 PID 终止其他进程。
- 安装器按实际 MODPATH 处理，验证 ARM64、SDK 35–37 和 Rust 二进制可执行性；失败中止，不静默回落到 shell 常驻调度。
- 修复被 source 的安装脚本提前 exit，保留管理器的 WebUI 权限和上下文，移除重复解压与强制配置迁移。
- 新安装默认关闭旧版充电控制、温度改写和 I/O/GPU 附加调优；升级保留用户已有配置。

### WebUI 与控制通道

- UNIX 控制 socket 权限收紧为 0600。
- HTTP 修改和缓存接口要求私有 token；doctor 含节点自检写入，同样要求认证。
- 增加 loopback Host 与 Origin 校验、请求头大小限制、读写超时和认证预检。
- 修正 KernelSU 字符串回调协议，完成、异常、超时均清理回调；shell 参数逐项引用。
- 浏览器入口读取 token 后清除 URL 片段，使用当前会话缓存；失败的修改与保存不再显示成功。
- 模块“操作”按钮改为打开授权 WebUI，保留现有 MIUIX 风格布局。

### 构建与验证

- 增加 Cargo 配置、锁文件和可复现构建入口。
- 验证 AArch64 静态 ELF、源码与二进制 SHA-256、ZIP 必需文件、LF 换行和 Unix 权限。
- 打包时同时生成对应源码包与模块校验文件。
- 完整测试迁到 Linux 临时目录，避免 Windows 挂载目录不支持 UNIX socket 造成假阳性，并强制验证真实 socket 及其权限。
- 最终自动验证：ARM64 完整回归 119 项、策略专项 5 项、WebUI/控制桥 10 项、发布保护 7 项，共 141 项通过。

### 文档与研究

- 核对一加主内核与配套厂商仓库的固定提交，区分 WALT、CPUFreq governor 和 sched_ext/hmbird。
- 补充公开 hmbird 选频公式及 mul_tl 对 target_loads 的替代关系；保留实验调参默认关闭。
- 修正把面板最高刷新率视为游戏目标 FPS、以及忽略亲和性处理死代码的旧结论。
- README 精简为项目介绍与常用入口；详细更新集中到本文件，操作与开发内容分别移至独立文档。

## 历史版本摘要

以下按旧版项目记录整理，不表示本轮重新进行过相应真机实验（过时 v1.x 文档已于 v3.2.0 清理）。

### v1.5.0

- 机型与 Android 版本从设备属性读取，增加 ColorOS 属性路径与 getprop 回退。
- 按 policy 的实际 CPU 集合计算线程规则目标，减少固定拓扑假设。
- 修复监督锁残留及 PID 记录问题。

### v1.4.x

- 修复安装包 CRLF、可执行权限和部分管理器安装问题。
- 改善图标读取、原生应用名与图标接口、缓存和回退处理。
- 补充双电芯功率显示、充电诊断、WALT/触控 boost 探测及 daemon 亲和性配置。
- 注：上述为 v1.4.x 早期演进摘要（对应遗留脚本与旧文档已于 v3.2.0 归档清理）。

### v1.2.x–v1.3.x

- 增加按应用策略、前台识别、游戏策略分档与线程规则。
- 游戏默认改为 official，保留 light / aggressive 供对照实验。
- 增加早期充电控制与诊断功能；当前版本新安装默认不启用这些附加调优。

### v1.0–v1.1

- 从早期 shell 实现演进到二进制 daemon，建立场景状态、命令行与 WebUI 控制入口。
- 历史 C/shell 实现保留作参考，当前运行入口要求 Rust daemon。
