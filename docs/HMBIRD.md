# 一加风驰内核二代（`hmbird_II`）全量深度研究报告

> [!NOTE]
> **研究范围与证据基础**：本报告结合两条一手证据源交叉印证，严格区分**开源内核模块源码**、**一加 15 ColorOS 17 实机只读现场证据**与**工程推演**：
> 1. **开源内核模块源码（ColorOS 16 / SM8850）**：`OnePlusOSS/android_kernel_modules_and_devicetree_oneplus_sm8850` 下 `vendor/oplus/kernel/cpu/sched_ext/` 全量 30 个源码/头文件（约 6,500 行，模块名 `oplus_bsp_sched_ext.ko`）。
> 2. **一加 15 真机只读现场采集（ColorOS `V17.0.0` / `PLK110_17.0.2.301` / Linux `6.12.69`）**：`/system/bin/bpftool` 导出实时内核加载的闭源 BPF BTF（`btf_id 142/143/144`）、34 个 BPF 程序元信息、`.rodata` / `.data` / `.bss` / `.data.HMBIRD` 内存映射表、`/proc/sys/hmbird_II/*`、`/proc/oplus_hmbird/*` DFX、`/proc/kallsyms` 全部 `hb_bpf_*` 符号、`/system_ext/bin/oplusHmbirdBpfManager` 与 `/apex/vendor.oplus.hmbird/lib64/libhmbirdm.so`（含 `.BTF.ext` 调试符号，严格零写入只读采样）。

---

## 1. 总体定位与四层架构全景

**核心结论**：`hmbird_II`（风驰游戏内核二代，`ro.sys.oplus.hmbird_bpf.version = 2`）并不是传统意义上“打在 CFS/WALT 上的调参补丁”，而是一套**基于 Linux 6.12 `sched_ext` 的三引擎可插拔混合调度平台**。它由 **用户态 APEX 插件管理器 + 内核桥接模块（`oplus_bsp_sched_ext.ko`）+ 专用调速器（`cpufreq_hmbird_gov`）+ 闭源 eBPF 调度核心（`hmbird_II` / `multimedia` / `CameraScene`）** 四层协同构成，并将高通 WALT 窗口负载追踪、动态 Core Control、64 位分级 DSQ 队列与优先级反转保护完整重构进了 eBPF 虚拟机中。

```mermaid
flowchart TB
    subgraph L1["Layer 1 · 用户态编排与 APEX 热更新层"]
        MGR["/system_ext/bin/oplusHmbirdBpfManager<br/>(SCHED_FIFO RT=89 · seqpacket 0660)"]
        APEX["/apex/vendor.oplus.hmbird/lib64/libhmbirdm.so (3.38 MB)<br/>内嵌 3 套 BPF Skeleton + libbpf 加载 + 调速器切换"]
        CLIENTS["游戏助手 (GPA) / 相机 HAL (libocam_hmbird.so) / 多媒体服务"]
        CLIENTS -->|"seqpacket: ATTACH/DETACH/HEARTBEAT"| MGR
        MGR -->|"APEX Linker Namespace dlopen"| APEX
    end

    subgraph L2["Layer 2 · 内核桥接与支撑模块 (oplus_bsp_sched_ext.ko · 237 KB)"]
        VH["9 个 Android Vendor Hooks (hmbird_II.c)<br/>task_should_scx · cpumask 全核扩宽 · fair_dl_server 修复"]
        KF["50+ 自定义 BTF Kfuncs (hmbird_kfunc.c + ColorOS 17 新增 14 项)<br/>UX/锁保护 · DSQ 遍历 · qcom_lpm 禁入 · 调频驱动"]
        GOV["专用调速器 cpufreq_hmbird_gov (hmbird_II_freqgov.c)<br/>32 级双曲线 mul_tl (2;70:90:10) · soft_freq · heavy/top boost"]
        ST["1ms Shadow Tick (hmbird_II_shadow_tick.c)<br/>3x per-CPU hrtimer (+1/2/3ms) · NOHZ 空闲自停"]
        CTM["Critical Task Monitor (hmbird_II_critical_task_monitor.c)<br/>挂载 oplus_bsp_waker_identify TTWU 唤醒计数 -> 写 sched_prop"]
        DFX["DFX & Minidump (hmbird_dfx.c + hmbird_minidump.c)<br/>/proc/oplus_hmbird/* · 2.5s 心跳看门狗 · 20 项异常快照"]
    end

    subgraph L3["Layer 3 · 内核态闭源 eBPF 调度三引擎 (开机预加载 state=INIT，按场景原子挂载)"]
        B1["hmbird_II_ops (btf_id 142 · 游戏/通用)<br/>16 struct_ops + 18 tp_btf (~100 KB xlated)<br/>WALT-in-BPF + 3 域 DSQ + Core Control"]
        B2["CameraScene_ops (btf_id 144 · 相机)<br/>复用 hmbird_II 底座 + 8 路 Pipeline 30ms 延迟监测 + sub_scene"]
        B3["multimedia_ops (btf_id 143 · 多媒体)<br/>独立 2608B 簇上下文 + 216B task_ctx + ENERGY/BALANCE/PERF"]
    end

    subgraph L4["Layer 4 · 底层内核与厂商联动依赖 (lsmod 实机验证)"]
        KDEP["oplus_bsp_sched_assist (UX) · oplus_locking_strategy (锁保护)<br/>oplus_bsp_waker_identify (唤醒链) · qcom_lpm (深睡禁入)<br/>qcom minidump · Linux 6.12 ext_sched_class"]
    end

    APEX -->|"bpf() 预加载 & struct_ops attach"| B1 & B2 & B3
    APEX -->|"写 /proc/sys/hmbird_II/* & scaling_governor=hmbird"| GOV & VH
    VH -->|"trace_hmbird_* 零拷贝推入 BPF"| B1 & B2 & B3
    B1 & B2 & B3 -->|"hb_bpf_cpuperf_set(cpu, perf, flag)"| GOV
    B1 & B2 & B3 --> KF --> KDEP
    ST -->|"1kHz task_tick"| B1 & B2 & B3
    CTM -->|"64-bit sched_prop"| B1
    MGR -.->|"2.5s 心跳 /proc/oplus_hmbird/manager_hb_feed"| DFX
```

