# 使用说明

## 安装与界面

在 ROOT 管理器中从本地安装模块 ZIP 并重启。目标为 Android 15–17、ARM64。守护进程在 `sys.boot_completed=1` 之后才接管，避开开机加速期。

- KSU / APatch：模块 WebUI。
- Magisk：点模块「操作」，用浏览器打开 `http://127.0.0.1:7891/#token=…`。页面读取 token 后清除 URL 片段；不要分享含 token 的链接。
- v2.0 起，除静态页面与版本号外，所有 HTTP 接口都需要 token（状态里包含前台应用等隐私信息）。

## 推荐设置

保持 `mode=auto`、`game_mode=official`、`touch_aware=1`、`kill_boost=0`。

| 项 | 默认 | 说明 |
|---|---|---|
| `adpf_enable` | 1 | Google ADPF 范式主调度闭环（单轴 `uclamp` 双向 PID + 热裕量外环） |
| `intensity` | 50 | 只影响日常/省电/熄屏的「空闲」上限，±20 个百分点 |
| `touch_aware` / `touch_hold_ms` | 1 / 1500 | 触控时放开上限，离手 1.5 秒后收紧 |
| `launch_boost` / `boost_ms` | 1 / 3000 | 切换应用后放开上限的窗口 |
| `screen_off_saver` | 1 | 熄屏 3 秒后进入 sleep 档 |
| `kill_boost` | 0 | 关闭厂商触控加速（不推荐） |
| `game_mode` | official | `adpf` / `light` / `aggressive` 为可选接管或 A/B 实验项 |
| `cvchg_enable` | 0 | 多协议（UFCS/PPS）恒压加速与速度型 PI 温控闭环（开启后按需加载 `cvchg.ko`） |

> 充电采样（`charge.rs`）为只读；旧版兼容限流（`charge_ctrl`、`charge_knee_soc`、`charge_temp_wall`、`charge_resume_temp`、`charge_curve`）、壳温注入（`cvchg_shell_inject`/`cvchg_shell_val`）与旁路强制 Buck（`cvchg_bypass_buck`）已移除：`config.ini` 中残留的旧键会被静默忽略，`set` 这些键返回 `err=unknown_key`。

应用级策略写在 `apps.conf`（WebUI「应用」页维护）：命中包名的应用脱离场景判定。

## 命令

~~~sh
ctl=/data/adb/modules/feather_tune/bin/ctl.sh
su -c "sh $ctl status"          # 实时状态
su -c "sh $ctl adpf"            # ADPF 闭环遥测与热裕量
su -c "sh $ctl doctor"          # 全量诊断（拓扑、节点、前台识别、还原日志、hmbird、cvchg 自检）
su -c "sh $ctl rules"           # 查看线程归位规则
su -c "sh $ctl apprule <pkg>"   # 查看单应用白名单规则
su -c "sh $ctl chglog list"     # 查看历史充电曲线会话
su -c "sh $ctl mode auto"
su -c "sh $ctl set intensity 60"
su -c "sh $ctl restore-sched"   # 仅还原调度并暂停，保留当前充电会话
su -c "sh $ctl restore"         # 软移交原厂充电、还原全部参数并停用
su -c "sh $ctl journal"         # 查看当前还原日志
su -c "sh $ctl restart"         # 重启守护并自动恢复 enable=1
~~~

`set` 只接受白名单内的键与合法取值，非法输入返回 `err=unknown_key` / `err=bad_value`。守护进程不在时，修改类命令只写配置，不碰硬件。

## 关闭与卸载

- `set enable 0` 或 WebUI「还原」：立即还原所有修改，守护进程保持运行。
- 管理器中禁用/卸载：守护进程检测到 `disable`/`remove` 标记后还原并退出。
- 守护进程被强杀：下一次启动或卸载脚本按还原日志回放（仅限同一次开机）。

## 真机对照采样

只读采样脚本位于仓库 `tools/sample.sh`（推送到 `/data/local/tmp/sample.sh` 执行）：

~~~sh
su -c 'sh /data/local/tmp/sample.sh 600 /data/local/tmp/feather-A.csv'
~~~

固定亮度、网络、刷新率、SOC 与环境温度，原厂与模块 ABBA 各 ≥10 分钟 ×3 组；比较积分能量、p95/p99 帧时间、冷启动与通知/音频表现。方法见 [RESEARCH_2026-12-04.md §6](RESEARCH_2026-12-04.md)。
