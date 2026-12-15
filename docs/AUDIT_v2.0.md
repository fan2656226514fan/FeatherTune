# FeatherTune v2.0.0 代码审计报告

本文记录 v2.0.0 重构完成后进行的两轮代码审计（一轮自审 + 一轮独立只读安全与稳定性审计）发现的全部隐患、修复方案、对应回归验证以及明确保留的设计边界。

## 审计范围

- Rust 守护进程全部 16 个模块（`rust/*.rs`，零外部 crate，静态 AArch64 ELF）
- 模块生命周期与安装脚本（`module/service.sh`、`module/customize.sh`、`module/uninstall.sh`、`module/action.sh`、`module/bin/ctl.sh`）
- WebUI 前端与桥接（`module/webroot/index.html`、`module/webroot/app.js`）
- 构建与打包脚本（`build.py`、`tools/build_arm64.sh`、`tools/validate_release.sh`）

---

## 一、高危隐患（1 项，已修复）

### H-1：WebUI `innerHTML` 未转义导致 XSS → root 命令执行

- **位置**：`module/webroot/app.js`（`renderApps`、`renderRules`、`renderSceneTable`）及 `module/webroot/index.html`
- **根因**：管理器 WebView 暴露 `window.ksu.exec`（直接以 root 执行 shell）；`renderApps` 将来自系统 `ksu.getPackagesInfo()` 的 `appLabel`、包名与模式文案直接拼入 `innerHTML`，`renderRules` 也仅对 `<` 做了不完整替换，且页面无 CSP 限制。任意已安装应用只需在 `AndroidManifest.xml` 中设置恶意 `android:label`（如 `<img src=x onerror=ksu.exec(...)>`），用户切到「应用」页即会触发 root 任意命令执行。
- **修复**：
  1. 重写 `renderApps`、`renderRules`、`renderSceneTable`，全部改用 `document.createElement` + `textContent` 构建 DOM，彻底消除 `module/webroot/app.js` 中所有 `innerHTML` 写入点；同时对 `ksu://icon/<pkg>` 校验 `^[A-Za-z0-9._-]+$`。
  2. 在 `module/webroot/index.html` 加入 `<meta http-equiv="Content-Security-Policy" ...>`，并在 `rust/net.rs` 响应头增加 `X-Frame-Options: DENY` 及 HTML 的 `Content-Security-Policy`（含 `frame-ancestors 'none'`、`object-src 'none'`、`base-uri 'none'`）。
- **回归验证**：`tests/test_web_bridge.py` 的 Node VM 回归测试对所有节点挂载了禁止 `innerHTML` 的 setter，并注入恶意 `appLabel`/`pkg`/`rules` 验证只作为纯文本渲染。

---

## 二、中危隐患（10 项，已修复）

### M-1：充电过温暂停（`input_suspend=1`）导致死循环振荡

- **位置**：`rust/charge.rs`、`rust/main.rs`
- **根因**：写入 `input_suspend=1` 后，内核电池驱动会将 `battery/status` 从 `Charging` 改为 `Not charging` 或 `Discharging`。下一秒 `housekeeping()` 误判为「已拔线」，调用 `charge_restore()` 解除暂停并清零 `gear`，随后驱动又恢复 `Charging`，次秒再次暂停，形成每秒一次的开关振荡。
- **修复**：新增 `charge::usb_online()` 检查 `usb/ac/wireless/dc` 的 `online` 节点；当 `st().chg.suspended` 为真且外接供电未明确为 `0` 时，视为仍处于充电控制会话，保留 `gear` 迟滞直到温度回落到 `charge_resume_temp` 或真正拔线（`online=0`）。同时修复 `v2-current-now` 亮屏分支下已暂停状态无法解除的边界。
- **回归验证**：`tests/test_policy_regressions.py::test_charge_suspend_does_not_oscillate_when_status_changes`。

### M-2：`charge_tick` 忽略 `enable=0`，执行 `restore` 后会被再次限流

- **位置**：`rust/charge.rs`
- **根因**：`charge_tick()` 仅检查 `charge_ctrl == 0`，未检查总开关 `enable == 0`。用户执行 `restore`（写 `enable=0`）后，下一次 `housekeeping()` 仍会重新施加充电限流。
- **修复**：`charge_tick()` 入口增加 `st().c.enable == 0` 判定，触发时立即 `charge_restore()` 并返回。
- **回归验证**：`tests/test_policy_regressions.py::test_charge_tick_respects_enable_zero`。

### M-3：`doctor` / `charge` 探测时冻结了拔线态的电流原值

- **位置**：`rust/charge.rs`
- **根因**：`charge_init()` 在首次探测时即将 `constant_charge_current_max` 当前值写入 `chg.cur.orig` 并设为 `ready=true`。若探测发生在拔线或协商前（读数为 `0` 或待机值），后续限流还原时会把错误的低电流写回内核。
- **修复**：`charge_init()` 只探测路径与节点类型，不冻结原值；真正进入限流写入前才在充电态采样当前值记入还原日志，释放时清空缓存。

### M-4：守护进程崩溃后 `service.sh` 退避期间未立即回放还原日志

