# 一加风驰内核二代（`hmbird_II`）全量源码与实机深度研究

> **证据来源**：
> 1. **开源内核模块源码（ColorOS 16 / SM8850）**：`OnePlusOSS/android_kernel_modules_and_devicetree_oneplus_sm8850` 分支 `oneplus/sm8850_b_16.0.0_oneplus_15`，`vendor/oplus/kernel/cpu/sched_ext/` 全量 30 个源码/头文件（`oplus_bsp_sched_ext.ko`）。
> 2. **一加 15 ColorOS 17 实机只读采集（`PLK110` / `V17.0.0` / `PLK110_17.0.2.301` / GKI `6.12.69`）**：`/system/bin/bpftool` 导出实时加载的 `btf_id 142/143/144`、34 个 BPF 程序元信息、`.rodata/.data/.bss/.data.HMBIRD` 内存映射表、`/proc/sys/hmbird_II/*`、`/proc/sys/hmbird_Camera/*`、`/proc/oplus_hmbird/*` DFX、`/proc/kallsyms` 全部 `hb_bpf_*` 符号、`/apex/vendor.oplus.hmbird/lib64/libhmbirdm.so`、`/odm/lib64/libocam_hmbird.so`，以及真实运行《王者荣耀》（`com.tencent.tmgp.sgame`）与系统相机的只读动态抓数。

---

## 1. 四层架构全景

`hmbird_II`（`ro.sys.oplus.hmbird_bpf.version = 2`）是一套基于 **Linux 6.12 `sched_ext`** 的三引擎可插拔混合调度平台，将高通 WALT 窗口负载追踪、动态 Core Control、64 位三域分级 DSQ 与优先级反转保护整体迁移至 eBPF 虚拟机：

```mermaid
flowchart TB
    subgraph L1["Layer 1 · 用户态编排与 APEX 热更新"]
        MGR["/system_ext/bin/oplusHmbirdBpfManager<br/>(SCHED_FIFO RT=89 · seqpacket 0660)"]
        APEX["/apex/vendor.oplus.hmbird/lib64/libhmbirdm.so (3.38 MB)<br/>内嵌 3 套 BPF Skeleton · libbpf · 调速器切换"]
        MGR -->|"APEX Linker Namespace"| APEX
    end

    subgraph L2["Layer 2 · 内核支撑模块 (oplus_bsp_sched_ext.ko · 237 KB)"]
        VH["9 个 Android Vendor Hooks (hmbird_II.c)<br/>cpumask 全核扩宽 · fair_dl_server 补丁 · task_should_scx"]
        KF["50+ 自定义 BTF Kfuncs (hmbird_kfunc.c + ColorOS 17 新增 14 项)"]
        GOV["专用调速器 cpufreq_hmbird_gov (hmbird_II_freqgov.c)<br/>分段/双曲线 mul_tl · soft_freq · heavy/top boost"]
        ST["1ms Shadow Tick (hmbird_II_shadow_tick.c)<br/>3x per-CPU hrtimer (+1/2/3ms) · NOHZ 空闲自停"]
        CTM["Critical Task Monitor (hmbird_II_critical_task_monitor.c)<br/>TTWU 唤醒计数 -> 自动注入 64-bit sched_prop"]
        DFX["DFX & QCOM Minidump (hmbird_dfx.c + hmbird_minidump.c)<br/>/proc/oplus_hmbird/* · 2.5s 心跳看门狗"]
    end

    subgraph L3["Layer 3 · 三套闭源 eBPF 引擎 (开机只 load 不 attach，日常 state=disabled)"]
        B1["hmbird_II_ops (btf_id 142 · 游戏主引擎)<br/>16 struct_ops + 18 tp_btf (~100 KB xlated)"]
        B2["CameraScene_ops (btf_id 144 · 相机)<br/>复用 hmbird_II 底座 + 8 路 30ms Pipeline + sub_scene"]
        B3["multimedia_ops (btf_id 143 · 多媒体)<br/>独立 2608B 簇上下文 + 216B task_ctx + 3 档 work_mode"]
    end

    APEX -->|"bpf() 预加载 & 场景热挂载"| B1 & B2 & B3
    VH -->|"trace_hmbird_* 零拷贝推入 BPF"| B1 & B2 & B3
    B1 & B2 & B3 -->|"hb_bpf_cpuperf_set(cpu, perf, flag)"| GOV
    B1 & B2 & B3 --> KF
    ST -->|"1kHz task_tick"| B1 & B2 & B3
    CTM -->|"sched_prop"| B1
    MGR -.->|"2.5s 心跳"| DFX
```

