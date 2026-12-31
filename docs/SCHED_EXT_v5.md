# 一加 15（SM8850）`sched_ext` 主调度调研、设计与实机验证报告（FeatherTune v5.0）

> 本文档面向 Snapdragon `SM8850`（一加 15 / `PLK110` / ColorOS 17 / GKI Linux `6.12.69`），完整记录 FeatherTune v5.0 **彻底移除 Google ADPF** 并重构为 **Linux 6.12 `sched_ext`（`scx_feather`）主调度 + WALT/EAS 无损回退 + 一加风驰零冲突协同** 的调研证据、场景矩阵、架构设计、关键参数、可复现 A/B 验证数据、改动范围边界与风险回滚方案。

---

## 1. 范围、平台现状与可改造点（SM8850 / 一加 15）

### 1.1 一加 15 实机与 DTBO / 内核硬事实（已验证）

数据来源：已连接一加 15 真机（`PLK110`，ColorOS `V17.0.0`，Build `PLK110_17.0.2.301(CN01)`，内核 `6.12.69-android16-6-g5fd39602326e-ab16372235-4k`）只读采集 + 设备树（DTBO）提取 + `OnePlusOSS/android_kernel_oneplus_sm8850` 与 `android_kernel_modules_and_devicetree_oneplus_sm8850` 开源代码核对。

| 硬件 / 内核维度 | `policy0`（性能簇 CPU0–5） | `policy6`（超大核簇 CPU6–7） | 调度工程含义 |
| --- | --- | --- | --- |
| 核心数与掩码 | 6 核（`0x3f`） | 2 核（`0xc0`） | 异构 6+2 双簇，无传统极小核簇 |
| `capacity-dmips-mhz` (DTBO) | `0x700`（`1792`） | `0x766`（`1894`） | 单核 IPC 相近，频率差距主导算力 |
| 内核 `cpu_capacity`（实机读回） | **`762`** | **`1024`** | `schedutil` 选频分母不同，BPF 调频必须按 `762/1024` 折算 |
| `dynamic-power-coefficient` (DTBO) | `0x00ee`（**`238`**） | `0x024c`（**`588`**） | **超大核动态功耗系数为性能簇的 2.47 倍**；日常轻载严禁被短任务唤醒 |
| 频率表（实机 `scaling_available_frequencies`） | `384 – 3628.8 MHz`（28 档） | `768 – 4396.8 / 4608 MHz`（27 档） | 2.6 GHz 以上能耗曲线陡峭 |
| `cpuidle` 状态与延迟（实机） | `WFI` (`1µs`) / `medium-cluster0` (`222µs`, residency `560µs`) | `WFI` (`1µs`) / `large-cluster1-` (`302µs`, residency `686µs`) | 紧凑装箱减少散核唤醒可显著抬高深睡占比 |
| 默认调速器与可用列表 | `walt`（可用：`hmbird walt conservative powersave performance schedutil`） | 同左 | 具备标准 `schedutil` 与原厂 `hmbird` |
| Linux 6.12 `sched_ext` & BTF | `CONFIG_SCHED_CLASS_EXT=y`、`CONFIG_BPF_SYSCALL=y`、`CONFIG_BPF_JIT=y`、`CONFIG_DEBUG_INFO_BTF=y` | `/sys/kernel/btf/vmlinux`（7.04 MB）、`/system/bin/bpftool` | 原生支持 CO-RE BPF `sched_ext_ops` 热加载与卸载 |

### 1.2 现有原厂调度链路与三大核心发现

通过实机 `ps -A`、`bpftool struct_ops list`、`/dev/cpuctl`、`/dev/cpuset`、`/proc/oplus_freqreq_monitor/fqm_dump` 与开源源码交叉验证，确认一加 15 现有调度栈包含四层：

1. **内核调度器与调速器层**：
   - 日常态：`/sys/kernel/sched_ext/state = disabled`，使用高通 **WALT**（`kernel/sched/walt/walt.c` + `cpufreq_walt.c`）。
   - **关键硬事实 A（`walt.c:2955`）**：`walt_update_task_ravg()` 入口明确 `if (task_on_scx(p)) return;`。因此任何 `sched_ext` 调度器挂载期间若停留在 `walt` 调速器，频率闭环将完全失明，**必须切换至支持 `scx_cpuperf_target()` 的 `schedutil`**（或如一加风驰编写专用 `hmbird` 调速器）。
   - **关键硬事实 B（`cpufreq_schedutil.c:190-239, 501-514` & `ext.c:5317`）**：
     - 内核在调用 `ops.init()` 前将所有 CPU 的 `rq->scx.cpuperf_target` 初始化为 `SCX_CPUPERF_ONE (1024)`；紧凑装箱下长期空闲的核若未在 `ops.init()` 与 `ops.update_idle()` 清零，会在 `sugov_next_freq_shared()` 的 `max()` 中永久锁高整簇频率。
     - `scx_cpuperf_target(cpu)` 返回原始 `perf`（不做容量缩放），而 `schedutil` 按 `next_freq = max_freq × (perf × 1.25) / arch_scale_cpu_capacity(cpu)` 计算频点；一加原厂 `hmbird_II_freqgov.c:150-157` 亦采用相同的 `mult_frac(freq, perf * 100 / tl, arch_scale_cpu_capacity(cpu))`。在 `policy0`（`cap=762`）上必须按 `perf = rel_target × 762 / 1280` 折算，否则轻载会被错误放大 1.68 倍顶上高频。
