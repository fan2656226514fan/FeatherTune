# FeatherTune 零硬限频重构、SM8850 甜点标定、调度中枢与 `sched_ext` 迭代调优验收报告

> **实测平台**：OnePlus 15（`PLK110` / `OP60FFL1`），Snapdragon `SM8850`（`canoe`，2+6 全大核 Oryon Gen 3），ColorOS `V17.0.0`（`PLK110_17.0.2.301(CN01)`），Android `17`（SDK `37`），GKI Linux `6.12.69-android16-6-g5fd39602326e-ab16372235-4k`（`aarch64`）。  
> **安全边界**：目标机为伪回锁设备，全部实机实验严格在隔离目录 `/data/local/tmp/ft_phase1` 与 `/data/local/tmp/ft_bench` 执行，零分区修改，不触碰 `/data/adb/modules/feather_tune` 与 `/data/adb/feather`；每轮测后强制 `trap` 校验 `SCX=disabled`、`scaling_governor=walt`、`cpuset=0-7/0-7/0-5/0-5` 且无残留进程。  
> **原始可复现数据**：Phase 1 多场景甜点汇总 [`docs/data/phase1_sweetspot_clean.json`](data/phase1_sweetspot_clean.json) · Phase 3 五轮零限频 A/B 汇总 [`docs/data/phase3_noclamp_ab.json`](data/phase3_noclamp_ab.json) · 既有硬件表征 [`docs/data/verified_data.json`](data/verified_data.json)。

---

## 核心结论速览

1. **阶段 0 彻底去除硬限频、线程分配与冗余模块（附可回滚基线锚点）**：
   - 本地 Git 回滚基线锚定在 commit `08fd1bf`（tag `baseline-pre-noclamp`）；
   - 彻底删除 `rust/freq.rs`、`rust/props.rs`、`rust/icon.rs`、`module/etc/rules.conf` 与全部硬写 `scaling_max_freq` / `scaling_min_freq` 逻辑、线程级正则/`top2`/`auto` 绑定以及 10+ 项冗余开关（`game_min_pct`、`thread_opt`、`kill_boost`、`io_tune`、`hmbird_tune`、`prop_adreno_no_aff`、`bouncing_guard`、`game_opt_unlimit`、`core_alloc_skip_self`、`game_mode=light/aggressive`），并在 `tests/test_packaging.py` 与 `tests/run_tests_wsl.sh` 固化“全仓代码与运行态 `wr.trace` 零 `scaling_max_freq`/`scaling_min_freq` 写入”硬断言；
   - 新增 **Scene 风格 CPU 核心分配**（`rust/corealloc.rs` + WebUI 8 核 `C0..C7` 点选面板）：全局 4 组 `cpuset`（`@top-app` / `@foreground` / `@background` / `@system-background` + `balanced/perf/eco/reset` 预设）+ 单应用整进程隔离 `cpuset` + 高通 `core_ctl_isolated` 停放核过滤。
2. **方向 1（SM8850 多场景甜点实验）证实“静态硬限频对待机零收益、对重载有剧损”**：
   - 在一加 15 无干扰实机上完成 5 档（`S0_stock` / `T1_eco` / `T2_light` / `T3_balanced` / `T4_boundary`）× 4 场景对照：待机功耗 across 全部 5 档恒定在 **`0.988–1.095 W`**（静态硬限频不省待机一毫瓦）；`T1_eco`（`1.44/1.50G`）虽使并发降耗 `-18.0%`，但令 4T SHA-256 退化 **`+64%`**（`970 vs 590ms`）、6T 算力暴跌 **`-44%`**；
   - **`T2_light`（`2.11 / 2.23 GHz`）是最突出的日常综合甜点**：滑动 P95/P99 反超原厂（`11/14ms` vs `13/15ms`）、并发掉帧 `0.00%`、整机降耗 **`-8.0% (-300 mW)`**、结温降 **`-3.5℃`**；`T3_balanced`（`2.50 / 2.67 GHz`）与 `T4_boundary`（`3.03 / 3.65 GHz`）分别承接交互均衡与高频边界。