- **位置**：`module/service.sh`
- **根因**：守护进程异常退出后，`service.sh` 进入 2~60 秒退避等待且永不重置退避时长；若退避期间收到 `disable`/`remove`/`stop` 标记，监督循环直接 `break` 退出，导致内核节点维持在限频/限流态。
- **修复**：在 `wait "$child"` 之后（只要 `rc != 3`）立即调用 `"$BIN/feather" journal-restore` 回放遗留日志，然后再判断 `should_stop` 和退避；子进程存活满 60 秒则重置 `delay=2`；`cleanup()` 强制 `kill -9` 后同样补做 `journal-restore`。

### M-5：`screen_off_saver=0` 时熄屏不收回触控/启动放开的 100% 上限

- **位置**：`rust/policy.rs`
- **根因**：亮灭屏边沿只把 `interactive` 与 `touch_down` 置 `false`，未清理 `burst_until` 也未调用 `update_caps()`；当 `screen_off_saver=0` 时 `want == cur == "daily"`，上限会停在 100% 直到其他事件触发。
- **修复**：`!scr` 边沿同时清空 `burst_until = None` 并立即调用 `update_caps(now)`。
- **回归验证**：`tests/test_policy_regressions.py::test_screen_off_drops_caps_even_with_screen_off_saver_zero`。

### M-6：`run_cmd` 吞掉外部配置文件变更，导致编辑 `config.ini` 不生效

- **位置**：`rust/cfg.rs`、`rust/cmd.rs`、`rust/main.rs`
- **根因**：WebUI 轮询 `/status` 时 `run_cmd` 调用 `cfg_load()` 并丢弃返回值，更新了 `conf_mtime`；紧接着 inotify 或 tick 调用 `reload_cfg()` 时因 `mtime` 已相同而不再置位 `cfg_changed`。
- **修复**：在 `cfg_load`/`apps_load`/`games_load`/`rules_load` 内部，只要已完成过首次加载且运行在守护进程模式下发生重载，即直接置位 `st().rt.cfg_changed = true`；主循环在每次 `poll` 处理完命令后检查 `st().rt.cfg_changed` 并触发求值。
- **回归验证**：`tests/test_policy_regressions.py::test_external_config_edit_not_swallowed_by_status_poll`。

### M-7：编辑前台自定义应用规则（`app set`/`app del`/`pkg add`）未立即生效

- **位置**：`rust/cmd.rs`、`rust/policy.rs`、`rust/state.rs`
- **根因**：`cmd_apps`/`cmd_pkg` 改写文件后未触发重新求值；且 `policy.rs` 用列表下标 `app_applied` 判断是否需要重刷，列表重排或同下标参数被修改时会漏刷。
- **修复**：用当前应用规则完整签名 `app_sig: Option<(pkg, mode, perf, prime, floor, threads)>` 替代下标比较，并在 `cmd_apps`/`cmd_pkg` 成功写盘且守护进程在线时立即调用 `apply_now()`。
- **回归验证**：`tests/test_policy_regressions.py::test_custom_app_edit_applies_immediately`。

### M-8：本机恶意慢速 HTTP 连接可拖住单线程调度循环达 8 秒

- **位置**：`rust/net.rs`、`rust/main.rs`
- **根因**：原设置每轮最多 accept 4 个连接、单连接读 1s + 写 1s，无权限的本机 App 并发向 `127.0.0.1:7891` 发半截请求头即可阻塞触控感知和场景切换最长 8 秒。
- **修复**：将 HTTP 读超时收紧至 250ms、写超时收紧至 500ms（UNIX 0600 socket 维持 1s），主循环每轮最多 accept 2 个 HTTP 连接并设 250ms 总时间预算，超时即让回调度循环。
- **回归验证**：`tests/test_web_bridge.py::test_08_slow_clients_have_absolute_deadlines`。

### M-9：`feather start` 孤儿进程与 `action.sh` / `service.sh` 状态失配

- **位置**：`rust/main.rs`、`module/action.sh`、`module/service.sh`
- **根因**：`action.sh` 直接调用 `feather start`，而 `cli_daemonize()` fork 后直接进入 `run_daemon()`，导致 `/proc/<pid>/cmdline` 是 `feather start` 而非 `feather run`，不被 `service.sh` 的 `pid_is` 识别，执行 `service.sh stop` 时会误删 pid/sock 并留下持锁孤儿进程。
- **修复**：`action.sh` 改走 `sh "$MODDIR/service.sh" ensure` 并等待 `webui.token` 就绪；`cli_daemonize()` 在子进程中 `execv(current_exe, ["feather", "run"])`（无 binfmt_misc 的 qemu-user 环境 `execv` 失败时再回落）；`service.sh` 的 `pid_is` 同时校验 `/proc/$1/exe`。

### M-10：游戏内切换 `game_mode` 或配置项时残留旧的 `hmbird_II` 参数与线程属性