2. **一加风驰（`oplusHmbirdBpfManager`）`sched_ext` 预注册机制**：
   - 实机 `bpftool struct_ops list` 证实系统仅预注册 3 个未挂载的 `sched_ext_ops`（`181: hmbird_II_ops`、`196: multimedia_ops`、`211: CameraScene_ops`），日常全天候 `state=disabled`。
   - `hmbird_II.c` 中所有 vendor hook 均以 `if (hmbird_enable != HMBIRD_II_SCENE) return;` 保护，日常挂载自定义 `feather_scx` 时不会被劫持亲和性，且 `android_vh_scx_ops_enable_state` 卸载时仍会执行 `replenish_fair_dl_server()` 保护。
   - 进入游戏（默认 `game_mode=official`）或相机时，`FeatherTune` 立即卸载 `scx_feather` 并还原 `walt`，确保 `oplusHmbirdBpfManager` 零 `-EBUSY` 冲突接管。
3. **Android cgroup 与用户态限频治理缺口（可改造点）**：
   - 实机读取 `/dev/cpuctl/{top-app,foreground,background,system-background,display,touch}/cpu.uclamp.{min,max,latency_sensitive}` 全部为 `min=0.00 max=max lat=0`，`/dev/cpuset/background/cpus = 0-5`、`restricted/cpus = 0-7`——原厂未通过 `uclamp.max` 约束后台任务，也未把后台收敛在性能簇子集（导致 4 路后台并发时 `policy0` 6 核全忙 0% 深睡、均频 2.36 GHz）。
   - 用户态存在多路性能/温控服务：`android.hardware.power-service`、`vendor.qti.hardware.perf2-hal-service`、`vendor-oplus-hardware-performance-V1-service`、`vendor.oplus.hardware.urcc-service`、`thermal-engine-v2`、`android.hardware.thermal-service.qti` 及 `qti_cpufreq_cdev` / `scmi_limit_notify_cb`。定制调度器必须尊重下层 `freq_qos` / 温控墙，绝不绕过或关闭硬件热保护。

---

## 2. 调度思路横向对比与取舍

| 方案 | 调度粒度与机制 | 一加 15（SM8850）适用性 | 收益 | 代价与风险 | 结论与定位 |
| --- | --- | --- | --- | --- | --- |
| **调优 `sched_ext`（`scx_feather` + `schedutil`）** | 内核态 BPF `struct_ops` 接管 `select_cpu / enqueue / dispatch / update_idle / tick`，直接调用 `scx_bpf_cpuperf_set()` | **高（原生支持）**：GKI 6.12 已启 `CONFIG_SCHED_CLASS_EXT=y` + BTF，日常 `state=disabled` 空闲可挂载 | 微秒级任务分类、4 级 vtime DSQ、`SCX_KICK_PREEMPT` 零延迟抢占、紧凑装箱提深睡、后台强隔离且免修改内核/分区 | 需处理 `schedutil` 异构容量折算、帧间保频与风驰游戏/相机让渡；5s watchdog 防饥饿兜底 | **主调度方案（默认开启）** |
| **原厂 WALT / EAS + `schedutil` / `walt` 调参** | 窗口负载跟踪（WALT）+ 能耗模型选核 + 全局 sysctl（`sched_upmigrate` 等） | 原生内置 | 成熟稳定，开机即可用，无外部依赖 | 无法自定义 vtime 队列与跨类抢占；盲改全局 WALT 参数易破坏厂商标定且对突发与后台隔离粗糙 | **非 SCX / 禁用 / 异常时的无损回退路径** |
| **cgroup `uclamp` + `cpuset` + 核心分配（`corealloc.rs`）** | 通过 `cpu.uclamp.max`、隔离 `cpuset` 与 `sched_setaffinity` 限制资源边界 | 通用 Android 15–17 | 适合对特定应用/游戏线程做显式物理核池隔离（如 `UnityMain`/`RenderThread` 独享大核） | 纯用户态轮询难以及时响应微秒级唤醒与短突发；风驰生效期普通多核亲和会被内核扩回全核 | **与 `sched_ext` 正交互补（默认关闭，按需单应用启用）** |
| **Vendor Hint / PowerHAL / 原厂 `hmbird_II`** | 用户态 `PowerHAL` / `URCC` 注入 hint；游戏/相机由 `oplusHmbirdBpfManager` 加载闭源 BPF | 一加 ColorOS 17 专有 | 游戏与相机帧同步、触控预测与专有渲染管线深度耦合 | 闭源黑盒，不覆盖日常轻载与自定义后台隔离策略 | **游戏（`official`）与相机自动让渡；保留只读 `fqm_dump` 归因与可选协同开关** |
| **Google ADPF（已彻底移除）** | 用户态轮询 `schedstat` + `sched_setattr(uclamp)` 模拟 PID | 已移除 | 曾用于非 `sched_ext` 环境的单轴保帧 | 用户态轮询存在毫秒级滞后、高系统调用开销、单向锁高与原生 PowerHAL 抢锁风险 | **v5.0 彻底剔除（全仓零残留）** |