### 关键架构特征（实机已验证）
1. **开机只 `load` 不 `attach`，日常零常驻开销**：实机 `/proc/oplus_hmbird/scene_stat` 与 `bpftool struct_ops list` 证实，开机 `sys.boot_completed=1` 后 `oplusHmbirdBpfManager` 一次性完成 3 套 BPF skeleton 的 `open` + `load`（`bpf_status = 2 (load)`，`state = BPF_STRUCT_OPS_STATE_INIT`），但保持 `/sys/kernel/sched_ext/state = disabled` 与原厂 `walt`。只有进入游戏、相机或特定多媒体场景时，才通过 socket 指令瞬间 `attach` 并将 cpufreq governor 从 `walt` 切到 `hmbird`（规避加载校验延迟，毫秒级切入）。
2. **APEX 模块化解耦与双内核代际就绪**：`/system_ext/bin/oplusHmbirdBpfManager` 只是轻量外壳（`HmbirdDynamicLoader`），通过 Android APEX linker namespace 加载 `/apex/vendor.oplus.hmbird/lib64/libhmbirdm.so`（版本 `@8`，3.38 MB）；`/system_ext/etc/init/oplusHmbirdBpfManager.rc` 已同时配置 `ro.kernel.version=6.12` 与 **`ro.kernel.version=6.18`** 启动条件，说明一加已面向下一代 GKI 6.18 布局可独立热更新的 BPF 调度算法。
3. **RT 级管理器与 2.5s 心跳自愈**：管理器启动后写入 `/proc/sys/hmbird/common/hmbird_manager_register` 将自身提权至 **`SCHED_FIFO` RT 优先级 89**（`MAX_RT_PRIO - 1 - 10`），防止重载期无法响应 detach；内核侧 `hmbird_dfx.c` 维护 `MANAGER_HB_TIMEOUT_NSEC = 2.5s` 看门狗，超时向管理器与游戏助手（`gpa_pid`）发 `SIGUSR1` 强制退出风驰。

---

## 2. 内核模块层（`oplus_bsp_sched_ext.ko`）全组件深度剖析

### 2.1 九大 Android Vendor Hooks（``hmbird_II.c``）

| Vendor Hook | 回调逻辑与实机影响 | 门控条件 |
| --- | --- | --- |
| `android_vh_task_should_scx` | 将 `prio > 10` 的任务纳入 `ext_sched_class`（**放行极高优先级 RT `prio <= 10`**，如 `oplusHmbirdBpfManager` 本身与关键中断线程，避免自锁）；卸载期跟踪 `sched_ext_helper` 过渡到 `SCX_OPS_DISABLING_SWITCH` | `hmbird_enable == HMBIRD_II_SCENE (2)` |
| `android_vh_scx_ops_enable_state` | ① 切入/切出过渡期对全 8 核通过 `hmbird_qos_request_min` 拉满 `FREQ_QOS_MAX`（5 秒超时自动复位），防止切换卡顿；② **`SCX_OPS_DISABLING` 时执行 `replenish_fair_dl_server()`**，修复 Linux 6.12–6.16 卸载 `sched_ext` 触发 `fair_server` 反复入队饿死 RT 任务的内核缺陷（上游 commit `fe3ad7a58b58`，6.17 才修复）；③ 异常非正常退出记录 `HMBIRD_DISABLED_WITHOUT_ING` 至 Minidump | **无 `hmbird_enable` 门控（全局生效）** |
| `android_vh_scx_enabled` | 同步 `__hb_ops_enabled` 原子态并写入 Minidump 切换历史 | 全局生效 |
| `android_vh_scx_task_switch_finish` & `android_vh_scx_set_cpus_allowed` | **核心机制——多核亲和性全核扩宽**：只要任务 `nr_cpus_allowed > 1`，将原 `cpus_mask` 备份到 `scx->cpus_mask_back` 并把 `p->cpus_mask` 扩宽至 `task_cpu_possible_mask(p)`（全 8 核），把核选择权 100% 收归 BPF；仅单核绑定（`weight == 1`）保留不扩宽，退出时按 `need_back` 还原 | `hmbird_enable == HMBIRD_II_SCENE (2)` |
| `android_vh_scx_ops_consider_migration` | 强制 `*consider_migration = true`，允许内核在 `select_cpu` 路径考虑跨核迁移 | `hmbird_enable == 2` |
| `android_vh_scx_fix_prev_slice` | 将被抢占/保片任务的 `p->scx.slice` 固定为 `1,000,000 ns (1ms)` | `hmbird_enable == 2` |
| `android_vh_dup_task_struct` | `fork` 时继承 `cpus_mask_back` 与 `need_back`，但清零子进程 `scx->sched_prop = 0`（防止父线程定向绑核/抢占属性误传染子线程） | 全局生效 |
| `android_vh_scx_restore_flags` (QCOM) | 在 `rt_sched_class ↔ ext_sched_class` 跨类切换时补齐 `DEQUEUE_MOVE` 标志，修复高通 WALT 统计与状态迁移异常 | QCOM 平台全局生效 |

