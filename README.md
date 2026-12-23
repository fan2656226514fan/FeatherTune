<div align="center">

# 羽量调校 · FeatherTune（AaTempSpoof 兼容修改版）

**面向 Snapdragon SM8850（一加 15 等）的 Google ADPF 范式主调度、三层核心分配双引擎与多协议 120W 恒压控充模块**

> [!IMPORTANT]
> **本仓库是个人修改版（Fork）**：基于上游 [mingzun09/FeatherTune](https://github.com/mingzun09/FeatherTune) **v3.3.2（66e54ca）**，针对 **AaTempSpoof v16** 共存做了本地适配：
> - **外部强控复位容错**：`COOL_DOWN/UFCS_CURR/FV_MAX` 的 `force_active` 被外部（OPLUS 充电栈）复位时，补票轮询 5s→2s、日志限频并点名实际被复位节点、45s 内抑制电流凹陷型 `TIMER_RESET`、放宽 `fallback_to_ufcs` 重试；
> - **自动伪插拔电源毛刺容错**：识别 AaTempSpoof 自动伪插拔的 2s MMI 断充瞬态，毛刺期与恢复后 9s 宽限窗冻结 `CV_UNLATCH`/PID 升流/`FAILSAFE`，恢复时重置 PID 与 failsafe 计数并保持原 `cv_only`/目标电流，不再误掉到 910mA 或掉 QC2；
> - **删除 3 项重复边缘功能**：`cvchg_shell_inject` 壳温注入、`charge_ctrl` 兼容充电限流、`cvchg_bypass_buck`（保留 `plc_bypass_active()` 旁路让渡检测）；
> - **更新源改指本 Fork**：`module/module.prop` 的 `updateJson`、`update.json` 的 `zipUrl`/`changelog`、README 安装链接均指向本仓库与其 Release。
>
> 补丁清单、上游更新后的重新适配流程与真机验证清单见 **[docs/FORK_MAINTENANCE.md](docs/FORK_MAINTENANCE.md)**。

Zero-dependency Rust Daemon · Google ADPF Per-Task UClamp PID & Thermal Headroom · 3-Tier Core Allocation (`cpuset` + `affinity` / `hmbird`) · Event-Driven (`poll` + `inotify` + `evdev`) · Multi-Protocol 120W CV & Velocity-PI Charging · Live Charging Curve Recorder · ColorOS 17 Living Flow WebUI

[![Version](https://img.shields.io/badge/version-v3.3.2%20compat-2563eb.svg)](CHANGELOG.md)
[![Release](https://img.shields.io/github/v/release/fan2656226514fan/FeatherTune?label=release)](https://github.com/fan2656226514fan/FeatherTune/releases)
[![Language](https://img.shields.io/badge/Rust-0_external_crates-dea584.svg)](Cargo.toml)
[![Target](https://img.shields.io/badge/target-AArch64_static--pie-10b981.svg)](tools/build_arm64.sh)
[![Android](https://img.shields.io/badge/Android-15--17_(SDK_35--37)-3ddc84.svg)](docs/USAGE.md)
[![License](https://img.shields.io/badge/license-GPL--3.0_%7C_kmod_GPL--2.0-6366f1.svg)](LICENSE)

[核心理念](#核心理念) · [架构一览](#架构一览) · [ADPF 主调度](#adpf-主调度闭环) · [核心分配双引擎](#核心分配双引擎core-allocation) · [调度策略](#调度策略) · [多协议恒压控充](#多协议恒压充电与温控闭环一加-15--13) · [安全与稳定](#安全与稳定边界) · [安装与使用](#安装与使用) · [构建与验证](#构建与验证) · [文档索引](#文档索引)

</div>

> [!NOTE]
> **当前版本：v3.3.2**。基于一加 15（ColorOS 17）实机 `/proc/oplus_freqreq_monitor/fqm_dump` 采样与 `oplus_bsp_game_opt.ko` 静态反汇编，在 v3.3.1（三层核心分配双引擎 + 8 组可选游戏预设 + `FdLru` 零重开采样 + UFCS 120W 极速爬坡）之上新增 **P0 只读 `freq_qos` 限频归因诊断**（`feather doctor` 按簇直接定位 `URCC/msm_performance`、`cpufreq_bouncing`、`thermal_cdev`、`scmi_limit`、`game_opt` 等限频源）与 **P1/P2 三项默认关闭的 OPLUS 原厂内核按场景协同选项**（`bouncing_guard`、`game_opt_unlimit`、`core_alloc_skip_self`，均严格 Fail-Closed 记入 `.restore.journal`，切场景/息屏/停用/崩溃 100% 原子还原，非一加机型静默跳过）。已完成 15 项 Rust 单元测试、`clippy -D warnings` 零告警、x86_64 与 AArch64 (`qemu-aarch64-static`) 全量回归测试及 `cvchg.ko` 6 道离线门禁核验。

---

## 核心理念

FeatherTune v2.x 不依赖「玄学参数」或激进篡改系统机制，所有落地策略均以 **OnePlus SM8850 开源内核（WALT + `hmbird_II` / `sched_ext`）与实机 ColorOS 17（GKI 6.12）只读分析** 为依据：

- **日常交互优先，空闲只裁顶端**：手指在屏幕上或应用切换启动窗口（3s）内完全放开上限，保持与原厂一致的流畅度；仅在空闲期裁掉频率表顶端能效最差的高频段，并适度收紧非 `top-app` cgroup 的 `cpu.uclamp.max`。
- **游戏不与风驰（`hmbird_II`）对抗**：默认 `game_mode=official` 进入游戏后彻底释放模块施加的全部频率上限、地板、`uclamp` 与 `boost` 修改，将选频与任务放置完整交还系统风驰框架，避免两套调度逻辑互相拉扯导致掉帧和升温。
- **极低开销的两线程事件驱动守护进程**：主控制线程单线程 `poll()` 同时监听 `inotify`、`evdev`（触摸屏/电源键）、`NETLINK_KOBJECT_UEVENT` 与内部唤醒管；独立控制面线程（`feather-srv` + 有界工作池）承接 UNIX socket、回环 HTTP 与异步图标提取，彻底消除网络慢连接与 `pm list` 对实时调度/快充环的阻塞。
- **可证伪、可回滚、Fail-Closed**：每个内核节点首次修改前先落盘持久化还原日志（绑定 `boot_id`）；持久化失败即拒绝写入；正常退出、禁用、卸载或守护进程被 `kill -9` 强杀均可完整还原。

---

## 架构一览

```mermaid
flowchart LR
    subgraph Events["事件输入（主控制环 poll + 独立 feather-srv 控制面线程）"]
        E1["evdev 只读监听<br/>触摸屏(250ms静默) / 电源键"]
        E2["inotify + uevent 监听<br/>top-app/cgroup.procs · 配置 · 背光 · 电源插拔"]
        E3["独立控制面 (feather-srv)<br/>UNIX Socket (0600) · 127.0.0.1 HTTP (Token)"]
    end

    subgraph Daemon["feather (Rust 静态 ELF · 0 外部依赖 · 钉低容量双核 · 50ms timer slack)"]
        FG["前台识别<br/>cgroup + oom_score_adj<br/>(零全 /proc 扫描)"]
        ADPF["ADPF 主调度闭环 (adpf.rs)<br/>单轴 uclamp 投票 + 非对称 PID<br/>Heuristic Boost / 热裕量外环"]
        CA["核心分配双引擎 (corealloc.rs)<br/>静态规则 / Top-N / Auto 负载分配<br/>core_ctl 停核过滤 / 风驰自动让渡"]
        POL["场景护栏引擎 (policy.rs)<br/>场景判定 + 迟滞状态机<br/>空闲频限护栏 / 风驰让渡"]
        CV["多协议控充引擎 (cvchg.rs)<br/>UFCS 120W 极速爬坡 / 峰值续接<br/>设备树电芯标定 / 速度型 PI 温控"]
        JRN["Fail-Closed 还原日志<br/>.restore / .adpf / .corealloc / .prop (boot_id)"]
    end

    subgraph Kernel["内核接口（仅安全可控节点）"]
        K0["sched_setattr / sched_getattr<br/>per-task uclamp_min / uclamp_max<br/>(-1 重置 / 防踩原生 PowerHAL)"]
        K1["cpufreq freq_qos (护栏)<br/>scaling_max/min_freq<br/>(释放写 cpuinfo_max/min)"]
        K2["隔离 cpuset + sched_setaffinity<br/>/dev/cpuset/feathertune · cgroup uclamp.max"]
        K3["hmbird_II (默认交还)<br/>显式规则走 prefer_cpu/cluster 协同"]
        K4["oplus-votable / cvchg.ko (可逆)<br/>UFCS/PPS 闭环 · 4 钩子默认全 0"]
    end

    E1 --> POL & ADPF
    E2 --> FG --> POL & ADPF & CA
    E3 --> POL & CA & CV
    ADPF --> JRN --> K0
    CA --> JRN
    POL --> JRN
    CV --> JRN
    JRN --> K1
    JRN --> K2
    JRN --> K3
    JRN --> K4
```

---

## ADPF 主调度闭环

v3.0 将 Google ADPF 的核心范式沉淀为主调度引擎（详述与审计记录见 [docs/ADPF_v3.md](docs/ADPF_v3.md)），让**线程级 `uclamp` 闭环**主导流畅度与能效，全局 `scaling_max_freq` 退居空闲/熄屏兜底护栏：

| 机制 | 设计说明 |
| --- | --- |
| **角色分层单轴控制** | 关键渲染链（UI 主线程、`RenderThread`、`hwuiTask`、游戏主/渲染线程、`SurfaceFlinger`/`RenderEngine`）仅写 `MIN` 轴按需抬升；纯后台 worker 线程仅写 `MAX` 轴施加 `POWER_EFFICIENCY` 压顶（留在能效簇，不唤醒超大核）；**绝对豁免 RT (`SCHED_FIFO/RR`)、`SCHED_DEADLINE`、音频/视频解码与 Binder 同步 IPC** |
| **无锁 `schedstat` 非对称 PID** | 读取关键线程 `/proc/<pid>/task/<tid>/schedstat` 增量，过滤 C-state 微唤醒假延迟（需 `d_exec≥2ms` 或 `busy≥8%` 且 `d_delay≥1ms`），以归一化速度式非对称 PID（快升慢降）+ 12 帧 `SessionRecords` 三级抖动分级（`LIGHT`/`MODERATE`/`SEVERE`）实时调节 `uclamp.min` |
| **多票 TTL 仲裁与热裕量外环** | 聚合触摸 `CPU_LOAD_UP`（260ms）、切换首帧 `CPU_LOAD_RESET`（600ms）、PID 稳态票与 `POWER_EFFICIENCY` 票；结合壳温/CPU 热裕量在撞温控墙前提前平滑收紧 worker 上限与 PID 天花板 |
| **原生 PowerHAL 零冲突协同** | 写前 `sched_getattr` 核查内核现值，外部更高时零冗余写入；校验 `starttime` 防 TID 复用；释放强制传 `UCLAMP_RESET_NONE (-1)` 清除 `user_defined`；重扫淘汰线程差集即时还原；`.adpf.journal` 保障 `SIGKILL` 崩溃零残留 |
| **低唤醒与风驰让渡** | 熄屏强制释放；亮屏空闲归 1Hz 兜底（零额外唤醒）；游戏默认 `official` 交还风驰，新增 `game_mode=adpf` 支持 ADPF 全接管游戏做 A/B 对照 |

---

## 核心分配双引擎（Core Allocation）

v3.3 新增与 ADPF 正交互补的 **纯 Rust 三层核心分配双引擎**（默认关闭 `core_alloc=0`，规则集中保存在 `$DATA/corealloc.conf` 并由 `inotify` 热重载）——ADPF 管**算力与频点需求（`uclamp`）**，核心分配管**物理核放置（`cpuset`/`affinity`/`prefer_*`）**：

| 维度 | 设计说明 |
| --- | --- |
| **层 1 · 静态包级/线程级规则** | 借鉴 `AppOptR`：支持包级兜底 `pkg=perf`、线程级多分支通配 `pkg{RenderThread\|UIThread}=prime`（多条命中按位 OR 合并）；内置运行时拓扑语义核名（`prime`/`hp-core`、`prime1`/`prime2`、`perf`/`p-core`、`mid`、`low`/`e-core`、`bg`、`all`）与数字范围自由组合，禁止 `*` 包级全局通配误伤系统进程 |
| **层 2 · 动态 Top-1/Top-2 重线程** | 借鉴 `thread-opt`：支持 `pkg{top1:Thread-}=prime1` 与 `pkg{top2:Thread-}=prime1\|prime2`，按实时 `/proc/<pid>/task/<tid>/stat` 增量揪出匿名高负载线程分置独立超大核，自动豁免音频与 Binder IPC 线程 |
| **层 3 · 单应用 Auto 负载分配** | 借鉴 `QixiaThreads`：支持 `pkg=auto` 与自定义阶梯 `pkg=auto(5:low\|25:perf\|60:prime)`，采用 **6 秒时间加权滑窗 + 核心容量归一化 + 自身负载扣除 (`subtract_self_loads`) + 连续 2 轮确认 + 8 秒迁移驻留防抖**，线程进入静默期自动归还租约 |
| **双后端与风驰协同** | 非风驰（WALT/EAS）默认隔离 `/dev/cpuset/feathertune/<mask>` + `sched_setaffinity` 双写（读前短路防冗余写，`core_alloc_cpuset=0` 可退纯亲和）；一加风驰（`hmbird_II`）`game_mode=official` 下默认自动让渡（`core_alloc_game_yield=1`），仅对显式配置了独立规则的游戏切至 `prefer_cpu`/`prefer_cluster` 协同 |
| **停核避让与双基线还原** | 实时过滤离线核与高通 `core_ctl_isolated` 停放核；严禁修改 `SCHED_FIFO/RR/DEADLINE` 线程；切前台 `0s / 1.5s / 5s` 零 eBPF 补扫捕获晚改名线程；首次写入前持久化 `(pid, tid, starttime, orig_aff, orig_cpuset)` 到 `.corealloc.journal`（防子线程继承受控目录污染基线），切出/停用/还原/崩溃后经 `journal-restore` 原子迁回原 Android cpuset 并清理空目录 |
| **一键引擎预设与 FD LRU 采样（v3.3.1）** | 内置 8 组可选游戏/日常引擎模板（`unity_dual`、`unity_single`、`ue_game`、`ue_render`、`ue_rhi`、`ue_game_rhi`、`anon_top2`、`daily_eco`）及 `clear` 清空，WebUI 单应用弹层按包名标星推荐、按需点选生效（默认不写任何规则）；热路径 `/proc` 采样与 ADPF 共用有界 `FdLru` + `pread(0)` 零重开机制，退线程/切前台/还原全量 `close_all()` 零泄漏 |
| **OPLUS 原厂内核按场景协同（v3.3.2）** | `feather doctor` 按需只读解析 `/proc/oplus_freqreq_monitor/fqm_dump` 逐簇归因限频源；提供 3 项默认关闭的可选协同开关（`bouncing_guard` 仅满速/ADPF/激进游戏暂关 50ms 弹跳限频、`game_opt_unlimit` 仅非风驰游戏暂清 `game_opt` 自身限频、`core_alloc_skip_self` 仅核心分配接管游戏期间拦截游戏自改绑核），全部 Fail-Closed 记入 `.restore.journal`，切出/息屏/崩溃 100% 原子还原 |

---

## 调度策略

| 场景 | 触发条件 | 空闲频率上限 (`perf` / `prime`) | 交互 / 启动期间上限 | `cpu.uclamp.max` (`bg / sys-bg / fg / top-app`) | 说明 |
| --- | --- | --- | --- | --- | --- |
| **日常 (`daily`)** | 亮屏默认 | `72%` / `62%`（随 `intensity` ±20%） | **100% / 100%** | `30 / 40 / 55 / 100` | 触摸或切应用 3s 内与原厂一致，离手后收紧高频 |
| **省电 (`battery`)** | 电量 ≤ 20% 且未充电 / 手动 | `50%` / `45%` | `75%` / `65%` | `25 / 35 / 40 / 60` | 兼顾基本跟手与低电续航 |
| **熄屏 (`sleep`)** | 熄屏 3 秒后（`screen_off_saver=1`） | `60%` / `50%` | 亮屏/电源键立即退出 | `20 / 30 / 30 / 100` | 不压 `top-app`，避免亮屏解锁与指纹识别卡顿 |
| **游戏 (`game`)** | 精确命中 `games.conf` / 应用规则 | **100% / 100%（完全释放）** | **100% / 100%** | **交还系统** | 默认 `official` 清理全部改动交给风驰；`light`/`aggressive` 仅作实验项 |
| **相机 (`camera`)** | 命中主流相机包名 | **100% / 100%** | **100% / 100%** | `30 / 40 / 55 / 100` | 厂商有独立 `hmbird` 相机场景，不压频 |
| **满速 (`perf`)** | 手动指定 / 应用规则 | **100% / 100%** | **100% / 100%** | `40 / 50 / 70 / 100` | 释放全频上限，仅轻约束后台 |
| **自定义 (`custom`)** | `apps.conf` 按应用配置 | 自定义 `20–100%` + 可选地板 | 同自定义值 | `30 / 40 / 55 / 100` | 覆盖自动场景，改动即时生效 |

> [!TIP]
> `games.conf` 已合并 AsoulOpt 公开游戏清单（328 个完整包名，严格按完整包名精确匹配，避免子串误判），也可通过 WebUI「应用」页或 `ctl.sh pkg add <包名>` 自由增删。

---

## 多协议恒压充电与温控闭环（一加 15 / 13）

移植自 [`aapplle/op13-cvchg`](https://github.com/aapplle/op13-cvchg)，直接运行在 FeatherTune 单线程事件循环内（默认关闭 `cvchg_enable=0`），面向第三方高功率快充协议提供恒压加速与闭环温控：

| 机制 | 说明 |
| --- | --- |
| **受控与让渡协议** | 仅接管 `UFCS (15)` 与 `PPS (8)`；原厂 `SVOOC (14)`、`PD (6)`、5V 充电及 ColorOS 旁路充电（`common/plc status=3/4`）全量交还原厂 |
| **设备树自适应标定与双芯均衡** | 启动自动读取 `oplus_spec,vbatt-ov-thr-mv` / `fv-mv` / `ufcs_full_normal_hw_vbat`；一加 15（`OV=4600mV`、`FV=4530mV`、`curr_max=10900mA`）自动收敛至 UFCS `4530mV`、PPS `4520mV`、`FAILSAFE 4550mV`；实时监测 `vbat_min_mv` 双芯压差（`>=60mV` 强制回退保守起步）与能量守恒校验的真实 USB 端口输入功率 `chg_in_w` |
| **120W 极速爬坡与可选短时维持** | UFCS 宽电压/温度裕量分层起步（`80% / 60% / 40%`）+ `500ms` 爬坡节拍 + 深度恒流抗微分踢腿，~1.5s 锁满 `10900mA`（物理斜率由内核 `+200mA/200ms` 护航），完整命中 120W 适配器 30 秒峰值窗，同时修复 `TIMER_RESET` 后高电量盲写 `10900mA` 撞 `HARD_RED`；可选 `cvchg_peak_boost=1`（默认关闭）经 **13 道刚性门禁**（仅熄屏静默 ≥15s、`<=41.5℃`、`<60%`、`<4.39V`、芯差 `<60mV`、限 3 次、18s 未达 `9800mA` 单次熔断）在低电量期安全续接 120W 峰值并标注 `PEAK_HOLD` |
| **速度型 PI 温控外环** | 30 秒滑动窗口斜率预测 + 非对称死区 + $I^2 R$ 电流缩放 + Anti-Windup + 温度×电压耦合动态恒压衰减（`>=45/47/48.5℃` 收紧 `-15/-30/-45mV`、1.0℃ 降温滞回）；电池温度 `≥50.0℃` 强制释放全部强控与钩子（`≤48.0℃` 恢复） |
| **可逆内核模块 `cvchg.ko`** | 仅在 `enable=1`、`cvchg_enable=1` 且 `cvchg_kmod_enable=1` 并检测到一加充电节点时**按需延迟加载**（关闭态零内核常驻；4 处 kprobe 钩子默认全 `0`，其中 `full_hook` 按需动态注册，跨模块读取全走 `copy_from_kernel_nofault()`）；加载后绑定 `/dev/cvchg_ctl` 看门狗（守护崩溃自动归零钩子），插线期关闭仅清钩子延后至拔线/退出再 `rmmod`；通过 6 道离线 ABI/kCFI/Dynamic SCS 门禁，无 `.ko` 或不匹配时自动回退纯用户态（PPS 上限 `≤4480mV`） |
| **崩溃兜底与充电期安全还原** | 所有 `oplus-votable`（含 `0444` 节点）与钩子写入均记入 `.restore.journal`，`SIGKILL` 强杀或卸载均可完整归还原厂；充电中点击还原提供「仅还原调度（`restore-sched`）/ 软移交全部停用」双路径，若处 `FAILSAFE` 过压期强制保留 `CHG_DISABLE=1` 直至拔线或电芯回落安全电压 |
| **全协议充电曲线记录（`chglog.rs`）** | 移植自 `op13-cvchg`，自动记录每次充电（含原厂 SVOOC/PD 与 UFCS/PPS 闭环）的 9 列 CSV（3s 采样、内存缓冲 30s 落盘、保留最近 20 会话），服务端计算梯形积分 Ah/Wh/等效容量与极值保真降采样，独立「充电」页提供 120Hz 双缓冲 Canvas 多维交互曲线（功率/电流/温度/SOC/单芯电压）与历史会话管理 |

详述、实机反汇编分析与 6 项离线 `.ko` 门禁见 [docs/CVCHG_OP15.md](docs/CVCHG_OP15.md)。

---

## v1.x → v2.x 核心重构对比

| 维度 | v1.x 旧实现 | v2.x 重构实现 |
| --- | --- | --- |
| **代码架构** | 单文件 `rust/cpu.rs` + 遗留 C / Shell 后端 | 22 个模块化 Rust 源码（0 外部 crate，静态 PIE ELF）+ 独立 GPL-2.0 `kmod/cvchg.c` |
| **频率释放语义** | 依赖 `scaling_max_freq` 读回值判归属，温控降频后永久漏释放 | 直接写回 `cpuinfo_max_freq` / `cpuinfo_min_freq`，兼容 `freq_qos` 聚合语义 |
| **前台与交互感知** | 每 10 秒 `dumpsys window` + 每秒扫 `/proc`，高开销且有锁竞争 | `inotify` 监听 `top-app/cgroup.procs` + `oom_score_adj` + `evdev` 触控/电源键 |
| **日常功耗与流畅度** | 固定上限 + 默认关闭厂商输入加速（首帧响应变差） | 触控/启动放开上限 + 空闲裁顶；默认保留厂商输入加速（`kill_boost=0`） |
| **快充与温控** | 伪造电池温度「充电加速」（绕过温保，高风险） | 移除温度伪装；v2.1 新增 `op13-cvchg` 移植的 UFCS/PPS 恒压 PID + 速度型 PI 温控闭环（DT 自适应、50℃ 强制归还、可逆 `cvchg.ko`） |
| **崩溃恢复** | 仅内存快照，守护进程被杀后把改过的值误当成原值 | 持久化 `.restore.journal`（绑定 `boot_id`，支持 `0444` procfs 还原），重启/崩溃/卸载自动回放 |
| **安全性** | APK 图标抠图经 shell 拼接；WebUI 存在 `innerHTML` XSS；`/status` 无鉴权 | 全部外部命令 `fork+execvp` 参数数组；WebUI 零 `innerHTML` + CSP；全接口 Token 鉴权 + 250ms HTTP 防慢连接阻塞 |
| **无效/危险项清理** | 包含 SCX 下无效的 `game_bg_cpus`、`target_loads`、`cpus_reserved` | 全部移除；旧版配置升级时自动无损迁移并备份（`config.ini.v1.bak`） |

---

## 安全与稳定边界

### 已落实的防护机制
1. **Fail-Closed 还原日志**：所有写入节点前记录原始值与 `/proc/sys/kernel/random/boot_id`；写盘失败则拒绝修改硬件；`service.sh` 在守护进程异常退出后立即执行 `journal-restore`。
2. **开机避让**：`service.sh` 等待 `sys.boot_completed=1` 与 cpufreq policy 就绪后再接管，避免把开机加速态误记为基线。
3. **进程与通信隔离**：UNIX socket（`0600`）仅限 root；回环 HTTP 强制校验 `Host`、`Origin`、`X-Feather-Token`（除静态页面与 `/version` 外全接口鉴权），设置 `X-Frame-Options: DENY`、严格 CSP 与 250ms 读超时 / 250ms 轮询预算。
4. **WebUI 防注入与充电期防误触**：全部列表与规则渲染改用 `document.createElement` + `textContent`，彻底杜绝恶意 `appLabel` 借 `window.ksu.exec` 提权执行命令；快充/过压保护期点击「还原频率与参数」弹出二次分流确认（仅还原调度或软移交全部停用）。
5. **零残留卸载与跨 Shell 锁隔离**：`service.sh` 内建 `feather _lock` / `_pid-is` 规避 Android `mksh` `FD_CLOEXEC` 与 `toybox tr` `/proc` 死循环；`uninstall.sh` 停止守护、回放日志、卸载 `cvchg.ko` 后带路径护栏清空 `/data/adb/feather/`，重装零旧配置残留。

### 刻意不做的事
- **不改调速器（governor）与系统温控（thermal）**：绝不关闭或抬高系统温控墙，绝不卸载或篡改系统/厂商内核模块（仅在启用时动态管理自身可逆辅助模块 `cvchg.ko`，停用或退出即自动归零并卸载）。
- **不写 WALT 全局阈值**：不盲改 `sched_upmigrate` / `sched_downmigrate` / `hispeed_*`，不快照瞬态 `sched_boost`。
- **不做伪造电池温度的「充电加速」**：旧版电池温度欺骗已移除；v2.1 新增的 `cvchg`（默认 `0` 关闭）通过 `oplus-votable` 恒压 PID + 速度型 PI 温控闭环控流，保留 `>=50.0℃` 交还原厂与 51℃ 原厂过温强杀，支持 `SVOOC` / `PD` / ColorOS 旁路充电自动让渡，并按设备树电芯 OV 自动推导安全电压红线（详述见 [docs/CVCHG_OP15.md](docs/CVCHG_OP15.md)）。
- **不做 SCX 下无效的盲目多核绑核**：`hmbird_II` 源码确认风驰生效期多核亲和会被扩回全核；默认关闭核心分配且 `game_mode=official` 自动让渡风驰，仅在非风驰场景走隔离 `cpuset + affinity`、显式风驰游戏规则走 `prefer_cpu/prefer_cluster`。

---

## 安装与使用

### 兼容要求
- **系统**：Android 15–17（SDK 35–37），`arm64-v8a`
- **ROOT 管理器**：KernelSU / KernelSU Next / SukiSU / APatch / Magisk（无需 system/vendor 挂载，兼容元模块）
- **硬件拓扑**：运行时自动探测 cpufreq policy、频点表、核心容量与屏幕刷新率，不硬编码机型

### 安装步骤
1. 从 [Releases](https://github.com/fan2656226514fan/FeatherTune/FeatherTune/FeatherTune/releases) 下载（或自行构建）`FeatherTune_v3.3.2.zip`（已装 `v2.1.2+` 可直接在 ROOT 管理器内在线更新），刷入并重启。
   - 覆盖升级会无损保留用户配置，逐键补全缺失配置项（含 `corealloc.conf`）并合并新版游戏名单。
2. **打开 WebUI**：
   - **KernelSU / SukiSU / APatch**：直接在模块列表点击「WebUI」。
   - **Magisk（或禁用 `ksu.exec` 的环境）**：点击模块「操作」按钮，自动唤起带鉴权令牌的本地浏览器界面（`http://127.0.0.1:7891/`）。
3. **推荐配置**：调度保持默认的 `mode=auto` + `game_mode=official` + `touch_aware=1` 即可；需要精细核池隔离或自动负载分核时，可在 WebUI「调度」页开启「核心分配双引擎」并在「应用」页为指定应用一键选定核心池/Auto 或编辑规则；需要第三方 UFCS/PPS 快充闭环时再于「充电」页开启「多协议恒压与温控闭环」（可选开启熄屏 120W 峰值短时维持）。

### 常用命令（Android Root Shell）
```sh
CTL=/data/adb/modules/feather_tune/bin/ctl.sh

su -c "sh $CTL status"                              # 查看实时场景、上限、ADPF、核心分配、cvchg.ko 状态与日志计数
su -c "sh $CTL adpf"                                # 查看 ADPF 热裕量、uclamp.min/worker_max、syscall 与原生保帧计数
su -c "sh $CTL corealloc"                           # 查看核心分配活跃租约、隔离 cpuset、停放核、FD LRU 命中与规则
su -c "sh $CTL corealloc presets"                   # 列出 8 组可选游戏/日常核心分配预设模板
su -c "sh $CTL corealloc preset com.tencent.tmgp.dfm ue_render" # 一键套用预设（传 clear 清空该应用全部规则）
su -c "sh $CTL corealloc set com.tencent.mm perf"   # 为单个应用设置包级核心池（支持 perf/low/prime/auto/follow）
su -c "sh $CTL corealloc add 'com.netease.yyslscn{top2:Thread-}=prime1|prime2'"  # 添加动态 Top-2 规则
su -c "sh $CTL doctor"                              # 全量环境诊断（拓扑、ADPF、核心分配、fqm 限频归因、hmbird、cvchg）
su -c "sh $CTL charge"                              # 查看电池/端口功率、设备树标定与 cvchg.ko 7/7 kprobe 健康码
su -c "sh $CTL chglog list"                         # 列出已保存的充电曲线 CSV 会话（支持 read <file|latest> / del <file>）
su -c "sh $CTL mode auto"                           # 切换模式：auto | daily | battery | game | perf
su -c "sh $CTL set intensity 50"                    # 调整空闲省电强度（0~100，默认 50）
su -c "sh $CTL set core_alloc 1"                    # 开启核心分配双引擎（0=关闭并原子迁回原 cpuset）
su -c "sh $CTL set bouncing_guard 1"                # 可选：满速/ADPF/激进游戏暂关 cpufreq_bouncing（日常保持原厂）
su -c "sh $CTL set game_opt_unlimit 1"              # 可选：非风驰游戏档暂清 /proc/game_opt 自身限频（不碰温控）
su -c "sh $CTL set core_alloc_skip_self 1"          # 可选：核心分配接管游戏时阻止游戏自身覆写亲和性
su -c "sh $CTL set cvchg_enable 1"                  # 开启多协议恒压与温控闭环（0=关闭并交还原厂）
su -c "sh $CTL set cvchg_peak_boost 1"              # 可选开启 120W 熄屏峰值短时维持（13 道门禁，默认关闭）
su -c "sh $CTL pkg add <包名>"                       # 将应用加入游戏名单（精确包名）
su -c "sh $CTL restore-sched"                       # 仅还原调度/频率/核心分配并暂停调度（不中断当前充电会话）
su -c "sh $CTL restore"                             # 安全软移交原厂充电、还原全部节点与租约并停用
```

---

## 构建与验证

### 目录结构
```text
FeatherTune/
├── rust/                # 23 个模块化 Rust 源码（零外部 crate）
│   ├── main.rs          # 主控制 poll 事件循环与 CLI 入口
│   ├── adpf.rs          # Google ADPF 范式主调度（单轴 sched_setattr、非对称 PID、热裕量、.adpf.journal）
│   ├── corealloc.rs     # 三层核心分配双引擎（静态语义/Top-N/Auto、隔离 cpuset + affinity/hmbird、.corealloc.journal）
│   ├── policy.rs        # 场景状态机、迟滞、交互窗口与空闲护栏
│   ├── props.rs         # 纯内存一次性渲染/ADPF 属性白名单管理（resetprop -n + .prop.journal）
│   ├── freq.rs          # cpufreq 上限/地板与 freq_qos 语义处理
│   ├── fg.rs            # top-app cgroup + oom_score_adj 前台识别
│   ├── events.rs        # inotify 事件监视
│   ├── uevent.rs        # Linux 内核 NETLINK_KOBJECT_UEVENT 充电插拔事件监听
│   ├── input.rs         # 只读 evdev 触摸屏与电源键监听
│   ├── hmbird.rs        # 风驰 hmbird_II 探测与实验钩子
│   ├── tune.rs          # cgroup uclamp.max / 静态 boost / I/O
│   ├── journal.rs       # boot_id 绑定的 fail-closed 还原日志（支持 0444 procfs）
│   ├── cvchg.rs         # UFCS/PPS 恒压 PID + 速度型 PI 温控闭环（DT 自动标定 & cvchg.ko 生命周期）
│   ├── chglog.rs        # 全协议充电会话 9 列 CSV 曲线记录、梯形积分分析与极值保真降采样
│   ├── charge.rs        # 电池遥测归一化与兼容降流保护（默认关闭）
│   ├── net.rs           # 独立 feather-srv 控制面线程（0600 UNIX socket + 令牌认证回环 HTTP + 有界工作池）
│   ├── icon.rs          # 线程安全缓存 + 有界后台线程 APK 图标提取（参数数组防注入）
│   └── cfg.rs / cmd.rs / topo.rs / state.rs / util.rs
├── kmod/                # 独立 GPL-2.0 可逆内核辅助模块 cvchg.c（含 /dev/cvchg_ctl 看门狗）与 6.12 符号 CRC 表
├── module/              # 可刷入模块文件（service/customize/uninstall/action/webroot/etc/bin）
├── tests/               # 假 Android 树 + 端到端 / 策略 / ADPF / 控充与曲线 / WebUI 桥 / 打包回归测试
├── tools/               # ARM64 交叉编译、cvchg.ko 构建与 6 道离线门禁校验、只读采样脚本与全量发布验证
├── docs/                # 重构设计、控充移植、代码审计、验证记录与使用/构建文档
└── build.py             # LF 归一化、6 处版本同步、ELF/.ko 校验、Unix 权限打包与源码归档
```

### 一键验证与打包（Linux / WSL）
需要 `rustc`（含 `aarch64-unknown-linux-gnu` target）、`aarch64-linux-gnu-gcc`、`qemu-aarch64-static`、`python3`、`node`：

```bash
# 全量验证（clippy -D warnings + Rust 单测 + x86 全套回归 + 静态 ARM64 + qemu-aarch64 全套回归 + cvchg.ko 6 道门禁 + 打包自检）
bash tools/validate_release.sh

# 单独校验 cvchg.ko（vermagic / this_module 0x640 / 双 MODVERSIONS CRC / 严格 kCFI / PAC / Dynamic SCS）
python3 tools/verify_ko.py module/bin/cvchg.ko kmod/op15_6.12.symvers

# 打包模块 ZIP、SHA-256 校验与 GPL 对应源码包（输出至 dist/）
python3 build.py
```

---

## 文档索引

| 文档 | 内容 |
| --- | --- |
| [docs/ADPF_v3.md](docs/ADPF_v3.md) | v3.0 Google ADPF 范式主调度设计、18 项审计加固与一加 15 真机 syscall 实测 |
| [docs/CVCHG_OP15.md](docs/CVCHG_OP15.md) | 一加 15 ColorOS 17 多协议恒压与闭环温控移植、`cvchg.ko` 6.12 适配与真机验证 |
| [docs/REFACTOR_v2.md](docs/REFACTOR_v2.md) | v2.0 重构设计依据：内核源码硬事实、参考项目取舍与刻意不做的边界 |
| [docs/AUDIT_v2.0.md](docs/AUDIT_v2.0.md) | 两轮代码审计完整报告（1 高危 / 10 中危 / 10 低危修复与保留边界） |
| [docs/VALIDATION_2.0.md](docs/VALIDATION_2.0.md) | x86_64 与 AArch64（`qemu-aarch64-static`）回归记录、产物哈希与未真机验证声明 |
| [docs/USAGE.md](docs/USAGE.md) | 详细配置项说明、WebUI 通道排查与 CLI 完整命令手册 |
| [docs/BUILD.md](docs/BUILD.md) | 本地与交叉编译环境配置指南 |
| [docs/HMBIRD.md](docs/HMBIRD.md) | 一加风驰内核（`hmbird_II` / `sched_ext`）机制分析与对照记录 |
| [CHANGELOG.md](CHANGELOG.md) | 全版本变更日志 |

---

## 参考与致谢

- 内核与厂商模块：[OnePlusOSS/android_kernel_oneplus_sm8850](https://github.com/OnePlusOSS/android_kernel_oneplus_sm8850/tree/oneplus/sm8850_b_16.0.0_oneplus_15) · [android_kernel_modules_and_devicetree_oneplus_sm8850](https://github.com/OnePlusOSS/android_kernel_modules_and_devicetree_oneplus_sm8850)
- 充电与闭环温控参考：[aapplle/op13-cvchg](https://github.com/aapplle/op13-cvchg)（`kmod/cvchg.c` 保持独立 `GPL-2.0` 协议并保留原作者版权归属）
- 核心分配参考：[SutoLiu/AppOptR](https://github.com/SutoLiu/AppOptR) · [cinitdev/QixiaThreads](https://github.com/cinitdev/QixiaThreads) · [reigadegr/thread-opt](https://github.com/reigadegr/thread-opt) · [murongruyan/muronggameopt](https://github.com/murongruyan/muronggameopt)
- 开源调度参考：[uperf](https://github.com/yc9559/uperf) · [fas-rs](https://github.com/shadow3aaa/fas-rs) · [MW_CpuTurboScheduler](https://github.com/MoWei-2077/MW_CpuTurboScheduler) · [Encore Tweaks](https://github.com/Rem01Gaming/encore) · [Magisk_AsoulOpt](https://github.com/nakixii/Magisk_AsoulOpt) · [KTweak](https://github.com/tytydraco/KTweak)

## 许可协议

本项目用户态守护进程、脚本与 WebUI 采用 **[GPL-3.0](LICENSE)** 开源协议；独立内核辅助模块 [`kmod/cvchg.c`](kmod/cvchg.c) 源自 [`aapplle/op13-cvchg`](https://github.com/aapplle/op13-cvchg) 并遵循 **GPL-2.0** 协议（与 Linux 内核一致）。发布二进制时同步提供对应完整源码归档（`FeatherTune_<version>_source.zip`）。
