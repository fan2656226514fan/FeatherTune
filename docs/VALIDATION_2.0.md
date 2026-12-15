# FeatherTune v2.0.0 构建与验证记录

本文记录 FeatherTune v2.0.0 重构后的主机端构建、静态分析、x86_64 与 AArch64（`qemu-aarch64-static`）仿真回归测试以及打包自检结果，并明确区分**已验证项**与**尚未在真机验证的项**。

---

## 1. 构建产物与校验信息

- **目标三元组**：`aarch64-unknown-linux-gnu`（静态 PIE ELF，无 `INTERP` 动态链接器依赖）
- **编译器**：`rustc 1.99.1 (58cf8f9c3 2026-10-13)`（零外部 crate，`Cargo.lock` 锁定）
- **二进制路径**：`module/bin/feather`
- **二进制体积**：`1,586,304` 字节（约 1.51 MiB，stripped）
- **ELF 属性**：`ELF 64-bit LSB pie executable, ARM aarch64, static-pie linked`
- **`source_sha256`**：`8357da05dda5330092e6308fed6277d97cad9bdc86673569bf2932734eac7eb2`
- **`binary_sha256`**：`c1ed9e224615ea1c8e6047c4a00958b2ee43169fb4f23bd7d7873c6f80c1c783`
- **`module/etc/build-info.json`**：`device_tested: false`（与实际一致，待真机实测后再标记）

---

## 2. 自动化验证结果（WSL Ubuntu-24.04）

| 验证项 | 目标架构 / 工具 | 结果 | 覆盖重点 |
| --- | --- | --- | --- |
| `cargo clippy --locked --all-targets -- -D warnings` | x86_64 | **通过（0 警告）** | Rust 全模块静态检查 |
| `node --check module/webroot/app.js` | Node.js v24.21.0 | **通过** | WebUI 前端 JS 语法 |
| `sh -n module/*.sh module/bin/*.sh` | POSIX sh | **通过** | 安装/卸载/监督/CLI 脚本语法 |
| `tests/run_tests_wsl.sh` | x86_64 release | **61 passed, 0 failed** | 拓扑/掩码、cgroup+adj 前台识别、场景迟滞、inotify 启动窗口、evdev 触控感知、温控 `freq_qos` 读回语义、漂移检测、静态 boost 节点、激进档/官方档切换、熄屏/电源键、还原日志崩溃回放与跨开机丢弃、充电限流/暂停、HTTP 令牌鉴权、APK 图标抠取与命令注入防护、停止标记退出还原 |
| `tests/test_policy_regressions.py` | x86_64 release | **14 passed, 0 failed** | 命令洪泛不缩短迟滞、温控压低读回下进游戏释放、PID 复用防误杀、raw `0..1024` uclamp 往返、`enable=0` 全释放与恢复、自定义应用即时生效、充电暂停（`Not charging` + `usb/online=1`）不振荡与拔线还原、`enable=0` 阻断 `charge_tick`、`screen_off_saver=0` 熄屏收回放开上限、`aggressive→light→official` 与 `frame_per_sec=-1` 完整清理、外部编辑 `config.ini` 不被 `/status` 轮询吞掉、带 `disable` 标记启动不碰硬件 |
| `tests/test_web_bridge.py` | x86_64 release + Node VM | **10 passed, 0 failed** | 0600 socket/token 权限与修复、静态与受保护路由鉴权、`Host`/`Origin`/`OPTIONS` 预检、头长限制与分片请求、250ms 绝对读超时、DOM XSS 防护（禁止 `innerHTML` 写入，恶意 `appLabel`/`pkg`/`rules` 仅按 `textContent` 渲染）、CSP 与 `X-Frame-Options: DENY` 响应头 |
| `tests/test_packaging.py` | Python 3 | **7 passed, 0 failed** | 安装脚本门禁、v1→v2 迁移、包结构与打包约束 |
| `tests/run_tests_wsl.sh` | **AArch64 (`qemu-aarch64-static`)** | **61 passed, 0 failed** | 打包二进制 `module/bin/feather` 端到端全量回归 |
| `tests/test_policy_regressions.py` | **AArch64 (`qemu-aarch64-static`)** | **14 passed, 0 failed** | 打包二进制策略与审计修复定向回归 |
| `tests/test_web_bridge.py` | **AArch64 (`qemu-aarch64-static`) + Node VM** | **10 passed, 0 failed** | 打包二进制 HTTP/UNIX 桥接与 WebUI 回归 |
| `tools/build_info.py::verify()` | Python 3 | **通过** | 源码哈希与 AArch64 二进制哈希一致性校验 |

---

## 3. 未在真机验证的范围（须如实说明）

以上所有验证均在 Linux/WSL 仿真文件树（`tests/mkfake.sh`）与 `qemu-aarch64-static` 下完成，**尚未在实体 OnePlus 15（SM8850）及 Android 15–17 真机上实测**，以下事项仍属「候选方案，待真机 ABBA 验证」：

1. **真实功耗与续航收益**：日常触控感知上限（默认空闲 perf 72% / prime 62%，触控/启动期间 100%）与 cgroup `uclamp.max`（`background=30%`、`system-background=40%`、`foreground=55%`）在真实应用中的整机电流与帧时间表现，需通过真机同场景 ABBA 对照实测确认，本文不预设具体省电百分比。
2. **真机 `hmbird_II` 交互与 `light`/`aggressive` 档位**：`game_mode=official`（默认）在游戏内释放模块全部干预，理论上与原厂风驰一致；`light`（仅对齐 `frame_per_sec`）和 `aggressive` 的真实 1% low 帧与温升需真机游戏实测。
3. **SELinux / 管理器兼容性**：`evdev` 只读打开 `/dev/input/event*`、`/dev/cpuset/top-app/cgroup.procs` inotify、以及 KernelSU / SukiSU / APatch / Magisk WebView 下 CSP 与 `ksu://icon/` 的实际兼容性，均需真机刷入后通过 `bin/ctl.sh doctor` 复核。
4. **不同固件充电节点差异**：`charge_ctrl`（默认 `0` 关闭）在 Oplus charger v2（`v2-current-now`）与通用 `constant_charge_current_max` / `input_suspend` 节点上的实际驱动响应，需真机开启后对照 `bin/ctl.sh charge` 与 `bin/ctl.sh power` 验证。