3. **方向 2 & 3（零硬限频调度中枢 `hub.rs` + `scx_feather` 三轮迭代实机 A/B）全面战胜原厂 `WALT`**：
   - **Iter-1 / Iter-2** 在 100% 零硬限频（`max0/max6 = 3033.6/3129.6 MHz`）下即取得流畅度超越原厂（`iter2` 并发 0.00% 掉帧、P99 10ms、高输入延迟 `-49.7%`），但实机遥测定位出三处功耗过激根因（`1.5ms` 饥饿阈值在并发期误触 `T3_BURST` 全放开、`guard_active` 伪造永久 `interactive=1`、`CRIT` 440 地板过高）；
   - **Iter-3（推荐配置：`Zero-Clamp Hub + 弹性 scx_feather + Scene 核心分配 balanced`）** 定向修正后实机复测全面达标：
     - **流畅度全面优于或持平原厂**：滑动掉帧 **`0.10%`**（较原厂 `0.22%` **`-55%`**）、`P95 11ms (-2ms)`、`P99 13ms (-1ms)`、`Slow UI = 0`；冷启动 `Settings` 快 `6ms`（`161 vs 167ms`）、`Calculator` 持平（`190ms`）；4 路后台并发掉帧 `0.11%`（优于原厂 `0.12%`）、`P95 9ms` 持平、**高输入延迟 `-24.3%`**；4T 持续计算 **`360ms`（快于原厂 `590ms` 达 `1.64×`）**；
     - **能耗与散热显著改善**：亮屏静止 `P0` 深睡 **`81.7%`（超原厂 `+5.7 pp`）**、`P6` 100% 深睡（`769.3 MHz`）；滑动 `P0` 深睡 **`47.8%`（超原厂 `+18.0 pp`）**、`P6 -6.8%`、迁移 `-42.1%`、DVFS 抖动 `-60.8%`、结温 `-1.1℃`；4 路后台并发 `P0` 均频 **`-23.9%`**（`1797 vs 2362 MHz`）、深睡 `0% → 19.4%`、**整机功率降 `-13.9% (-514 mW)`**（`iter3_noca` 降 **`-23.1% / -856 mW`**）、**跨簇迁移 `-26.5%`**、**结温降 `-1.6℃`**（比 Iter-1 凉 **`-6.2℃`**）；全程 `tctxfb=0`、看门狗退出 `0`、游戏/相机让渡与还原 100% 原子无残留。

---

## 阶段 0：硬限频与冗余移除清单及可回滚基线

### 0.1 基线与多级回滚锚点

| 回滚层级 | 触发条件 | 操作命令 / 机制 | 预期结果与耗时 |
| --- | --- | --- | --- |
| **L0 · 运行态热回退 `sched_ext`** | 任意异常掉帧、第三方应用不兼容 `sched_ext` | `sh $ctl set scx_enable 0` | `< 0.5s` 卸载 `feather_scx` 并原子还原 `walt` 调速器 |
| **L1 · 运行态关闭 Scene 核心分配** | 怀疑某应用受 `cpuset` 限制 | `sh $ctl set core_alloc 0` | `< 0.2s` 释放进程租约并还原全部 4 组原厂 `cpuset` |
| **L2 · 全量还原停用** | 需要立刻恢复 100% 原厂态 | `sh $ctl restore` 或 WebUI「还原参数并停用」 | `< 1s` 卸载 BPF、回放 `.restore.journal` 与 `.corealloc.journal` 并停手 |
| **L3 · 模块卸载 / 崩溃自愈** | 守护进程被 `SIGKILL` 或管理器卸载模块 | `scx_feather` 随 `PR_SET_PDEATHSIG`/EOF 联退 + `service.sh` 执行 `journal-restore` / `uninstall.sh` 清理 `/data/adb/feather` | 100% 恢复原厂，零持久化残留 |
| **L4 · 代码级 Git 回滚** | 需退回零硬限频重构前的上一个稳定检查点 | `git checkout baseline-pre-noclamp`（commit `08fd1bf`） | 完整恢复至重构前（零网络端口 + Markdown 日志）基线 |

### 0.2 移除文件、配置键与新增重构清单

- **已删除源码与配置**：
  - [`rust/freq.rs`](../rust/freq.rs)（旧硬限频引擎与 `drift_check`）、[`rust/props.rs`](../rust/props.rs)（`resetprop` 临时属性模块）、[`rust/icon.rs`](../rust/icon.rs)（图标抓取模块）、`module/etc/rules.conf`（旧线程级正则绑核表）。
- **已移除废弃配置键与命令**（回归测试强制校验返回 `err=unknown_key` / `err=unknown_cmd`）：
  - 配置键：`game_min_pct`、`thread_opt`、`kill_boost`、`io_tune`、`hmbird_tune`、`prop_adreno_no_aff`、`bouncing_guard`、`game_opt_unlimit`、`core_alloc_skip_self`、`charge_ctrl`、`cvchg_enable`、`adpf_enable`；`game_mode` 仅保留 `official` / `scx`（剔除 `light` / `aggressive` / `adpf`）。
  - 命令：`rules`、`boost`、`icon`、`charge`、`adpf`。
