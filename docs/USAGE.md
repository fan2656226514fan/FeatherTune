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
| `intensity` | 50 | 只影响日常/省电/熄屏的「空闲」上限，±20 个百分点 |
| `touch_aware` / `touch_hold_ms` | 1 / 1500 | 触控时放开上限，离手 1.5 秒后收紧 |
| `launch_boost` / `boost_ms` | 1 / 3000 | 切换应用后放开上限的窗口 |
| `screen_off_saver` | 1 | 熄屏 3 秒后进入 sleep 档 |
| `kill_boost` | 0 | 关闭厂商触控加速（不推荐） |
| `game_mode` | official | light / aggressive 为 A/B 实验项 |
| `charge_ctrl` | 0 | 充电限流（只降不升） |

应用级策略写在 `apps.conf`（WebUI「应用」页维护）：命中包名的应用脱离场景判定。

## 命令

~~~sh
ctl=/data/adb/modules/feather_tune/bin/ctl.sh
su -c "sh $ctl status"          # 实时状态
su -c "sh $ctl doctor"          # 全量诊断（拓扑、节点、前台识别、还原日志、hmbird 自检）
su -c "sh $ctl mode auto"
su -c "sh $ctl set intensity 60"
su -c "sh $ctl set enable 0"    # 停手并还原全部修改
su -c "sh $ctl journal"         # 查看当前还原日志
su -c "sh $ctl restart"
~~~

`set` 只接受白名单内的键与合法取值，非法输入返回 `err=unknown_key` / `err=bad_value`。守护进程不在时，修改类命令只写配置，不碰硬件。

## 关闭与卸载

- `set enable 0` 或 WebUI「还原」：立即还原所有修改，守护进程保持运行。
- 管理器中禁用/卸载：守护进程检测到 `disable`/`remove` 标记后还原并退出。
- 守护进程被强杀：下一次启动或卸载脚本按还原日志回放（仅限同一次开机）。

## 真机对照采样

~~~sh
su -c 'sh /data/adb/modules/feather_tune/bin/sample.sh 600 /data/local/tmp/feather-A.csv'
~~~

固定亮度、网络、刷新率、SOC 与环境温度，原厂与模块 ABBA 各 ≥10 分钟 ×3 组；比较积分能量、p95/p99 帧时间、冷启动与通知/音频表现。方法见 [RESEARCH_2026-12-04.md §6](RESEARCH_2026-12-04.md)。