---

## 3. 全场景调度矩阵

| 场景类别 | 典型负载 | 负载特征 | 调度核心关注点 | `scx_feather` 策略映射 |
| --- | --- | --- | --- | --- |
| **日常轻载** | 社交聊天、图文浏览、信息流阅读、视频播放 | 高频短突发（0.3–2ms）+ 长空闲间隔；对首帧与滑动跟手敏感，总算力需求低 | 抑制 `policy0` 尾段高频、防止 0.4ms 微唤醒惊动超大核、放大 `medium-cluster0` / `large-cluster1-` 深睡占比 | `FT_MODE_DAILY`：`compact=1` 紧缩 `CPU0..5`，`prime` 仅接受 `ewma_run>=3ms` 重任务；离手 `perf_cap=74% / prime_cap=64%`，触控/活跃 `CRIT` 放开上限并给 24ms 帧间保频 |
| **复杂多任务** | 应用切换、分屏、后台 `dex2oat`/同步/备份并发时前台滑动、导航 | 前台渲染链与多路后台满载线程竞争同一 `policy0` 时钟域与核资源 | 绝对保障前台 `RenderThread`/`SurfaceFlinger`/`Input` 唤醒延迟与帧稳，防止后台拉满 6 核升温 | 后台分组经 `cg_tier_map`（`kernfs_node->id`）O(1) 归入 `FT_DSQ_BG`，限核 `bg_mask=CPU0..3` + `bg_cap=260`，前台 `CRIT` 经 `SCX_KICK_PREEMPT` 毫秒内抢占 |
| **相机场景** | 拍照、4K60/120 录像、夜景多帧合成 | ISP/HAL 实时流水线 + OPLUS 专属 `CameraScene_ops` | 杜绝与原厂 `CameraScene_ops` 争抢 `sched_ext` 槽位与频点 | 识别主流相机包名后自动进入 `yield_camera`：立即卸载 `scx_feather` 并还原 `walt`，完整交还原厂 |
| **高负载与游戏** | 3D 商业游戏、持续多线程计算、本地重载编译 | 持续高占空比多核吞吐；游戏对 1% Low 帧时间敏感，编译对吞吐和温控敏感 | 游戏默认与风驰零冲突；`game_mode=scx` 提供低时延双超大核分流；持续重载跑满多核且不触发热失控 | `game_mode=official`（默认）自动 `yield_hmbird`；`game_mode=scx` 切 `FT_MODE_GAME`（1.5ms 关键片 + `1024/1024` 上限 + 降低 `prime_util_thresh`）；纯重载通过 `ewma_run>=3ms` 自然铺满 `policy0+policy6` |
| **瞬态场景** | 应用冷/热启动、通知弹出、前后台快速切换 | 500–2000ms 内类加载/JIT/首帧构建并发突发，新进程初始 `util=0` | 克服 EWMA 冷启动滞后，立即给前台主链与类加载线程高频率与超大核加速 | `inotify` 监听 `top-app/cgroup.procs` 毫秒级置 `launching=1`：`launch_floor=860`、允许前台 `FG/CRIT` 上超大核、完全释放 `perf_cap/prime_cap` |
| **温控降频边界** | 高温环境、持续重载、边充边用 | 壳温 `shell_back`（`tz62`）逼近 42–46℃ 或大核结温逼近 75–84℃ | 在撞上硬件断崖温控墙前提前平滑降功耗，且与独立充电模块 `emul_temp` 互不致盲 | 热裕量外环自动跳过 `emul_temp > 0` 壳温区；随 `headroom` 下降优先收紧 `prime_cap`（最多 -50%）并抬高 `prime_util_thresh`（最高 960），`hr<40%` 再平滑收敛 `perf_cap`（最低 72%），不碰任何系统温控节点 |
| **低电量边界** | 电量 ≤ 20% 且未充电 / 熄屏待机 | 续航优先，需保留基本交互与亮屏指纹解锁流畅度 | 低电压制尾段高能耗频点与大核晋升；熄屏彻底停用超大核但绝不压死 `top-app` 解锁链 | `low_batt=1` 抬高 `prime_util_thresh +180`、`perf/prime` 收紧；`FT_MODE_SLEEP` 设 `prime_cap=0`（彻底屏蔽超大核）+ 电源键/亮屏 `evdev` 毫秒级退出 |

---

## 4. 专业调研与证据来源分级

