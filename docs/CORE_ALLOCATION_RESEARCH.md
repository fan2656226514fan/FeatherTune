# FeatherTune 核心分配（Core Allocation）GitHub 源码调研与架构设计

> 本文基于 2026-12 对 GitHub 主流 Android Root 核心分配开源项目的**源码级拆解**，结合一加 15（SM8850 / ColorOS 17）内核源码 `hmbird_II.c` 与 FeatherTune 现有 ADPF / 风驰架构，给出可直接落地的「安全、可还原、不与风驰/ADPF 互搏」核心分配方案。

---

## 一、核心结论

1. **为什么不能直接照搬市面上的绑核模块**：
   - 单纯调用 `sched_setaffinity` 在日常/前后台切换时容易被 Android `ActivityManager` 修改 `cpuset` 覆盖或被 `core_ctl` 停核坑害；
   - 在一加 15（SM8850）风驰（`hmbird_II` / `sched_ext`）激活期，`hmbird_II.c` 会把**所有多核掩码强行扩回全核 `0-7`**，仅保留单核掩码与 `prefer_cpu/prefer_cluster`，且已有实测证明盲目拆解官方游戏绑核会导致 JANK 涨 8.7×。
2. **核心分配与 FeatherTune 的最佳结合点**：
   - **正交分工**：ADPF 管「算力与频率需求（`uclamp_min/max`）」，核心分配管「物理核放置（`cpuset` + `affinity` / `hmbird prefer_*`）」，二者互不踩踏、相辅相成。
   - **双引擎三层能力**：吸收 `AppOptR` 的语义核名与隔离 `cpuset`、`thread-opt` 的动态 Top-1/Top-2 匿名重线程识别（专治 `Thread-xxxx`）、以及 `QixiaThreads` 的「双基线租约还原 + 避开 `core_ctl_isolated` + 8s 迁移防抖 + 自身负载扣除」，全部以**零第三方依赖纯 Rust** 融入现有守护进程，并默认对风驰 `official` 游戏档自动让渡。

---

## 二、GitHub 四大代表性开源项目源码级拆解