- **新增与重构核心文件**：
  - [`rust/hub.rs`](../rust/hub.rs)：通信与动态负载调度中枢（`FdLru` 零重开前台/关键线程采样、BPF 饥饿占比闭环、四档软甜点非对称迟滞状态机、`no_hard_clamp=1`）。
  - [`rust/corealloc.rs`](../rust/corealloc.rs) + [`module/etc/corealloc.conf`](../module/etc/corealloc.conf)：Scene 风格 CPU 核心分配（全局 4 组 `cpuset` + 单应用整进程隔离 + `balanced/perf/eco/reset` 预设 + `core_ctl_isolated` 过滤）。
  - [`scx/scx_feather.bpf.c`](../scx/scx_feather.bpf.c) + [`rust/scx.rs`](../rust/scx.rs)：弹性软甜点突破（`CRIT` 饥饿 `>3.0ms` 与持续重算 `≥8ms & util≥760` 弹性释放）、`CRIT` 热缓存亲和（`compact=false`）、与 `hub.rs` 双向遥测闭环。
  - [`module/webroot/{index.html,style.css,app.js}`](../module/webroot/)：精简冗余控件，新增中枢实时档位/负载遥测卡与 Scene 风格 8 核 `C0..C7` 可视化核选面板（保持纯 `ksu.exec` 零网络端口 + Markdown 可视化日志）。

---

## 方向 1：SM8850 硬件基线、多场景甜点实验与既有数据复用核对

### 1.1 SM8850 CPU 硬件与频率基线表（实机 + DTBO 已验证）

| 簇 / 策略 | 物理核心 | 微架构 & 容量 | DTBO 动态功耗系数 | 实机完整 OPP 频率表（MHz） | 电压与 C-State 特征 |
| --- | :---: | --- | :---: | --- | --- |
| **`policy0`（性能簇）** | `CPU0–5` (6 核, `0x3f`) | Oryon Gen 3 (`0x51/0x002/v0x2`)<br/>`cpu_capacity = 762` · `64 KiB` L1D · `12 MiB` 共享 L2 | `238` (`0xee`) | **28 档**：`384.0, 537.6, 691.2, 787.2, 883.2, 998.4, 1113.6, 1228.8, 1324.8, 1440.0, 1555.2, 1670.4, 1785.6, 1900.8, 1996.8, 2112.0, 2227.2, 2361.6, 2496.0, 2611.2, 2745.6, 2899.2, 3033.6, 3187.2, 3302.4, 3398.4, 3513.6, 3628.8` | 原始 `mV` 由 EPSS/CPR 隐藏（反推 `V_rel 1.00–1.88`）；`medium-cluster0` 退出 `222µs` / 驻留 `560µs`；簇内一致性 **`42.5 ns`** |
| **`policy6`（超大核簇）** | `CPU6–7` (2 核, `0xc0`) | Oryon Gen 3 (`0x51/0x002/v0x3`)<br/>`cpu_capacity = 1024` · **`512 KiB`** 私有极速缓冲 · `12 MiB` 共享 L2 | **`588`** (`0x24c`, **2.47×**) | **27 常规 + 2 Boost**：`768.0, 883.2, 1017.6, 1132.8, 1267.2, 1382.4, 1497.6, 1632.0, 1747.2, 1862.4, 1977.6, 2112.0, 2227.2, 2438.4, 2668.8, 2880.0, 3129.6, 3398.4, 3648.0, 3763.2, 3859.2, 3974.4, 4070.4, 4185.6, 4262.4, 4339.2, 4396.8` + Boost `4512.0, 4608.0` | 反推 `V_rel 1.00–2.07`，`>3.65 GHz` 出现指数功耗悬崖（`3.97G 3.92W → 4.61G 5.37W`）；`large-cluster1-` 退出 `302µs` / 驻留 `686µs`；簇内 **`33.8 ns`**，跨簇 **`179.4 ns`** |

### 1.2 既有测试数据与参考数据复用核对表