| 资料类别 | 具体来源 | 提炼的关键机制与对本设计的直接指导 |
| --- | --- | --- |
| **上游内核实现** | ACK Linux 6.12 `kernel/sched/ext.c`、`ext.h`、`cpufreq_schedutil.c` | 验证 `ext.c:5317` 初始 `cpuperf_target=1024`、`SCX_OPS_KEEP_BUILTIN_IDLE` 可与 `ops.update_idle` 并存、`sugov_next_freq_shared` 对共享域取 `max()` 且除以 `arch_scale_cpu_capacity(cpu)`；5s runnable watchdog 防死锁 |
| **上游开源 `sched_ext` 实践** | `scx_lavd`（Igalia，虚拟截止时间 + 紧凑装箱 Core Compaction）、`scx_bpfland`（交互/批处理双队列分离 + 本地直投）、Linux `sched-ext.rst` 文档 | 吸收虚拟截止时间奖励、紧凑装箱放大 C-state 深睡、本地热缓存直投（`SCX_DSQ_LOCAL`）与关键任务抢占（`SCX_KICK_PREEMPT`）思路，针对移动端 6+2 异构拓扑与 Android cgroup v1 深度裁剪 |
| **厂商内核开源代码** | `OnePlusOSS/android_kernel_oneplus_sm8850`（`walt.c`、`cpufreq_walt.c`）与 `oplus_modules`（`hmbird_II.c`、`hmbird_II_freqgov.c`、`game_opt/cpufreq_limits.c`） | 验证 `walt.c:2955` 跳过 `task_on_scx(p)`、`hmbird_II` 钩子以 `hmbird_enable` 门控零冲突、以及 `hmbird_II_freqgov.c:150` 同源的 `arch_scale_cpu_capacity` 选频公式 |
| **一加 15 实机证据** | `PLK110`（ColorOS 17 / `6.12.69`）DTBO、`/sys/kernel/btf/vmlinux`、`bpftool`、`/dev/cpuctl`、`/dev/cpuset`、`fqm_dump`、`ftrace`、`gfxinfo`、`time_in_state`、`cpuidle` | 实测 `cpu_capacity=762/1024`、`dynamic-power-coefficient=238/588`、原厂 `uclamp.max=max` 缺口、两轮实机 A/B `ftrace`/`gfxinfo`/深睡/功耗/温升对照数据 |

---

## 5. `scx_feather` 架构、关键参数与改动范围

### 5.1 核心架构设计

1. **零内核修改、纯用户态 CO-RE 加载**：
   - `scx/scx_feather.bpf.c` 使用 NDK 27 `clang -target bpf` 针对实机 `/sys/kernel/btf/vmlinux` 编译为 CO-RE BPF ELF，内嵌于静态 AArch64 二进制 `module/bin/scx_feather`（链接静态 `libbpf 1.5`、`libelf`、`zlib`、`libzstd`，无 `PT_INTERP` 动态依赖）。
   - `scx_loader.c` 启用 `PR_SET_PDEATHSIG(SIGTERM)` + stdin EOF 监听：无论守护进程正常退出或 `SIGKILL`，加载器立即销毁 `bpf_link`，内核原子退回原厂 CFS/WALT。
2. **四级 vtime DSQ 与无饥饿数学不变量**：
   - `FT_DSQ_CRIT (1)`：SurfaceFlinger、关键渲染/输入/音频线程名、Android `display`/`touch`/`systemui` cgroup、前台主线程及高频短突发交互线程；获 `-slice` 虚拟截止时间奖励与 `SCX_KICK_PREEMPT` 抢占。
   - `FT_DSQ_PERF (2)`：常规前台与系统服务任务，默认在性能簇 `perf_mask`（`CPU0..5`）按紧凑顺序装箱。
   - `FT_DSQ_PRIME (3)`：仅持续重负载（`ewma_run_ns >= 3ms && util >= prime_util_thresh`）或启动/游戏/满速关键线程进入。
   - `FT_DSQ_BG (4)`：Android `background` / `system-background` / `dex2oat` / `restricted` cgroup 与 `nice >= 10` 任务；严格限定在 `bg_mask`（`CPU0..3`）消费，超大核永不拉取 `FT_DSQ_BG`。
   - **零饥饿不变量与防抖加固（融合 `hmbird_II` 深度研究提炼的 5 项机制）**：
     - 单核亲和任务直投 `SCX_DSQ_LOCAL_ON | cpu`；入队校验 `cpus_mask` 交集非空；`ops.timeout_ms = 5000`；
     - **O(1) 无锁位图抢占 + 100µs 抢占保护门槛（`PREEMPT_PROTECT_NS`）**：维护 `tier_cpu_mask[3]` + 无分支 `ctz16_u64()` 常数时间定位后台/前台受害核，前台任务刚起跑 `<100µs` 时暂缓打断防 L1/L2 缓存抖动（计数 `pskip`）；
     - **`FT_DSQ_BG` 33.3ms 防饥饿轮转（`BG_STARVE_NS`）**：仿 `hmbird_II` `DDL_LEVEL4`，后台队列等待超 33.3ms 且 `CRIT` 为空时在 `bg_mask` 核上提升 1 槽（计数 `bgrot`）；
     - **2048 槽静态预分配 `task_ctx_prealloc_map` + `exit_task` 清理**：内存高压下 `task_storage` 分配失败无缝兜底，绝不返回 `-ENOMEM`（计数 `tctxfb`）。
3. **精准异构 `cpuperf` 闭环、16 级双曲线目标负载与 24ms 帧间保频**：
   - 真实墙钟占空比 16ms 窗 EWMA（`feather_tick` 与 `feather_stopping` 增量严格无双计）。
   - **16 级双曲线非对称目标负载表（`asym_margin_pct[16]`）**：仿 `hmbird_II` `mul_tl (70:90:10)`，极轻载 `115%` 保静默、中低突发段给 `130–134%` 极速提频、中高负载平滑收敛至 `111–114%` 控功耗。
   - 按 `perf = rel_target × cluster_cap / 1280` 精确抵消 `schedutil` 1.25× 裕量与 `policy0` `cap=762` 缩放差异。
   - `CRIT`/启动帧写 `hold_until_ns = now + 24ms`：帧间微空闲期暂不瞬时清零 `cpuperf`（消除后台并发期帧间跌回 900 MHz 与高频震荡），超窗后由 `feather_running` 顺手清扫已过期空闲核归零，兼顾 120Hz 稳频与静止 84%+ 深睡。

