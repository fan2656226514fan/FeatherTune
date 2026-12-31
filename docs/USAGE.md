# 使用说明（零硬限频 · 动态中枢 · `sched_ext` · Scene 核心分配）

## 安装与界面

在 ROOT 管理器中从本地安装 `FeatherTune` 模块包并重启。目标为 Android 15–17、ARM64。守护进程在 `sys.boot_completed=1` 之后接管，避开开机加速期，并自动逃离 KernelSU Manager 5 层应用 cgroup 防止清理后台误杀。

- **零硬限频承诺**：守护进程全路径不写入 `scaling_max_freq` / `scaling_min_freq`，绝不锁死硬件频率上限；由调度中枢（`hub`）与 `scx_feather` 弹性软甜点协同控制能效。
- **零网络端口控制面**：模块不监听任何 TCP/HTTP 端口、不生成 `webui.token`；KernelSU / SukiSU / APatch 直接通过原生 `ksu.exec` 调用 `bin/feather` → 本地 `0600` 权限 UNIX Socket（`/data/adb/feather/control.sock`），WebUI 锁定 `connect-src 'none'`。
- **Magisk / 纯命令行环境**：点击模块「操作」按钮可拉起守护进程并打印实时状态摘要，完整操控通过 `sh /data/adb/modules/feather_tune/bin/ctl.sh <命令>` 完成。

## Markdown 可视化运行日志（`/data/adb/feather/feather.md`）

守护进程与 `service.sh` 统一将运行记录写入标准 GFM Markdown 文件 `/data/adb/feather/feather.md`（超过 `256 KiB` 自动轮转至 `feather.prev.md` 并为新文件重建标题与表头）：

- **结构化呈现**：每次启动自动生成 `## 会话启动` 横幅与设备/拓扑摘要块，所有事件按 `| 时间 | 级别 | 模块 | 事件详情 |` 表格记录，自动归类 `🟢 INFO` / `🧠 HUB` / `⚡ SCX` / `🎯 SCENE` / `🧩 CORE` / `🛡️ SAFE` / `🟡 WARN` / `🔴 ERR`。
- **双通道阅读**：既可用 MT 管理器、Markor、Obsidian 等任意 Markdown 查看器直接打开 `/data/adb/feather/feather.md`，也可在 WebUI「设置 → 查看运行日志 (Markdown)」中以彩色事件流视图查看或一键切换原始 Markdown，或执行 `sh $ctl log 60`。

## 推荐配置（`/data/adb/feather/config.ini`）

日常保持默认 `mode=auto`、`hub_dynamic=1`、`hub_starve_guard=1`、`scx_enable=1`、`game_mode=official`、`touch_aware=1`；一加 15（SM8850）推荐在 WebUI「调度 → CPU 核心分配」开启 **Scene 风格核心分配（均衡预设 `balanced`）**，可在 4 路后台并发下进一步降低高输入延迟 `27.1%`、跨簇迁移 `33.2%`。

| 项 | 默认 | 取值范围 | 说明 |
| --- | :---: | :---: | --- |
| `enable` | `1` | `0 / 1` | 总开关；`0` 立即卸载 `sched_ext` 并还原全部 uclamp / cpuset / 调速器修改 |
| `mode` | `auto` | `auto / daily / battery / game / perf / sleep` | 场景模式；推荐 `auto` 自动识别 |
| `intensity` | `50` | `0 – 100` | 中枢软甜点偏移（±14%），仅影响 `scx_feather` 软目标，绝不写硬限频节点 |
| `hub_dynamic` | `1` | `0 / 1` | 中枢前台/关键线程负载感知（`FdLru` 零重开采样），驱动 `T0_ECO ↔ T3_BURST` 四档状态机 |
| `hub_starve_guard` | `1` | `0 / 1` | BPF 关键线程饥饿占比闭环守卫（连续 3 拍 `≥25/s` 且占比 `≥12%` 自动放开 `T3_BURST` 8 秒保帧） |
| `scx_enable` | `1` | `0 / 1` | Linux 6.12 `sched_ext` 主调度（`scx_feather` + `schedutil`）；关闭或旧内核无损回退 WALT/EAS |
| `scx_compaction` | `1` | `0 / 1` | 性能簇普通任务紧凑装箱放大深睡（关键渲染线程自动保留 `prev_cpu` L1D 热缓存） |
| `scx_prime_bias` | `50` | `0 – 100` | 超大核晋升倾向（`0` 最省电 / `50` 均衡 / `100` 激进） |
| `scx_preempt` | `1` | `0 / 1` | 关键渲染/输入/音频线程唤醒遇核忙时主动 `SCX_KICK_PREEMPT` 抢占后台/普通核 |
| `scx_thermal_guard` | `1` | `0 / 1` | 壳温/CPU 热裕量外环（自动跳过 `emul_temp > 0` 壳温区，兼容独立 `OP15Charge`） |
| `touch_aware` / `touch_hold_ms` | `1` / `1500` | `0/1` / `200–10000` | 触控 0ms 切入 `T2_BALANCED`，离手保持 `touch_hold_ms` 后经 `2000ms` 迟滞逐级回落 |
| `launch_boost` / `boost_ms` | `1` / `3000` | `0/1` / `500–8000` | 切换/冷启动应用 0ms 切入 `T3_BURST` 加速首帧 |
| `screen_off_saver` | `1` | `0 / 1` | 熄屏 3 秒后进入 `sleep` 档并封停超大核（`prime_soft_cap=0`），电源键立即退出 |
| `game_mode` | `official` | `official / scx` | `official` 自动卸载 `scx_feather` 交还一加风驰；`scx` 由 `scx_feather` 低时延游戏档接管 |
| `core_alloc` | `0` | `0 / 1` | Scene 风格 CPU 核心分配（全局 4 分组 + 单应用整进程隔离 `cpuset`，零线程规则，见 `corealloc.conf`） |
| `core_alloc_game_yield` | `1` | `0 / 1` | `game_mode=official` 时无单应用规则的游戏自动还原 `cpuset` 交还风驰 |