> [!IMPORTANT]
> **与第三方 `sched_ext` 调度器的安全共存原理**：除 `replenish_fair_dl_server()`（对所有 `sched_ext` 均有益的防死锁补丁）外，所有可能干预任务行为的 vendor hook 都严格以 `hmbird_enable == HMBIRD_II_SCENE` 门控，而 `hmbird_enable` 仅由 `hmbird_II` 自己的 `hb_bpf_hmbird_II_init_deinit(true)` 置 `2`。因此日常挂载自定义 `scx_feather` 时，一加内核模块不会劫持任何任务的 `cpus_mask` 或 `slice`。

### 2.2 64 位每任务调度属性 `scx->sched_prop`（``hmbird_II_bpf.h`` + ColorOS 17 实机扩展）

`hmbird_II` 在每个 `task_struct` 的 `oplus_ext_entity` 中开辟了一个无锁 64 位字段 `sched_prop`，用于游戏助手/CTM/sysctl 直接向 BPF 下发单线程微操指令：

| Bit 区间 | 掩码宏名 | 含义与行为 |
| --- | --- | --- |
| `0–6` + `7` | `PREFER_CLUSTER_MASK (0x7f)` + `SET (BIT 7)` | 偏好簇位图（如 `0x1` 性能簇、`0x2` 超大核簇） |
| `8–15` + `23` | `PREFER_CPU_MASK (0xff<<8)` + `SET (BIT 23)` | 偏好物理核位图（如 `0x80` = CPU7）；BPF 内按此覆盖候选掩码 |
| `24–31` | `DSQ_IDX_MASK (0xff<<24)` | 强制指定目标 DSQ 索引 |
| `32` | `PREFER_PREEMPT` | 允许该线程抢占低优正在运行线程（ColorOS 17 扩展为多级 `PREFER_PREEMPT_0/1` 与 `PREFER_PRI0/1`） |
| `33` | `PREFER_IDLE` | 唤醒优先找空闲核，降低排队等待 |
| `34` + `35` + `36–46` | `SET_UCLAMP` + `UCLAMP_KEEP_FREQ` + `UCLAMP_VAL (0..1024)` | 线程级自定义 `uclamp` 算力保底，且 `UCLAMP_KEEP_FREQ` 支持在任务切换间维持对应频点 |
| `47–63`（ColorOS 17 新增） | `THROTTLE_EXEC_EXTRA_MASK` / `THROTTLE_EXEC_REFRESH` / `SCENE_CAM` | 实机 `libhmbirdm.so` 证实 ColorOS 17 启用了高保留位，用于给关键线程按需倍增单次节流预算（`HMBIRD_II_RUNTIME_THROTTLE_MS << extra`）及区分相机/游戏场景属性 |

### 2.3 专用调速器 `cpufreq_hmbird_gov`（``hmbird_II_freqgov.c``）

因为高通 `walt` 调速器在 `walt.c:2955` 直接跳过 `task_on_scx(p)`，一加编写了专属调速器 `hmbird`（实机 `scaling_available_governors` 首位即是 `hmbird`）：

1. **核心选频公式（第 150–157 行）**：
   $$\text{next\_freq} = \text{max\_freq} \times \frac{\text{perf} \times 100 / \text{tl}(\text{perf})}{\text{arch\_scale\_cpu\_capacity}(\text{cpu})}$$
   - `perf` 来自 BPF 经 `hb_bpf_cpuperf_set(cpu, perf, flags)` 写入的 `rq->scx.cpuperf_target`（**用完即在 `hmbirdgov_update_freq` 末尾清零 `rq->scx.cpuperf_target = 0`**，避免陈旧值锁死频率！）。
   - **32 级双曲线动态 `target_load`（`mul_tl`，默认 `"2;70:90:10"`）**：
     $$tl(x) = tl_{\min} + (tl_{\max} - tl_{\min})\left(1 - \frac{1}{0.01 \cdot \text{rate} \cdot x + 1}\right)$$
     低负载段 `tl ≈ 70`（裕量高达 **1.43×**，突发提频极快），高负载段平滑收敛至 `tl ≈ 90`（裕量收窄至 **1.11×**，避免中高负载过早冲顶功耗墙）——比标准 `schedutil` 全程写死 `tl = 80 (1.25×)` 明显更精细！
2. **五类调频触发源（`flags & 0xff`）**：
   - `WINDOW_ROLLOVER (1)`：8ms 窗口翻滚常规调频；
   - `HEAVY_BOOST (2)` & `TOP_TASK_BOOST (4)`：由 `/proc/sys/hmbird_II/heavy_boost`（默认 `type=0, bottom_perf=400, boost_weight=140`）门控，触发时 `perf = max(400, perf × 1.40)`；
   - `TASK_UCLAMP_UPDATE (3)`：带 `SET_UCLAMP` 线程切换即时抬频；
   - `CAMERA_BOOST (5)`：相机管线延迟超 30ms 应急抬频。
3. **软限频与能效表旁路**：
   - 提供 `soft_freq_min` / `soft_freq_max` / `soft_freq_cur` + `apply_freq_immediately=1`（软钳位 `next_raw_freq`，不覆盖硬件 thermal `freq_qos`）；
   - `hmbird_gov_start()` 主动备份并关闭 `policy->efficiencies_available = false`，绕过内核对低效 OPP 频点的过滤，完全听从 BPF 计算结果。

### 2.4 1ms Shadow Tick 与 CTM 唤醒监测

