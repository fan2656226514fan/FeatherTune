# 使用说明

## 安装与界面

在 ROOT 管理器中从本地安装 `FeatherTune` 模块包并重启。目标为 Android 15–17、ARM64。守护进程在 `sys.boot_completed=1` 之后接管，避开开机加速期，并自动逃离 KernelSU Manager 5 层应用 cgroup 防止清理后台误杀。

- **零网络端口控制面**：模块不监听任何 TCP/HTTP 端口、不生成 `webui.token`；KernelSU / SukiSU / APatch 直接通过原生 `ksu.exec` 调用 `bin/feather` → 本地 `0600` 权限 UNIX Socket（`/data/adb/feather/control.sock`），WebUI 锁定 `connect-src 'none'`。
- **Magisk / 纯命令行环境**：点击模块「操作」按钮可拉起守护进程并打印实时状态摘要，完整操控通过 `sh /data/adb/modules/feather_tune/bin/ctl.sh <命令>` 完成。

## Markdown 可视化运行日志（`/data/adb/feather/feather.md`）

守护进程与 `service.sh` 统一将运行记录写入标准 GFM Markdown 文件 `/data/adb/feather/feather.md`（超过 `256 KiB` 自动轮转至 `feather.prev.md` 并为新文件重建标题与表头）：

- **结构化呈现**：每次启动自动生成 `## 会话启动` 横幅与设备/拓扑摘要块，所有事件按 `| 时间 | 级别 | 模块 | 事件详情 |` 表格记录，自动归类 `🟢 INFO` / `⚡ SCX` / `🎯 SCENE` / `🧩 CORE` / `🛡️ SAFE` / `🟡 WARN` / `🔴 ERR`。
- **双通道阅读**：既可用 MT 管理器、Markor、Obsidian 等任意 Markdown 查看器直接打开 `/data/adb/feather/feather.md`，也可在 WebUI「设置 → 查看运行日志 (Markdown)」中以彩色事件流视图查看或一键切换原始 Markdown，或执行 `sh $ctl log 60`。

## 推荐设置

保持默认 `mode=auto`、`scx_enable=1`、`game_mode=official`、`touch_aware=1`、`kill_boost=0`。

| 项 | 默认 | 说明 |
| --- | --- | --- |
| `scx_enable` | 1 | Linux 6.12 `sched_ext` 主调度（`scx_feather` + `schedutil`）；关闭或旧内核无损回退 WALT/EAS |
| `scx_compaction` | 1 | 性能簇升序紧凑装箱，放大 `medium-cluster0` 深睡占比 |
| `scx_prime_bias` | 50 | 超大核晋升倾向（`0` 最省电 / `50` 均衡 / `100` 最激进） |
| `scx_preempt` | 1 | 关键渲染/输入/音频线程唤醒遇核忙时主动 `SCX_KICK_PREEMPT` 抢占后台/普通核 |
| `scx_thermal_guard` | 1 | 壳温/CPU 热裕量外环（自动跳过 `emul_temp > 0` 壳温区，平滑收紧高功耗超大核） |
| `intensity` | 50 | 调节日常/省电/熄屏离手空闲上限（±16%～±20%） |
| `touch_aware` / `touch_hold_ms` | 1 / 1500 | 触控时放开上限，离手 1.5 秒后收紧 |
| `launch_boost` / `boost_ms` | 1 / 3000 | 切换/冷启动应用首帧放开窗口（配合 `launch_floor=860`） |
| `screen_off_saver` | 1 | 熄屏 3 秒后进入 `sleep` 档并封停超大核（`prime_cap=0`） |
| `game_mode` | official | `official` 卸载 `scx_feather` 交还一加风驰；`scx` 由 `scx_feather` 低时延游戏档接管；`light` / `aggressive` 可选 |
| `core_alloc` | 0 | 三层核心分配双引擎（默认关闭，规则见 `corealloc.conf`） |
| `bouncing_guard` | 0 | 可选：仅满速或 SCX/激进游戏档暂关 `cpufreq_bouncing` |
| `game_opt_unlimit` | 0 | 可选：仅 SCX/激进游戏档暂清 `/proc/game_opt` 自身限频 |
| `prop_adreno_no_aff` | 0 | 可选：纯内存 `resetprop -n` 取消 Adreno 后端核心亲和（还原/卸载自动恢复） |

> 充电控制与曲线功能已独立拆分为 [OP15Charge](https://github.com/mingzun09/OP15Charge)，可与 FeatherTune 无缝共存。

## 常用命令

```sh
ctl=/data/adb/modules/feather_tune/bin/ctl.sh
su -c "sh $ctl status"          # 实时状态
su -c "sh $ctl scx"             # sched_ext 主调度遥测、拓扑掩码、热裕量与 BPF 统计
su -c "sh $ctl corealloc"       # 核心分配遥测与租约状态
su -c "sh $ctl doctor"          # 全量诊断（拓扑、sched_ext、节点、前台识别、还原日志、hmbird、fqm 归因）
su -c "sh $ctl rules"           # 查看线程归位规则
su -c "sh $ctl apprule <pkg>"   # 查看单应用白名单规则
su -c "sh $ctl mode auto"
su -c "sh $ctl set scx_enable 0"     # 热回退至 WALT/EAS
su -c "sh $ctl set intensity 60"
su -c "sh $ctl restore"         # 卸载 sched_ext、还原全部参数并停用
su -c "sh $ctl log 60"          # 查看最新 60 条 Markdown 表格日志（含会话横幅与表头）
su -c "sh $ctl journal"         # 查看当前还原日志
su -c "sh $ctl restart"         # 重启守护并自动恢复 enable=1
```

## 关闭、回滚与卸载

- `set scx_enable 0`：仅卸载 `scx_feather` 并还原 `walt`，即时平滑退回 WALT/EAS 护栏。
- `set enable 0` 或 WebUI「还原频率与参数」：立即卸载 `scx_feather` 并还原全部修改，守护进程待命。
- 管理器禁用/卸载：`uninstall.sh` 停进程、回放全部还原日志并清理 `/data/adb/feather/`，系统 100% 恢复原厂。
- 守护进程被强杀：`scx_feather` 随父进程联退立即卸载 BPF，`service.sh` 随即执行 `journal-restore` 还原调速器与全部节点。