### 核心运行事实（实机验证）
- **开机预加载、日常闲置**：`/proc/oplus_hmbird/scene_stat` 证实开机后 3 套引擎全部处于 `bpf_status = 2 (load)` / `BPF_STRUCT_OPS_STATE_INIT`，日常全天候 `/sys/kernel/sched_ext/state = disabled`（由高通 `walt` 调度）。进入目标游戏或相机录像子场景时，由 `oplusHmbirdBpfManager` 经 seqpacket socket 毫秒级 `attach` 并同步将 cpufreq governor 切为 `hmbird`。
- **双内核代际准备**：`/system_ext/etc/init/oplusHmbirdBpfManager.rc` 已同时配置 `ro.kernel.version=6.12` 与 `6.18` 启动触发器，核心逻辑封装在可独立热更新的 `/vendor/apex/vendor.oplus.hmbird.apex`。
- **RT 管理器与心跳看门狗**：管理器经 `/proc/sys/hmbird/common/hmbird_manager_register` 提权至 `SCHED_FIFO RT=89`；内核 `hmbird_dfx.c` 维护 2.5s 心跳看门狗（`/proc/oplus_hmbird/manager_hb_feed`），超时即向管理器和游戏助手（`gpa_pid`）发 `SIGUSR1` 强退风驰。

---

## 2. 内核模块层核心机制（`oplus_bsp_sched_ext.ko`）

### 2.1 九大 Vendor Hooks 与零冲突门控（`hmbird_II.c`）

- **`android_vh_scx_ops_enable_state`（全局生效）**：切入/切出过渡期给全 8 核提 `FREQ_QOS_MAX`（5s 兜底释放）；并在 `SCX_OPS_DISABLING` 时执行 **`replenish_fair_dl_server()`**，规避 Linux 6.12–6.16 卸载 `sched_ext` 触发 `fair_server` 饿死 RT 任务的内核缺陷（上游 Linux 6.17 commit `fe3ad7a58b58`）。
- **`android_vh_scx_task_switch_finish` & `android_vh_scx_set_cpus_allowed`（仅 `hmbird_enable == 2` 生效）**：风驰激活期将任何 `nr_cpus_allowed > 1` 的任务掩码备份至 `scx->cpus_mask_back` 并扩宽至全 8 核，把选核权 100% 收归 BPF；仅**单核绑定（`weight == 1`）**被保留。日常 `hmbird_enable == 0` 时直接 `return`，因此**不会干扰第三方 `sched_ext`（如 `scx_feather`）**。
- **`android_vh_task_should_scx`**：仅接管 `prio > 10` 的任务，放行极高优先级 RT（含 `oplusHmbirdBpfManager`）。
- **`android_vh_scx_fix_prev_slice`**（`1ms`）、**`android_vh_scx_ops_consider_migration`**、**`android_vh_dup_task_struct`**（清零子线程 `sched_prop`）、**`android_vh_scx_restore_flags`**（QCOM RT↔EXT 补 `DEQUEUE_MOVE`）。

### 2.2 专用调速器 `cpufreq_hmbird_gov`（`hmbird_II_freqgov.c`）

由于高通 `walt.c:2955` 跳过 `task_on_scx(p)`，一加编写了专用 `hmbird` 调速器：
- **选频公式**：`next_freq = max_freq × (perf × 100 / tl(perf)) / arch_scale_cpu_capacity(cpu)`；并在 `hmbirdgov_update_freq()` 末尾清零 `rq->scx.cpuperf_target = 0`。
- **两模式 `mul_tl` 动态目标负载**：
  - 模式 `1`（分段表）：按 `stage:tl` 分段查表（实机《王者荣耀》实发见第 4 节）。
  - 模式 `2`（双曲线，默认 `2;70:90:10`）：$tl(x) = tl_{\min} + (tl_{\max} - tl_{\min})(1 - 1 / (0.01 \cdot \text{rate} \cdot x + 1))$，低载给 1.43× 快提频、高载收敛至 1.11× 控功耗。