### 5.2 关键配置参数（`/data/adb/feather/config.ini`）

| 参数键 | 默认值 | 取值范围 | 作用与调优说明 |
| --- | --- | --- | --- |
| `scx_enable` | `1` | `0 / 1` | 开关 `scx_feather` 主调度；`0` 或内核无 `sched_ext`/BTF 时自动无损回退 WALT/EAS |
| `scx_compaction` | `1` | `0 / 1` | 性能簇升序紧凑装箱；`1` 最大化 `medium-cluster0` 深睡占比，`0` 优先 `prev_cpu` 热缓存 |
| `scx_prime_bias` | `50` | `0 – 100` | 超大核晋升倾向：`0`（阈值 720 最省电）→ `50`（540 均衡）→ `100`（360 最激进） |
| `scx_preempt` | `1` | `0 / 1` | 关键线程唤醒遇核忙时主动 `SCX_KICK_PREEMPT` 抢占后台/普通核 |
| `scx_thermal_guard` | `1` | `0 / 1` | 壳温/CPU 热裕量外环（自动跳过 `emul_temp > 0` 壳温区，平滑收紧 `prime_cap` 与晋升阈值） |
| `game_mode` | `official` | `official / scx / light / aggressive` | `official` 自动卸载 `scx_feather` 交还风驰；`scx` 由 `scx_feather` 低时延游戏档接管 |
| `intensity` | `50` | `0 – 100` | 调节日常/省电/熄屏离手空闲上限偏移（±16%～±20%） |

### 5.3 分层改动范围、依赖条件与验证成本（伪回锁安全约束）

| 改动层级 | 本方案改动内容 | 依赖条件 | 风险与验证成本 |
| --- | --- | --- | --- |
| **Linux 内核 / Boot 分区** | **零修改**（保持原厂 GKI `6.12.69` 镜像与 AVB 完整） | 需 `CONFIG_SCHED_CLASS_EXT=y` + BTF（一加 15 原厂已具备） | 零刷机变砖风险，伪回锁设备安全 |
| **设备树（DTBO）** | **零修改**（运行时读取 `/sys/devices/system/cpu/cpu*/cpu_capacity` 与频点表） | 标准 cpufreq/topology sysfs | 零分区篡改，跨机型自适应 |
| **Vendor 分区 / PowerHAL / 温控** | **零修改**（不替换 PowerHAL、不改 `thermal-engine-v2`、不卸载厂商 `.ko`） | 保持原厂温控与 `oplusHmbirdBpfManager` 完好 | 零 OTA/兼容性破坏，低维护成本 |
| **Android 框架层** | **零修改**（无需 Xposed/Zygisk 注入框架；仅可选纯内存 `resetprop -n` 调整 `prop_adreno_no_aff`，默认关） | Root 权限读写 `/dev/cpuctl` 与 `bpf()` | 升级系统大版本后无需重适配框架 |
| **用户态模块 + CO-RE BPF（本仓库）** | `module/bin/feather`（Rust 守护进程）+ `module/bin/scx_feather`（CO-RE BPF 加载器）+ WebUI/脚本 | KernelSU / APatch / Magisk + Linux 6.12 `sched_ext` | 自动化双架构测试 234 项（~2 分钟）+ 真机瞬态 A/B 基准（~2 分钟） |

---

## 6. 观测体系、A/B 验证流程与通过/不通过标准

### 6.1 观测工具与指标真源

| 观测维度 | 工具 / 内核接口 | 采集指标与注意点 |
| --- | --- | --- |
| 帧率与掉帧 / 输入延迟 | `dumpsys gfxinfo <pkg> framestats`、`dumpsys SurfaceFlinger --latency` | `Total frames`、`Janky frames (%)`、`P50/P90/P95/P99` 帧时间、`High input latency`、`Slow UI thread` |
| 调度/唤醒延迟与任务迁移 | `ftrace`（`/sys/kernel/tracing/events/sched/{sched_wakeup,sched_switch,sched_migrate_task}`）或 `perfetto` | `sched_wakeup → sched_switch` 排队时延（全任务与 UI/Render 子集 P50/P95/P99）、跨簇迁移 `policy0 ↔ policy6`、`/proc/schedstat` |
| 频率分布与 DVFS 抖动 | `cpufreq/policy*/stats/time_in_state`、`ftrace power:cpu_frequency` | 硬件积分加权均频（**严禁仅靠轮询 `scaling_cur_freq`，存在显著观测者效应**）、高频段占比（≥72% max）、每秒调频次数 |
| 核心深睡与紧凑度 | `cpu0..7/cpuidle/state{0,1}/{time,usage}` | `medium-cluster0`（`222µs`）与 `large-cluster1-`（`302µs`）深睡时间占比及超大核唤醒次数 |
| 功耗与温度 | `power_supply/battery/{voltage_now,current_now,temp,capacity,status}`、`thermal_zone62/temp`（`shell_back`）、`thermal_zone10/temp`（`cpu-0-0`） | 整机电池电流/功率（插 USB 时需注明固定 5V 偏置并仅作同条件 A/B 差值参考；真续航需拔线长测）、壳温与 CPU 结温 |
| 冷启动与重载吞吐 | `am start -W`、4 线程 1GB `sha256sum`、`feather scx` BPF 统计 | `TotalTime (ms)`、墙钟耗时、`local/global/crit/prime/bg/preempt/starve/cpuperf`、`/proc/oplus_freqreq_monitor/fqm_dump` |