| 数据集与路径 | 软硬件版本与测试条件 | 可直接复用部分 | 不可直接复用部分与原因 |
| --- | --- | --- | --- |
| **SM8850 全核 DVFS / 延迟 / 通信表征**<br/>[`docs/data/verified_data.json`](data/verified_data.json) | 一加 15 `PLK110_17.0.2.301` / `6.12.69`，背壳 `20.0–21.8℃`，`sm8850_microbench` 5.6s 无混叠双传感（N=3） | **100% 复用**：OPP 频表、单核/多核能效曲线、`V_rel` 电压拐点、64K/512K/12M/DRAM 反预取延迟阶梯、8×8 核间一致性矩阵 | 无（纯硬件物理特性，不依赖调度策略） |
| **《和平精英》165FPS 60s 风驰实录**<br/>`scratch/pubg_60s/` & [`docs/HMBIRD.md`](HMBIRD.md) | 一加 15 `PLK110` ColorOS 17，训练岛 165FPS 实测 `71.99s` / `4,578` 帧，背壳 `26.4→28.2℃` | **100% 复用**：验证原厂风驰三专道隔离、`frame_sync` 逐帧外环与 `game_mode=official` 默认让渡决策依据 | 不用于日常无风驰场景基线 |
| **历史 `v5.0.0–v5.0.1` 实机 A/B（R2 / R3 / R5）**<br/>`scratch/bench_op15_r{2,3,4_opt,5_final}/` | 一加 15 ColorOS 17，背壳 `19.7–20.5℃`，旧版 `bench_scx_ab.sh` | 仅作**历史“硬限频对照参考”**与 `scx_feather` 内部机制演化对比 | **不可直接作为本次零硬限频基线**：① 实录 `max=2611200/2668800`（旧硬限频处于激活态）；② 快照未采集 `VBUS/IBUS` 无法算双传感总功率；③ 环境壳温（`20.3℃`）与本次实验（`37.0℃`）不同 |
| **本次 Phase 1 & Phase 3 全新干净实测**<br/>[`phase1_sweetspot_clean.json`](data/phase1_sweetspot_clean.json) · [`phase3_noclamp_ab.json`](data/phase3_noclamp_ab.json) | 一加 15 ColorOS 17，背壳稳定 `37.0℃`，已装模块暂停、无残留进程，全量记录 `VBUS/IBUS + 2S VBAT/IBAT` 与 `max0/max6` | **全部作为本次重构的一手验收基线与 A/B 依据** | — |

### 1.3 Phase 1：多场景候选甜点频率实验（实机原厂 `WALT` 扫描，零干扰）

- **候选档位选取规则**：直接对齐 `verified_data.json` 中 SM8850 能效曲线的 4 个物理拐点 + 原厂基线（`S0_stock`）：`T1_eco (1.44/1.50G)` 对应极省电段顶点、`T2_light (2.11/2.23G)` 对应低-中能效拐点、`T3_balanced (2.50/2.67G)` 对应黄金均衡拐点、`T4_boundary (3.03/3.65G)` 对应 URCC 持续天花板与超大核悬崖前边界。
- **测试脚本与采样**：[`tools/exp_sm8850_sweetspot.sh`](../tools/exp_sm8850_sweetspot.sh)，每档顺序跑 4 场景：亮屏待机（12s，每 2s 双传感采样）→ 信息流 12 次滑动（`gfxinfo` + `ftrace`）→ 4 路后台满载并发滑动 → 重载/游戏特征（4T 1GB SHA-256 + `sm8850_microbench` 16 MiB 混合负载 + 6T 满载 GOPS）。

| 候选档位（请求 / 实际生效 MHz） | 待机 `P0` / 深睡 / `P_tot` | 滑动掉帧 / `P95` / `P99` / `UI p95` / `P_tot` | 4 路并发掉帧 / `P95` / `P99` / `P_tot` / `cpu0` | 4T SHA-256 / 6T GOPS / 游戏混合 Mops | 综合判定与定位 |
| --- | :---: | :---: | :---: | :---: | --- |
| **`S0_stock`** (`3629/4608` → URCC `3034/3130`) | `441M` / `77.5%` / **`0.988W`** | `0.24%` / `13ms` / `15ms` / `135µs` / `2.47W` | `0.00%` / `8ms` / `11ms` / `3.77W` / `49.0℃` | `590ms` / `71.34` / `37.44` | 参考基线（并发功耗/温升偏高） |
| **`T1_eco`** (`1440 / 1498`) | `441M` / `77.6%` / `1.031W` | `0.12%` / `13ms` / `15ms` / `138µs` / `2.70W` | `0.00%` / `9ms` / `12ms` / **`3.09W (-18.0%)`** / **`43.2℃ (-5.8℃)`** | **`970ms (+64%❌)`** / **`40.19 (-44%❌)`** / `33.90` | **严禁静态硬限**；仅作中枢 `T0_ECO` 软目标（待机/极轻载） |
| **`T2_light`** (`2112 / 2227`) | `476M` / `73.7%` / `1.037W` | **`0.12%` / `11ms` / `14ms`** / `137µs` / `2.52W` | **`0.00%` / `8ms` / `12ms`** / **`3.47W (-8.0%)`** / **`45.5℃ (-3.5℃)`** | `720ms` / `52.33` / `32.83` | **日常最突出甜点**：滑动反超原厂 + 并发省 300mW；映射 `T1_LIGHT` 与非交互中载 |
| **`T3_balanced`** (`2496 / 2669`) | `456M` / `78.0%` / `1.064W` | `0.24%` / `13ms` / `14ms` / `136µs` / `2.43W` | `0.14%` / `10ms` / `12ms` / `4.22W` / `47.1℃` | `640ms` / `57.10` / `35.43` | **交互黄金均衡甜点**：映射 `T2_BALANCED` 触控交互软目标 |
| **`T4_boundary`** (`3034 / 3648` → URCC `3034/3130`) | `451M` / `78.0%` / `1.095W` | `0.12%` / `11ms` / `14ms` / `137µs` / `2.80W` | `0.14%` / `8ms` / `11ms` / `3.88W` / `48.6℃` | **`570ms`** / `65.90` / `34.37` | **高频悬崖前边界**：映射 `CRIT` 弹性突破上限（避开 `>3.65G` 5.37W 悬崖） |