- **5 类调频标志**：`WINDOW_ROLLOVER (1)`、`HEAVY_BOOST (2)`、`TASK_UCLAMP_UPDATE (3)`、`TOP_TASK_BOOST (4)`、`CAMERA_BOOST (5)`；提供 `soft_freq_min/max/cur`（ColorOS 17 新增 `soft_freq_min_ua / soft_freq_max_ua`），运行期关闭 `policy->efficiencies_available`。

### 2.3 1ms Shadow Tick 与 CTM 唤醒追踪

- **Shadow Tick（`hmbird_II_shadow_tick.c`）**：在 `HZ=250`（4ms）基础上借 3 个 per-CPU 绑定 `hrtimer`（`+1/+2/+3ms`）实现 **1 kHz 调度滴答**，`nohz_idle_stop_tick` 自动全取消，零待机唤醒。
- **CTM（`hmbird_II_critical_task_monitor.c`）**：挂接 `oplus_bsp_waker_identify.ko` 的 `set_ttwu_callback`，每 8 秒统计目标游戏下匹配线程的 `waker_count + wakee_count`，自动对最高频唤醒核心线程注入 64 位 `sched_prop`，并自动搜寻标记 `surfaceflinger`。

---

## 3. 闭源 eBPF 调度核心（`btf_id 142`）与 ColorOS 17 升级点

### 3.1 34 个 BPF 程序与内存结构（实机 `btf_id 142` 验证）

- **16 个 `struct_ops` 回调**（`hmbird_II_tick` 25.1 KB、`select_cpu` 9.5 KB、`enqueue` 8.3 KB、`dispatch` 6.9 KB 等）+ **18 个 `tp_btf` 追踪程序**（`btf_sched_switch` 高达 **35.2 KB** 承担 WALT-in-BPF 窗口记账；其余 11 个监听 `trace_hmbird_*` 直接将 sysctl 改写零拷贝推入 BPF Map）。
- **核心结构体**：
  - `hmbird_sched_cluster`（336 B × 3）：`cpus_active`、`nr_active/nr_busy/nr_exclusive`、`coefficient`、`perf`、`perf_h`、`cc_reserved/cc_exclusived/cc_assist/cc_assist_min`、`cumulative_load`、`uclamp_min/max[8]`。
  - `cpu_ctx`（176 B × 8）：内嵌 56 B `select_cluster_cpu_env` 规避 BPF 512 B 栈限；维护 `prev/curr_busy_sum`、`prev/curr_runnable_sum[_low_lat]`。
  - `task_ctx`（144 B）：主存储 `TASK_STORAGE` + **4096 槽静态预分配 `task_ctx_prealloc_stor`** 防内存高压 `GFP_ATOMIC` 失败；含 `sum_history[]`、`demand_scaled`、`runtime`、`deadline`、`cpupri`、`throttle`、`preempt_pri`。
  - `hb_cpupri`（80 B）：`cpu_to_pri[8]` + `pri_to_cpu[6]`，O(1) 定位最低优先级受害核。

### 3.2 64 位三域 DSQ 体系与五级超时轮转

- **三域标志**：`BIT(61)` `PER_CPU`（每核 6 条私有队列） / `BIT(60)` `PER_CLUSTER`（每簇 12 槽） / `BIT(59)` `GLOBAL`（全局 12 槽）。
- **27 组 `cgrp2dsq` 实机映射（`MAP 175`）**：
  - `BIT(51)`：`display`、`rt`、`touch`（`share=6ms, DDL2`）
  - `BIT(49)`：`top-app`（`share=7ms, DDL2`，同时为 `g_allow_prio_inver_bit = 49` 优先级反转保护边界）
  - `BIT(47)`：`foreground`、`foreground_window`、`ssfg`、`sstop`、`system`（`share=7ms, DDL3`）
  - `BIT(46)`：`multimedia`、`mem`、`nnapi-hal`（`share=4ms, DDL3`）
  - `BIT(45)`：`camera`、`camera-background`、`camera-daemon`（`share=4ms, DDL3`）
  - `BIT(44)`：`background`、`bg`、`dex2oat`、`log`、`system-background`（`share=4ms, DDL4`）
  - `BIT(41)`：`h-background`、`l-background`、`normal-foreground`、`restricted-*`、`service-foreground`、`systemui`
  - 全局高优位：`BIT(58)` `RT`（`41ms / DDL0`）、`BIT(57)` `UX`（`39ms / DDL0`）、`BIT(56..52)` 多级优先队列。