- **1ms 高精度影子滴答（``hmbird_II_shadow_tick.c``）**：Android GKI 6.12 默认 `HZ=250`（4ms tick），对 120/165Hz 游戏窗口控制与抢占颗粒度偏粗。当 `/proc/sys/hmbird_II/highres_tick_enable=1` 时，利用 `android_vh_scheduler_tick` 与 `sched_switch`（退出 idle）在每核启动 3 个 `HRTIMER_MODE_REL_PINNED` 定时器（`+1ms, +2ms, +3ms`），直接调用 `curr->sched_class->task_tick(rq, curr, 0)` 实现 **1 kHz 调度精度**；一旦 `android_vh_tick_nohz_idle_stop_tick` 触发，立即取消全部 3 个定时器，**零待机唤醒损耗**。
- **关键线程唤醒监测器 CTM（``hmbird_II_critical_task_monitor.c``）**：挂载于 `oplus_bsp_waker_identify.ko` 的 `set_ttwu_callback`，在 `try_to_wake_up` 路径以 `write_trylock` 无阻塞统计目标游戏 TGID 下匹配线程名（如 `UnityMain` / `Thread-`）的 `waker_count + wakee_count`；每 8 秒排序选出唤醒最频繁的真正核心线程，自动注入预设 64 位 `sched_prop`，并支持自动搜寻并标记 `surfaceflinger`。

---

## 3. 闭源 eBPF 调度核心（`btf_id 142`）深度还原

通过实机 `bpftool` 导出 `btf_id 142`（268 KB）与 `.data`/`.rodata`/`.bss` 内存镜像，首次完整还原了 ColorOS 17 `hmbird_II` 闭源 BPF 的内部数据结构、DSQ 体系与核心算法。

### 3.1 零开销双路径架构：16 个 `struct_ops` + 18 个 `tp_btf`

`hmbird_II` 共向内核加载 **34 个 BPF 程序**（仅核心路径 xlated 字节码近 100 KB）：
- **调度回调（16 个 `struct_ops`）**：
  - 核心热路径：`hmbird_II_tick`（**25,080 B xlated / 18,552 B JIT**，规模最大，承担窗口翻滚、簇算频、超时扫描与动态 Core Control）、`hmbird_II_select_cpu`（9,528 B）、`hmbird_II_enqueue`（8,256 B）、`hmbird_II_dispatch`（6,880 B）、`hmbird_II_stopping`（3,384 B）、`hmbird_II_running`（2,672 B）、`hmbird_II_runnable`、`hmbird_II_quiescent`。
  - 生命周期：`init`、`exit`、`init_task`、`exit_task`、`enable`、`cgroup_init`、`cpu_online`、`cpu_offline`。
- **内核事件与配置热同步（18 个 `tracing / tp_btf`）**：
  - **`btf_sched_switch`（35,176 B xlated / 25,564 B JIT——全套最大单程序！）**：钩挂在内核 `sched_switch` tracepoint，承担 WALT-in-BPF 任务/CPU 窗口记账、簇累计负载修正与 `hb_cpupri` 实时优先级表维护。
  - `btf_cpu_idle`（维护 `g_hmbird_idle` 空闲核掩码、入睡时间戳与 C-state）、`hmbird_freq_update`、`btf_hmbird_task_can_run_on_rq`、`btf_hmbird_dispatch_enqueue_locked`、`btf_hmbird_minidump_snapshot`。
  - **11 个 sysctl 热推程序**（`btf_hmbird_cfg_coefficient`、`btf_hmbird_cfg_perf_high_ratio`、`btf_hmbird_frame_update`、`btf_hmbird_busy_pct_update`、`btf_hmbird_feature_update`、`btf_hmbird_feature_params_update`、`btf_hmbird_uclamp_ctrl_update` 等）：用户态写 `/proc/sys/hmbird_II/*` 时，内核触发对应 tracepoint 直接改写 BPF 全局变量，无需用户态操作 BPF map fd！

### 3.2 核心内存数据结构（ColorOS 17 `btf_id 142` 实机验证）

| BPF Map / 结构体 | 规格 | 核心字段与职责 |
| --- | --- | --- |
| `hmbird_cluster` (`hmbird_sched_cluster`) | Array × 3，**336 B** | `cpus` / `cpus_active`、`nr_active` / `nr_exclusive` / `nr_busy`、`cap_orig`、`active_cap[]`、`coefficient`（默认 1024）、`perf_h`（默认 60）、`perf`、`cc_reserved` / `cc_exclusived` / `cc_assist` / `cc_assist_min`（动态核控）、`cumulative_load`、`low_lat_exec_scaled`、`total_exec_scaled`、`nr_latency_aware`、`uclamp_min[8]` / `uclamp_max[8]` / `max_uclamp_min` |
| `cpu_ctx_stor` (`cpu_ctx`) | Array × 8，**176 B** | `select_cluster_cpu_env`（56 B 选核栈外暂存，避免压爆 BPF 512 B 栈！）、`is_busy`、`freq_max`、`cap_orig`、`window_start`、`mark_start`、`latest_clock`、`task_exec_scale`、`prev/curr_busy_sum`、`prev/curr_runnable_sum`、`prev/curr_runnable_sum_low_lat` |
| `task_ctx_stor` + `task_ctx_prealloc_stor` (`task_ctx`) | `TASK_STORAGE` + **4096 槽预分配 Hash 兜底**，**144 B** | `prefer_cpu`、`demand_cpu`、`cpupri`、`uclamp`、`throttle`、`preempt_pri`、`is_timeout`、`deadline`、`running_at`、`dsq_id`、`mark_start`、`window_start`、`sum`、`sum_history[]`、`cidx`、`demand`、`demand_scaled`、`runtime`、`task_info`、`tracked{policy, cluster}` |
| `dsq_ctx_stor` (`dsq_ctx`) | Hash × 512，**96 B** | `dsq` 指针、`bit`、`dsq_id`、`nr`、`ddl_level`、`runtime`、`runtime_sum`、`share`、`rotation`、`timeout`、`consumed_cnt`、`easy_dsq_id` |
| `cgroup_ctx_stor` (`cgroup_ctx`) | Hash × 512，**24 B** | `sched_capacity_margin_up`、`sched_capacity_margin_down`、`dsq_flag`、`is_root` |
| `.data.HMBIRD` | Array × 1，**5,328 B** | `g_key_tasks`（`top_app`/`surfaceflinger`/`scx_helper`/`multimedia`）、`g_dsqs_map`（544 B）、`g_percpu_dsqs_map[8]`、`g_hmbird_idle`（104 B：`idle_mask` + 每核入睡时间戳与 C-state） |
| `hb_cpupri`（`.bss`） | 80 B | `cpu_to_pri[8]` + `pri_to_cpu[6]` —— **仿 Linux RT `cpupri` 位图**，O(1) 定位最低优先级运行核作为抢占目标！ |