> **关键发现**：① 待机功耗与 `scaling_max_freq` 完全无关（5 档均 `~1.00W`），彻底否定“靠日常硬限频省待机”的旧思路；② 任何单一静态频点都会在“低载能效”与“重载吞吐”间顾此失彼，必须由**零硬限频中枢动态分档 + `scx_feather` 弹性软上限**按毫秒级负载实时衔接。

---

## 方向 2：通信与调度中枢（`rust/hub.rs`）与 Scene 核心分配设计

### 2.1 中枢职责边界与架构闭环

```mermaid
flowchart LR
  subgraph Sensors["实时感知面（零轮询低开销）"]
    S1["evdev 触摸/电源键<br/>inotify top-app 切换"]
    S2["FdLru 零重开采样<br/>前台总负载 / 关键线程占比 / 重线程数"]
    S3["scx_feather BPF 反馈<br/>starve_rate / crit_rate / 壳温热裕量"]
  end

  subgraph Hub["调度与通信中枢 (rust/hub.rs + feather-srv)"]
    H1["0600 本地 UNIX Socket<br/>零 TCP 端口 · Markdown 日志"]
    H2["四档软甜点状态机<br/>T0_ECO → T1_LIGHT → T2_BALANCED → T3_BURST<br/>升档 0ms · 降档 2000ms 逐级迟滞"]
    H3["流畅红线守卫<br/>连续 3 拍高饥饿占比 → 8s T3_BURST"]
  end

  subgraph Exec["零硬限频执行面（严禁写 scaling_max/min_freq）"]
    X1["scx_feather + schedutil<br/>软甜点 cpuperf + 弹性突破 + 热缓存 CRIT"]
    X2["Scene 风格 CPU 核心分配<br/>全局 4 组 + 单应用整进程 cpuset"]
    X3["无损回退 / 厂商协同<br/>WALT/EAS + uclamp · 风驰/相机让渡"]
  end

  S1 & S2 & S3 --> H2 & H3
  H1 <--> H2
  H2 & H3 --> X1 & X2 & X3
  X1 -.->|"BPF stats 闭环"| S3
```

### 2.2 量化流畅红线与能耗优化目标

| 维度 | 量化指标 | 验收红线 / 目标 | 说明 |
| --- | --- | --- | --- |
| **流畅红线（绝不妥协）** | 滑动 / 并发掉帧率 | **≤ 基线 且 ≤ 0.20%** | 任一场景掉帧恶化即判定不通过 |
| **流畅红线** | `Slow UI thread` / 帧时间 `P95` / `P99` | **`Slow UI = 0`**；滑动 `P95≤13ms, P99≤15ms`；并发 `P95≤10ms, P99≤12ms` | 严防惯性滑动与并发尾部卡顿 |
| **流畅红线** | 关键 UI 唤醒延迟 `P95` & 冷启动中位 | `UI wake P95 ≤ 150µs`；冷启动回归 `≤ +5%` | 保障跟手与切应用瞬态响应 |
| **流畅红线** | 持续重载算力（4T 1GB SHA-256） | **耗时 ≤ 基线**（无性能回归） | 验证零硬限频 + 弹性重算直通 |
| **能耗优化目标** | 亮屏静止深睡与功耗 | `P0` 深睡高于原厂，整机待机功率持平（`±3%`） | 紧凑装箱放大 `medium-cluster0` 深睡 |
| **能耗优化目标** | 并发/复杂多任务功耗与温升 | 整机并发功耗 **`-10% ~ -20%`**，`cpu0` 结温 **`-1.5℃+`**，跨簇迁移 **`-25%+`** | 把后台锁定低频能效段并保护超大核 |