### 6.2 可测量通过 / 不通过标准（Acceptance Thresholds）

一加 15 屏幕当前日常渲染刷新率为 90/120 Hz（帧预算 `11.11ms / 8.33ms`），据此制定以下硬门槛：

| 指标 | 通过标准（相对原厂 `walt` 基线） | 依据说明 |
| --- | --- | --- |
| 日常滑动掉帧率与 `Slow UI` | `Janky ≤ 1.0%` 且无新增明显卡顿，`Slow UI == 0` | 90/120Hz 列表滑动下 <1% 单帧抖动人眼不可察觉 |
| 日常滑动 `P95 / P99` 帧时间 | `P95 ≤ 原厂 + 1ms`（且 ≤ 11ms），`P99 ≤ 原厂 + 2ms` | 守住 90Hz 单帧预算（11.1ms）并消除长尾卡顿 |
| UI/Render 唤醒延迟（`ftrace`） | `UI P95 ≤ 200µs` 且 `P99 ≤ 原厂` | 低于 0.2ms 确保不侵占 8.33ms 帧预算（<2.5%） |
| 冷启动 `TotalTime` | 中位数回归 `≤ +5%`（或 `≤ +10ms`） | 消除人类可感知的启动拖慢（~30ms 以下难以分辨） |
| 后台 4 路并发下前台流畅度 | `Janky ≤ 1.0%`、`P95 ≤ 11ms`、`Slow UI == 0`，且 `policy0` 均频降低 ≥ 15% 或 CPU 温度更低 | 体现后台隔离真实收益且不牺牲前台交互 |
| 亮屏静止能效 | `policy0` / `policy6` 深睡占比 ≥ 原厂，且 `hi-freq`（≥2.6GHz）占比 ≤ 原厂 | 保障日常阅读/待机续航不劣于原厂 |
| 持续重载性能回归 | 多线程计算耗时回归 `≤ +3%` | 严禁以牺牲满载算力换取跑分虚假省电 |
| 稳定性与回滚 | 0 次 watchdog 退出、游戏 `official` / 退出还原 100% 回到 `state=disabled` + `gov=walt` | 零内核告警、零残留硬红线 |

---

## 7. 一加 15 实机 A/B 验证结果（已验证数据）

测试脚本：[`tools/bench_scx_ab.sh`](../tools/bench_scx_ab.sh) 与解析器 [`tools/parse_bench_ab.py`](../tools/parse_bench_ab.py)（全程仅在 `/data/local/tmp/ft_bench` 运行，零分区修改，测试结束后自动恢复原厂 `walt` 并清理临时目录）。测试设备：一加 15（`PLK110`，ColorOS `V17.0.0`，`6.12.69-android16-6`，`1272×2772`，SOC 50%，环境壳温 `19.5–20.2℃`，ADB USB 5V 连接）。

> **迭代调优验证**：首轮实机 A/B（R1）暴露了 3 项瓶颈——并发期帧间即刻清零导致 `p95=13ms/p99=18ms` 与 `freq/s=2084`、短任务频繁唤醒超大核（空闲 `P6 wake=469`）、冷启动 `launch_floor=560` 偏低（计算器 `228ms`）。针对这 3 项完成 BPF 24ms 帧间保频、`ewma_run>=3ms` 超大核门槛与 `launch_floor=860` 优化后，第 2 轮（R2）实机复测结果如下：

### 7.1 R2 实机对照总表（原厂 `walt` vs FeatherTune v5.0 `scx_feather` + `schedutil`）

