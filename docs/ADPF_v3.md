# FeatherTune v3.0 · Google ADPF 范式主调度闭环设计说明

> 本文记录 FeatherTune `v3.0.0` 将 Google ADPF（Android Dynamic Performance Framework）核心机制改造为模块主调度的架构设计、独立代码审计加固记录，以及一加 15（`PLK110` / SM8850 / ColorOS 17 / Linux `6.12.69-android16-6`）真机系统调用验证结果。

---

## 1. 为什么用 ADPF 范式取代「全局压频」作为主调度

v2.x 依赖全局 `scaling_max_freq` 裁切簇上限：优点是简单可控，但无法区分同一前台进程内的**关键渲染线程**与**后台杂活线程**——压频太低会憋卡主线程，放开上限又会让后台 worker 唤醒超大核白白烧电。

Google ADPF（对照 `hardware/google/pixel/power-libperfmgr/aidl` 的 `PowerHintSession.cpp`、`PowerSessionManager.cpp`、`UClampVoter.cpp`、`SessionTaskMap.cpp` 与 `SessionRecords.cpp`）给出了更本质的范式：
1. **按线程而非按整簇施控**：通过 Linux `sched_setattr(SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_*)` 给关键线程打 `uclamp.min` 保底（EAS 自动选大核 + 调速器按需拉频，线程一睡即回落），给非关键 worker 线程打 `POWER_EFFICIENCY` 风格的 `uclamp.max` 压顶（钉在能效簇，不唤醒超大核）。
2. **闭环而非拍脑袋**：以每条关键线程的无锁 `/proc/<pid>/task/<tid>/schedstat` 运行与排队等待增量（`run_delay`）驱动**归一化速度式非对称 PID**（超时快升 `PidPo`、流畅慢降 `PidPu`）+ `SessionRecords` 三级掉帧防抖（`LIGHT` / `MODERATE` / `SEVERE`）。
3. **热裕量外环（Thermal Headroom）**：实时监测壳温（`shell_back`/`shell_front`/`shell_frame`）与 CPU 温区，在逼近温控墙前提前平滑收紧 worker 上限与 PID 天花板，避免满频撞墙后断崖降频。
4. **绝不替换厂商 Power HAL**：保持 100% 静态 Rust 用户态（伪回锁友好、零 `/vendor` 改动、跨 Android 15–17 通用），通过 `sched_getattr` 协同读回与原生 PowerHAL 无冲突共存。

---

## 2. 核心架构与防冲突协议

| 模块/机制 | 实现要点（[rust/adpf.rs](../rust/adpf.rs)） |
| --- | --- |
| **单轴 `sched_setattr`** | 精确 56 字节 Linux 6.12 `struct SchedAttr`（AArch64 `274/275`、x86_64 `314/315`）。关键线程只写 `MIN` 轴（绝不覆盖外部 `MAX` 限顶）；worker 线程只写 `MAX` 轴（绝不污染 `MIN`）；释放与还原强制传 `UCLAMP_RESET_NONE (-1)` 清除内核 `user_defined` 标志位 |
| **RT / DL 绝对豁免** | `SCHED_FIFO (1)` / `SCHED_RR (2)` / `SCHED_DEADLINE (6)` 线程一律跳过；音频与同步 IPC（`AudioTrack`/`AudioOut`/`MediaCodec`/`ExoPlayer`/`Binder:`）移出 worker 压顶名单 |
| **原生 PowerHAL 防踩** | 仅追踪自身写入的 `owned_min`/`owned_max`；若内核 `cur_min >= want_min` 则零冗余写入（杜绝 TOCTOU 锁高）；归还时仅当 `cur == owned` 才重置，绝不覆盖原生正在保帧的会话，也不把历史瞬态值“诈尸”写回 |
| **多票 TTL 仲裁** | 复刻 `UClampVoter`：触摸（`CPU_LOAD_UP` 260ms）、应用切换首帧（`CPU_LOAD_RESET` 600ms，遵循 `launch_boost`）、PID 稳态票（`CPU_VOTE_DEFAULT`）取 `max`；非关键 worker 取 `POWER_EFFICIENCY` `uclamp.max` |
| **TID `starttime` 防复用 & 崩溃恢复** | 校验 `/proc/<pid>/task/<tid>/stat` 第 22 字段 `starttime`；活跃托管线程同步落盘至 `$DATA/.adpf.journal`（绑定 `boot_id`），`SIGKILL` / 崩溃后经 `journal-restore` 精准还原，稳态清空后删除文件不写闪存 |
| **低唤醒 & 熄屏停机** | 亮屏空闲无活跃票时 `next_due = None`（复用 1Hz `housekeeping`，零额外唤醒）；熄屏（即使 `screen_off_saver=0`）立即停机并释放全部线程 |
| **风驰（`hmbird_II`）协同** | `game_mode=official`（默认）进入游戏立即全量释放 ADPF 交还风驰；新增 `game_mode=adpf` 供非风驰机型或 A/B 对照由 ADPF 全面接管游戏线程 |