- **五级帧周期超时防饥饿（`ddl_tab`）**：`[2.00ms, 4.17ms, 8.33ms, 16.67ms, 33.33ms]`，由 `scan_timeout_dsqs()` 扫描队头超时并置位 `g_dsqs_map.timeout` 轮转拉取。

### 3.3 ColorOS 16 → 17 新增特性（实机 `/proc/kallsyms` & sysfs 证实）

较开源 ColorOS 16 新增 **14 项专有 kfunc** 与多组新控制面：
- `feature = 5`（启用 `HMBIRD_AFFINITY_FEATURE` + `HMBIRD_PREEMPT_PROTECT_FEATURE`，配套 `hmbird_feature_ctl_params/preempt_protect_threshold = 100000 ns` 即 **100µs 抢占保护门槛**）及 `HMBIRD_MULTI_PREEMPT_FEATURE`；
- `hb_bpf_lpm_disallow_touch` + `/proc/sys/hmbird_II/lpm_disallow_window`（BPF 直控高通 `qcom_lpm` 深睡禁入窗）；
- `hb_bpf_get_topapp_boost_tbl` + `topapp_boost`、`hb_bpf_task_prio_type` + `prefer_pri / prefer_cpu2pri / prefer_preempt2pri`；
- `hb_bpf_boost_soft_min_freq`、`hb_bpf_consume_wake_boost`、`hb_bpf_kick_cpu_if_idle`、`hb_bpf_cfg_busy_pct_get`（`busy_pct = 95`）、`hb_bpf_cfg_uclamp_ctrl_get`（`uclamp_ctrl = 1`）、`hb_bpf_get_allow_mask` / `hb_bpf_disallow_run_rq`、`hb_bpf_cfg_camera_sub_scene`。

---

## 4. 一加 15 ColorOS 17 实机动态抓取记录（游戏 & 相机）

### 4.1 《王者荣耀》（`com.tencent.tmgp.sgame`）实机参数与 8 步动态核控曲线

在真实启动《王者荣耀》期间（严格只读采集，退出后自动恢复 `scx=disabled, gov=walt`），记录到 `oplusHmbirdBpfManager` 实发全套配置：

| 参数 / 节点 | 静默默认 | 游戏加载期（T=3–9s） | `hmbird_II` 挂载运行期（T≥12s） |
| --- | --- | --- | --- |
| `sched_ext/state` / `ops` | `disabled` / — | `disabled` / — | **`enabled` / `hmbird_II`** |
| `policy0` / `policy6` governor | `walt` / `walt` | `walt` / `walt` | **`hmbird` / `hmbird`** |
| `policy0/hmbird/mul_tl` (`cap=762`) | — | — | **`1;251:95;381:93;533:92;762:95`**（性能簇偏省电高 `tl`） |
| `policy6/hmbird/mul_tl` (`cap=1024`) | — | — | **`1;337:74;512:77;1024:80`**（超大核偏激进低 `tl` 1.35× 裕量） |
| `frame_per_sec` / 窗口 / `divisor` | `120` / `8.0ms` | `125` | **`144`** → 窗口 `6.944ms`，`divisor = 6781`，`busy_threshold = 6,597,221 ns` |
| `cpus_reserved` / `cpus_exclusive` | `0xf0` / `0x0` | `0xf0` / `0x0` | **`0xe0`（保留 CPU5–7，常开 CPU0–4）** / `0x0` |
| `perf_high_ratio` → `perf_h` | `60 60` | `60 60` | **`70 100`** → `cls0.perf_h = 533`（`762×70%`），`cls1.perf_h = 1024` |
| `lpm_disallow_window` / `feature` | `0` / `5` | `6` / `5` | **`5`（5ms 深睡禁入）** / **`5`** |
| 实发线程 `prefer_cpu` | 空 | — | `UnityMain::80`（**独享 CPU7**） |
| 实发线程 `prefer_preempt` | 空 | — | `UnityMain::1`、`UnityGfxDeviceW::1`、`Job.worker 1::1`、`Thread-76::1` |
| 实发线程 `prefer_pri` | 空 | — | `UnityMain::1`、`pcdn_main::1`、`pcdn_http::1`、`Thread-159::1`、`Thread-156::1` |
| Socket 二进制指令（`socket_info`） | — | — | `attach: 00100000 ...` / `detach: 00010000 ...` |

