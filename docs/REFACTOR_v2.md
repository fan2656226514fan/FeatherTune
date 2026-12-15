# FeatherTune v2.0 重构设计：调研 → 可行性 → 实现边界

本文记录 v2.0 重构「为什么这么改」。原则：**每一条落地策略都要能指到内核源码或成熟项目的依据；没有依据或已被实测推翻的，一律不做或保持默认关闭**。没有真机 A/B 数据之前，不承诺任何省电百分比或帧率数字。

## 1. 依据来源

| 来源 | 版本 | 用途 |
|---|---|---|
| [OnePlus 内核](https://github.com/OnePlusOSS/android_kernel_oneplus_sm8850) `kernel/sched/walt/*` | 分支 `oneplus/sm8850_b_16.0.0_oneplus_15` | WALT governor、input-boost |
| [OnePlus 厂商模块](https://github.com/OnePlusOSS/android_kernel_modules_and_devicetree_oneplus_sm8850) `vendor/oplus/kernel/cpu/sched_ext/hmbird_II/*` | 同上 | 风驰 governor、亲和性改写 |
| Linux cpufreq 核心（`drivers/cpufreq/cpufreq.c`）与 [freq QoS 文档](https://docs.kernel.org/power/pm_qos_interface.html) | 主线 ≥ 5.4 | `scaling_max_freq` 读写语义 |
| [fas-rs](https://github.com/shadow3aaa/fas-rs) | HEAD | 帧感知调频 |
| [uperf](https://github.com/yc9559/uperf) | HEAD | 交互提示（touch/switch）+ 场景预设 |
| [MW_CpuTurboScheduler](https://github.com/MoWei-2077/MW_CpuTurboScheduler) | HEAD | inotify 监听 top-app 切换 |
| [Encore Tweaks](https://github.com/Rem01Gaming/encore) | HEAD | Binder 进程观察者、游戏档 |
| [AsoulOpt](https://github.com/nakixii/Magisk_AsoulOpt) | HEAD | 游戏包名清单 |
| [KTweak](https://github.com/tytydraco/KTweak) | HEAD | 通用 sysctl 预设 |

参考仓库只读克隆在工作区外（`D:\Tools\refs`），不进入项目。

## 2. 从源码确认的硬事实

### 2.1 `scaling_max_freq` 读到的不是自己写进去的值

cpufreq 核心：写 `scaling_max_freq` 只是更新**用户态那一个** freq QoS 请求（`policy->max_freq_req`）；读回的是 `policy->max`，即用户请求、热管理 cooling device、厂商驱动等**所有约束聚合后的有效值**。

推论（旧版的三个真实 bug 都源于此）：

1. 旧版 `release_cap()` 用「读回值 == 上次写入值」判断上限是否还归自己所有。温控一降频，读回值就变了，模块误以为别人改过上限，于是**永远不释放自己的日常上限**，进游戏后仍被压在 72%。
2. 旧版启动时把读回的 `scaling_max_freq/scaling_min_freq` 当基线，退出时写回。若启动时恰好处于温控或开机加速期，就会把一个临时值写成永久用户请求（上限偏低或地板偏高）。
3. 正确做法：释放 = 把用户请求还原为默认值，即写 `cpuinfo_max_freq` / `cpuinfo_min_freq`。温控走独立的 QoS 请求，不会被这个写入覆盖。

### 2.2 风驰（hmbird_II）governor

`hmbird_II_freqgov.c`：

- `get_next_freq()`：`next_f = max_freq × (perf × 100 / target_load) / capacity`，随后 `cpufreq_driver_resolve_freq()` 按 `policy->min/max` 截断。**因此 `scaling_max_freq` 上限在风驰下同样生效**，游戏时必须完全释放。
- 默认 `mul_tl = "2;70:90:10"`（分段目标负载已启用），此时 `target_loads` 不参与计算。旧版激进模式写 `target_loads=88` 是无效写入，v2.0 删除。
- `heavy_boost` 默认 `type=0`，重载与 top-task 加速默认关闭；`coefficient/perf_high_ratio` 只经 kfunc 交给预编译 BPF，开源代码里无法推导方向，继续默认不写。

`hmbird_II.c` 的 `hmbird_task_change_cpumask()` / `trace_set_cpus_allowed_common()`：任务切入 SCX 后多核掩码被扩到全部可用核，只有单核掩码保留（`SCA_USER` 分支在 `if (0)` 内是死代码）。推论：

- 游戏期间 cpuset（含旧版 `game_bg_cpus` 把 background 收到 0-3）对 SCX 任务**无效**，v2.0 删除该功能。
- 线程多核绑定无效，只有 `prefer_*` 或单核亲和有效；实测（HMBIRD.md §7）这些都劣于官方，继续默认关闭。

### 2.3 WALT 输入加速

`input-boost.c` 通过独立的 `freq_qos` min 请求抬地板，受 `policy->max` 约束。推论：**日常上限天然限制了输入加速的功耗**，保留厂商触控加速不会让上限失效；关掉它只会损失首帧响应。因此 v2.0 新安装默认 `kill_boost=0`。

## 3. 参考项目分析：采纳什么、拒绝什么

| 项目 | 机制 | 结论 | 原因 |
|---|---|---|---|
| fas-rs | eBPF uprobe 抓 `queueBuffer` 帧时间 → 按帧预算写 `scaling_max_freq` | **不采纳** | 需要 eBPF + libbpf 依赖；风驰 governor 本身已按帧预算选频，叠加上限会与之对抗（HMBIRD.md §7 实测：压频造成长尾帧从 7s 涨到 45s） |
| uperf | 输入事件分 idle/touch/switch 提示，交互时放开、空闲时收紧 | **采纳思路** | 与 Android PowerHAL 的 INTERACTION 提示同一原理；只放开/收紧**上限**，不强抬频率，风险低 |
| uperf | 停 perf HAL、改温控、接管全部调度 | **拒绝** | 动温控有安全风险；与风驰/厂商热管理对抗 |
| MW_CTS | inotify 监听 `top-app` cgroup，事件驱动识别切换 | **采纳** | 应用切换写 `top-app/cgroup.procs` 会触发 `IN_MODIFY`，延迟从 ≤1s 降到毫秒级，并可去掉高频轮询 |
| MW_CTS | 各档固定写频率表、改 governor、写 `sched_*_granularity` | **拒绝** | 写死频点不适配 SM8850；改 governor 与风驰冲突 |
| Encore | Binder `IProcessObserver` 回调识别前台 | **不采纳** | 需动态链接 `libbinder_ndk`；本模块是静态 ELF |
| Encore | 游戏档 min=max 锁频、关厂商 sched_assist | **拒绝** | 与「功耗尽力优化」目标相反；关 sched_assist 会破坏厂商 UX 线程调度 |
| AsoulOpt | 游戏包名清单 | **采纳清单** | 合并进 `games.conf`，仍按完整包名精确匹配，避免子串误判 |
| KTweak | 通用 sysctl 预设（latency/throughput） | **拒绝** | 针对 CFS 桌面/通用机，WALT + sched_ext 下大多不存在或语义不同 |

## 4. 旧版其它问题（审计结论）

| 级别 | 问题 | 影响 | v2.0 处理 |
|---|---|---|---|
| 高 | 图标抠图把 APK 内条目名拼进 shell 命令 | 恶意 APK 资源名可触发 root 命令注入 | 外部命令一律 `fork+execvp` 参数数组执行，不经 shell；条目名白名单校验 |
| 高 | 「充电加速」向充电驱动写伪造电池/机身温度 | 绕过充电温度保护，存在电池安全风险 | **整体移除** |
| 高 | 释放上限逻辑（§2.1） | 游戏仍被日常上限压住；地板/上限残留 | 写 `cpuinfo_*` 还原 |
| 高 | 进程崩溃后快照丢失 | 新进程把被改过的 uclamp/boost 值当成「原值」，卸载后仍残留 | 引入持久化还原日志，启动时先回放 |
| 中 | 每 10 秒 `dumpsys window` | `dumpsys window` 持有 WindowManager 全局锁，游戏中可造成周期性卡顿；每次 fork 3 个进程 | 前台识别改为 cgroup + `oom_score_adj`，dumpsys 仅在识别失败时低频兜底，游戏中禁用 |
| 中 | 每秒遍历整个 `/proc` 找新进程 | 常驻 CPU 开销 | 删除，改由 top-app 事件驱动 |
| 中 | 每 2 秒重写 state 文件（含 ~20 次节点读取） | 持续闪存写入与唤醒 | 仅内容变化时写；status 由守护进程实时生成 |
| 中 | `sched_boost` 被快照后还原 | 若快照时厂商加速正在生效，还原会把加速永久留住 | 只处理静态配置节点，移除瞬态节点 |
| 中 | 熄屏档上限 30%/25% + top-app uclamp 30% | 亮屏解锁头 1~2 秒动画受限；指纹解锁计算受限 | 熄屏档改为只去掉低能效高频段，并监听电源键事件立即退出 |
| 中 | HTTP `/set` 可写任意配置键；`/status`、`/log` 无需认证 | 本机任意 App 可读取前台应用历史 | 配置键白名单 + 取值校验；除静态页面外全部要求 token |
| 低 | 日志只在启动时轮转 | 长时间运行日志无限增长 | 写入时按大小轮转 |
| 低 | 日志时间戳依赖 glibc 时区文件 | Android 上没有 zoneinfo，实际打 UTC | 启动时取一次系统时区偏移，自行换算 |

## 5. v2.0 策略

### 5.1 场景与档位

| 场景 | 空闲上限（perf/prime） | 交互上限 | uclamp.max（bg/fg/top/sys-bg） | 说明 |
|---|---|---|---|---|
| daily | 72% / 62%（受 `intensity` ±20） | 不限 | 30 / 55 / 100 / 40 | 触控或切换应用时放开，空闲时收紧 |
| battery | 50% / 45% | 75% / 65% | 25 / 40 / 60 / 35 | 电量 ≤ 20% 且未充电，或手动 |
| sleep | 60% / 50% | — | 20 / 30 / 100 / 30 | 熄屏 3 秒后进入；电源键/亮屏立即退出 |
| game | 不限 | 不限 | 交还系统 | 默认 official：清理模块所有改动，交给风驰 |
| perf | 不限 | 不限 | 40 / 70 / 100 / 50 | 手动 |
| 相机 | 不限 | 不限 | 同 daily | 厂商有专门的 hmbird 相机场景，模块不压频 |

空闲上限只裁掉频率表顶端能效最差的一段；交互期间与原厂一致，保证滑动、启动的流畅度。

### 5.2 事件驱动守护进程

- `poll` 同时等待：控制 socket、HTTP、inotify（top-app 成员变化、配置目录、停止标记、背光）、输入设备（触摸屏、电源键）。
- 触摸设备读完后静默 250ms 再加入 poll，滑动期间每秒最多约 4 次唤醒。
- 周期 tick 只做兜底校验：亮屏 1s、熄屏 2s；所有事件路径失效时仍能按轮询正确工作。
- 自身亲和性固定在最低容量簇的前两个核（通常是承接中断的 CPU0-1），并设置 50ms timer slack，让内核合并定时唤醒。

### 5.3 游戏

- official（默认）：释放上限与地板、还原 uclamp、还原 boost 节点、不写 hmbird 参数。
- 游戏期间不调用 dumpsys、不扫描 `/proc`，守护进程只做轻量 tick。
- light / aggressive 保留为 A/B 实验项，默认关闭；aggressive 退出时清除自己写过的线程属性。

### 5.4 安全与稳定

- 所有被修改的节点在首次写入前记入 `$DATA/.restore.journal`（原子写入，绑定 `boot_id`，持久化失败即放弃写节点）；正常还原后清空，崩溃后由下一次启动、监督脚本或卸载脚本回放。
- 开机等待 `sys.boot_completed=1` 再启动守护进程，避开开机加速期。
- 不改 governor、不改温控、不 rmmod、不写 WALT 全局阈值。

## 6. 刻意不做的事

| 项目 | 不做的原因 | 需要什么数据才能做 |
|---|---|---|
| WALT `sched_upmigrate/downmigrate`、`hispeed_*`、`pl` | 厂商按此 SoC 调过，无 A/B 数据 | 同场景 ABBA 能耗 + 帧时间 |
| 日常线程绑核 | 厂商 sched_assist 已做 UX 线程识别；多核绑定在 SCX 下无效 | — |
| 帧感知调频 | 见 §3 fas-rs | 可靠的帧时间来源 + 不与风驰冲突的方案 |
| `frame_per_sec` 默认改写 | 面板最高刷新率 ≠ 游戏目标帧率；官方框架会自行设置 | 逐游戏验证 |
| core_ctl 限核 | 与风驰掩码可能冲突，影响大 | `core_ctl` 现值与功耗数据 |

## 7. 验收方法

见 [RESEARCH_2026-12-04.md §6](RESEARCH_2026-12-04.md)：同一 ROM / 内核 / 管理器，固定亮度、刷新率、网络、温度，原厂与模块 ABBA 各 ≥10 分钟 ×3 组；游戏比较 p95/p99 帧时间与能耗，日常比较冷启动、滑动 jank 与 mAh。未完成前，版本标注为候选版。