> [!TIP]
> **工程精巧细节**：
> 1. **`task_ctx_prealloc_stor`（4096 槽静态预分配 Hash）**：解决 `BPF_MAP_TYPE_TASK_STORAGE` 在原子上下文下 `GFP_ATOMIC` 偶发内存分配失败导致的 `TASK_CTX_ERR` / 调度崩溃。
> 2. **`cpu_ctx.env`（56 B 堆外选核暂存）**：将 `allowed_mask`、`allowed_mask_cls[3]`、`tmp_mask`、`pri` 放进 per-CPU Map，彻底规避 BPF 512 B 栈帧限制。

### 3.3 精准解码：64 位三域多级 DSQ 编码与五级超时轮转防饥饿

从实机 `MAP 175 (.rodata)` 与 `MAP 176 (.data)` 完整解码出 `hmbird_II` 的 64 位 DSQ ID 体系：

1. **高 3 位域编码（Bits 59–61）**：
   - `BIT(61)` (`0x2000...`)：`PER_CPU`（每核 6 条私有队列：1 条 Exclusive `8ms/DDL0` + 3 条 Global-Fill `41/37/24ms` + 2 条 Per-Cluster-Fill `6/4ms`，支持 `check_pcp_dsq_need_rotation` 轮转）。
   - `BIT(60)` (`0x1000...`)：`PER_CLUSTER`（每簇 12 槽，低位 OR `cluster_id`，预算 `3–8ms`）。
   - `BIT(59)` (`0x0800...`)：`GLOBAL`（全局 12 槽，跨簇共享，预算 `20–41ms`）。
2. **27 个 Android cgroup → DSQ Flag 映射（`MAP 175 cgrp2dsq` 实机全表）**：
   - **`BIT(51)`（最高系统交互/RT，`share=6ms, DDL2=8.33ms`）**：`display`、`rt`、`touch`
   - **`BIT(49)`（前台核心 `TOP_APP`，`share=7ms, DDL2=8.33ms`）**：`top-app`（同时为 `g_allow_prio_inver_bit = 49` 优先级反转保护基准位！）
   - **`BIT(47)`（常规前台/系统，`share=7ms, DDL3=16.67ms`）**：`foreground`、`foreground_window`、`ssfg`、`sstop`、`system`
   - **`BIT(46)`（多媒体/AI，`share=4ms, DDL3=16.67ms`）**：`multimedia`、`mem`、`nnapi-hal`
   - **`BIT(45)`（相机服务，`share=4ms, DDL3=16.67ms`）**：`camera`、`camera-background`、`camera-daemon`
   - **`BIT(44)`（后台批处理 `BG_APP`，`share=4ms, DDL4=33.33ms`）**：`background`、`bg`、`dex2oat`、`log`、`system-background`
   - **`BIT(41)`（默认/受限，`share=3ms, DDL3=16.67ms`）**：`h-background`、`l-background`、`normal-foreground`、`restricted-background`、`restricted-foreground`、`service-foreground`、`systemui`
   - **Global 专属高优位**：`BIT(58)` = `RT`（`41ms / DDL0`）、`BIT(57)` = `UX`（`39ms / DDL0`，配合 `BIT(43)` 为 `37ms`）、`BIT(56..52)` = 5 级全局优先队列（`35 / 32 / 28ms @ DDL1`、`24 / 22ms @ DDL2`）。
3. **五级帧周期超时防饥饿（`ddl_tab`）**：
   - `DDL_LEVEL0 = 2.00 ms`（1/4 帧）、`DDL_LEVEL1 = 4.17 ms`（240Hz）、`DDL_LEVEL2 = 8.33 ms`（120Hz）、`DDL_LEVEL3 = 16.67 ms`（60Hz）、`DDL_LEVEL4 = 33.33 ms`（30Hz）。
   - `scan_timeout_dsqs()` 在 `tick` 中检查各 DSQ 队头等待时长；一旦超过对应 `ddl_tab[ddl_level]`，在 `g_dsqs_map.timeout` 置位并在下轮消费优先拉取（`tconsumed`），既严格保证高优低延迟，又确保后台任务 33ms 内绝不饥饿触发 5s watchdog；同时通过 `taskc->runtime > HMBIRD_II_RUNTIME_THROTTLE_MS` 限制单次超长占核（防止单个重任务独占大核）。

### 3.4 WALT-in-BPF 算法与动态 Core Control

- **窗口算频（WALT-in-BPF）**：
  - 默认 `hmbird_sched_ravg_window = 8,000,000 ns (8.0 ms)`（对齐 120Hz；通过 `frame_per_sec` 触发 `update_window_size_cb` + `work_timer` 异步调窗）。
  - 单任务维护 `sum_history` 历史窗口，产出 `demand` 与容量归一化 `demand_scaled`；单核维护 `busy_sum`（判定 `is_busy` 门槛 `busy_threshold = window × busy_pct / 100`，默认 `95%`）与 `runnable_sum` / `runnable_sum_low_lat`。
  - 簇算频：`cluster->perf = runnable_sum / hmbird_scale_demand_divisor`，并受 `cluster->coefficient`（`!= 1024` 时按比例缩放）、`cluster->max_uclamp_min` 约束，最终调用 `hb_bpf_cpuperf_set(cpu, cluster->perf, flag)` 驱动 `hmbird` 调速器。