**8 步（每 1.5s）BPF 动态 Core Control 实机开核三态曲线（`MAP 166 hmbird_cluster` + `MAP 177 .bss`）**：

| 采样步 | `cls0.perf / perf_h` | `cc_assisted` | `__cpu_reserved_mask` | `cls0.active` | `cls1.active` | `cls1.busy / F6` | 状态机理 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Step 2 | `637 / 533` | **`2`** | `0x00` | `0x3f` (6/6) | `0xc0` (2/2) | `2` / `1018 MHz` | **满开态**：超阈值全开 8 核（`nr_available_cluster=2`） |
| Step 3 | `139 / 533` | **`0`** | `0xe0` (CPU5–7) | `0x1f` (5/6) | `0x00` (0/2) | `0` / `768 MHz` | **收敛态**：低载立刻回收 CPU5–7，仅开 CPU0–4 |
| Step 4–5 | `641–652 / 533` | **`2`** | `0x00` | `0x3f` (6/6) | `0xc0` (2/2) | `1` / `768 MHz` | **突发全开态**：负载再超 533，瞬时释放全部 8 核 |
| Step 6 | `300 / 533` | **`0`** | `0xe0` (CPU5–7) | `0x1f` (5/6) | `0x00` (0/2) | **`1` / `1978 MHz`** | **专道隔离态**：普通任务禁入大核，但 `UnityMain (0x80)` 仍在 CPU7 独立跑 1.98 GHz！ |
| Step 7 | `549 / 533` | **`1`** | **`0xc0` (CPU6–7)** | **`0x3f` (6/6)** | `0x00` (0/2) | `0` / `768 MHz` | **阶梯解封态**：刚越 `533` 时**先仅释放 CPU5**，仍锁住超大核！ |
| Step 8 | `483 / 533` | **`0`** | `0xe0` (CPU5–7) | `0x1f` (5/6) | `0x00` (0/2) | **`1` / `2227 MHz`** | **专道隔离态**：回落至 483 立即回收 CPU5，保留 CPU7 给 `UnityMain`（2.23 GHz） |

### 4.2 《和平精英》训练岛 165FPS 1 分钟全量实测与深度动态剖析（`com.tencent.tmgp.pubgmhd`）

在真实运行《和平精英》训练岛 165FPS 场景下完成 `71.99s` 严格只读连续采样（75 拍传感器 + 38 拍 BPF Map + 4,578 个连续去重渲染帧间隔 + 144 线程 60s 统计 + 250ms `soft_freq_min` 高频追踪），**首次完整抓到 `cpus_exclusive` 非零分配、`coefficient = 4096 8` 极端反向压频、77 条实时 DSQ 流量分布与 `game_opt` 四环联动全貌**：

#### A. 帧率、硬件频点、GPU、温升与功耗总表（72s 实测）

| 观测维度 | 实测结果 | 关键发现 |
| --- | --- | --- |
| **帧率与帧稳**（BLAST `#2855` / 165Hz） | 均帧 **`163.56 FPS`**，1% Low `82.85 FPS`，P50 **`6.03ms`** / P95 **`6.04ms`** / P99/Max **`12.07ms`**；`≤6.5ms` **98.69%**（4518 帧），`>12.5ms` **0 帧（0.00%）** | 满刷稳帧、零多帧掉帧 |
| **`policy0` (CPU0–5)** | 加权均频 **`2,463.7 MHz`**（`3034MHz` 占 **51.4%**），核忙 `48.5–65.7%`，深睡 **`0.0%`**；`mul_tl = 1;152:73;762:75`，**`coefficient = 4096`** | 性能簇强拉高频扛 `RHIThread + TaskGraphNP 0–3` |
| **`policy6` (CPU6–7)** | 加权均频 **`1,253.6 MHz`**（`1267MHz` **29.5%**、`1133MHz` **20.8%**、`1018MHz` **19.5%**），`cpu6` 忙 `30.8%` / `cpu7` 忙 `73.1%`，深睡 **`0.0%`**；`mul_tl = 1;204:98;1024:98`，**`coefficient = 8`** | 超大核主动压制 BPF 负载拉频，精准锁在 `1.0–1.27 GHz` 能效甜点区 |
| **Adreno GPU** | 均频 **`167.4 MHz`**（`160–222 MHz`），负载均值 **`76.9%`**（峰 `86%`），温度 `50.2 → 53.7℃`（峰 `54.9℃`） | 典型 CPU 主导 165FPS 流畅档，GPU 频点极低 |
| **温升与功耗** | `shell_back` `26.41 → 28.21℃`（+1.80℃），CPU 热区 `62.5 → 65.2℃`（峰 `70.6℃`），电池 `22.5 → 23.8℃`；连 USB 5V 下电池净放均流 **`+564.9 mA`**（2S `~7.85V` → 净耗 `~4.43W`，叠加 USB 输入估算整机总功耗 `~6.5–7.0W`） | 72s 未撞温控降频，URCC 上限稳在 `3033.6 / 3129.6 MHz` |