---

## 3. 独立代码审计与加固记录

v3.0.0 编码完成后经独立研究子代理全量审计，检出的 **4 项 P0、8 项 P1、6 项 P2（共 18 项）已全部修复并写入回归测试**：

- **P0 修复**：提高 `schedstat` 有效活跃与绝对延迟门槛（`d_exec >= 2ms || busy >= 8%`，且 `d_delay >= 1ms && slice_delay >= 400us`），杜绝光标闪烁/C-state 唤醒引发假卡顿风暴；`SessionRecords` 窗口收敛至 12 帧且 `missed == 0 || smooth_streak >= 6 || max <= target` 强制回落 `LIGHT`；重构为单轴 `owned_min/owned_max` 彻底消除原生 PowerHAL 锁高与还原诈尸；新增 `.adpf.journal`（`boot_id + starttime`）保证 `SIGKILL` 崩溃可还原。
- **P1 修复**：拆分 `MIN`/`MAX` 单轴调用与 `-1` 重置、纳入 `SCHED_DEADLINE` 保护、改用 `last_os_error()` 与 64 位安全变参；加入 `starttime` 防 TID 复用；重扫上限提至 512 且对淘汰/关闭 SF 线程做差集即时还原；熄屏强制释放；亮屏空闲归 1Hz 零额外唤醒；修复 PID 双积分器改用归一化单层速度式非对称 PID；`on_app_switch` 移至 `apply_profile` 之后避免切进官方游戏先污染再还原；移除音频/视频/Binder 压顶并加强 `surfaceflinger` `exe` 路径校验防冒充。
- **P2 修复**：`cmd.rs` `volatile()` 补齐 5 个 ADPF 易变键防每秒写闪存；同步 WebUI `v3.0.0` 文案、`MOCK_STATE` 与 `/adpf` 路由；修正 `adpf_target_fps`（拒绝 `1..29`）与 `base_worker=180` 校验一致性；`customize.sh` 正则防空白重复并保留 `config.ini.v2.bak`；完善假环境 `ESRCH` 模拟与 12 项专项回归（[tests/test_adpf_regressions.py](../tests/test_adpf_regressions.py)）。

---

## 4. 真机实测结果（一加 15 `PLK110` · ColorOS 17 `6.12.69-android16-6`）

在未修改任何系统分区的前提下，于已连接真机以隔离临时环境（真实 `/proc`、真实 `/sys` 温区、真实 AArch64 `SYS_SCHED_GETATTR=275` / `SYS_SCHED_SETATTR=274`、一次性可控子进程）实测：
- **真机原生环境摸底**：运行态 `sched_schedstats=1` 已默认启用，原生 `performance_hint` 在线，`shell_back`/`shell_front`/`cpu-*` 温区自动探测成功（`skin=27.3℃`、`cpu=33.2℃`、`headroom=100%`）。
- **首帧抬升与持久化**：进入测试应用后立即执行单轴 `sched_setattr(MIN=480)`（`syscalls=1/0` 零错误、`touched=1`），`.adpf.journal` 正确写入 `boot_id` 与线程 `starttime`（`9724 9724 3288095 480 -1`）。
- **TTL 到期自动归零**：600ms 后自动执行单轴 `UCLAMP_RESET_NONE (-1)` 重置（`syscalls=2/0`、`uclamp_min=0`、`touched=0`），`.adpf.journal` 自动删除，退出后机内零残留。
- **自动化回归**：`cargo clippy --all-targets -- -D warnings` 0 警告；x86_64 与 AArch64 `qemu-aarch64-static` 全套回归全部通过。

---

## 5. v3.2.0 深度审计加固补充

- **修复 `apply_critical_min()` 单向棘轮锁高（P0-D1）**：旧实现遇 `cur_min >= want` 一律跳过，导致在 `game-adpf` 或持续活跃场景下，触摸/首帧 boost 到期或热裕量收紧后 `uclamp.min` 永远锁死在高位；v3.2.0 改为仅当外部高于 `want`（`prev_owned != Some(cur_min)`）时退让，若内核现值正是本模块前一次写入的 `owned_min` 且 `cur_min > want`，则主动平滑下调至 `want`（并封顶不超过当前 `cur_max`）。
- **热裕量传感器与渲染线程完善**：`cpu_zones` 上限从 8 增至 24 并按编号排序（完整覆盖一加 15 的 4 颗超大核 `cpu-1-*` 温区）；`shell_back`/`shell_front`/`shell_frame` 全部按真实温区读取（壳温注入 `cvchg_shell_inject` 已随 v3.3.2 本地补丁移除）；`scan_threads()` 显式纳入主线程 `fg_pid`；移除过宽的 `"Worker"` 匹配并豁免 `RenderWorker`/`CompositorTile`。