> 充电控制与曲线功能已独立拆分为 [OP15Charge](https://github.com/mingzun09/OP15Charge)，可与 FeatherTune 无缝共存。

## Scene 风格 CPU 核心分配（`/data/adb/feather/corealloc.conf`）

全面移除旧版复杂且易冲突的线程级正则 / `top2` / `auto` 绑定，改为类似 Scene 的直观物理核池分配：

- **全局 4 组 `cpuset`**：`@top-app`、`@foreground`、`@background`、`@system-background`，支持物理核列表（如 `0-7`、`0-5`、`0-3`、`0-1,6-7`）或语义名（`all` / `perf` / `prime` / `bg`），内置一键预设 `balanced` / `perf` / `eco` / `reset`。
- **单应用整进程隔离 `cpuset`**：`<包名>=<核列表>`（例如 `com.ss.android.ugc.aweme=0-5`），将指定前台应用整体迁入 `/dev/cpuset/feathertune/<cpulist>/cgroup.procs`，自动过滤高通 `core_ctl_isolated` 停放核，切走、停用、卸载或异常 `SIGKILL` 均按 `.corealloc.journal` 100% 原子还原。

## 常用命令

```sh
ctl=/data/adb/modules/feather_tune/bin/ctl.sh
su -c "sh $ctl status"                          # 实时状态（含 no_hard_clamp=1 与中枢档位）
su -c "sh $ctl hub"                             # 中枢负载采样、档位、饥饿率与软甜点目标
su -c "sh $ctl scx"                             # sched_ext 主调度遥测、拓扑掩码、热裕量与 BPF 统计
su -c "sh $ctl corealloc"                       # Scene 核心分配全局 4 组与单应用租约状态
su -c "sh $ctl corealloc preset balanced"       # 应用 Scene 均衡预设（top=0-7 fg=0-5 bg/sbg=0-3）
su -c "sh $ctl corealloc group background 0-1"  # 自定义全局分组核范围
su -c "sh $ctl corealloc set com.app.pkg 0-5"   # 为单应用配置整进程物理核范围
su -c "sh $ctl doctor"                          # 全量诊断（拓扑、hub、sched_ext、corealloc、fqm 归因、还原日志）
su -c "sh $ctl mode auto"
su -c "sh $ctl set scx_enable 0"                # 热回退至 WALT/EAS（零重启）
su -c "sh $ctl set core_alloc 1"                # 启用 Scene 风格核心分配
su -c "sh $ctl restore"                         # 卸载 sched_ext、还原全部参数并停用
su -c "sh $ctl log 60"                          # 查看最新 60 条 Markdown 表格日志
su -c "sh $ctl journal"                         # 查看当前还原日志
su -c "sh $ctl restart"                         # 重启守护并自动恢复 enable=1
```

## 关闭、回滚与卸载

- `set scx_enable 0`：仅卸载 `scx_feather` 并还原 `walt`，即时平滑退回 WALT/EAS + `uclamp` 路径。
- `set core_alloc 0`：立即释放单应用租约并原子还原全部 4 组原厂 `cpuset`。
- `set enable 0` 或 WebUI「还原参数并停用」：立即卸载 `scx_feather` 并还原全部修改，守护进程待命。
- 管理器禁用/卸载：`uninstall.sh` 停进程、回放全部还原日志并清理 `/data/adb/feather/`，系统 100% 恢复原厂。
- 守护进程被强杀：`scx_feather` 随父进程联退立即卸载 BPF，`service.sh` 随即执行 `journal-restore` 还原调速器、uclamp 与 cpuset。