#### B. 三专道物理隔离与 77 条实时 DSQ 消耗真相（`MAP 171 dsq_ctx_stor` + 144 线程 60s）

与《王者荣耀》“性能簇省电、超大核激进”完全相反，《和平精英》165FPS 下 `hmbird_II` 启用 **`cpus_exclusive = 0xa0`（CPU5 + CPU7）** + **`cpus_reserved = 0x40`（CPU6）** + `/proc/game_opt/skip_gameself_setaffinity = 1`（阻止 UE4 自身改绑核），构建出**三核物理专道 + 五核对称算力池**：

| 物理核角色 | 对应实时 DSQ（`MAP 171`） | 累计消费次数 / 累计时长 | 承载 UE4 核心线程（60s 实测） | 60s CPU% / 平均调度等待 |
| --- | --- | --- | --- | --- |
| **CPU7（Exclusive）** | `3700`（`PER_CPU\|EXCL\|cpu7`, `ROT=0, DDL0=2ms`） | `928,867` 次 / **`353.7 s`**（全机第 1） | **`Thread-17`**（UE4 GameThread，`prefer_preempt=1`） | **`71.6%`** / **`0.1 µs`**（72s 仅等 `11.5ms`） |
| **CPU5（Exclusive）** | `3500`（`PER_CPU\|EXCL\|cpu5`, `ROT=0, DDL0=2ms`） | `284,076` 次 / **`317.8 s`**（全机第 2） | **`RHIThread`**（`rt_num=1` 提 RT，`prefer_pri=2`） | **`63.6%`** / **`0.4 µs`**（72s 仅等 `16.3ms`） |
| **CPU6（Reserved）** | `3600`（`PER_CPU\|EXCL\|cpu6`, `ROT=0, DDL0=2ms`） | `794,996` 次 / **`155.2 s`** | **`RenderThread 2`**（`prefer_pri=2`） | **`29.1%`** / **`0.1 µs`**（72s 仅等 `9.4ms`） |
| **CPU0–4（5 核对称池）** | `2002 / 2102 / 2202 / 2302 / 2402`（`PER_CPU\|GLOBAL_FILL[2]`） | 每核 **`663k–680k`** 次 / **`70.5–72.1 s`**（5 核近乎完美均衡！） | `TaskGraphNP 0–3`（25.8/17.7/12.1/7.5%）、`NativeThread`（12.0%）、`MainThread-UE4`（7.6%）、`AsyncCompilePSO`（`prefer_cpu=0x1f` 锁死 CPU0–4）、`PoolThread 3–7`（`0x7f` 禁入 CPU7） | `7–100 µs` |
| **全局/簇级共享队列** | `10000002`（`GLOBAL\|UX`, `3.38M` 次 / `237.8s`）、`10000000`（`GLOBAL\|RT`, `1.57M` 次）、`100002`（`PER_CLUSTER\|TOP_APP2`, `ROT=1`）、`100011`（`BG_APP`, `DDL4=33.3ms`, `ROT=1`, 仅 `7.06s`） | 跨核快车道 `ROT=0` 零妥协；簇级队列 `ROT=1` 按预算轮转防饥饿 | 系统合成、Binder、后台杂项 | 后台仅占总算力 ~0.5%，零饥饿 |

同时，`MAP 167 (cpu_ctx_stor)` 与 `MAP 166 (hmbird_cluster)` 实证实：**`cpu5/6/7` 的 `prev_runnable_sum_low_lat / prev_runnable_sum = 100%`**（`cls1` `low_lat_exec_scaled = 88/88`），`g_hmbird_idle.states = [0, 0, 0, -1, 0, -1, 0, 0]` 证实全部空闲均停留在 `state 0`（`1µs WFI`），绝不进入深 C-state。