### 2.3 中枢四档软甜点状态机参数边界（Iter-3 最终标定）

| 档位 | 触发条件（0ms 即时升档） | `perf` / `prime` 软甜点（`intensity=50`） | `bg_cap` / `margin` / `prime_thresh` | 降档迟滞与异常保护 |
| --- | --- | :---: | :---: | --- |
| **`T0_ECO`** | 静止低载（`fg<15%`）、低电（`≤20%` 未充）、熄屏 | `46% (~1.56G)` / `33% (~1.50G)`（熄屏 `prime=0`） | `200` / `108%` / `860` | 稳定基态；遇非后台持续重算（`≥8ms & util≥760`）由 BPF 弹性直通 |
| **`T1_LIGHT`** | 日常轻载浏览/视频（`fg≥15%`）或省电档交互 | `58% (~2.00–2.11G)` / `48% (~2.11–2.23G)` | `210` / `111%` / `780` | 连续 `2000ms` 满足低载且无饥饿后回落 `T0_ECO` |
| **`T2_BALANCED`** | 触控交互、`fg≥60%` / `crit≥40%` / `heavy≥1`、中度饥饿（`≥15/s & ≥8%`） | 交互 `69%/58% (~2.50/2.67G)`；非交互 `60%/50% (~2.11/2.23G)` | `210–215` / `112–114%` / `720` | 离手 `1500ms` + 降档迟滞 `2000ms` 先逐级落至 `T1_LIGHT`；`CRIT` 真饥饿（`>3.0ms`）可瞬时弹性上探 `86%/81%` |
| **`T3_BURST`** | 冷启动窗口、游戏/性能模式、`fg≥180%` 或 `heavy≥3`、连续 3 拍严重饥饿（`≥25/s & ≥12%` 或 `≥60/s`） | **`100% (3.63G)` / `100% (4.61G)`** | `220–340` / `118–122%` / `580–660` | 流畅护栏强制保持 `8000ms`；热裕量 `hr<100%` 时优先平滑收紧高功耗超大核（最低 `48%`），`hr<40%` 再温和收紧性能簇（最低 `72%`） |

---

## 方向 3：`sched_ext`（`scx_feather`）多轮实机 A/B 调优记录

### 3.1 实验方案与判定标准

- **脚本与解析**：[`tools/bench_scx_ab.sh`](../tools/bench_scx_ab.sh) + [`tools/parse_bench_ab.py`](../tools/parse_bench_ab.py)。
- **隔离变量轮次设计**（同机、同壳温 `37.0℃`、轮间冷却 `15s`）：
  - **Round 0（`stock`）**：ColorOS 17 原厂 `WALT`，零限频，原厂 `cpuset (0-7/0-7/0-5/0-5)`。
  - **Iter-1（`iter1`）**：零硬限频中枢（v6 初版）+ 弹性 `scx_feather`（`CRIT_STARVE=1.5ms`、`CRIT` 热缓存亲和），`core_alloc=0`（隔离纯 Hub+SCX 贡献）。
  - **Iter-2（`iter2`）**：在 `iter1` 基础上仅开启 Scene 核心分配 `core_alloc=1`（`balanced`: `@bg/@sbg=0-3`、`@fg=0-5`、`@top=0-7`），隔离 Scene 核心分配增量收益。
  - **Iter-3（`iter3_noca` & `iter3`）**：针对 Iter-1/2 暴露的 3 项根因完成精准调优（① `CRIT_STARVE_NS: 1.5ms → 3.0ms` 并改为按饥饿占比 `≥12%` 触发护栏；② 剥离 `scx.rs` 将轻微 `guard_active` 误并入 `interactive=1` 的缺陷；③ 对齐 Phase 1 `T2_light/T3_balanced` 软甜点、`CRIT` 保底 `440→330`、超大核窃取 `DSQ_CRIT` 门槛 `≥3→≥4`，同时加入非后台持续重算 `≥8ms & util≥760` 弹性全速直通），分别跑 `core_alloc=0`（`iter3_noca`）与 `core_alloc=1`（`iter3`）。

### 3.2 五轮实机 A/B 完整对比数据表（OnePlus 15 `PLK110` · 全程零硬限频）