- **BPF 内置动态 Core Control**：
  - 读取 `/proc/sys/hmbird_II/cpus_reserved`（实机默认 **`0xf0` = CPU4..7**）与 `cpus_exclusive`（默认 `0x0`）。
  - 根据 `cluster_load_scaled = (cluster_load << 10) / active_cap` 与 `nr_busy`，动态执行 `try_to_reserved()` 与 `try_to_exclusive()` 调整 `cluster->cpus_active`、`cc_assist`、`nr_available_cluster` 与 `max_available_id`：轻中负载期将 `CPU4..7` 保留在 `reserved` 池外减少唤醒，重负载或出现 `prefer_cpu` 独占需求时毫秒级解封协助（`cc_assist`），无需经过缓慢的用户态或 `core_ctl` 定时器。

---

## 4. 三引擎横向对比与 ColorOS 16 → 17 演进差异

### 4.1 三套内置 BPF 引擎对比（实机 `btf_id 142 / 143 / 144`）

| 维度 | `hmbird_II_ops`（`btf_id 142`） | `CameraScene_ops`（`btf_id 144`） | `multimedia_ops`（`btf_id 143`） |
| --- | --- | --- | --- |
| 目标场景 | 游戏（主流 3D/高刷游戏主引擎） | 相机拍照 / 4K60/120 录像 / 夜景 | 视频播放 / 音视频编解码 / 轻多媒体 |
| `hmbird_cluster` / `task_ctx` 大小 | `336 B` / `144 B`（含 4096 预分配表） | `336 B` / `144 B`（与 `hmbird_II` 同源） | **`2,608 B` / `216 B`**（无 prealloc 表，独立分支） |
| `.data.HMBIRD` 大小 | `5,328 B`（含 `g_percpu_dsqs_map[8]`） | `5,328 B` | `680 B`（无 per-CPU DSQ，仅全局+簇级） |
| 专属特色机制 | `hb_cpupri` 抢占、`topapp_boost_tbl`、`preempt_protect`、动态 `cpus_reserved` | 8 路 Camera Pipeline `30ms` 延迟监测（`hb_bpf_check_pipeline_delayed`）、`camera_sub_scene` 位图、自动 `chmod 0666 soft_freq_min` | `ENERGY / BALANCE / PERFORMANCE` 三档 `sched_work_mode`、`sched_load_granule=16000`、`curr_top/prev_top` 头号负载追踪、`is_multimedia_task` 轻 RT 特判 |

### 4.2 ColorOS 16（开源源码）→ ColorOS 17（一加 15 实机）关键升级（实机 `/proc/kallsyms` & `sysfs` 实证）

一加 15 ColorOS 17 相比开源 ColorOS 16 新增了 **14 项专有 kfunc** 与 **10+ 新 sysctl 控制面**：

| 新增能力（ColorOS 17 实机实证） | 对应内核符号 / 节点与实机默认值 | 解决的工程痛点 |
| --- | --- | --- |
| **Feature 位图门控 + 100µs 抢占保护** | `/proc/sys/hmbird_II/feature = 5`（`BIT(0) \| BIT(2)`）；`hmbird_feature_ctl_params/preempt_protect_threshold = 100000`；`HMBIRD_AFFINITY_FEATURE` / `HMBIRD_PREEMPT_PROTECT_FEATURE` / `HMBIRD_MULTI_PREEMPT_FEATURE` | 防止刚跑不足 `100µs` 的任务被频繁 `SCX_KICK_PREEMPT` 打断导致缓存抖动与上下文切换风暴 |
| **BPF 直控高通 `qcom_lpm` 深睡禁入** | `hb_bpf_lpm_disallow_touch(prefer_cpu)`；`/proc/sys/hmbird_II/lpm_disallow_window = 0` | 关键渲染线程选中某核前直接短暂禁入深 C-state，消除 `large-cluster1-` `302µs` 唤醒延迟毛刺 |
| **TopApp 需求分级大核提拔表** | `hb_bpf_get_topapp_boost_tbl`；`/proc/sys/hmbird_II/topapp_boost = 0` | 按 `taskc->demand_scaled > topapp_boost_tbl[i].demand` 直接把前景高负载线程路由至指定高算力核 |
| **多级定向优先级与抢占映射** | `hb_bpf_task_prio_type`；`prefer_pri` / `prefer_cpu2pri` / `prefer_preempt2pri` | 把单一 `prefer_preempt` 布尔位升级为分层优先级映射，避免多核心线程互相踩踏 |
| **BPF 直触 `soft_freq_min` 与唤醒 Boost** | `hb_bpf_boost_soft_min_freq`、`hb_bpf_consume_wake_boost`、`hb_bpf_kick_cpu_if_idle` | 缩短“唤醒 → 抬频 → 核唤醒”路径延迟 |
| **可配置核满载门槛与 uclamp 总闸** | `busy_pct = 95`、`uclamp_ctrl = 1`、`boost_uclamp`、`taskset_affinity` | 允许云控/场景策略动态调整忙核判据、统一开关 `uclamp` 生效并补充用户态 `taskset` 白名单 |
| **场景化 `allow_mask` 裁决** | `hb_bpf_get_allow_mask`、`hb_bpf_disallow_run_rq`、`hb_bpf_sched_prop_update_masked` | 统一治理相机/游戏子场景下的合法核集与非阻塞单字段属性更新 |

---