#### C. 彻底参悟：风驰（`hmbird_II` + `game_opt` + `early_detect` + `GEAS`）四环闭环真相

通过 250ms 连续追踪 `policy{0,6}/hmbird/soft_freq_min` 与 `/proc/game_opt/*` 源码交叉印证，彻底揭开风驰实现“165FPS 满帧 + 超低大核功耗”的四环联动设计：

```mermaid
flowchart LR
    subgraph Loop1["环 1 · 逐帧外环软保底 (frame_sync / hfs_ctrl -> soft_freq_min)"]
        FS["SurfaceFlinger / EGL 每帧 6.06ms<br/>写 /proc/game_opt/frame_sync/{produce,consume,tl_pred}"]
        GPA["用户态帧控闭环 (GPA / PerfService / GEAS)<br/>epoll 唤醒 -> 逐帧单 OPP 步进调制 soft_freq_min"]
        FS --> GPA -->|"policy0: 1113↔3513 MHz<br/>policy6: 768↔1632 MHz"| HBGOV["cpufreq_hmbird_gov<br/>apply_freq_immediately=1"]
    end

    subgraph Loop2["环 2 · 帧内微秒级抢救 (early_detect + chtb)"]
        ED["/proc/game_opt/early_detect (ed_enable=1, 165fps)<br/>rbt_us=4000 / rst_us=5400 未交帧即应急拉频"]
        CHTB["chtb_cpu_min_freq<br/>P0=1670MHz / P6=1632MHz"]
        ED & CHTB -->|"频点地板保底"| HBGOV
    end

    subgraph Loop3["环 3 · 内核态 BPF 物理专道 + 反向系数静音 (hmbird_II_ops)"]
        BPF["cpus_exclusive=0xa0 (CPU5+7) · reserved=0x40 (CPU6)<br/>skip_gameself_setaffinity=1 · 77 条 DSQ"]
        COEF["coefficient=4096 8 + mul_tl (P0=73-75 / P6=98)<br/>故意静音 P6 负载拉频，交由环 1 逐帧控频！"]
        BPF --> COEF -->|"hb_bpf_cpuperf_set"| HBGOV
    end

    subgraph Loop4["环 4 · 零深睡毛刺 + 全总线协同 (qcom_lpm + GEAS)"]
        LPM["lpm_disallow_window=4 (全核 0.0% 深睡, 纯 1us WFI)"]
        GEAS["geas_ctrl (FRDR/GPU/MEMLAT/BWMON/EMI)<br/>帧事件同步 DDR/L3 带宽与 GPU 160-222MHz"]
        BPF --> LPM
        FS --> GEAS
    end
```

- **250ms `soft_freq_min` 实机波形铁证**：在 6 秒（24 拍）实测中，`policy6/hmbird/soft_freq_min` 在 `768 → 883 → 1018 → 1133 → 1267 → 1382 → 1498 → 1632 MHz` 间逐档精细呼吸，且实测 `scaling_cur_freq` 与 `soft_freq_min` 高度贴合（如 `t=04: F6=smin6=1267.2MHz`、`t=19: F6=smin6=1632.0MHz`、`t=24: F6=smin6=1132.8MHz`）。
- **核心设计哲学（彻底参悟）**：传统基于利用率的调速器（WALT / `schedutil`）看到 `Thread-17` 占 CPU7 达 `71.6%` 会本能把超大核顶上 `3.1–4.6 GHz`，白烧大量 $CV^2f$ 动态功耗却无法多出一帧；一加风驰的反直觉妙招是 **“内环管放置与静音，外环按真实帧时间控频”**——BPF 内环用 `cpus_exclusive` 隔离出 `0.1µs` 零干扰专道，并用 `coefficient=8 + mul_tl=98` 故意关闭超大核的负载盲目提频，把精确的 OPP 选频权交给追踪每帧 6.06ms 实际进度的 `frame_sync → soft_freq_min` 外环，再以 `4.0ms/5.4ms` 的 `early_detect` 兜底防掉帧、以 `4ms lpm_disallow` 消灭深睡唤醒延迟。**每一层各司其职、互不抢权**，这就是一加 15 能以 `1.25 GHz` 超大核 + `167 MHz` GPU 稳跑 165FPS 且 0% 多帧掉帧的根本原因。