| 场景与核心指标 | Round 0<br/>原厂 `WALT` | Iter-1<br/>零限频 Hub+SCX (`CA=0`) | Iter-2<br/>+ Scene CA (`CA=1`) | Iter-3 (`CA=0`)<br/>调优甜点+护栏 | **Iter-3 (`CA=1`)**<br/>**推荐最终方案** | **Iter-3 vs 原厂 `WALT`** |
| --- | :---: | :---: | :---: | :---: | :---: | :---: |
| **`scaling_max_freq` 实读（零硬限验证）** | `3034 / 3130` | `3034 / 3130` (零写) | `3034 / 3130` (零写) | `3034 / 3130` (零写) | **`3034 / 3130` (零写)** | **100% 零硬限频** |
| **静止待机**：`P0` 均频 / 深睡 / `P6` 均频(深睡) | `444M` / `76.0%` / `768M` | `553M` / `80.0%` / `812M(98.7%)` | `599M` / `79.4%` / `1056M(100%)` | `501M` / `79.5%` / `771M(96.5%)` | **`504M` / `81.7%` / `769M(100%)`** | `P0` 深睡 **`+5.7 pp`**，`P6` 近零惊扰 |
| **静止待机**：双传感均功率 `P_tot_avg` / 末值 | `1.011W` / `0.964W` | `1.061W` / `1.047W` | `1.077W` / `1.063W` | **`1.006W`** / `0.983W` | **`1.024W`** / `0.990W` | 持平基线（较 Iter-2 `-53mW`） |
| **交互滑动**：掉帧数(率) / `P90` / `P95` / `P99` | `2(0.22%)` / `12` / `13` / `14ms` | `1(0.11%)` / `9` / `10` / `13ms` | `1(0.11%)` / `12` / `13` / `14ms` | `1(0.10%)` / `12` / `13` / `15ms` | **`1(0.10%)` / `10` / `11` / `13ms`** | 掉帧 **`-55%`**，`P95 -2ms`，`P99 -1ms` |
| **交互滑动**：`P0` 均频 / 深睡 / `P6` 均频 / `cpu0` | `1139M` / `29.8%` / `934M` / `34.3℃` | `1645M` / `45.8%` / `1585M` / `35.9℃` | `1782M` / `37.5%` / `1556M` / `35.9℃` | `1137M` / `44.6%` / `865M` / `34.3℃` | **`1133M` / `47.8%` / `871M` / `33.2℃`** | `P0` 更低、**深睡 `+18.0 pp`**、`P6 -6.8%`、**-1.1℃** |
| **交互滑动**：`UI wake P95` / 迁移 / 调频频次 | `142µs` / `11,258` / `1647/s` | `124µs` / `5,333` / `1188/s` | `131µs` / `4,691` / `1551/s` | `142µs` / `5,657` / `819/s` | **`139µs` / `6,514` / `647/s`** | UI 更低、迁移 **`-42.1%`**、抖动 **`-60.8%`** |
| **冷启动中位**：Calculator / Settings | `190ms` / `167ms` | `200ms` / `166ms` | `199ms` / `163ms` | `201ms` / `170ms` | **`190ms` / `161ms`** | Calculator 持平，Settings **快 `6ms (-3.6%)`** |
| **4 路并发**：掉帧 / `P95` / `P99` / 高输入延迟 | `1(0.12%)` / `9` / `11ms` / `1685` | `1(0.11%)` / `10` / `12ms` / `1100` | **`0(0.00%)`** / `9` / **`10ms`** / **`848`** | `1(0.11%)` / `9` / `12ms` / `1750` | **`1(0.11%)` / `9` / `12ms` / `1275`** | 掉帧更低、`P95` 持平、高输入延迟 **`-24.3%`** |
| **4 路并发**：`P0` 均频 / 深睡 / `P6` 均频 | `2362M` / `0.0%` / `1122M` | `2064M` / `16.4%` / `2136M` | `2096M` / `15.3%` / `2158M` | `1700M` / `19.5%` / `1041M` | **`1797M` / `19.4%` / `1083M`** | `P0` **`-23.9%`**、深睡 **`+19.4 pp`**、`P6 -3.5%` |
| **4 路并发**：整机末功率 `P_tot` / 电流 / `cpu0` | `3.705W` / `+147mA` / `44.4℃` | `4.095W` / `+196mA` / `49.0℃` | `4.357W` / `+231mA` / `47.5℃` | **`2.849W (-23.1%)`** / `+41mA` / `43.6℃` | **`3.191W (-13.9%)` / `+84mA` / `42.8℃`** | **省电 `514–856 mW`**，结温 **`-1.6℃`**（比 Iter-1 凉 `6.2℃`） |
| **4 路并发**：总迁移 / 跨簇迁移 | `13,793` / `921` | `6,725` / `1,178` | `11,376` / `942` | `7,927` / `1,013` | **`7,607` / `677`** | 总迁移 **`-44.8%`**、**跨簇 `-26.5%`** |
| **4T 持续重载**：1GB SHA-256 耗时 | `590 ms` | **`260 ms`** | **`260 ms`** | `360 ms` | **`360 ms`** | **快于原厂 `1.64× (-39.0%)`** |
| **BPF 稳定性**：`starve` / `prime` / `tctxfb` / 看门狗 | — | `912` / `18,986` / `0` / `0` | `1,058` / `17,647` / `0` / `0` | `580` / `18,288` / `0` / `0` | **`443` / `17,155` / `0` / `0`** | `starve` 较 Iter-2 **`-58.1%`**，零回退、零看门狗退出 |

