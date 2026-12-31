<div align="center">

# 羽量调校 · FeatherTune

**面向 Snapdragon SM8850（一加 15）的零硬限频三支柱调度引擎、硬件甜点标定与全栈能效研究**

零硬限频动态调度中枢（Hub） · 弹性 Linux 6.12 `sched_ext`（`scx_feather`） · Scene 风格 CPU 核心分配 · 零网络端口 UNIX Socket · Markdown 可视化日志

[![Live Dashboard](https://img.shields.io/badge/GitHub_Pages-在线预览极客湾能效看板-0ea5e9?style=for-the-badge&logo=githubpages&logoColor=white)](https://mingzun09.github.io/FeatherTune/)
[![V6 Report](https://img.shields.io/badge/v6.0_验收报告-零硬限频与多轮_A%2FB_实测-10b981?style=for-the-badge)](docs/V6_NOCLAMP_REFACTOR_REPORT.md)
[![Releases](https://img.shields.io/badge/Release-v6.0.2-2563eb?style=for-the-badge)](https://github.com/fan2656226514fan/FeatherTune/releases)

[![NoHardClamp](https://img.shields.io/badge/Policy-Zero_Hard_Clamp-16a34a.svg)](docs/V6_NOCLAMP_REFACTOR_REPORT.md)
[![Scheduler](https://img.shields.io/badge/Primary-Linux_6.12_sched__ext-10b981.svg)](docs/SCHED_EXT_v5.md)
[![Rust](https://img.shields.io/badge/Rust-0_external_crates-dea584.svg)](Cargo.toml)
[![Target](https://img.shields.io/badge/Target-AArch64_Static_ELF-0ea5e9.svg)](tools/build_arm64.sh)
[![Android](https://img.shields.io/badge/Android-15--17_(SDK_35--37)-3ddc84.svg)](docs/USAGE.md)
[![Tests](https://img.shields.io/badge/Tests-199_x86__64_%2B_QEMU_ARM64_Passing-22c55e.svg)](tools/validate_release.sh)
[![License](https://img.shields.io/badge/License-GPL--3.0_%2F_BPF_GPL--2.0-6366f1.svg)](LICENSE)

[在线交互看板](https://mingzun09.github.io/FeatherTune/) · [v6.0 零硬限频三支柱](#v60-零硬限频三支柱架构) · [一加 15 零限频 A/B 验收](#一加-15-零硬限频五轮实机-ab-验收) · [SM8850 硬件与甜点](#sm8850-硬件实测与多场景甜点标定) · [Scene 核心分配](#scene-风格-cpu-核心分配) · [安装与回滚](#安装使用与多级安全回滚) · [研究档案全索引](#研究档案与可复现数据索引)

</div>

> [!IMPORTANT]
> **个人 Fork（同步上游 v6.0.1）**：本仓库基于上游 [mingzun09/FeatherTune](https://github.com/mingzun09/FeatherTune) **v6.0.1（`050f8fe`）**，更新源、Release 与安装包指向本 Fork（[Releases](https://github.com/fan2656226514fan/FeatherTune/releases)）。
> - **与恒压充电模块零冲突共存**：本机充电控制由独立的「恒压充电控制」模块（`cvchg` / [OP15Charge](https://github.com/mingzun09/OP15Charge) 系列，当前 `cvchg v2.6.0-beta.1`）负责。上游 v4.0 起已将控充拆分、v5 移除 ADPF、v6 仅保留纯调度（Hub + 弹性 `scx_feather` + Core Allocation），本模块不再写入 `/proc/oplus-votable` 等任何充电/温控节点；壳温/CPU 热裕量护栏自动跳过充电模块注入的 `emul_temp>0` 壳温区，避免热裕量致盲，两者同时启用互不冲突。
> - **旧版兼容分支**：`compat/v3.3.2-legacy`（tag `local-v3.3.2-compat` / `v3.3.2`）保留旧版 v3.3.2（含 120W 控充）可随时回滚；本 Fork `v6.0.1` 起回归上游纯调度主线，仅保留更新源与文档适配。
> - 上游同步、打包发布与验证流程见 **[docs/FORK_MAINTENANCE.md](docs/FORK_MAINTENANCE.md)**。

> [!TIP]
> **在线交互预览**：访问 **[FeatherTune GitHub Pages 能效看板](https://mingzun09.github.io/FeatherTune/)**（零外链 CDN、内置深/浅色模式与悬停 OPP 探针），直接交互探索 SM8850 性能-功耗曲线、反预取缓存延迟阶梯、8×8 核间一致性热力图及 5 张 240 DPI 高清原图。

> [!NOTE]
> **纯粹调度边界**：自 `v6.0.0` 起，FeatherTune **彻底废弃传统硬限频（零 `scaling_max_freq` / `scaling_min_freq` 写入）**、彻底移除线程级绑核规则、Google ADPF、充电控制与 WebUI 网络端口，聚焦 **纯 CPU 调度与物理核池能效优化**。一加 15 充电加速、温控闭环与解容请使用独立解耦配套项目 **[OP15Charge](https://github.com/mingzun09/OP15Charge)**，二者零冲突共存。

---

## v6.0 零硬限频三支柱架构

```mermaid
flowchart LR
    subgraph Events["事件驱动感知与控制面（零 TCP 端口 · Markdown 可视化日志）"]
        E1["evdev 只读监听<br/>触摸屏 / 电源键"]
        E2["inotify 实时监听<br/>top-app/cgroup.procs · 配置 · 背光"]
        E3["控制面 (feather-srv)<br/>0600 本地 UNIX Socket · 原生 ksu.exec<br/>GFM 日志 /data/adb/feather/feather.md"]
    end

    subgraph Hub["支柱 1 & 2 · 动态负载调度中枢 (rust/hub.rs · 零硬限频)"]
        FG["前台与关键线程采样<br/>FdLru 零重开 · fg/crit/heavy"]
        FSM["四档软甜点状态机<br/>T0_ECO → T1_LIGHT → T2_BALANCED → T3_BURST<br/>0ms 升档 · 2000ms 逐级防抖 · 饥饿占比护栏"]
        CA["Scene 风格核心分配 (corealloc.rs)<br/>全局 4 组 + 单应用整进程 cpuset<br/>core_ctl 停放核自动过滤"]
        JRN["Fail-Closed 还原日志<br/>.restore / .corealloc (boot_id)"]
    end

    subgraph Kernel["支柱 3 · 弹性 Linux 6.12 sched_ext 与原厂协同（零分区改动）"]
        K0["scx_feather (CO-RE BPF struct_ops)<br/>4 级 vtime DSQ · 弹性软甜点突破<br/>CRIT 热缓存亲和 · O(1) 抢占 · 5s 看门狗"]
        K1["schedutil + scx_bpf_cpuperf_set<br/>cap=762/1024 折算 · 16 级双曲线裕量<br/>卸载原子还原 walt"]
        K2["WALT/EAS 无损回退 + uclamp<br/>OPLUS 风驰 hmbird_II / CameraScene 自动让渡"]
    end

    E1 & E2 --> FG --> FSM
    E3 <--> FSM & CA
    FSM --> JRN --> K0 --> K1
    CA --> JRN --> K2
    K0 -.->|"starve_rate / crit_rate 闭环"| FSM
```

### 四大核心特性

- **100% 零硬限频 + 四档动态软甜点（[`rust/hub.rs`](rust/hub.rs)）**：全仓代码与运行态 `wr.trace` 强制断言零 `scaling_max_freq` / `scaling_min_freq` 写入。中枢基于 `FdLru` 零重开采样前台负载与关键渲染线程占空比，叠加内核 BPF `starve_rate` 占比闭环，在 `T0_ECO`（待机省电）、`T1_LIGHT`（日常轻载 `~2.11G`）、`T2_BALANCED`（交互均衡 `~2.50G`）与 `T3_BURST`（启动/重载/游戏全释放）间 **0ms 升档、2000ms 逐级降档**，杜绝乒乓抖动与卡顿。
- **弹性 `scx_feather` CO-RE BPF 主调度（[`scx/scx_feather.bpf.c`](scx/scx_feather.bpf.c)）**：4 级 vtime DSQ（`CRIT`/`PERF`/`PRIME`/`BG`）、O(1) Android cgroup 分类、O(1) 无锁位图抢占 + `100µs` 抢占保护门槛、`DSQ_BG` `33.3ms` 防饥饿轮转、2048 槽预分配防 `-ENOMEM` 兜底；**软而不死**：关键线程真实排队 `>3.0ms` 或非后台持续重计算（`ewma_run ≥ 8ms && util ≥ 760`）毫秒级弹性突破软上限，`CRIT` 线程优先复用 `prev_cpu` 保留 64 KiB L1D 热缓存，普通任务紧凑装箱放大深睡。
- **Scene 风格 CPU 核心分配（[`rust/corealloc.rs`](rust/corealloc.rs)）**：彻底淘汰复杂易冲突的线程级正则绑核，改为直观的 **全局 4 组 `cpuset`**（`@top-app`/`@foreground`/`@background`/`@system-background` + `balanced/perf/eco/reset` 预设）与 **单应用整进程隔离 `cpuset`**，配套 WebUI 8 核 `C0..C7` 可视化核心点选器。
- **零网络端口控制面 + Markdown 可视化日志 + 5 层 cgroup 逃逸**：移除所有 TCP/HTTP 监听与 `webui.token`（WebUI 锁定 `connect-src 'none'`，直走原生 `ksu.exec` → `0600` UNIX Socket）；运行事件以标准 GFM 表格写入 `/data/adb/feather/feather.md`；启动自动逃离 KernelSU Manager 5 层应用 cgroup，划掉后台不误杀。

---

## 一加 15 零硬限频五轮实机 A/B 验收

全部实测在一加 15（`PLK110` / ColorOS `17.0.2.301` / Linux `6.12.69`，背壳恒温 `37.0℃`，双传感 `P_usb + 2S P_batt` 功率采集，全程实读 `scaling_max_freq` 验证 **零硬限频**）上完成，原始数据见 [`docs/data/phase3_noclamp_ab.json`](docs/data/phase3_noclamp_ab.json)，完整迭代诊断见 **[`docs/V6_NOCLAMP_REFACTOR_REPORT.md`](docs/V6_NOCLAMP_REFACTOR_REPORT.md)**：

| 场景与核心指标 | 原厂 `WALT` | Iter-1<br/>(初版零限频 `CA=0`) | Iter-2<br/>(+Scene `CA=1`) | Iter-3 (`CA=0`)<br/>(调优甜点+护栏) | **Iter-3 (`CA=1`)**<br/>**推荐最终方案** | **Iter-3 vs 原厂 `WALT`** |
| --- | :---: | :---: | :---: | :---: | :---: | :---: |
| **`scaling_max_freq` 实读** | `3034 / 3130` | `3034 / 3130` (零写) | `3034 / 3130` (零写) | `3034 / 3130` (零写) | **`3034 / 3130` (零写)** | **100% 零硬限频** |
| **亮屏静止**：`P0` 均频 / 深睡 / `P6` 均频 | `444M` / `76.0%` / `768M` | `553M` / `80.0%` / `812M` | `599M` / `79.4%` / `1056M` | `501M` / `79.5%` / `771M` | **`504M` / `81.7%` / `769M`** | `P0` 深睡 **`+5.7 pp`**，`P6` `100%` 深睡 |
| **交互滑动**：掉帧 / `P95` / `P99` / `Slow UI` | `0.22%` / `13` / `14ms` / `0` | `0.11%` / `10` / `13ms` / `0` | `0.11%` / `13` / `14ms` / `0` | `0.10%` / `13` / `15ms` / `0` | **`0.10%` / `11` / `13ms` / `0`** | 掉帧 **`-55%`**，`P95 -2ms`，`P99 -1ms` |
| **交互滑动**：`P0` 深睡 / 迁移 / 调频抖动 / `cpu0` | `29.8%` / `11258` / `1647/s` / `34.3℃` | `45.8%` / `5333` / `1188/s` / `35.9℃` | `37.5%` / `4691` / `1551/s` / `35.9℃` | `44.6%` / `5657` / `819/s` / `34.3℃` | **`47.8%` / `6514` / `647/s` / `33.2℃`** | 深睡 **`+18.0 pp`**，迁移 **`-42.1%`**，抖动 **`-60.8%`**，**-1.1℃** |
| **冷启动中位**：Calculator / Settings | `190` / `167ms` | `200` / `166ms` | `199` / `163ms` | `201` / `170ms` | **`190` / `161ms`** | Calculator 持平，Settings **快 `6ms`** |
| **4 路并发**：掉帧 / `P95` / 高输入延迟 | `0.12%` / `9ms` / `1685` | `0.11%` / `10ms` / `1100` | `0.00%` / `9ms` / `848` | `0.11%` / `9ms` / `1750` | **`0.11%` / `9ms` / `1275`** | 掉帧更优，高输入延迟 **`-24.3%`**（CA 独立再降 `-27.1%`） |
| **4 路并发**：`P0` 均频 / 深睡 / 整机功率 / `cpu0` | `2362M` / `0%` / `3.71W` / `44.4℃` | `2064M` / `16.4%` / `4.10W` / `49.0℃` | `2096M` / `15.3%` / `4.36W` / `47.5℃` | `1700M` / `19.5%` / **`2.85W`** / `43.6℃` | **`1797M` / `19.4%` / `3.19W` / `42.8℃`** | `P0` **`-23.9%`**，**省电 `514–856 mW (-13.9%~-23.1%)`**，**-1.6℃** |
| **4 路并发**：总迁移 / 跨簇迁移 | `13,793` / `921` | `6,725` / `1,178` | `11,376` / `942` | `7,927` / `1,013` | **`7,607` / `677`** | 总迁移 **`-44.8%`**，**跨簇 `-26.5%`**（CA 独立再降 `-33.2%`） |
| **持续重载**：4T 1GB SHA-256 耗时 | `590 ms` | `260 ms` | `260 ms` | `360 ms` | **`360 ms`** | **快于原厂 `1.64×`**，全程 `tctxfb=0`、看门狗退出 `0` |

---

## SM8850 硬件实测与多场景甜点标定

FeatherTune 的每一条中枢档位与调度阈值，均源自自研静态 AArch64 微基准 [`tools/sm8850_microbench.c`](tools/sm8850_microbench.c) 与多场景甜点扫描 [`tools/exp_sm8850_sweetspot.sh`](tools/exp_sm8850_sweetspot.sh) 在一加 15 上的真实硅片实测（详见 [SM8850 完整报告](docs/SM8850_CPU_POWER_REPORT.md) 与 [Phase 1 数据](docs/data/phase1_sweetspot_clean.json)）：

<p align="center">
  <a href="https://mingzun09.github.io/FeatherTune/">
    <img src="docs/assets/chart_geekerwan_perf_power.png" alt="Snapdragon SM8850 极客湾风格性能-功耗曲线" width="100%" />
  </a>
</p>

| 硬件实证 / 甜点发现 | 一加 15 (`SM8850`) 实机证据 | 对 v6.0 调度中枢与 `scx_feather` 的直接映射 |
| --- | --- | --- |
| **全大核 2+6 能效差 `2.39×`** | `policy0`（`CPU0–5`, `cap=762`, `dynP=238`）与 `policy6`（`CPU6–7`, `cap=1024`, `dynP=588`）同频 IPC 一致，同等 `~2.44 W` 下 6T 性能簇输出 `66.7 GOPS` vs 2T 超大核 `28.4 GOPS` | `prime_thresh` 日常标定 `720–860`、超大核窃取 `DSQ_CRIT` 门槛 `≥4`，常规并发与后台严守性能簇 |
| **静态硬限频待机零省电、重载剧损** | Phase 1 实测 5 档待机功率均 `~1.00 W`；`T1_eco (1.44/1.50G)` 令 4T SHA-256 退化 `+64%`；而 **`T2_light (2.11/2.23G)`** 滑动反超原厂且并发省 `300 mW` | 彻底废除硬限频，由中枢四档软甜点（`T0_ECO 1.56G` → `T1_LIGHT 2.11G` → `T2_BALANCED 2.50G` → `T3_BURST 3.63/4.61G`）+ BPF 弹性突破动态衔接 |
| **超大核 `3.65 GHz` 以上指数悬崖** | `policy6` 单核 `3.13G` 仅 `1.79 W`，越过 `3.65G` 后 `3.97G` 跃至 `3.92 W`，`4.61G` 飙至 `5.37 W`（`4.6 GOPS/W`） | 日常 `CRIT` 弹性上探止步 `~3.65 GHz`（`81%`），仅冷启动/重算/游戏档释放至 `4.61 GHz` |
| **跨簇延迟断层 `4.2×–5.3×` + 512K 私有缓冲** | 簇内一致性 `42.5 / 33.8 ns` vs 跨簇 **`179.4 ns`**；超大核拥有 `512 KiB` 极速私有缓冲与低 `30%` DRAM 延迟 | `CRIT` 线程优先复用 `prev_cpu` 保留 L1D 热缓存；仅冷启动、游戏主链与持续重计算（`≥4ms`）定向投放 `CPU6–7` |

---

## Scene 风格 CPU 核心分配

借鉴 Scene 经典的物理核池分配理念，与 `sched_ext` 原生正交协同（规则保存在 `/data/adb/feather/corealloc.conf` 并由 `inotify` 热重载）：

- **全局 4 组 `cpuset`**：`@top-app`、`@foreground`、`@background`、`@system-background`，支持物理核号（`0-7` / `0-5` / `0-3` / `0-1,6-7`）或语义名（`all`/`perf`/`prime`/`bg`），内置 `balanced` / `perf` / `eco` / `reset` 四套一键预设。
- **单应用整进程隔离 `cpuset`**：`<包名>=<核列表>`（如 `com.ss.android.ugc.aweme=0-5`），WebUI 支持直观点击 8 颗物理核 `C0..C7` 实时生效，自动避让高通 `core_ctl_isolated` 停放核，切走、停用、卸载或异常崩溃按 `.corealloc.journal` 100% 原子还原。
- **一加 15 推荐**：默认 `core_alloc=0` 保守兼容全机型；在一加 15（SM8850）上推荐开启 `core_alloc=1` 并选用 **`balanced`** 预设（`@top-app=0-7`, `@foreground=0-5`, `@background=0-3`, `@system-background=0-3`）。

---

## 安装、使用与多级安全回滚

### 兼容要求与安装
- **系统与内核**：Android 15–17（`arm64-v8a`）；Linux 6.12+ 具备 `CONFIG_SCHED_CLASS_EXT=y` + BTF 自动启用 `scx_feather`，旧内核自动无损回退 WALT/EAS + `uclamp`。
- **ROOT 管理器**：KernelSU / KernelSU Next / SukiSU / APatch / Magisk（零 system 挂载，零分区修改，伪回锁设备安全）。
- **安装**：从 [Releases](https://github.com/fan2656226514fan/FeatherTune/releases) 下载 `FeatherTune_v6.0.2.zip` 刷入并重启（支持从 `v1.x–v6.0` 覆盖升级，自动备份并迁移旧配置；从本 Fork v3.3.2 兼容版升级时，`customize.sh` 会备份旧配置并清理已迁往 OP15Charge 的充电键；若检测到系统已安装 NoActive 将自动备份并释放省电与输入法保护配置）。

### 常用控制命令（Android Root Shell）
```sh
CTL=/data/adb/modules/feather_tune/bin/ctl.sh

su -c "sh $CTL status"                          # 实时状态（含 no_hard_clamp=1 与中枢档位）
su -c "sh $CTL hub"                             # 中枢实时负载采样、档位、饥饿率与软甜点频点
su -c "sh $CTL scx"                             # scx_feather 状态、拓扑掩码、热裕量与 BPF 统计
su -c "sh $CTL corealloc"                       # Scene 全局 4 组与单应用核心租约状态
su -c "sh $CTL corealloc preset balanced"       # 一键启用 Scene 均衡核池预设
su -c "sh $CTL doctor"                          # 全量环境诊断（拓扑 / hub / scx / corealloc / fqm_dump）
su -c "sh $CTL set scx_enable 0"                # 热回退至 WALT/EAS（传 1 恢复 sched_ext）
su -c "sh $CTL set core_alloc 1"                # 启用/关闭 Scene 核心分配
su -c "sh $CTL noactive status"                 # 探测 NoActive 环境状态（支持 apply / restore 一键释放与回滚）
su -c "sh $CTL log 60"                          # 查看最新 60 条 Markdown 表格日志（/data/adb/feather/feather.md）
su -c "sh $CTL restore"                         # 卸载 sched_ext、还原全部参数与调速器并停用
```

### 五级可逆安全回滚
1. **运行时秒级回退 `sched_ext`**：`set scx_enable 0`，`<0.5s` 卸载 `bpf_link` 并还原 `walt`。
2. **运行时秒级关闭核心分配**：`set core_alloc 0`，`<0.2s` 还原全部 4 组 `cpuset` 并释放应用租约。
3. **全量还原停用**：`restore` 或 WebUI「还原全部调度参数」，一键恢复原厂并待命。
4. **崩溃/卸载自愈**：`PR_SET_PDEATHSIG(SIGTERM)` + 内核 `5s` 看门狗 + 绑定 `boot_id` 的 Fail-Closed 还原日志；`uninstall.sh` 清理 `/data/adb/feather/` 零残留。
5. **一键重编与双架构验证（WSL / Linux）**：
   ```bash
   bash tools/build_scx.sh          # 编译 CO-RE BPF 调度器与静态 libbpf 加载器
   bash tools/validate_release.sh   # clippy + Rust 单测 + x86_64/QEMU AArch64 198 项回归 + 打包自检
   ```

---

## 研究档案与可复现数据索引

| 档案 / 工具 | 路径 | 核心内容 |
| --- | --- | --- |
| **v6.0 零硬限频重构与多轮 A/B 验收报告** | [docs/V6_NOCLAMP_REFACTOR_REPORT.md](docs/V6_NOCLAMP_REFACTOR_REPORT.md) | 硬限频移除清单、Phase 1 甜点扫描、中枢状态机、Scene 核心分配与 Iter-1~3 实机对比 |
| **输入法调度根因修复与 NoActive 省电配置报告** | [docs/NOACTIVE_AND_IME_OPTIMIZATION.md](docs/NOACTIVE_AND_IME_OPTIMIZATION.md) | `SCX_OPS_ENQ_LAST` 444ms 滞留根除、`ime_tgid` 保障、120 用户应用冻结评估与 `noactive_sync.sh` |
| **交互式极客湾能效看板** | **[https://mingzun09.github.io/FeatherTune/](https://mingzun09.github.io/FeatherTune/)** | 零外链交互网站：极客湾性能-功耗曲线、缓存阶梯、8×8 矩阵、A/B 对照与高清图库 |
| **SM8850 CPU 架构与功耗优化全量报告** | [docs/SM8850_CPU_POWER_REPORT.md](docs/SM8850_CPU_POWER_REPORT.md) | 2+6 全大核架构、完整 OPP 表、单核/多核/延迟/8×8 矩阵实测与三段甜点表征 |
| **一加 15 `sched_ext` 主调度调研与设计** | [docs/SCHED_EXT_v5.md](docs/SCHED_EXT_v5.md) | 调度方案横向对比、全场景矩阵、异构调频推导与观测体系 |
| **一加风驰内核二代 (`hmbird_II`) 深度剖析** | [docs/HMBIRD.md](docs/HMBIRD.md) | 30 个开源内核文件 + ColorOS 17 `bpftool` 剖析 + 60s 和平精英 165FPS 实机动态采样 |
| **硬件表征、甜点与 A/B 基准工具链** | [tools/sm8850_microbench.c](tools/sm8850_microbench.c) · [tools/exp_sm8850_sweetspot.sh](tools/exp_sm8850_sweetspot.sh) · [tools/bench_scx_ab.sh](tools/bench_scx_ab.sh) · [tools/parse_bench_ab.py](tools/parse_bench_ab.py) | 完整可编译复现的 C 微基准、多场景甜点脚本、零限频 A/B 脚本与 `ftrace`/`gfxinfo` 解析器 |
| **实机清洗 JSON 与高清图表** | [docs/data/phase1_sweetspot_clean.json](docs/data/phase1_sweetspot_clean.json) · [docs/data/phase3_noclamp_ab.json](docs/data/phase3_noclamp_ab.json) · [docs/data/verified_data.json](docs/data/verified_data.json) · [`docs/assets/`](docs/assets/) | 全部 Phase 1 / Phase 3 / 硬件表征原始结构化 JSON 与 5 张 240 DPI 极客湾图表 |
| **使用、构建、审计与变更记录** | [docs/USAGE.md](docs/USAGE.md) · [docs/BUILD.md](docs/BUILD.md) · [docs/AUDIT_v2.0.md](docs/AUDIT_v2.0.md) · [CHANGELOG.md](CHANGELOG.md) | 完整参数字典、交叉编译环境、安全审计记录与全版本变更日志 |

## 许可协议

本项目采用 **[GPL-3.0](LICENSE)** 开源协议（`scx/` 内核 BPF 调度器及加载器采用 `GPL-2.0-only`）。每次二进制发布均随附对应完整源码归档 `FeatherTune_<version>_source.zip`。