- **位置**：`rust/hmbird.rs`
- **根因**：游戏前台保持不变时，从 `aggressive` 切到 `light`、在 `aggressive` 下把 `hmbird_tune` 改为 `0`、`thread_opt` 改为 `0` 或 `hmbird_frame_per_sec` 改为 `-1`，先前写入的 `coefficient`/`perf_high_ratio`/`heavy_boost`/`frame_per_sec` 及线程属性未及时清理。
- **修复**：拆分 `restore_frame()`、`restore_tunables()` 与 `clear_threads()`，在 `apply_light()` 和 `apply_aggressive()` 中对当前未启用的子项逐一即时还原。
- **回归验证**：`tests/test_policy_regressions.py::test_hmbird_mode_transitions_clean_up_stale_nodes`。

---

## 三、低危与首轮自审修复汇总（已修复）

| 编号 | 位置 | 问题与修复 |
| --- | --- | --- |
| L-1 | `rust/journal.rs` + 各写入方 | `journal::record()` 改为返回 `bool`；若持久化失败则回滚内存条目并拒绝修改内核节点（fail-closed）；回放/还原写入失败时记录明确日志。同时去除每次写日志的 `fsync`（因日志带 `boot_id` 仅当次开机有效）。 |
| L-2 | `rust/cfg.rs`、`rust/state.rs` | 各配置文件 `mtime` 改用 `Option<(i64, i64)>`，避免缺失文件返回 `(0, 0)` 导致每 1 秒重复重载并重刷档位。 |
| L-3 | `rust/tune.rs`、`rust/state.rs` | 缓存 `boost_targets()` 并记录 `boost.attempted`，避免 `kill_boost=1` 且节点不可写/已为 0 时反复遍历 `/sys/devices/platform`。 |
| L-4 | `rust/util.rs`、`rust/hmbird.rs` | 迷你正则回溯增加步数上限（4096）防 ReDoS；`apply_threads` 达到 `MAX_SEEN` 后停止重复操作未记录线程，避免重复打属性与计数虚增。 |
| L-5 | `rust/util.rs` | `run_argv_bytes` 关闭管道后改用 `waitpid(..., WNOHANG)` 轮询至 `deadline`，超时向进程组发 `SIGKILL`，避免子进程关 stdout 后无限阻塞；子进程 `execvp` 前重置 CPU 亲和性，避免 `pm`/`dumpsys` 继承守护进程 2 核亲和。 |
| L-6 | `rust/main.rs` | 启动时在首次 `policy::evaluate()` 之前检查 `stop_marked()`，若已存在 `disable`/`remove`/`stop` 则不触碰任何硬件节点直接退出（回归：`test_startup_with_disable_marker_does_not_touch_hardware`）。 |
| L-7 | `rust/net.rs`、`rust/state.rs` | 取消 `OnceLock<Option<String>>` 对失败令牌的永久缓存，改为存于单线程 `State` 中按需重试。 |
| L-8 | `rust/icon.rs` | 异步后台抠图子进程在 `fork()` 后关闭 fd `3..1024`，杜绝继承 `.daemon.lock` 或监听 socket；修复 `unzip -p` 走 UTF-8 转换损坏 PNG/WebP 二进制数据的问题（改为 `run_argv_bytes`）。 |
| L-9 | `rust/fg.rs`、`rust/main.rs` | 周期性（30s）刷新 `top-app` PID 对应的包名缓存防 PID 复用误判；熄屏状态下的触摸事件（双击亮屏、指纹）只触发屏幕复查，不再放开上限。 |
| L-10 | `module/customize.sh`、`module/uninstall.sh` | `games.conf` 合并循环补充 `\|\| [ -n "$line" ]` 处理无尾换行；`kill_boost=1` 兼容尾空白；卸载清理补充隐藏临时文件 `.*.tmp*`。 |

---

## 四、明确保留的设计边界（已知局限，不构成漏洞）

1. **实验模式线程属性不入持久化还原日志（`rust/hmbird.rs`）**：线程 TID 在守护进程崩溃后可能已被复用，把 TID 持久化回放存在误改新线程的风险；正常切换与退出均通过 `clear_threads()` 写 `<tid> 0` 清理，且 `aggressive` 默认关闭。
2. **AOD（息屏显示）亮度判屏（`rust/policy.rs`）**：部分机型开启 AOD 时背光 `brightness` 非 0，按亮屏 `daily` 处理属于「宁可不省电也不卡顿」的安全偏向；且未引入因机型差异大的 DRM 私有路径。
3. **`action.sh` 经 URL fragment 传递 WebUI 令牌（`module/action.sh`）**：Magisk 浏览器入口需要通过 `VIEW` Intent 将令牌交给本地页面；fragment 不会发往 HTTP 服务端且页面加载后立即经 `history.replaceState` 擦除，但本地其他可读取 Intent 历史的特权组件理论上可见——这是无 `ksu.exec` 管理器下的已知权衡。
4. **`drift_check()` 覆写外部拉高 `scaling_max_freq` 的行为（`rust/freq.rs`）**：仅在模块主动持有上限（日常空闲/省电/熄屏）且读回高于模块请求 2% 以上时触发；游戏默认 `official` 与触控/启动放开期间 `req_max == 0`，不会触发。若用户同时安装其他主动写 `scaling_max_freq` 的调频模块，两者会冲突，应只保留其一。