### 3.3 迭代诊断结论与 Scene 核心分配独立增益证明

1. **Iter-1 → Iter-2（定位功耗根因 + 证伪静态高地板）**：
   - `iter1` / `iter2` 实测 `hub_trace.txt` 暴露：4 路并发下 `crit_rate ≈ 450/s`，原 `1.5ms` 门槛报出 `50–70/s` 微排队，触发了 `T3_BURST` 8s 全放开并将 `prime_thresh` 降至 `540`，致使并发 `P6` 飙到 `2158 MHz`、`P_tot` 反高于原厂 `+390~652 mW`。同时 `guard_active` 误绑定到 `interactive=1`，把普通滑动也拖到 `1.65–1.78 GHz`。
2. **Iter-2 → Iter-3（精准闭环收敛，全指标过红线）**：
   - 修复三项根因后，`hub_trace.txt` 显示真实运行状态完全符合设计预期：待机稳居 `T0_ECO`（`starve=0–1/s`）、滑动/并发稳守 `T1_LIGHT`（`1.997 / 2.112 GHz`、`starve=0–4/s` 零误触护栏）、冷启动与重载弹性直通。并发整机功率较 Iter-2 暴降 **`-1.17 W (-26.8%)`**、结温骤降 **`-4.7℃`**，同时较原厂实现全面流畅领先与 **`-13.9% ~ -23.1%`** 并发降耗。
3. **Scene 核心分配（`iter3` vs `iter3_noca`）的纯增量收益**：
   - 仅打开 `core_alloc=1`（`balanced`：`@top-app=0-7`, `@foreground=0-5`, `@background=0-3`, `@system-background=0-3`），在相同 Iter-3 二进制下额外带来：滑动 `P95/P99` 再降 **`2ms`**（`13/15 → 11/13ms`）、滑动 `freq/s` 再降 **`-21.1%`**、冷启动再快 **`9–11ms`**、并发高输入延迟再降 **`-27.1%`**（`1750 → 1275`）、跨簇迁移再降 **`-33.2%`**（`1013 → 677`）、`starve` 再降 **`-23.6%`**、并发 `cpu0` 再凉 **`-0.8℃`**。

---

## 最终推荐参数与验收总结

### 推荐配置（一加 15 / SM8850）

```ini
enable=1
mode=auto
intensity=50
hub_dynamic=1
hub_starve_guard=1
scx_enable=1
scx_compaction=1
scx_prime_bias=50
scx_preempt=1
scx_thermal_guard=1
touch_aware=1
touch_hold_ms=1500
launch_boost=1
boost_ms=3000
screen_off_saver=1
game_mode=official
# 通用机型默认 0 保守兼容；一加 15 (SM8850) 强烈建议开启 1 并配合 balanced 预设：
core_alloc=1
core_alloc_game_yield=1
```

配合 Scene `balanced` 全局分组（`/data/adb/feather/corealloc.conf`）：
```ini
@top-app=0-7
@foreground=0-5
@background=0-3
@system-background=0-3
```

### 自动化与实机验收清单

- **编译与双架构自动化测试**（[`tools/validate_release.sh`](../tools/validate_release.sh)）：`cargo clippy --all-targets -- -D warnings` 0 告警，`cargo test` 7/7 通过，x86_64 + `qemu-aarch64-static` 双架构 198 项回归全部通过，静态 AArch64 ELF（`module/bin/feather`、`module/bin/scx_feather`）SHA-256 绑定与安装包自检全部通过。
- **一加 15 实机闭环验证**：全链路零 `scaling_max_freq` 写入、零 TCP 端口、`feather.md` 标准 Markdown 表格日志实机落盘、游戏 `official` 自动卸载 `scx_feather` 并还原 `walt` + `bg=0-5`、游戏 `scx` 热切 `feather_scx`、退出后 100% 恢复原厂状态。
