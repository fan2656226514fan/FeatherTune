<div align="center">

# 羽量调校 · FeatherTune

**面向 Snapdragon SM8850（一加 15）的 Linux 6.12 `sched_ext` 主调度、硬件甜点标定与全栈能效研究**

CO-RE BPF `sched_ext` (`scx_feather`) · `schedutil` 异构闭环调频 · 零依赖静态 Rust 守护进程 · 三层核心分配双引擎 · ColorOS 17 Living Flow WebUI

[![Live Dashboard](https://img.shields.io/badge/GitHub_Pages-在线预览极客湾能效看板-0ea5e9?style=for-the-badge&logo=githubpages&logoColor=white)](https://mingzun09.github.io/FeatherTune/)
[![SM8850 Report](https://img.shields.io/badge/研究报告-SM8850_全核架构与功耗实测-10b981?style=for-the-badge)](docs/SM8850_CPU_POWER_REPORT.md)
[![Releases](https://img.shields.io/badge/Release-v5.0.1-2563eb?style=for-the-badge)](https://github.com/mingzun09/FeatherTune/releases)

[![Scheduler](https://img.shields.io/badge/Primary-Linux_6.12_sched__ext-10b981.svg)](docs/SCHED_EXT_v5.md)
[![Rust](https://img.shields.io/badge/Rust-0_external_crates-dea584.svg)](Cargo.toml)
[![Target](https://img.shields.io/badge/Target-AArch64_Static_ELF-0ea5e9.svg)](tools/build_arm64.sh)
[![Android](https://img.shields.io/badge/Android-15--17_(SDK_35--37)-3ddc84.svg)](docs/USAGE.md)
[![Tests](https://img.shields.io/badge/Tests-234_x86__64_%2B_QEMU_ARM64_Passing-22c55e.svg)](tools/validate_release.sh)
[![License](https://img.shields.io/badge/License-GPL--3.0_%2F_BPF_GPL--2.0-6366f1.svg)](LICENSE)

[在线交互看板](https://mingzun09.github.io/FeatherTune/) · [SM8850 硬件实测](#sm8850-硬件实测与极客湾能效曲线) · [架构与 sched_ext](#架构一览与-scx_feather-主调度) · [实机 A/B 验收](#一加-15-实机-ab-验收原厂-vs-优化前后) · [核心分配双引擎](#核心分配双引擎core-allocation) · [安装与回滚](#安装使用与四级回滚) · [研究档案全索引](#研究档案与可复现数据索引)

</div>

> [!TIP]
> **在线交互预览**：访问 **[FeatherTune GitHub Pages 能效看板](https://mingzun09.github.io/FeatherTune/)**（零外链 CDN、内置深/浅色模式与悬停 OPP 探针），直接交互探索 SM8850 性能-功耗曲线、反预取缓存延迟阶梯、8×8 核间一致性热力图、FeatherTune 优化前后 A/B 数据及 5 张 240 DPI 高清原图。

> [!NOTE]
> **架构边界说明**：自 `v5.0.0` 起，FeatherTune 彻底移除旧版 Google ADPF 与充电控制代码，聚焦 **纯 CPU 调度与能效优化**（主调度 `scx_feather` CO-RE BPF + WALT/EAS 无损回退 + 一加风驰 `hmbird_II`/`CameraScene` 零冲突让渡）。一加 15 充电加速、温控闭环与解容请使用独立解耦配套项目 **[OP15Charge](https://github.com/mingzun09/OP15Charge)**，二者可零冲突共存。

---

## SM8850 硬件实测与极客湾能效曲线

与传统凭经验拍脑袋设频不同，FeatherTune 的每一条调度阈值、超大核晋升门槛、跨簇迁移门控与甜点上限，均源自自研静态 AArch64 微基准 [`tools/sm8850_microbench.c`](tools/sm8850_microbench.c) 在 **一加 15（`PLK110` / ColorOS 17 / GKI `6.12.69`）** 上的真实硅片标定（双传感 `P_usb + 2S P_batt` 扣减基线 + 匹配 5.0s 电量计周期的 5.6s 无混叠采样）。

<p align="center">
  <a href="https://mingzun09.github.io/FeatherTune/">
    <img src="docs/assets/chart_geekerwan_perf_power.png" alt="Snapdragon SM8850 极客湾风格性能-功耗曲线" width="100%" />
  </a>
</p>

### 实机揭示的 4 项硬核架构事实

| 发现维度 | 一加 15 (`SM8850`) 实机证据 | 对调度器的直接指导 |
| --- | --- | --- |
| **全大核 2+6 异构能效差 `2.39×`** | 无传统小核；性能核 `policy0`（`CPU0–5`, `variant=0x2`, `cap=762`, `dynP=238`）与超大核 `policy6`（`CPU6–7`, `variant=0x3`, `cap=1024`, `dynP=588`）同频 IPC 几乎一致（`5.32 vs 5.30 GOPS/GHz`），同等 `~2.44 W` 功耗下 6T 性能簇输出 **`66.7 GOPS`** vs 2T 超大核 **`28.4 GOPS`** | 抬升全大核 `prime_thresh`（默认 `540 → 680`）与持续门槛（`3ms → 4ms`），常规并发与后台严守性能簇 |
| **超大核 `3.65 GHz` 以上指数悬崖** | `policy6` 单核 `3.13 GHz` 仅 `1.79 W`；跨过 `3.65 GHz` 后 `3.97 GHz` 跃至 **`3.92 W`**，`4.61 GHz` 飙至 **`5.37 W`（`4.6 GOPS/W`、`54.4℃`）** | `daily` 冷启动保持双簇 100%，**日常触控交互将超大核封顶于 `79% (~3.65 GHz)`**，切掉 **69%** 峰值功耗且零掉帧 |
| **跨簇通信延迟断层 `4.2×–5.3×`** | 64B 独占缓存行原子 ping-pong 实测：性能簇内 **`42.5 ns`**、超大核簇内 **`33.8 ns`**、跨簇飙升至 **`179.4 ns`**，叠加超大核 `302 µs` 深睡退出代价 | 禁止交互期普通 `FG` 任务跨簇溢出超大核，收紧超大核窃取 `DSQ_CRIT` 积压门槛（`≥2 → ≥3`） |
| **超大核独享 `512 KiB` 私有极速缓冲** | 反预取 XOR 索引追逐实证：`CPU0` 在 `64 KiB` 溢出 L1D（`2.00 → 6.26 ns`），`CPU6` 在 **`16–512 KiB` 恒定 `1.67–1.85 ns (6.1–6.8c)`** 且 DRAM 延迟低 **30%**（`85.2 vs 121.1 ns`），16 MiB 混合随机负载 2T 超大核（`141.2 Mops/s`）反超 6T 性能簇（`110.4 Mops/s`） | 单/双线程重延迟与大工作集场景（冷启动、重度游戏主线程 + 渲染线程）精准定向投放 `CPU6–7` |

### SM8850 三段甜点频率速查（详见 [完整报告](docs/SM8850_CPU_POWER_REPORT.md)）

| 甜点分段 | `policy0` 性能簇 (`CPU0–5`) | `policy6` 超大核簇 (`CPU6–7`) | 适用负载与 FeatherTune 映射 |
| --- | --- | --- | --- |
| **① 低频极省电段** | **`0.79 – 1.44 GHz`** (`34.2–39.8 GOPS/W`, `V_rel 1.00–1.09`) | **`1.13 – 1.86 GHz`** (`13.9–15.6 GOPS/W` 2T) | 静止阅读、视频硬解、低电/省电档（锚定 `2.11G / 1.86G`）、轻中载高刷游戏 |
| **② 中频黄金均衡段** | **`1.79 – 2.50 GHz`** (`24.7–30.0 GOPS/W` 6T, `V_rel 1.16–1.28`) | **`2.23 – 3.13 GHz`** (`10.2–13.0 GOPS/W` 2T) | 120Hz 日常滑动、后台并发、导航；日常离手锚定 **`2.50G / 2.30G`** |
| **③ 高频边界 / 悬崖** | `2.61 – 3.63 GHz`（单核 `1.82 W`） | **`3.65 GHz` 边界**；`3.97–4.61 GHz` 悬崖（`3.92→5.37 W`） | 仅冷启动 500ms 冲刺与游戏重载；日常触控交互止步 `3.65 GHz` |

---

## 一加 15 实机 A/B 验收（原厂 vs 优化前后）

<p align="center">
  <a href="https://mingzun09.github.io/FeatherTune/">
    <img src="docs/assets/chart_feathertune_ab.png" alt="FeatherTune SM8850 甜点优化前后一加 15 实机 A/B 对比" width="100%" />
  </a>
</p>

测试脚本：[`tools/bench_scx_ab.sh`](tools/bench_scx_ab.sh) + [`tools/parse_bench_ab.py`](tools/parse_bench_ab.py)（`PLK110` / ColorOS 17 / `6.12.69`，室温背壳 `19.7–20.5℃`，零分区改动）：

| 场景与核心指标 | 原厂 `WALT` | `v5.0.0` 优化前 (R3) | **`v5.0.0+` 甜点优化 (R5)** | 优化收益（对比 R3 / 原厂） |
| --- | --- | --- | --- | --- |
| **亮屏静止**：`policy0` 硬件加权均频 / 深睡 | `453.6 MHz` / `79.4%` | `992.7 MHz` / `76.7%` | **`536.5 MHz` / `88.5%`** | 均频较 R3 **`-46.0%`**，深睡超原厂 **`+9.1 pp`** |
| **亮屏静止**：超大核均频 / 唤醒次数 / 净电流 | `768 MHz` / `7` / `-167.3 mA` | `1028 MHz` / `655` / `-150.2 mA` | **`777 MHz` / `77` / `-168.0 mA`** | 超大核唤醒 **`-88.2%`**，待机省 `~143 mW` |
| **交互滑动**：`gfxinfo` P95 / P99 / `Slow UI` | `10 / 14 ms` / `0` | `13 / 14 ms` / `1` | **`12 / 14 ms` / `0`** | P95 降 `1 ms`、`Slow UI` 清零、P99 持平原厂 |
| **交互滑动**：总迁移 / 跨簇迁移 / DVFS 抖动 | `10,202` / `1` / `1610/s` | `6,333` / `195` / `507/s` | **`5,097` / `162` / `623/s`** | 迁移较原厂 **`-50.0%`**，调频抖动 **`-61.3%`** |
| **4 路后台并发**：掉帧率 / P95 / P99 / 高输入延迟 | `0.12%` / `8 / 11` / `1667` | `0.23%` / `10 / 13` / `1698` | **`0.11%` / `9 / 12` / `1261`** | 掉帧优于原厂，高输入延迟 **`-25.7%`** |
| **4 路后台并发**：`P0` 均频 / 深睡 / 跨簇 / 结温 | `2362M` / `0%` / `1` / `36.3℃` | `1875M` / `19.8%` / `1634` / `38.2℃` | **`1762M` / `20.7%` / `1062` / `35.5℃`** | 均频较原厂 **`-25.4%`**，跨簇 **`-35.0%`**，电池放电降 **`~600 mW`** |
| **持续重载**：4 线程 1GB SHA-256 耗时 / `P0` 均频 | `590 ms` / `1747 MHz` | `300 ms` / `2226 MHz` | **`290 ms` / `1592 MHz`** | **快于原厂 `2.03×`** 且均频更低 |
| **全程 BPF 统计**：超大核总调度 / 关键饥饿 / 看门狗 | — | `39,309` / `1,263` / `0` | **`19,738` / `971` / `0`** | 超大核总调度 **`-49.8%`**，饥饿 **`-23.1%`**，零异常 |

---

## 架构一览与 `scx_feather` 主调度

```mermaid
flowchart LR
    subgraph Events["事件驱动输入（主循环 poll + 独立控制面线程 feather-srv）"]
        E1["evdev 只读监听<br/>触摸屏(250ms静默) / 电源键"]
        E2["inotify 实时监听<br/>top-app/cgroup.procs · 配置 · 背光"]
        E3["控制面 (feather-srv)<br/>纯本地 UNIX Socket (0600 · 零 TCP 端口)<br/>原生 ksu.exec · Markdown 日志 (/data/adb/feather/feather.md)"]
    end

    subgraph Daemon["feather (静态 Rust ELF · 0 外部 crate · 5 层 cgroup 逃逸)"]
        FG["前台识别<br/>cgroup + oom_score_adj"]
        SCX["sched_ext 主控 (scx.rs)<br/>CO-RE 生命周期 · SM8850 三段甜点<br/>热裕量外环 · 风驰/相机零冲突让渡"]
        CA["核心分配双引擎 (corealloc.rs)<br/>静态规则 / Top-N / Auto 负载分配"]
        POL["WALT/EAS 回退护栏 (policy.rs)<br/>迟滞状态机 · 交互/启动窗口"]
        JRN["Fail-Closed 还原日志<br/>.restore / .corealloc / .prop (boot_id)"]
    end

    subgraph Kernel["内核执行面（零内核修改 / 零分区篡改 / 伪回锁安全）"]
        K0["scx_feather (CO-RE BPF struct_ops)<br/>4 级 vtime DSQ · Core Compaction<br/>O(1) 位图抢占 · 100µs 保护 · 5s 看门狗"]
        K1["schedutil + scx_bpf_cpuperf_set<br/>cap=762/1024 折算 · 精准门控 24ms 帧间保频<br/>卸载原子还原 walt"]
        K2["cpufreq / cpuset / uclamp.max<br/>(非 SCX 回退与按需核心分配)"]
        K3["OPLUS 风驰 hmbird_II / CameraScene<br/>官方游戏/相机自动让渡 · fqm_dump 归因"]
    end

    E1 --> POL & SCX
    E2 --> FG --> POL & SCX & CA
    E3 --> POL & SCX & CA
    SCX --> JRN --> K0 --> K1
    CA --> JRN --> K2
    POL --> JRN --> K2 & K3
```

### `scx_feather` 关键工程机制（吸收 `hmbird_II` 深度源码与 SM8850 实测精髓）

- **四级 vtime DSQ + O(1) Android 分组**：启动时将 `/dev/cpuctl/*` 目录 `kernfs_node->id` 推送入 `cg_tier_map`，零循环将任务精准划入 `DSQ_CRIT` / `DSQ_PERF` / `DSQ_PRIME` / `DSQ_BG`；`PF_KTHREAD` 归 `FG` 防误升 `CRIT`，后台任务死锁于 `bg_mask (CPU0..3)` 且永不惊动超大核。
- **O(1) 无锁位图抢占 + 100µs 保护 + 33.3ms 后台防饥饿**：维护 `tier_cpu_mask[3]` + 无分支 `ctz16_u64()` 毫秒级抢占后台核；刚起跑 `<100µs` 的前台任务触发保护跳过防 L1/L2 抖动；后台等待超 `33.3ms` 自动轮转 1 槽防饿死；内置 2048 槽静态预分配 `task_ctx_prealloc_map` 防高压 `-ENOMEM`。
- **异构 `schedutil` 精准折算 + 精准门控 24ms 帧间保频**：按 `perf = rel_target × cluster_cap / 1280` 精确抵消 `policy0 (cap=762)` 的 1.68× 选频偏差；16 级双曲线 `asym_margin_pct` 兼顾中低突发跟手与过拐点功耗收敛；24ms `hold_until_ns` 仅在交互或活跃渲染帧武装，静息瞬间归零保深睡。
- **零网络端口控制面 + Markdown 可视化日志体系**：守护进程彻底移除 TCP/HTTP 端口与令牌，仅保留 `0600` 本地 UNIX Socket（WebUI 锁定 `connect-src 'none'`，直走原生 `ksu.exec`）；全部运行事件以标准 GFM 表格写入 `/data/adb/feather/feather.md`（带会话启动摘要、彩色级别徽章与自动轮转重建表头），支持 WebUI 可视化事件流或任意 Markdown 阅读器直开。
- **一加风驰 & 相机零冲突协同 + 5 层 cgroup 逃逸**：默认 `game_mode=official` 进入游戏或打开相机自动卸载 `scx_feather` 并原子还原 `walt`；守护进程启动自动迁出 `cgroup2`/`freezer`/`cpuset`/`cpuctl`/`blkio` 应用分组，划掉 KSU 管理器后台不误杀。

---

## 核心分配双引擎（Core Allocation）

与 `sched_ext` 正交互补的 **纯 Rust 三层核心分配双引擎**（默认关闭 `core_alloc=0`，规则保存在 `$DATA/corealloc.conf` 并由 `inotify` 热重载，详见 [docs/CORE_ALLOCATION_RESEARCH.md](docs/CORE_ALLOCATION_RESEARCH.md)）：

- **静态包/线程规则**：`pkg=perf` 与多分支通配 `pkg{RenderThread|UIThread}=prime`（语义核名 `prime/prime1/prime2/perf/mid/low/bg/all`），禁止 `*` 全局规则误伤系统进程。
- **动态 Top-1 / Top-2 重线程**：`pkg{top2:Thread-}=prime1|prime2` 精准捕获游戏匿名主线程，自动豁免音频与 Binder IPC。
- **单应用 Auto 负载分配**：`pkg=auto(5:low|25:perf|60:prime)`，6s 滑窗 + 核容量归一化 + 自身负载扣除 + 8s 迁移防抖，支持隔离 `cpuset` + `affinity` / `hmbird` 双后端、8 组一键预设、`core_ctl_isolated` 停核避让与 `FdLru` 零重开采样。

---

## 安装、使用与四级回滚

### 兼容要求与安装
- **系统与内核**：Android 15–17（`arm64-v8a`）；Linux 6.12+ 开启 `CONFIG_SCHED_CLASS_EXT=y` + BTF 自动启用 `scx_feather`，旧内核自动无损回退 WALT/EAS 护栏。
- **ROOT 管理器**：KernelSU / KernelSU Next / SukiSU / APatch / Magisk（零 system 挂载，零分区修改，伪回锁安全）。
- **安装**：从 [Releases](https://github.com/mingzun09/FeatherTune/releases) 下载最新刷机包刷入并重启，打开管理器 WebUI 保持默认 `mode=auto` + `scx_enable=1` + `game_mode=official` 即可。

### 常用控制命令（Android Root Shell）
```sh
CTL=/data/adb/modules/feather_tune/bin/ctl.sh

su -c "sh $CTL status"                 # 实时场景、频率上限、sched_ext 与核心分配状态
su -c "sh $CTL scx"                    # scx_feather 状态、拓扑掩码、热裕量与 BPF 统计
su -c "sh $CTL doctor"                 # 全量环境诊断（拓扑 / sched_ext / fqm_dump 限频归因 / hmbird）
su -c "sh $CTL mode auto"              # 切换模式：auto | daily | battery | game | perf
su -c "sh $CTL set scx_enable 0"       # 一键热回退至 WALT/EAS（传 1 恢复 sched_ext）
su -c "sh $CTL set scx_prime_bias 50"  # 超大核晋升倾向（0=最省电 840，50=均衡 680，100=激进 520）
su -c "sh $CTL set game_mode official" # 游戏档：official（让渡风驰）| scx | light | aggressive
su -c "sh $CTL log 60"                 # 查看最新 60 条 Markdown 表格日志（/data/adb/feather/feather.md）
su -c "sh $CTL restore"                # 卸载 sched_ext、还原全部参数与调速器并停用
```

### 四级可逆安全回滚
1. **运行时秒级回退**：`feather set scx_enable 0` 或 WebUI 关闭开关，瞬间销毁 `bpf_link` 并恢复 `walt`。
2. **参数微调**：随时通过 `scx_prime_bias` / `intensity` 在省电与激进之间平滑滑动。
3. **异常自动兜底**：`PR_SET_PDEATHSIG(SIGTERM)` + 内核 `5s` 看门狗 + 绑定 `boot_id` 的 Fail-Closed 还原日志，`SIGKILL` 或卸载均可 100% 恢复原厂态。
4. **一键重编与全量验证（WSL / Linux）**：
   ```bash
   bash tools/build_scx.sh          # 编译 CO-RE BPF 调度器与静态 libbpf 加载器
   bash tools/validate_release.sh   # clippy + Rust 单测 + x86_64/QEMU AArch64 234 项回归 + 打包自检
   ```

---

## 研究档案与可复现数据索引

所有实机测试、内核源码剖析、原始微基准源码与 JSON 数据均完整开源归档，欢迎复核与二次研究：

| 档案 / 工具 | 路径 | 核心内容 |
| --- | --- | --- |
| **交互式极客湾能效看板** | **[https://mingzun09.github.io/FeatherTune/](https://mingzun09.github.io/FeatherTune/)** | 零外链交互网站：极客湾性能-功耗曲线、缓存阶梯、8×8 矩阵、A/B 对照与高清图库 |
| **SM8850 CPU 架构与功耗优化全量报告** | [docs/SM8850_CPU_POWER_REPORT.md](docs/SM8850_CPU_POWER_REPORT.md) | 2+6 全大核架构、完整 OPP 表、单核/多核/延迟/8×8 矩阵实测、三段甜点与 R5 优化验收 |
| **一加 15 `sched_ext` 主调度调研与设计** | [docs/SCHED_EXT_v5.md](docs/SCHED_EXT_v5.md) | 调度方案横向对比、全场景矩阵、异构调频推导、观测体系与 R1→R2 迭代验证 |
| **一加风驰内核二代 (`hmbird_II`) 深度剖析** | [docs/HMBIRD.md](docs/HMBIRD.md) | 30 个开源内核文件 + ColorOS 17 `bpftool` 剖析 + **60s 和平精英 165FPS 实机动态采样** |
| **核心分配架构与策略调研** | [docs/CORE_ALLOCATION_RESEARCH.md](docs/CORE_ALLOCATION_RESEARCH.md) | Android 多核隔离、动态重线程识别、`cpuset` 与厂商风驰协同方案论证 |
| **硬件表征与 A/B 基准工具链** | [tools/sm8850_microbench.c](tools/sm8850_microbench.c) · [tools/bench_scx_ab.sh](tools/bench_scx_ab.sh) · [tools/parse_bench_ab.py](tools/parse_bench_ab.py) | 完整可编译复现的 C 微基准、安全隔离 A/B 脚本与 `ftrace`/`gfxinfo` 解析器 |
| **实机清洗 JSON 与高清图表** | [docs/data/verified_data.json](docs/data/verified_data.json) · [docs/data/ab_compare.json](docs/data/ab_compare.json) · [`docs/assets/`](docs/assets/) | 全部实测点原始结构化 JSON 与 5 张 240 DPI 极客湾图表 |
| **历史重构、审计与使用构建文档** | [docs/USAGE.md](docs/USAGE.md) · [docs/BUILD.md](docs/BUILD.md) · [docs/REFACTOR_v2.md](docs/REFACTOR_v2.md) · [docs/AUDIT_v2.0.md](docs/AUDIT_v2.0.md) · [CHANGELOG.md](CHANGELOG.md) | 配置字典、交叉编译环境、安全审计记录与全版本变更日志 |

## 许可协议

本项目采用 **[GPL-3.0](LICENSE)** 开源协议（`scx/` 内核 BPF 调度器及加载器采用 `GPL-2.0-only`）。每次二进制发布均随附对应完整源码归档 `FeatherTune_<version>_source.zip`。