### 4.3 相机场景（`CameraScene_ops`）实机接口与触发条件

- 实机存在独立 sysctl 目录 `/proc/sys/hmbird_Camera/`（15 个节点：`boost_enable`、`boost_threshold`、`cam_thread_set_params`、`camera_sub_scene`、`key_info`、`kswapd0_boost`、`wake_boost`、`strict_affinity`、`prefer_*` 等）。
- 从实机 `/vendor_dlkm/lib/modules/oplus_bsp_sched_ext.ko` 与 `/odm/lib64/libocam_hmbird.so` 提取证实：ColorOS 17 定义了 5 档 `camera_sub_scene`（`UNDEFINED / START / PREVIEW / PHOTO / VIDEO`），`libocam_hmbird.so` 在进入真实高载录屏档位（`video_1080P30`、`video_4k60`、`video_4k120`、`video_8k30`）时触发 `CameraScene_ops` 挂载并动态设置 `soft_freq_min`；静止预览未触发挂载（实机启动普通拍照/录像预览 4 秒内均保持 `state=disabled`、`camera_sub_scene=0`）。

---

## 5. 历史实测教训与 `FeatherTune v5.0` 协同策略

### 5.1 为什么“游戏档默认交还风驰”是唯一正解（v1.2.7 实测教训）

历史实测（王者荣耀 165fps 同机同路线）曾尝试在风驰生效期外部抬高 `policy0` 地板与覆写绑核，结果惨败：
- `policy0` 均频暴涨 `+39.5%`（`1231 → 1716 MHz`），`policy6` 反降 `-10%`，`FPS p1` 从 `161.0` 跌至 `135.8`（`-15.6%`），JANK 暴增 **8.7×**（`0.67 → 5.78 /100s`），功耗 `+17.3%`、CPU 升温 `+7.2℃`。
- **根因现已由本文第 4 节彻底揭晓**：一加 `hmbird_II` 已经把性能簇 `mul_tl` 设成省电 `92–95`、把超大核 `mul_tl` 设成激进 `74–80`、把 `CPU5–7` 设为阶梯 `reserved` 并把 `UnityMain` 用 `prefer_cpu=0x80` 单独送上 CPU7 专道；外部盲目抬低簇地板或改多核亲和（会被 `hmbird_task_change_cpumask` 扩回 8 核）等于精准拆毁了这套耦合体系。

### 5.2 `FeatherTune v5.0`（`scx_feather`）的分工与吸收落地

1. **互补分工**：游戏默认 `game_mode=official` 与相机场景自动卸载 `scx_feather` 还原 `walt`，100% 零冲突让渡给 `hmbird_II` / `CameraScene`；在风驰完全闲置（`state=disabled`）的 **95% 日常轻载/滑动/多任务/息屏场景** 由 `scx_feather` 接管。
2. **已合入 `scx_feather`（[`scx/scx_feather.bpf.c`](../scx/scx_feather.bpf.c)）的 5 项 `hmbird_II` 精华机制**：
   - **100µs 抢占保护门槛（`PREEMPT_PROTECT_NS`）**：防止刚运行 `<100µs` 的普通前台任务被频繁 `SCX_KICK_PREEMPT` 打断（统计项 `pskip`）；
   - **O(1) 无锁位图抢占（`tier_cpu_mask[3]` + `ctz16_u64`）**：仿 `hb_cpupri`，零循环常数时间锁定后台/前台受害核；
   - **16 级双曲线非对称目标负载表（`asym_margin_pct[16]`）**：仿 `mul_tl`，低中突发段 `130–134%` 极速提频，中高负载平滑收敛至 `111–114%` 控功耗；
   - **`FT_DSQ_BG` 33.3ms 防饥饿轮转（`BG_STARVE_NS`）**：仿 `ddl_tab[DDL_LEVEL4]`，持续重载下每 33.3ms 放行 1 个后台任务（永不抢占 `CRIT`、统计项 `bgrot`）；
   - **`task_ctx_prealloc_map`（2048 槽静态预分配兜底池 + `exit_task` 清理）**：仿 `task_ctx_prealloc_stor`，内存紧张时无缝兜底（统计项 `tctxfb`），杜绝 `-ENOMEM`。
