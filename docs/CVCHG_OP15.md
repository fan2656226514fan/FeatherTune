# 一加 15（ColorOS 17 / GKI 6.12）多协议恒压充电与速度型 PI 温控闭环移植说明

> 本文档记录 FeatherTune v2.1–v3.2（最新 `v3.2.0`）移植并整合 [`aapplle/op13-cvchg`](https://github.com/aapplle/op13-cvchg) 的核心设计与一加 15（`PLK110` / SM8850 / ColorOS 17 / Linux `6.12.69-android16-6`）实机只读逆向、内核 ABI 校验与 v3.2.0 安全边界加固结论。

---

## 1. 为什么拒绝盲目温控伪装，而采用 `op13-cvchg` 架构

旧版「充电加速」直接写低电池温度欺骗厂商温保，存在过温与过压安全隐患。`op13-cvchg` 的核心思路与之完全不同：

1. **只接管第三方/通用快充协议 `UFCS (15)` 与 `PPS (8)`**：原厂 `SVOOC (14)`、`PD (6)` 与 5V 始终旁路交还原厂；检测到 ColorOS 旁路充电（`/sys/class/oplus_chg/common/plc` `status=3/4`）立即全量让渡。
2. **闭环控温取代盲目加速**：通过 `/proc/oplus-votable`（`UFCS_CURR`、`PPS_CURR`、`COOL_DOWN`、`FV_MAX`、`GAUGE_UPDATE`）实现**临界阻尼速度型 PI 温控外环**（30 秒滑动窗口、$I^2 R$ 电流缩放、非对称死区 `[T*-0.4℃, T*+0.1℃]`、Anti-Windup、严苛升流上限 `<=22 mA/s`）+ **恒压 PID 内环**。
3. **硬安全底线**：电池温度 `>=50.0℃` 强制释放全部强控与内核钩子并持久化 `.cvchg_ht_hold` 交还原厂（降温至 `<=48.0℃` 才恢复）；单芯电压触及 `FAILSAFE` 红线立即释放全部电流/电压强控并锁存 `CHG_DISABLE=1`（直至回落 `<4200 mV`）。

---

## 2. 一加 15 硬件电芯标定（相对一加 13 的关键安全差异）

实机只读采集自一加 15（`PLK110_17.0.2.301(CN01)`，7300 mAh `silicon_1` 2S 双串联电芯）设备树 `/sys/firmware/devicetree/base/soc/`：

| 设备树属性 | 一加 13（参考） | 一加 15（实机只读） | 影响 |
| --- | --- | --- | --- |
| `oplus,batt_num` | `2` | `2` | 2S 双串联，所有电压阈值均为单芯 mV |
| `oplus_spec,vbatt-ov-thr-mv` | `4630 mV` | **`4600 mV`** | 硬件 OV 保护线低 30 mV，**严禁照搬一加 13 的 4560/4575 mV** |
| `oplus_spec,fv-mv`（常温） | `4560 mV` | **`4530 mV`** | 常温浮充标称低 30 mV |
| `oplus,ufcs_full_normal_sw/hw_vbat` | `4600 / 4610 mV` | **`4570 / 4580 mV`** | 原厂 UFCS 满充点低 30 mV |
| `oplus,ufcs_full_normal_sw_vbat_third` | `4500 mV` | **`4530 mV`** | 三方 UFCS SW 满充点 |
| `oplus,pps_full_normal_sw_vbat` | `4500 mV` | **`4530 mV`** | 三方 PPS SW 满充点 |
| `oplus,ufcs_charge/oplus,curr_max_ma` | `13700 mA` | **`10900 mA`** | 120W 2S 电流上限 |
| `oplus,pps_charge/oplus,curr_max_ma` | `5000 mA` | **`5000 mA`** | PPS 电流上限 |
| `oplus,{ufcs,pps}_charge_strategy_temp` | `..., 350, 440, 510` | `..., 350, 440, 510` | WARM=44.0℃、过温强杀=51.0℃ |

FeatherTune v2.1.0 在 `rust/cvchg.rs` 中默认 `cvchg_setpoint=0`（设备树自动标定）：

- **一加 15 自动标定结果**：UFCS 恒压 `4530 mV`、PPS 恒压 `4520 mV`（无 `.ko` 时自动压至 `<=4480 mV`）、`FV_MAX=4535 mV`、`HARD_RED=4540 mV`、`FAILSAFE=4550 mV`（距 4600 mV HW OV 留足 50 mV 裕量）、瞬时极端过压锁存 `4575 mV`（仍低于 4600 mV HW OV 25 mV）、`ladder_vbat=4545 mV`。
- **一加 13 自动标定结果**：按其 DT 自动推导 `4560 / 4550 / 4580 mV`，兼顾跨机型兼容与单芯安全。

---

## 3. ColorOS 17（Linux 6.12 GKI）实机 `oplus_chg_v2.ko` 4 处钩子反汇编适配

一加官方开源的 SM8850 内核仓为 ColorOS 16（Linux `6.11.0`），与实机 ColorOS 17（Google Android 16 GKI `6.12.69-android16-6`，Clang 19.0.1）ABI 不兼容。通过离线反汇编实机只读导出的 `oplus_chg_v2.ko`，发现 `op13-cvchg` 原版 `cvchg.c` 在 ColorOS 17 上存在 4 处破坏性变更，均已在 [`kmod/cvchg.c`](../kmod/cvchg.c) 中以零硬编码方式适配并向下兼容 ColorOS 15/16：

1. **钩子 A（`ladder_hook` — `puc2_strategy_register` → `puc_strategy_get_data[1]`）**
   - ColorOS 17 中 `get_data` 指针从 `desc + 0x38` 移至 **`desc + 0x40`**，`g_desc_off` 从 `0x378` 增至 **`0x448`**。
   - **修复**：动态扫描 `desc + {0x38, 0x40, 0x30, 0x48}`，按函数边界截断、`o1 ∈ [0x200, 0x800]`、`movz w?, #0x14`（精确掩码 `0xFFE00000`）三重指纹唯一锁定目标（离线模拟 `0x2043f4` 唯一命中）。
2. **钩子 B（`full_hook` — `vote`）**
   - `vote` 仍为 GLOBAL 符号，`votable->name` 仍在 `+0x0`，双白名单（仅限 4 条 PPS/UFCS votable + 3 个 `CHG_FULL*` client）保持不变。
3. **钩子 C（`warm_hook` — UFCS / PPS WARM 44.0℃ → 50.0℃ 运行期可逆改写）**
   - ColorOS 17 将温区状态机拆分为独立函数 `oplus_{ufcs,pps}_set_current_temp_normal_range(chip)`（经 `.rodata` 表分发），Clang 19 在 `ldr` / `sub #10` / `str` 间插入了调度指令；同时 `nh_addr - 4` 变为 `normal_high_pre_temp`（未配置时为 `-EINVAL = -22`）；且 `oplus_pps_charge_allow_check` 中相邻 `over_high_temp (0x820)` 与 `normal_high_temp (0x81c)` 均有 `sub #10`。
   - **修复**：优先扫描 `set_current_temp_normal_range`（窗口化 `ldr..sub#10..str` + 反向追踪 `def_off`，离线唯一锁定 UFCS `nh=0xc74/def=0xc24`、PPS `nh=0x81c/def=0x7c8`），旧固件自动回退 `monitor_work`；`allow_check` 精确匹配 `g_pps_mon_nh` 避开 `over_high_temp`；写前值域指纹允许 `v_lo == -22` 且强校验 `v_hi > 500` 保留原厂 51.0℃ 过温强杀。
4. **钩子 D（`pdo_hook` — `oplus_chg_adsp_ufcs_pdo_set` 超时死锁自愈）**
   - ColorOS 17 中该 ADSP 竞态 bug 仍存在（`strb wzr, [x24, #500]`，`mov w0, #-1` 在 `+0x26c`），但 Clang 19 将等待循环编译为 `ldrb; cmp #1; b.eq` 与 `ldrb; tbnz #0`。
   - **修复**：同时支持 Clang 18 (`cbnz`) 与 Clang 19 (`cmp #1; b.eq` / `tbnz #0`) 两种编码，并校验 `err_off > loop_idx * 4`（离线唯一锁定 `ready=x24+500, online=x19+0x24c0, exit=507`）。

---

## 4. 离线 6 项 `.ko` ABI / CRC / kCFI / PAC / Dynamic SCS 门禁

一加 15 ColorOS 17 内核启用了严格 `CONFIG_CFI_CLANG=y`、`CONFIG_CFI_ICALL_NORMALIZE_INTEGERS=y`（非 permissive）、`CONFIG_ARM64_PTR_AUTH_KERNEL=y`、`CONFIG_DYNAMIC_SCS=y`、`CONFIG_MODVERSIONS=y` 与 `CONFIG_EXTENDED_MODVERSIONS=y`（`CONFIG_ARM64_BTI_KERNEL=n`，未强制模块签名，`# CONFIG_MODULE_SIG_FORCE is not set`）。

[`tools/verify_ko.py`](../tools/verify_ko.py) 对任何编出的 `cvchg.ko` 在加载前离线强制执行 6 项门禁：

1. **`.modinfo` vermagic 标志**：严格匹配 `SMP preempt mod_unload modversions aarch64`。
2. **`.gnu.linkonce.this_module` 布局**：大小必须为 `0x640`，`init_module` 在 `+0x188`，`cleanup_module` 在 `+0x5f8`。
3. **双份 MODVERSIONS CRC**：所有未定义符号必须同时存在于 `__versions` 与 `__version_ext_crcs`/`__version_ext_names`，非零且与实机厂商 `.ko` 导出的 [`kmod/op15_6.12.symvers`](../kmod/op15_6.12.symvers) 逐位一致。
4. **严格 kCFI 前导哈希逐位匹配**：
   - `init_module`: `0x6fbb3035`
   - `cleanup_module`: `0xe5c47d60`
   - 全部 `kprobe->pre_handler`: `0xc073bc77`
   - 全部 `kernel_param_ops.set`/`.get`: `0xdcf05a8a` / `0x38f99aad`
   - `cvchg_ctl_fops.open` / `.release`: `0x9829071d`（与真机 `camera_extension.ko` 实采一致）
5. **ARM64 PAC 入口序言**：所有非叶间接调用目标首条指令必须属于 `{paciasp, pacibsp, bti c, bti jc}`（严格校验纯叶函数无 `BL`/`BLR` 例外）。
6. **Dynamic Shadow Call Stack (`.init.eh_frame`)**：校验 `.init.eh_frame` 与 `.rela.init.eh_frame` 完整存在，确保 6.12 内核加载期动态重写 `scs` 成功。

> **v3.2.0 内核模块加固亮点**：全部跨模块内存读取改走 `copy_from_kernel_nofault()`；新增 `/dev/cvchg_ctl` 进程保活看门狗（守护被强杀时内核 `.release()` 原子归零 4 处钩子）；`full_hook` 改为按需动态 `register_kprobe(&vote_kp)` / `unregister_kprobe(&vote_kp)`（关闭态零 `BRK` 陷阱）；`cvchg.ko` 改为仅在 `enable=1 && cvchg_enable=1 && cvchg_kmod_enable=1` 时按需延迟加载。

---

## 5. 实机只读 / 纯内存冒烟验证结果（一加 15 `PLK110` · ColorOS 17 `6.12.69-android16-6`）

在未修改任何系统/厂商分区的前提下，在已连接的真机一加 15 上完成两项安全验证：

1. **`module/bin/cvchg.ko`（`80,856 B`，SHA-256 `52aa204207d8ca2013e345947add69ca4bfcb19a7e5ee285527eb41c7c43eabb`）纯内存加载/卸载验证**（全部 4 个钩子保持默认 `0` 关闭，零驱动内存改写，验完立即 `rmmod` 并删临时文件）：
   - `INSMOD_RC=0`，`RMMOD_RC=0`（严格 kCFI + PAC/BTI + Dynamic SCS + EXTENDED_MODVERSIONS 零告警）；
   - **7/7 kprobe 零硬编码动态解析一次全过**：
     - `puc`: `anchor ok get_data=... desc_off=0x448` (`puc_stat = 0 0 1 0 1 1096 0 0`)
     - `vote`: `vote kprobe @ ... (full_hook=0)` (`full_stat = 0 0 1`)
     - `warm_ufcs`: `normal_range nh=0xc74 def=0xc24 delta=0x50` + `ufcs_gw nh=0x54c def=0x4fc`
     - `warm_pps`: `normal_range nh=0x81c def=0x7c8 delta=0x54` + `pps_ac nh=0x81c def=0x7c8`
     - `pdo`: `pdo kprobe @ ... (+0x26c, ready=x24+0x1f4 online=x19+0x24c0 exit=507)`
   - 卸载日志：`cvchg: unloaded (full=0/0 puc=0/0 warm=0/0 pdo=0/0)`。
2. **`module/bin/feather`（`v2.1.1`）隔离守护进程实机验证**（SELinux Enforcing、`u:r:ksu:s0`，`FEATHER_CPU_ROOT`/`FEATHER_DATA` 隔离，`enable=1` / `cvchg_enable=0` / `cvchg_kmod_enable=1`）：
   - 启动即自动预加载 `cvchg.ko`：`cvchg_kmod=1`、`cvchg_nodes_ok=1`、`cvchg_kmod_err=`（空）、`cvchg_hooks=0000`、`lsmod` 显示 `cvchg 53248 0`；
   - `chg_mv=4267`、`chg_ma=-183`、`cells=2`（修复 `v2.1.0` 中 µV 未换算 mV 导致 WebUI 显示 `4209.00V×2S` 的问题）；
   - 热切换 `set cvchg_kmod_enable 0` 即刻 `rmmod cvchg`（`cvchg_kmod=0`、`lsmod` 为空），再切换 `set cvchg_kmod_enable 1` 即刻重新加载（7/7 kprobe 全命中）；
   - `stop` 退出自动执行 `cvchg_shutdown()` 卸载 `cvchg.ko`，三次加载/卸载循环 `dmesg` 零内核告警，设备零残留；
   - `dt ov=4600mV fv=4530mV ufcs_hw=4580mV auto_sp=4530mV pps_sp=4520mV fs_cap=4555mV ufcs_max=10900mA`，`plc=0(2)`。
   - 注：尚未进行插接高功率 UFCS/PPS 充电器的实机长周期满充温升曲线测试，开启后建议结合 `ctl.sh charge` 与 `ctl.sh log` 观察。

---

## 6. 安全审计与修复记录

独立代码审计共检出并修复 **5 项 P0、7 项 P1、7 项 P2** 问题（均已补入 [`tests/test_cvchg_regressions.py`](../tests/test_cvchg_regressions.py) 回归验证）：

- **P0 修复**：`cvchg_init()` 失败路径漏判辅助 kprobe 注册状态导致潜在 UAF；`rmmod` 与 sysfs `warm_hook_set` 竞态可能残留 50℃ 阈值（已加 `cvchg_exiting` 双锁保护与卸载清 `captured`）；`FAILSAFE` 锁存前补齐 `release_session(KeepChgDisable)` 立即释放电流/电压强控；非接管态（`PD(6)`/`drop_latched`）禁止激活 `warm_hook` 与 `shell_inject`；拔线与停用统一复用 `has_any_active_artifact()` 彻底清理钩子、壳温注入、协议禁用票与 `drop_count`。
- **P1 修复**：`warm_restore_all_locked()` 改为 `def_addr` 与 `nh_addr` 独立校验还原；`puc_rd_u64`/`puc_rd_u32` 改为单指令对齐 `READ_ONCE` 杜绝跨核撕裂读；AArch64 扫描器补齐函数边界截断、`movz` `0xFFE00000` 移位掩码、寄存器别名清理与偏移去重防溢出；`clear_kernel_hooks()` 补齐复位与反记账 `ladder_vbat`；`poll()` 修复亚毫秒忙等；速度型 PI 补齐 `th_rem_ma_ms` 余数累加；`verify_ko.py` 与 `build.py` 强化全间接目标 BTI 与自动校验。

---

## 7. 许可与致谢

- [`kmod/cvchg.c`](../kmod/cvchg.c) 源自 [`aapplle/op13-cvchg`](https://github.com/aapplle/op13-cvchg)（`GPL-2.0`，Copyright © 2025 aapplle），保持独立 `GPL-2.0` 内核模块源码，与 Linux 内核许可一致；FeatherTune 用户态守护进程仅通过标准 sysfs `/sys/module/cvchg/parameters/*` 与之交互。
- FeatherTune 用户态实现（`rust/cvchg.rs` 等）按 `GPL-3.0-only` 发布。