| 项目 | 仓库与语言 | 核心机制 | 值得采纳的亮点 | 不采纳 / 风险点 |
|---|---|---|---|---|
| **AppOpt / AppOptR** | [SutoLiu/AppOptR](https://github.com/SutoLiu/AppOptR)（Rust） | `/dev/cpuset/<BASE>/<mask>` + `sched_setaffinity` 双写；`applist.conf` 规则 | 1. `sched_getaffinity` 读前短路零开销<br>2. 语义核名 `e-core/p-core/hp-core/all-core` 自动按 `cpuinfo_max_freq` 映射<br>3. `pkg=cpus` 兜底 + `pkg{thread*}=cpus` 通配符与多规则按位 OR 合并<br>4. 隔离 `cpuset` 防止被 Android AMS 覆写 | 1. 未保存线程原 Android `cpuset`（如 `/top-app`），退出/停用无法迁回原组<br>2. 未过滤 `core_ctl_isolated` 停核<br>3. 未适配 `hmbird_II`（多核掩码被 SCX 扩开） |
| **QixiaThreads（柒夏线程）** | [cinitdev/QixiaThreads](https://github.com/cinitdev/QixiaThreads)（Rust + Kotlin） | 频率加权算力需求积分 + 实时负载动态核心分配 + 自动校准 | 1. **双基线持久化租约**（`batch_apply.rs`）：记录 `(pid,tid,starttime)` + 原 `cpuset` + 原亲和，识别子线程继承防污染基线<br>2. **扣除自身负载**（`external_with_pinned`），避免绑核后追逐自身负载乒乓震荡<br>3. **防抖体系**：6s 滑窗均值、连续 2 轮确认、**8s 迁移驻留期**、读取 `core_ctl_isolated` 避停核<br>4. 负载阈值阶梯 `custom=5:0-5\|45:6-7` | 1. 架构极重（30+ 源码模块 + 独立 App + eBPF uprobe），全量 `/proc` 扫描常驻开销高于事件驱动<br>2. 动态全自动模式对部分已有厂商优化的游戏可能引入额外迁移延迟 |
| **thread-opt** | [reigadegr/thread-opt](https://github.com/reigadegr/thread-opt)（Rust） | 面向游戏的 `comm_match` + `usage_top1` + `usage_top2` | 1. **`usage_top1` / `usage_top2`** 精准解决国产手游把主逻辑/渲染藏在匿名 `Thread-xxxx` 里导致静态正则失灵的痛点<br>2. 自动读取 cgroup 拓扑映射 `Top/Middle/Background/Only7/Dualo` | 1. 仅硬调 `sched_setaffinity`，无隔离 `cpuset`、无崩溃还原日志<br>2. 未检查 `core_ctl` 停核与 `hmbird_II` 扩掩码<br>3. 无 `starttime` 校验，存在 TID 复用风险 |
| **muronggameopt（慕容线程）** | [murongruyan/muronggameopt](https://github.com/murongruyan/muronggameopt)（C + eBPF） | eBPF 捕获 `task_rename` + `cpuset/affinity` + 优先级 | 1. 解决游戏线程先 `clone()` 后 `prctl(PR_SET_NAME)` 改名导致一次性扫描漏网的问题 | 1. 强依赖 `libbpf.so` + BTF，破坏静态零依赖<br>2. 强改 `SCHED_FIFO/RR` 实时优先级在 Android 15–17 存在饥饿与音频爆音风险 |

---

## 三、一加 15（SM8850）内核硬约束实证

直接核对本地一加 15 内核模块源码 `D:\Tools\refs\oplus_modules\vendor\oplus\kernel\cpu\sched_ext\hmbird_II\hmbird_II.c`（L232–L345）：

```c
// hmbird_II.c: trace_set_cpus_allowed_common()
if (cpumask_weight(ctx->new_mask) == 1) {
    scx->need_back = false;
    cpumask_copy(&p->cpus_mask, ctx->new_mask);          // 仅单核掩码保留生效
} else {
    cpumask_copy(&scx->cpus_mask_back, ctx->new_mask);   // 多核掩码被备份
    scx->need_back = true;
    cpumask_copy(&p->cpus_mask, task_cpu_possible_mask(p)); // 强制扩回全核 0-7！
}
```

由此得出两条铁律：

| 运行场景 | 内核活跃调度器 | `cpuset` + `sched_setaffinity` 实际效果 | FeatherTune 正确策略 |
|---|---|---|---|
| **日常应用 / 省电 / 自定义应用 / 非风驰机型** | WALT / EAS（标准 CFS 路径） | **单核与多核均 100% 生效** | 主力发力区：按拓扑语义核名分配、隔离毒瘤/后台重负载、收紧次要线程，或对指定 App 启用负载分核 |
| **一加 15 游戏进风驰（`hmbird::live() == true`）** | `hmbird_II` (`sched_ext`) | 多核亲和被扩回 `0-7`；**仅单核亲和 + `prefer_cpu/prefer_cluster` 有效** | 默认 `game_mode=official` **自动完整让渡给风驰**；仅当用户显式为某游戏配置独立规则或切到 `adpf`/`aggressive` 时，自动按 `hmbird::live()` 走单核+`prefer_*` 协同路径 |

---

## 四、FeatherTune 核心分配架构设计蓝图

### 4.1 架构分层与数据流

```mermaid
flowchart TD
    A["前台切换 / top-app inotify<br/>+ 0s / 1.5s / 5s 延迟补扫（零 eBPF 捕获晚改名）"] --> B{"场景与安全门禁"}
    B -->|"off / sleep / game(official 且无显式覆盖)"| C["原子归还全部租约<br/>迁回原 Android cpuset + 恢复原亲和"]
    B -->|"启用 core_alloc=1 且命中规则/自动分配"| D["拓扑与在线核检查<br/>online & ~core_ctl_isolated"]
    D --> E1["层 1：静态包级/线程级规则<br/>pkg=perf · pkg{RenderThread}=prime"]
    D --> E2["层 2：动态 Top-N 匿名重线程<br/>top1/top2:Thread- -> prime1/prime2"]
    D --> E3["层 3：可选轻量化自动负载分配<br/>6s 滑窗 + 自身负载扣除 + 8s 驻留防抖"]
    E1 & E2 & E3 --> F{"hmbird::live() ?"}
    F -->|"否（WALT / EAS）"| G["双基线记入 .corealloc.journal<br/>可选隔离 /dev/cpuset/feathertune/<mask><br/>+ sched_setaffinity 短路写入"]
    F -->|"是（风驰 SCX）"| H["单核掩码 -> prefer_cpu + affinity<br/>多核掩码 -> prefer_cluster（不盲目拆官方）"]
```

### 4.2 关键机制细节

1. **统一拓扑语义核名（自动适配 2 簇 / 3 簇 / 4 簇 SoC）**
   - 复用现有 ``rust/topo.rs`` 运行时探测的 `policy` 与 `cpu_capacity`，同时兼容 `AppOptR` 习惯与 FeatherTune 现有命名：
     - `prime` / `hp-core`（最高频簇，一加 15 为 `6-7`）、`prime1`（`7`）、`prime2`（`6`）
     - `perf` / `p-core`（性能簇，一加 15 为 `0-5`）、`mid`（`4-5`）
     - `low` / `e-core`（最低频簇或性能簇低段 `0-3`）、`bg`（`0-1`）、`all` / `all-core`
     - 也支持直接写数字范围（如 `0-5`、`6,7`、`0-3,6`），写入前自动与 `online & !core_ctl_isolated` 求交集，防止绑到离线/停放核导致线程假死。
2. **三类分配规则统一配置（`corealloc.conf`，热重载 + WebUI 可编辑）**
   - **包级静态分配**（最常用，日常省电/性能隔离神器）：
     - 例：`com.ss.android.ugc.aweme=perf`（把重负载信息流/短视频约束在 6 颗性能核，不频繁唤醒 4.6GHz 超大核）
     - 例：`com.tencent.mm=perf` + `com.tencent.mm{RenderThread|UIThread}=all`（微信主体走性能簇，渲染线程不限核）
   - **线程级静态匹配 + 动态 `top1`/`top2` 匿名重线程识别**：
     - 例：`com.netease.yyslscn{top2:Thread-}=prime1,prime2`（自动揪出最重 2 条 `Thread-xxxx` 分置 CPU7/CPU6，其余 `Thread-` 留 `perf`）
   - **应用级自动负载分配（Auto 档，按应用显式开启）**：
     - 采样间隔 `1000ms`（仅在目标应用处前台且亮屏时运行，后台/熄屏零开销）；
     - 6 秒时间加权滑窗 + 自身负载扣除 + 2 轮确认 + **8 秒迁移驻留期**；
     - 支持默认三档映射（≥50% → `prime`，≥15% → `perf`，<15% → 兜底核）或自定义阶梯（如 `5:low|25:perf|60:prime`）。
3. **无 eBPF 捕获晚改名线程（`prctl(PR_SET_NAME)`）**
   - 应用切前台时在 `0s / 1.5s / 5s` 自动触发三次增量扫描，之后复用 2s 周期仅对新增 TID 与改名线程做增量检查（`sched_getaffinity` 相等则零写入），避免 `libbpf` 依赖与高频全表扫描。
4. **Fail-Closed 双基线租约与 100% 可还原（安全底线）**
   - **绝不触碰 RT/DL 线程**（`SCHED_FIFO`/`SCHED_RR`/`SCHED_DEADLINE` 直接跳过，复用 `adpf.rs` `sched_getattr` 校验）；
   - **双基线持久化**（`$DATA/.corealloc.journal`，绑定 `boot_id` + `tid` + `starttime`）：
     - 若启用隔离 `cpuset` 模式（`/dev/cpuset/feathertune/<mask>`），首次移入前先读取 `/proc/<pid>/task/<tid>/cpuset`（如 `/top-app`）与 `sched_getaffinity` 写入日志；若发现子线程继承了 `/feathertune/...` 则向上回溯父线程原始基线（拒绝把受控态当基线）；
     - 离开前台 / 关闭开关 / `restore` / `restore-sched` / 守护退出 / 崩溃后 `journal-restore`：先校验 `starttime` 防 TID 复用，再原子把线程写回原 Android `cpuset/tasks`、恢复原亲和掩码并 `rmdir` 清理全部 `/dev/cpuset/feathertune/*` 空目录。
5. **与现有模块的集成与兼容性**
   - **零冲突共存**：与 `adpf.rs`（`uclamp`）、`freq.rs`（空闲上限）、`cvchg.rs`（充电闭环）完全解耦；
   - **兼容现有 `rules.conf`**：现有 `game_mode=aggressive` 的 `rules.conf` 逻辑可平滑并入/升级为统一核心分配引擎，不破坏任何已有配置与 61+ 回归测试；
   - **WebUI「应用」页无缝融入**：无需增加多余 Tab，直接在「应用」页的单应用底部弹层（`#appSheet`）中增加「核心分配」档位（跟随 / 仅性能核 `perf` / 仅小核 `low` / 全核 / 自动负载分配 / 自定义规则）与实时命中状态胶囊。

---

## 五、需要你确认的 3 个设计决策

在动手编码前，请确认以下取舍方向（审阅本方案或直接回复选择即可）：

1. **核心分配默认策略范围**：
   - **方案 A（推荐，稳妥渐进）**：新增独立总开关 `core_alloc`（默认 `0` 关闭，开启后生效），包含「层 1 静态包级/线程级 + 层 2 动态 `top1/top2` 匿名重线程 + 层 3 单应用可选 Auto 负载分配」；默认内置精选模板但不强绑任何未配置应用，风驰游戏 `official` 档自动让渡。
   - **方案 B（仅静态 + 动态 Top-N，不含 Auto 负载规划）**：体量更轻、行为 100% 可预测，适合纯规则驱动。
2. **是否默认启用隔离 `cpuset`（`/dev/cpuset/feathertune/<mask>`）配合 `sched_setaffinity`**：
   - **方案 A（推荐）**：默认开启隔离 `cpuset` + 双基线自动迁回（可防 Android AMS 切前后台覆盖多核绑定），并提供 `core_alloc_cpuset=1/0` 开关供随时退回纯 `sched_setaffinity`。
   - **方案 B**：仅用纯 `sched_setaffinity`（零 cgroup 目录创建，更保守，但可能被系统切后台覆盖）。
3. **WebUI 交互形态**：
   - **方案 A（推荐）**：直接融入现有「应用」页单应用弹层（一键选择该应用核心池/自动分配）+「调度」页新增「核心分配」卡片（总开关、隔离 cpuset 开关、实时生效线程数与规则查看）。
   - **方案 B**：在「应用」页下方另增独立规则编辑区（支持直接增删改 `pkg{thread}=cpus` 文本规则）。