## 5. 对 `FeatherTune`（`scx_feather`）的工程启示与边界决策

### 5.1 值得吸收进 `scx_feather` 后续演进的 5 项高价值设计

1. **100µs 抢占保护门槛（`preempt_protect_threshold`）**：借鉴 ColorOS 17 `HMBIRD_PREEMPT_PROTECT_FEATURE`，在 `feather_enqueue` 触发 `SCX_KICK_PREEMPT` 前检查目标核正在运行任务的已执行时长，若 `< 100µs` 且非后台任务则暂不打断，进一步削减并发期无效抢占与 L1/L2 失配。
2. **类 `hb_cpupri` 的 O(1) 抢占受害核定位**：用轻量 8 核 `cpu_to_tier[8]` + 3 级 `tier_to_cpu_mask[3]` 位图替代 `feather_enqueue` 中的线性 `bpf_for` 循环，微秒级锁定正在跑 `FT_TIER_BG` 的核。
3. **非对称双曲线目标负载映射（仿 `mul_tl = 2;70:90:10`）**：在 `update_cpuperf()` 中用分段查找表实现“轻载高响应裕量（1.35×）→ 重载收敛（1.12×）”，兼顾瞬时跟手与中高负载能效，避免全段固定 `1.15–1.25×` 导致的中高负载过早碰顶。
4. **超时防饥饿旋转（仿 `ddl_tab`）**：给 `FT_DSQ_BG` 增加队头最长等待监控（如 33ms 阈值），极端重压下自动借 1 次短片，彻底消除极端多线程压测下的后台长时间饥饿。
5. **`task_ctx` 静态预分配兜底池**：参照 `task_ctx_prealloc_stor`，在内存紧张导致 `task_storage` 分配失败时提供有界静态哈希兜底（或在 `init_task` 失败前平滑降级，零丢单）。

### 5.2 `FeatherTune` 刻意不照搬的设计边界

- **不强行扩宽任务多核 `cpus_mask`**：`hmbird_II` 为纯游戏接管通过 vendor hook 把全系统多核亲和扩宽为 8 核，但日常多任务下会破坏 Android `cpuset` 与第三方核心分配规则；`scx_feather` 坚持尊重任务合法 `cpus_mask` 与 `corealloc` 隔离。
- **不绑定 OPLUS 私有 `.ko` 与未公开 kfunc**：`hmbird_II` 深度依赖 50+ 私有 `hb_bpf_*` kfunc、专用 `hmbird` 调速器与 `oplus_bsp_sched_assist`；`scx_feather` 坚持仅使用上游标准 Linux 6.12 `sched_ext` kfunc + 标准 `schedutil`，确保跨机型、跨 ColorOS 小版本更新与伪回锁设备的零崩溃可维护性。
- **游戏默认让渡风驰（`game_mode=official`）**：实证确认一加 `hmbird_II` 在游戏场景下拥有 `1ms shadow tick`、`qcom_lpm` 禁入、`mul_tl` 双曲线调速器、`topapp_boost_tbl` 与游戏助手 GPA 实时联动等私有硬件闭环；因此在默认游戏档主动卸载 `scx_feather` 让渡风驰，而在风驰完全闲置（`state=disabled`）的 **95% 日常亮屏/多任务/息屏场景** 由 `scx_feather` 接管补齐原厂空白，是收益最大且风险最低的工程最优解。

---

## 6. 实机动态抓取补充（《王者荣耀》8 步动态核控曲线 & 相机触发条件）

### 6.1 《王者荣耀》（`com.tencent.tmgp.sgame`）实发参数与三态开核曲线（已验证）
- **实时挂载参数**：`SCX_STATE=enabled / OPS=hmbird_II / gov=hmbird`、`policy0 mul_tl = 1;251:95;381:93;533:92;762:95`（性能簇偏省电高 `tl`）、`policy6 mul_tl = 1;337:74;512:77;1024:80`（超大核偏激进低 `tl` 1.35× 裕量）、`frame_per_sec = 144`（窗口 `6.944ms`、`divisor = 6781`、`busy_threshold = 6,597,221 ns`）、`cpus_reserved = 0xf0 → 0xe0`（保留 CPU5–7）、`perf_high_ratio = 70 100`（`cls0.perf_h = 533`、`cls1.perf_h = 1024`）、`lpm_disallow_window = 5`、`prefer_cpu UnityMain=0x80`（CPU7 专道）、`prefer_preempt`（`UnityMain / UnityGfxDeviceW / Job.worker 1 / Thread-76`）、`prefer_pri`（`UnityMain / pcdn_* / Thread-156,159`），`socket_info` 实录二进制指令 `attach=00100000...` / `detach=00010000...`。
- **8 步动态 Core Control 三态机（`MAP 166 + MAP 177` 实录）**：
  - **收敛/专道隔离态（`cc_assisted=0`，`cls0.perf < 533`，如 Steps 3/6/8）**：`__cpu_reserved_mask = 0xe0`，`cls0.active = 0x1f`（CPU0–4）、`cls1.active = 0x00`；但 `UnityMain (0x80)` 仍直通 CPU7 独立运行（`F6 = 1978–2227 MHz`），实现零杂项干扰的超大核专道；
  - **阶梯解封态（`cc_assisted=1`，`cls0.perf = 549 > 533`，Step 7）**：`__cpu_reserved_mask` 由 `0xe0 → 0xc0`，**先仅释放 CPU5**（`cls0.active = 0x3f`），仍保留超大核；
  - **全开态（`cc_assisted=2`，持续 `cls0.perf = 637–652`，Steps 2/4/5）**：`__cpu_reserved_mask → 0x00`，8 核全开（`nr_available_cluster = 2`）。

