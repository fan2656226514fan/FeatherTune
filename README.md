<div align="center">

# 羽量调校 · FeatherTune

**面向 Snapdragon SM8850（一加 15 等）的 Linux 6.12 `sched_ext` 主调度与异构核能效优化模块**

CO-RE BPF `sched_ext` (`scx_feather`) + `schedutil` Closed-Loop DVFS · Zero-Dependency Rust Daemon · 3-Tier Core Allocation (`cpuset` + `affinity` / `hmbird`) · Event-Driven (`poll` + `inotify` + `evdev`) · ColorOS 17 Living Flow WebUI

[![Version](https://img.shields.io/badge/version-v5.0.0-2563eb.svg)](CHANGELOG.md)
[![Scheduler](https://img.shields.io/badge/primary-Linux_6.12_sched__ext-10b981.svg)](docs/SCHED_EXT_v5.md)
[![Language](https://img.shields.io/badge/Rust-0_external_crates-dea584.svg)](Cargo.toml)
[![Target](https://img.shields.io/badge/target-AArch64_static_ELF-0ea5e9.svg)](tools/build_arm64.sh)
[![Android](https://img.shields.io/badge/Android-15--17_(SDK_35--37)-3ddc84.svg)](docs/USAGE.md)
[![License](https://img.shields.io/badge/license-GPL--3.0-6366f1.svg)](LICENSE)

[核心理念](#核心理念) · [架构一览](#架构一览) · [sched_ext 主调度](#sched_ext-主调度scx_feather) · [一加 15 实机对比](#一加-15-实机-ab-验证摘要) · [核心分配双引擎](#核心分配双引擎core-allocation) · [安全与稳定](#安全与稳定边界) · [安装与使用](#安装与使用) · [构建与验证](#构建与验证) · [文档索引](#文档索引)

</div>

> [!NOTE]
> **当前版本：v5.0.0（`sched_ext` 主调度重构版）**。自 `v5.0.0` 起，FeatherTune 彻底移除旧版 Google ADPF 调度代码、属性与配置，全面切换为内嵌 CO-RE BPF 调度器 **`scx_feather`（Linux 6.12 `sched_ext` + `schedutil` 异构闭环调频）**，并保留 WALT/EAS 无损回退、一加风驰（`hmbird_II`/`CameraScene`）零冲突让渡与三层核心分配双引擎。充电与快充控温请使用独立配套项目 **[OP15Charge](https://github.com/mingzun09/OP15Charge)**，二者架构解耦、互不干扰，可无缝共存。

---

## 核心理念

所有调度策略均基于 **OnePlus SM8850 开源内核（WALT + `hmbird_II`）、ACK Linux 6.12 `sched_ext`/`schedutil` 源码与一加 15（ColorOS 17 / GKI `6.12.69`）实机 DTBO & `ftrace` 采集**：

- **内核态微秒级 `sched_ext` 主控，告别用户态轮询**：内嵌针对 SM8850 6+2 异构拓扑（`policy0` `cap=762 / C_dyn=238`、`policy6` `cap=1024 / C_dyn=588`）深度定制的 `scx_feather` CO-RE BPF 调度器，通过 4 级 vtime DSQ、紧凑装箱、24ms 帧间保频与 `scx_bpf_cpuperf_set()` 直接驱动 `schedutil`，无需修改内核镜像或分区，伪回锁设备安全。
- **日常流畅省电与复杂并发兼得**：关键渲染/输入/音频线程获虚拟截止时间奖励与 `SCX_KICK_PREEMPT` 毫秒级抢占；后台 `background`/`dex2oat` 严格隔离在性能簇子集（`CPU0..3`）并封顶，永不唤醒 `2.47×` 高动态功耗的超大核；紧凑装箱放大 `medium-cluster0` / `large-cluster1-` 深睡占比。
- **一加风驰（`hmbird_II` / `CameraScene`）零冲突协同**：默认 `game_mode=official` 进入游戏或打开相机时，守护进程自动卸载 `scx_feather` 并原子还原 `walt`，完整让渡给 `oplusHmbirdBpfManager`；同时提供 `game_mode=scx` 供无风驰机型或 A/B 实测使用。
- **非 SCX 内核无损回退 + 5 层 cgroup 守护保活**：不支持 `sched_ext`/BTF 的环境自动退回调优后的 WALT/EAS 触控感知护栏与核心分配；守护进程与 `service.sh` 内建 5 层 cgroup 逃逸（`cgroup2`/`freezer`/`cpuset`/`cpuctl`/`blkio`），清除 KernelSU 管理器后台不误杀。
- **Fail-Closed 可证伪、可回滚**：所有内核节点首次写入前先落盘绑定 `boot_id` 的还原日志；`scx_feather` 带 5s 内核看门狗与 `PR_SET_PDEATHSIG` 进程联退；正常退出、禁用、卸载或 `SIGKILL` 强杀均可 100% 恢复原厂态。

---

## 架构一览

```mermaid
flowchart LR
    subgraph Events["事件输入（主控制环 poll + 独立 feather-srv 控制面线程）"]
        E1["evdev 只读监听<br/>触摸屏(250ms静默) / 电源键"]
        E2["inotify 监听<br/>top-app/cgroup.procs · 配置 · 背光"]
        E3["独立控制面 (feather-srv)<br/>UNIX Socket (0600) · 127.0.0.1 HTTP (Token)"]
    end

    subgraph Daemon["feather (Rust 静态 ELF · 0 外部 crate · 5 层 cgroup 逃逸)"]
        FG["前台识别<br/>cgroup + oom_score_adj"]
        SCX["sched_ext 主控 (scx.rs)<br/>CO-RE 生命周期 · 热裕量外环<br/>cgroup v1 inode 推送 · 风驰/相机让渡"]
        CA["核心分配双引擎 (corealloc.rs)<br/>静态规则 / Top-N / Auto 负载分配"]
        POL["场景护栏 (policy.rs)<br/>非 SCX 无损回退 WALT/EAS<br/>迟滞状态机 · 交互/启动窗口"]
        JRN["Fail-Closed 还原日志<br/>.restore / .corealloc / .prop (boot_id)"]
    end

    subgraph Kernel["内核执行面（零内核修改 / 零分区修改 / 零充电写入）"]
        K0["scx_feather (CO-RE BPF struct_ops)<br/>4 级 vtime DSQ · Core Compaction<br/>SCX_KICK_PREEMPT · 5s Watchdog"]
        K1["schedutil + scx_bpf_cpuperf_set<br/>异构 cap=762/1024 折算 · 24ms 帧间保频<br/>卸载原子还原 walt"]
        K2["cpufreq 护栏 / cpuset / uclamp.max<br/>(WALT 回退与按需核心分配)"]
        K3["OPLUS 风驰 hmbird_II / CameraScene<br/>官方游戏/相机自动让渡 · fqm_dump 归因"]
    end

    E1 --> POL & SCX
    E2 --> FG --> POL & SCX & CA
    E3 --> POL & SCX & CA
    SCX --> JRN --> K0 --> K1
    CA --> JRN --> K2
    POL --> JRN --> K2 & K3
```

---

## `sched_ext` 主调度（`scx_feather`）

完整调研依据、场景矩阵与调优细节见 [docs/SCHED_EXT_v5.md](docs/SCHED_EXT_v5.md)：

| 机制 | 设计说明 |
| --- | --- |
| **O(1) Android 分层与 4 级 vtime DSQ** | 启动时将 `/dev/cpuctl/*` 目录 `kernfs_node->id` 推送至 BPF `cg_tier_map`，结合 `SurfaceFlinger` / 前台 TGID、渲染/音频/输入线程名与执行/休眠 EWMA 实时划入 `DSQ_CRIT`、`DSQ_PERF`、`DSQ_PRIME`、`DSQ_BG` |
| **异构大小核放置与紧凑装箱** | 运行时读取 `cpu_capacity` 与拓扑掩码；轻载在 `perf_mask`（`CPU0..5`）升序紧凑装箱放大深睡占比；仅持续重计算（`ewma_run≥3ms` 且达 `prime_util_thresh`）或冷启动/游戏/满速关键线程晋升超大核；后台严格锁在 `bg_mask`（`CPU0..3`），超大核永不拉取 `DSQ_BG` |
| **精准异构 `cpuperf` 闭环调频** | 针对 Linux 6.12 `schedutil` 共享域 `max()` 与 `cpu_capacity=762/1024` 折算公式（`perf = rel_target × cluster_cap / 1280`），配合 `ops.init()` 全核归零、`24ms` `CRIT` 帧间保频 + 过期空闲核清扫，兼顾 120Hz 稳频与静止深睡 |
| **无延迟抢占与零饥饿保证** | 关键任务唤醒遇核忙时主动 `SCX_KICK_PREEMPT` 优先抢占正在跑后台任务的核；单核亲和任务直投 `SCX_DSQ_LOCAL_ON`，入队校验 `cpus_mask` 交集非空，内置 `timeout_ms=5000` 内核看门狗 |
| **热裕量与低电量自适应** | 监测 `shell_back` / CPU 温区（自动跳过 `emul_temp > 0` 壳温区，确保与 `OP15Charge` 共存不致盲），逼近温控墙前优先收紧高功耗超大核并抬升晋升阈值；熄屏设 `prime_cap=0` 彻底封停超大核 |

---

## 一加 15 实机 A/B 验证摘要

实机环境：OnePlus 15（`PLK110`，ColorOS `V17.0.0`，Linux `6.12.69-android16-6`，`1272×2772`），使用可复现瞬态脚本 [`tools/bench_scx_ab.sh`](tools/bench_scx_ab.sh) + [`tools/parse_bench_ab.py`](tools/parse_bench_ab.py) 实测（详见 [docs/SCHED_EXT_v5.md §7](docs/SCHED_EXT_v5.md#7-一加-15-实机-ab-验证结果已验证数据)）：

| 场景与核心指标 | 原厂 ColorOS 17（`walt`） | FeatherTune v5.0（`scx_feather` + `schedutil`） | 对比变化 |
| --- | --- | --- | --- |
| **亮屏静止**：`policy0` / `policy6` 深睡占比 | `81.5%` / `9.9%` | **`84.0%` / `99.8%`** | 性能簇 +2.5 pp，超大核近 100% 深睡 |
| **亮屏静止**：高频（≥2.6GHz）占比 / 电池电流（USB 5V） | `0.2%` / `-142.2 mA` | **`0.0%` / `-174.7 mA`** | 零高频毛刺，待机电流低 `32.5 mA` |
| **UI 滑动**：`gfxinfo` P95 / P99 帧时间 | `11 ms` / `14 ms` | **`10 ms` / `12 ms`** | **P95 -9.1%，P99 -14.3%** |
| **UI 滑动**：`ftrace` 全任务 P99 / UI P99 唤醒延迟 | `533 µs` / `203 µs` | **`228 µs` / `177 µs`** | **全任务 P99 -57.2%，UI P99 -12.8%** |
| **UI 滑动**：任务迁移 / DVFS 调频频率 / `policy0` 深睡 | `12,807` / `1588/s` / `39.5%` | **`6,380` / `536/s` / `49.7%`** | 迁移 -50.2%，调频抖动 -66.2%，深睡 +10.2 pp |
| **应用冷启动**：计算器 / 设置中位数（`am start -W`） | `185 ms` / `159 ms` | **`187 ms` / `164 ms`** | 与原厂持平（+1.1% / +3.1%） |
| **4 路后台并发 + 滑动**：`policy0` 均频 / 深睡 / CPU0 温升 | `2362 MHz` / `0.0%` / `37.0℃` | **`1862 MHz` / `20.5%` / `33.6℃`** | **均频 -21.2%，低温 3.4℃，高输入延迟 -41.3%** |
| **4 线程持续重载**（1GB SHA-256 耗时） | `570 ms` | **`320 ms`** | **提速 43.9%** |
| **风驰协同与退出还原** | — | `game_mode=official` 瞬切 `disabled+walt`，0 次看门狗退出 | 零冲突、100% 无痕还原 |

---

## 核心分配双引擎（Core Allocation）

与 `sched_ext` 正交互补的 **纯 Rust 三层核心分配双引擎**（默认关闭 `core_alloc=0`，规则保存在 `$DATA/corealloc.conf` 并由 `inotify` 热重载）：

- **层 1 · 静态包级/线程级规则**：`pkg=perf` 与多分支通配 `pkg{RenderThread|UIThread}=prime`（语义核名 `prime`/`prime1`/`prime2`/`perf`/`mid`/`low`/`bg`/`all`），禁止 `*` 全局误伤系统进程。
- **层 2 · 动态 Top-1/Top-2 重线程**：`pkg{top2:Thread-}=prime1|prime2` 揪出国产游戏匿名高负载线程，自动豁免音频与 Binder IPC。
- **层 3 · 单应用 Auto 负载分配**：`pkg=auto(5:low|25:perf|60:prime)`，6s 滑窗 + 核容量归一化 + 自身负载扣除 + 8s 迁移防抖。
- **双后端 + 一键预设 + OPLUS 内核协同**：支持 8 组可选游戏/日常引擎预设、隔离 `/dev/cpuset/feathertune` + `affinity` / `hmbird` 双后端、高通 `core_ctl_isolated` 停核避让、`FdLru` 零重开采样、以及 `fqm_dump` 限频归因与 `bouncing_guard` / `game_opt_unlimit` / `core_alloc_skip_self` 可选按场景协同。

---

## 安全与稳定边界

1. **零内核/分区修改**：不刷写 `boot`/`init_boot`/`vbmeta`/`system`/`vendor`/`odm`，不携带 `.ko` 内核模块，伪回锁设备安全。
2. **Fail-Closed 还原日志 + 5s 内核看门狗**：所有写入先落盘 `boot_id` 还原日志；`scx_feather` 随进程退出即原子卸载，`SIGKILL` 后由 `journal-restore` 恢复 `walt` 与原值。
3. **5 层 cgroup 逃逸**：`feather _detach` 与守护进程启动时主动迁出 KernelSU Manager 应用 cgroup，防 `cgroup.kill` 与 ColorOS Hans 冻结。
4. **控制面隔离与防 XSS**：UNIX socket（`0600`）仅限 root；回环 HTTP 强制校验 `Host`、`Origin`、`X-Feather-Token` 与严格 CSP；WebUI 零 `innerHTML`。
5. **刻意不做的事**：不干预任何充电控制节点（交由 [OP15Charge](https://github.com/mingzun09/OP15Charge)）、不关闭或抬高系统温控墙、不盲改 WALT 全局阈值。

---

## 安装与使用

### 兼容要求
- **系统**：Android 15–17（SDK 35–37），`arm64-v8a`
- **内核**：Linux 6.12+ 启用 `CONFIG_SCHED_CLASS_EXT=y` 与 BTF 时自动启用 `scx_feather` 主调度；旧内核自动无损回退至 WALT/EAS 护栏
- **ROOT 管理器**：KernelSU / KernelSU Next / SukiSU / APatch / Magisk（无需 system 挂载）

### 安装步骤
1. 从 [Releases](https://github.com/mingzun09/FeatherTune/releases) 下载 `FeatherTune_v5.0.0.zip`，刷入并重启。
   - 从 `v4.x` 覆盖升级时自动备份 `config.ini.v4.bak`，注释清理旧版 ADPF 配置项并补全 `scx_*` 配置键（`game_mode=adpf` 自动迁移为 `game_mode=scx`），保留全部应用与核心分配规则。
2. 打开 WebUI（KernelSU / SukiSU / APatch 点「WebUI」；Magisk 点「操作」按钮打开带令牌本地页面）。
3. 保持默认 `mode=auto` + `scx_enable=1` + `game_mode=official` + `touch_aware=1` 即可。

### 常用命令（Android Root Shell）
```sh
CTL=/data/adb/modules/feather_tune/bin/ctl.sh

su -c "sh $CTL status"                       # 查看实时场景、频率上限、sched_ext 与核心分配状态
su -c "sh $CTL scx"                          # 查看 scx_feather 引擎状态、拓扑掩码、热裕量与 BPF 调度统计
su -c "sh $CTL corealloc"                    # 查看核心分配活跃租约、停放核与规则
su -c "sh $CTL doctor"                       # 全量环境诊断（拓扑、sched_ext、核心分配、fqm 限频归因、hmbird）
su -c "sh $CTL mode auto"                    # 切换模式：auto | daily | battery | game | perf
su -c "sh $CTL set scx_enable 0"             # 一键热回退至 WALT/EAS（传 1 恢复 sched_ext）
su -c "sh $CTL set scx_prime_bias 50"        # 调整超大核晋升倾向（0=最省电，50=均衡，100=最激进）
su -c "sh $CTL set game_mode official"       # 游戏档：official（让渡风驰）| scx | light | aggressive
su -c "sh $CTL restore"                      # 卸载 sched_ext、还原全部调速器/上限/核心分配并停用
```

---

## 构建与验证

### 目录结构
```text
FeatherTune/
├── scx/                 # Linux 6.12 sched_ext CO-RE BPF 调度器与静态 AArch64 加载器
│   ├── scx_feather.h    # BPF <-> 用户态 ABI 共享结构体与统计下标
│   ├── scx_feather.bpf.c# 4 级 vtime DSQ + Core Compaction + scx_bpf_cpuperf_set 闭环调频
│   └── scx_loader.c     # 静态链接 libbpf 1.5 内嵌加载器（PR_SET_PDEATHSIG + 行协议桥）
├── rust/                # 19 个模块化 Rust 源码（零外部 crate）
│   ├── main.rs          # 事件循环、CLI、_lock / _detach / _pid-is 与 5 层 cgroup 逃逸
│   ├── scx.rs           # sched_ext 主控、schedutil 协同、cgroup inode 推送与热裕量外环
│   ├── corealloc.rs     # 三层核心分配双引擎（静态/Top-N/Auto、cpuset+affinity/hmbird）
│   ├── policy.rs / freq.rs / fg.rs / events.rs / input.rs / hmbird.rs / tune.rs
│   └── battery.rs / props.rs / journal.rs / net.rs / icon.rs / cfg.rs / cmd.rs / topo.rs / state.rs / util.rs
├── module/              # 可刷入模块（service/customize/uninstall/webroot/etc/bin/{feather,scx_feather}）
├── tests/               # 假 Android 树 + 端到端 / 策略 / sched_ext / 核心分配 / WebUI / 打包回归测试
├── tools/               # BPF 与 ARM64 构建脚本、摘要校验、A/B 实机基准与解析脚本、全量发布验证
├── docs/                # sched_ext 主调度调研验证报告、重构/审计文档与构建使用说明
└── build.py             # LF 归一化、双 ELF 静态校验、6 处版本同步、Unix 权限打包与 GPL 源码归档
```

### 一键验证与打包（Linux / WSL）
```bash
# 1. 重编 CO-RE BPF 调度器与静态加载器（修改 scx/ 后执行）
bash tools/build_scx.sh

# 2. 全量验证（clippy -D warnings + Rust 单测 + x86 回归 + 静态 ARM64 + qemu-aarch64 全套回归 + 打包自检）
bash tools/validate_release.sh
```

---

## 文档索引

| 文档 | 内容 |
| --- | --- |
| [docs/SCHED_EXT_v5.md](docs/SCHED_EXT_v5.md) | **一加 15（SM8850）`sched_ext` 主调度调研、架构设计、场景矩阵与实机 A/B 验证报告** |
| [docs/REFACTOR_v2.md](docs/REFACTOR_v2.md) | 内核源码硬事实、参考项目取舍与刻意不做的边界 |
| [docs/AUDIT_v2.0.md](docs/AUDIT_v2.0.md) | 代码审计记录与安全边界 |
| [docs/USAGE.md](docs/USAGE.md) | 配置项说明、WebUI 通道排查、CLI 命令与实机基准指引 |
| [docs/BUILD.md](docs/BUILD.md) | BPF / Rust ARM64 交叉编译与测试环境说明 |
| [docs/HMBIRD.md](docs/HMBIRD.md) | 一加风驰内核（`hmbird_II` / `sched_ext`）机制分析与对照记录 |
| [CHANGELOG.md](CHANGELOG.md) | 全版本变更日志 |

## 许可协议

本项目采用 **[GPL-3.0](LICENSE)** 开源协议（`scx/` 内核 BPF 调度器及加载器为 `GPL-2.0-only`）。发布二进制时同步提供对应完整源码归档（`FeatherTune_<version>_source.zip`）。