| 场景与指标 | 原厂 ColorOS 17（`walt`） | `scx_feather` v5.0（R2 调优后） | 变化幅度 | 判定 |
| --- | --- | --- | --- | --- |
| **1. 亮屏静止轻载（13s，Settings 静态页）** | | | | |
| `policy0` 深睡 `medium-cluster0` / WFI | `81.5%` / `12.0%` | **`84.0%`** / `10.2%` | **+2.5 pp 深睡**（R1: +14.4 pp） | **通过** |
| `policy6` 超大核深睡 `large-cluster1-` | `9.9%`（R1: `62.6%`） | **`99.8%`**（R1: `97.0%`） | **超大核近 100% 深睡** | **通过** |
| `policy0` 高频（≥2.6GHz）占比 | `0.2%`（R1: `4.0%`） | **`0.0%`** | **零空闲高频毛刺** | **通过** |
| 电池净电流均值（USB 5V，越负越省电） | `-142.2 mA`（R1: `-5.3 mA`） | **`-174.7 mA`**（R1: `-174.7 mA`） | **低 32.5 mA（~130 mW）** | **通过** |
| **2. 交互滑动（Settings 12 次快速滑动 + 3.5s `ftrace`）** | | | | |
| `gfxinfo` P50 / P90 / **P95** / **P99** 帧时间 | `9 / 10 / 11 / 14 ms` | **`9 / 10 / 10 / 12 ms`** | **P95 -9.1%，P99 -14.3%** | **通过（优于原厂）** |
| `gfxinfo` 掉帧数（率）/ `Slow UI` / 高输入延迟 | `1 (0.11%)` / `0` / `1744` | **`2 (0.21%)` / `0` / `1719`** | 掉帧极低，高延迟帧 -1.4% | **通过** |
| `ftrace` 全任务唤醒延迟 P50 / P95 / **P99** | `14 / 169 / 533 µs` | **`14 / 146 / 228 µs`** | **P95 -13.6%，P99 -57.2%** | **通过（优于原厂）** |
| `ftrace` UI/Render 唤醒延迟 P50 / P95 / **P99** | `14 / 136 / 203 µs` | **`16 / 137 / 177 µs`** | **UI P99 -12.8%** | **通过（优于原厂）** |
| 任务迁移总数（`sched_migrate_task`） | `12,807` | **`6,380`** | **-50.2% 迁移开销** | **通过（优于原厂）** |
| 调频事件频率（`cpu_frequency`/s） | `1,588.1 /s` | **`536.4 /s`** | **-66.2% DVFS 抖动** | **通过（优于原厂）** |
| 滑动期间 `policy0` 深睡 / `policy6` 均频 | `39.5%` / `933.9 MHz` | **`49.7%` / `883.2 MHz (100% 深睡)`** | **+10.2 pp 深睡，超大核零拉频** | **通过（优于原厂）** |
| **3. 瞬态冷启动（`am start -W`，各 3 轮）** | | | | |
| `com.coloros.calculator` 中位数 | `185 ms`（`199/165/185`） | **`187 ms`**（`259/180/187`） | `+2 ms`（`+1.1%`，R1→R2 缩短 41ms） | **通过** |
| `com.android.settings` 中位数 | `159 ms`（`158/161/159`） | **`164 ms`**（`160/164/170`） | `+5 ms`（`+3.1%`，R1→R2 缩短 11ms） | **通过** |
| **4. 复杂多任务（4 路 `background` 满载 + 前台 12 次滑动）** | | | | |
| `policy0` 加权均频 / 深睡占比 | `2,362.0 MHz` / `0.0%` | **`1,861.9 MHz` / `20.5%`** | **均频 -21.2%（-500 MHz），+20.5 pp 深睡** | **通过（优于原厂）** |
| CPU0 结束温度 / 电池结束电流 | `37.0℃` / `+214 mA` | **`33.6℃` / `+77 mA`** | **低温 3.4℃，低电流 137 mA** | **通过（优于原厂）** |
| `gfxinfo` P50 / P90 / P95 / P99 / 高输入延迟 | `7 / 8 / 8 / 11 ms` / `1666` | **`8 / 9 / 10 / 12 ms` / `978`** | P95≤10ms 稳健，**高输入延迟 -41.3%** | **通过** |
| 任务迁移总数 / `Slow UI` | `16,582` / `0` | **`7,581` / `0`** | **-54.3% 迁移，零慢 UI** | **通过** |
| **5. 持续重载（4 线程并发 1GB SHA-256）** | | | | |
| 完成耗时（越短越快） | `570 ms`（R1: `620 ms`） | **`320 ms`**（R1: `350 ms`） | **-43.9% 耗时（提速 1.78×）** | **通过（优于原厂）** |
| **6. BPF 运行稳健性与风驰切换** | | | | |
| 全程 BPF 调度总量 / `cpuperf` 写次 / 看门狗退出 | — | `309,075` 次 / `128,959`（R1→R2 降 76.5%）/ **`0` 次** | 零告警零异常退出 | **通过** |
| `mode game (official)` → `game_mode=scx` → `auto` | — | 瞬时切换 `disabled+walt` ↔ `enabled+schedutil` | 与 `hmbird_II` 零冲突 | **通过** |
| 结束复核（`scx_state` / `gov0` / `gov6` / 残留进程） | — | `disabled` / `walt` / `walt` / `0` | 100% 无痕还原 | **通过** |

> **诚实权衡说明**：在「4 路后台并发 + 滑动」场景下，原厂 WALT 将 `policy0` 全部 6 核顶在 `2.36 GHz`（`0%` 深睡、`37.0℃`、`+214 mA`）换取了 `P95=8ms / P99=11ms`；`scx_feather` 将后台压在 `CPU0..3` 并把 `policy0` 均频收敛至 `1.86 GHz`（`20.5%` 深睡、`33.6℃`、`+77 mA`），帧时间为 `P95=10ms / P99=12ms`（多出 1–2ms 仍稳居流畅区且高输入延迟反降 41.3%），以极小帧时间差换取显著的热与功耗裕量；若用户追求极致响应，可通过 `scx_prime_bias` 或 `intensity` 向性能侧微调。

---

## 8. 风险、回滚方案与结论置信度分级

### 8.1 风险与回滚保障