### 6.2 《和平精英》训练岛 165FPS 1 分钟全量实测与四环闭环真相（已验证）
- **帧稳与能效（`71.99s` / `4,578` 连续帧间隔）**：均帧 **`163.56 FPS`**、P50 `6.03ms` / P95 `6.04ms` / Max `12.07ms`、`≤6.5ms` **98.69%**、`>12.5ms` **0 帧（0.00%）**；`policy0` 均频 `2,463.7 MHz`、`policy6` 均频仅 **`1,253.6 MHz`**、GPU 均频 `167.4 MHz`（76.9% 忙）、`shell_back` `26.41→28.21℃`、全 8 核深睡 `0.0%`（`lpm_disallow_window=4`，`g_hmbird_idle.states` 全为 `0=WFI`）。
- **三专道物理隔离与 77 条实时 DSQ 分布（`MAP 171` + 144 线程 60s）**：
  - `cpus_exclusive = 0xa0`（CPU5+7）、`cpus_reserved = 0x40`（CPU6）、`skip_gameself_setaffinity = 1`；
  - `3700`（`CPU7 EXCL`）：`928,867` 次 / `353.7s` 跑 `Thread-17`（71.6% CPU，平均等待 **`0.1 µs`**）；
  - `3500`（`CPU5 EXCL`）：`284,076` 次 / `317.8s` 跑 `RHIThread`（63.6% CPU，提 RT，平均等待 **`0.4 µs`**）；
  - `3600`（`CPU6 EXCL`）：`794,996` 次 / `155.2s` 跑 `RenderThread 2`（29.1% CPU，平均等待 **`0.1 µs`**）；
  - `2002..2402`（`CPU0–4 GLOBAL_FILL[2]`）：每核 `663k–680k` 次 / `~71s` 高度均衡承接 `TaskGraphNP 0–3` / `MainThread-UE4` / `NativeThread`；`AsyncCompilePSO` 限 `0x1f`、`PoolThread 3–7` 限 `0x7f`（禁入 CPU7）；`BG_APP (100011)` `ROT=1` 仅占 `7.06s`（~0.5%）。
- **四环联动核心机密（250ms `soft_freq_min` 实测 + `game_opt` 源码实证）**：
  1. **`coefficient = 4096 8` + `mul_tl (P0=73-75 / P6=98)`**：故意静音超大核的 BPF 负载拉频，防止 `71.6%` 负载把 `policy6` 顶上 3–4 GHz 浪费功耗；
  2. **`frame_sync/{produce,consume,tl_pred}` → `hmbird/soft_freq_min` 逐帧外环**：250ms 追踪实证 `smin6` 在 `768 ↔ 1632 MHz` 间逐档实时呼吸（`F6` 紧贴 `smin6`），按每帧 6.06ms 实际进度只给刚好满帧的最低频点；
  3. **`early_detect`（`rbt_us=4000 / rst_us=5400`）+ `chtb`**：帧内 4.0ms / 5.4ms 未完工即刻触发应急保底（`1440/1670/1632 MHz`）防掉帧；
  4. **`lpm_disallow_window=4` + `geas_ctrl`（`FRDR/GPU/MEMLAT/BWMON/EMI`）**：全核锁 WFI 消唤醒延迟，帧事件同步总内存带宽与 GPU 频点。

### 6.3 相机场景（`CameraScene`）实机接口与触发边界（已验证）
- 实机 sysctl 位于 `/proc/sys/hmbird_Camera/`（15 节点含 `camera_sub_scene`、`cam_thread_set_params`、`wake_boost`、`kswapd0_boost`、`strict_affinity`）。
- 从 `/vendor_dlkm/lib/modules/oplus_bsp_sched_ext.ko` 与 `/odm/lib64/libocam_hmbird.so` 提取确认 5 档 `camera_sub_scene`（`UNDEFINED / START / PREVIEW / PHOTO / VIDEO`），且 `CameraScene` 仅在真实高载录屏模式（`video_1080P30 / video_4k60 / video_4k120 / video_8k30`）下挂载并写入 `soft_freq_min`，静止拍照/录像预览阶段保持 `state=disabled`。

## 7. 结论置信度分级

| 置信度级别 | 具体内容 |
| --- | --- |
| **已验证结论（源码 + 一加 15 实机双证）** | 四层架构（APEX `libhmbirdm.so` + `oplus_bsp_sched_ext.ko` + `cpufreq_hmbird_gov` + 3 套 BPF）、开机只 `load` 不 `attach`、9 个 Vendor Hook 及 `hmbird_enable` 门控、`replenish_fair_dl_server()`、`mul_tl` 双曲线与《王者荣耀》分段实发值、1ms Shadow Tick、CTM、64 位 DSQ 完整位图与 27 组 `cgrp2dsq`、`ddl_tab` 5 级超时、WALT-in-BPF 核心结构体、ColorOS 17 新增 14 项 kfunc、8 步动态 Core Control 三态开核曲线与 `CameraScene` 录屏子场景触发条件；5 项高价值机制已合入 ``docs/HMBIRD.md`` 与 `FeatherTune` `scx_feather` |
| **基于代码与符号的推断** | `feature = 5` 具体位编号对应 `BIT(0)=AFFINITY` / `BIT(2)=PREEMPT_PROTECT`（由 `libhmbirdm.so` 宏名与默认开启 `preempt_protect_threshold=100000` 推导）；`HMBIRD_III_SCENE = 3` 预示后续演进至第三代全场景/6.18 内核架构 |
| **待补充外场抓数的项** | 真实开启 4K60/120 相机录像按钮录制过程中的 `camera_sub_scene` 非零位值与 `soft_freq_min` 实写值，以及《王者荣耀》团战 5v5 高压下 `cpus_exclusive` 非零分配态 |