1. **内核级自动兜底（5s Watchdog）**：`feather_ops.timeout_ms = 5000`，任何极端调度滞留由 Linux 6.12 内核自动卸载 `feather_scx` 回退 CFS/WALT，不会死机。
2. **进程级自动解绑（`PR_SET_PDEATHSIG` + `bpf_link` fd）**：守护进程正常退出或 `SIGKILL` 崩溃时，`scx_feather` 立即关闭 `bpf_link` 卸载 BPF；`service.sh` 随即触发 `feather journal-restore` 依据绑定 `boot_id` 的 Fail-Closed 还原日志 `.restore.journal` 将 `scaling_governor` 与 `rate_limit_us` 原子还原为 `walt`。
3. **三层快速回滚入口**：
   - **热切换回退 WALT（不断服务）**：WebUI 关闭「`sched_ext` 主调度」或执行 `ctl.sh set scx_enable 0`，毫秒级卸载 `scx_feather` 并还原 `walt`，自动转由调优 WALT/EAS 护栏接管。
   - **一键停用全量还原**：WebUI 点击「还原频率与参数」或 `ctl.sh restore`。
   - **彻底卸载**：ROOT 管理器卸载模块后 `uninstall.sh` 自动停进程、回放全部日志并带路径护栏清理 `/data/adb/feather/`，系统 100% 恢复原厂态。
4. **KernelSU 后台清理免疫**：`rust/util.rs` 实现 5 层 cgroup（`cgroup2`/`freezer`/`cpuset`/`cpuctl`/`blkio`）逃逸、`feather _detach` 双 fork 脱壳与 `boot_id` 过期停止标记自动清理，彻底避免划掉 KSU 管理器误杀守护进程或跨重启误停。

### 8.2 结论置信度分级（严格区分实证、推断与待测假设）

- **已验证结论（有实机数据、内核源码或自动化测试直接证明）**：
  1. 一加 15（ColorOS 17 / `6.12.69`）原生支持 `sched_ext` + BTF，日常 `state=disabled`，`scx_feather` 可零报错通过实机 BPF 校验器挂载、运行与卸载，且进入游戏 `official` / 相机可零冲突让渡 `hmbird_II` / `CameraScene`。
  2. `walt` 调速器跳过 `task_on_scx(p)`（`walt.c:2955`），`sched_ext` 必须配合 `schedutil` 并按实机 `cpu_capacity=762` 折算 `scx_bpf_cpuperf_set()`，同时在 `ops.init()` 与 `ops.update_idle()` 清零空闲核 `cpuperf_target`。
  3. 实机 R2 A/B 数据证明：`scx_feather` 在亮屏静止（深睡 +2.5pp、超大核 99.8% 深睡、电流低 32.5–169 mA）、UI 滑动（P95 10ms / P99 12ms 优于原厂 11ms/14ms、P99 唤醒延迟 -57.2%、迁移 -50.2%、DVFS 抖动 -66.2%、深睡 +10.2pp）、4 路后台并发（均频 -21.2%、低温 3.4℃、高输入延迟 -41.3%）与 4 线程重载（提速 43.9%）上全部达到或超越通过标准。
  4. Google ADPF 代码、配置键、接口、属性与文档已彻底剔除；WSL 双架构（x86_64 + `qemu-aarch64-static`）全量回归 234 项全部通过。
- **基于资料的推断（依据公开文献、上游内核实现与厂商源码推导）**：
  1. 跨机型兼容性：通过运行时读取 `cpu_capacity`、`related_cpus` 与 `/dev/cpuctl/*` inode，`scx_feather` 理论上适用于所有启用 `CONFIG_SCHED_CLASS_EXT=y` + BTF 的 Android GKI 6.12+ ARM64 机型（6+2 / 4+4 / 1+3+4），不支持 `sched_ext` 的旧内核会自动退回 WALT/EAS 路径。
  2. `scx_feather` 在高负载触发壳温 42–46℃ 时，优先收紧 `2.47×` 高动态功耗系数超大核并抬升晋升阈值，可延缓撞上硬件 `thermal-engine-v2` 断崖降频的时间点（逻辑已由 `test_scx_regressions.py` 假温区闭环验证，物理温升曲线需高温实机长跑确认）。
- **需要实机验证的假设（受当前短时桌面 USB 连接条件限制，建议后续补充长测）**：
  1. **拔线长周期真实续航（SOT）**：当前电流测量在 USB 5V 连接下取得，虽同条件 A/B 差值一致指向省电，但完整 8 小时亮屏/待机综合续航收益需拔线复测（同亮度/网络/刷新率 ABBA 两组各 ≥ 2 小时）。
  2. **大型 3D 商业游戏 30 分钟长时热稳态对比（`game_mode=official` 风驰 vs `game_mode=scx`）**：需在《原神》/《崩坏：星穹铁道》/《三角洲行动》实机 30 分钟跑图中对比 1% Low 帧、整机功耗与最高壳温（当前默认 `game_mode=official` 完整让渡风驰，零回归风险）。
  3. **真实导航 + 微信语音/视频通话 + 4K60 录像多场景并发长测**：确认相机让渡（`yield_camera`）与多路后台保活（音频/定位白名单）在数小时真实外场使用中无异常断流或杀后台。
