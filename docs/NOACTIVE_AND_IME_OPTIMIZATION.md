# 一加 15（SM8850）输入法卡顿调度修复与 NoActive 省电配置优化报告

> **实测设备**：OnePlus 15（`PLK110` / ColorOS `17.0.2.301` / Android 17 / GKI Linux `6.12.69`）  
> **动态探测的 NoActive 工作区**：`/data/system/NoActive_gY12vPE0/`（`drwx------ system:system u:object_r:system_data_file:s0`，NoActive Pro `v400/core 320` + `LibNoActive v1.2` + `ReKernel-X v1.6`）  
> **活跃输入法**：`com.sohu.inputmethod.sogouoem/.SogouIME`（搜狗输入法 OEM，PID `9862` / UID `10391`，安装于 `/data/app` 用户态）

---

## 1. 输入法卡顿根因诊断与调度侧最小必要修复

### 1.1 实机取证定位的三大根因（`ftrace` + `schedstat` + `gfxinfo` 双证）

修复前对活跃输入法 `com.sohu.inputmethod.sogouoem`（PID `9862`）执行只读采样与真实打字基准，捕获到极端掉帧与长尾阻塞证据：
- 历史 `gfxinfo`：`Janky = 13/305 (4.26%)`、**`P99 = 400 ms`**、`High input latency = 259/305 (84.9%)`、`Slow UI thread = 11`。
- 历史 `schedstat`：主线程 `method.sogouoem (tid=9862, ni=-10)` 累计执行 `3.52 s`、**运行队列等待高达 `28.89 s`（均次等待 `2.46 ms`，为 `surfaceflinger` `37 µs` 的 `66×`）**；子线程 `ThreadProvider: (tid=11434, ni=10)` 执行 `33 ms`、等待 **`1,243 ms`（`37×`）**。
- 复现打字基准 `ftrace`（`7.30 s`）：抓获 **386 次** `R/R+ → swapper` 假空闲切换，以及输入法主线程在 `CPU 7` 上的一次 **`444.282 ms`** 完整滞留（`3823.197307: method.sogouoem (R+) ==> swapper/7`，直到 `3823.641589` 被 `OplusLooperPool` 唤醒 `CPU 7` 才恢复）。

**三条直接根因**：
1. **内核 `sched_ext` 假空闲滞留缺陷（`scx/scx_feather.bpf.c` `SCX_OPS_ENQ_LAST` + 缺空闲核唤醒）**：
   - `feather_ops.flags` 开启了 `SCX_OPS_ENQ_LAST`，单核仅剩当前任务且 4ms tick 耗尽片时，内核先 `balance_scx` 发现空队列切入 `swapper`，再 `put_prev_task_scx -> feather_enqueue` 把 `method.sogouoem` 投入 `FT_DSQ_CRIT`/`PERF`；因未调用 `scx_bpf_kick_cpu(..., SCX_KICK_IDLE)`，当任务在 `CPU 7` 上被切出且 `CPU0..5` 处于深睡时，形成高达 **444 ms** 的滞留卡顿。
2. **`scx_feather` 与中枢 `hub.rs` 未感知独立输入法进程（`ime_tgid` 盲区）**：
   - 打字时 `fg_tgid` 为宿主应用（如微信 `com.tencent.mm`），而输入法是独立的 `top-app` 进程（`adj=100`）；
   - `scx_feather.bpf.c` 将 `tgid != fg_tgid` 且 `nice >= 10`（`sprio >= 130`）的输入法工作线程（`ThreadProvider:`、`oplus.view.bg`）直接降入 `FT_TIER_BG`（`bg_cap=200` / `bg_mask=0-3`），诱发锁优先级反转；输入法主线程在候选词排版/长文本超 `2 ms` 时也会从 `FT_TIER_CRIT` 滑落至 `FT_TIER_FG`；`hub.rs` 仅采样宿主进程负载，对输入法打字负载失明。
3. **NoActive 与 Doze 对用户态 OEM 输入法无显式免冻/免深睡保护**：
   - `com.sohu.inputmethod.sogouoem` 位于 `/data/app`（非 `FLAG_SYSTEM`），原 `MasterConfig.json -> systemAppSet` 与 `FreezerConfig.json -> whiteUidSet` 均未收录该应用（且不在 Doze 白名单），在 `dozeType: "screenOff"` 与 `startLimit: true` 策略下存在息屏深睡或切换唤醒延迟风险。

### 1.2 最小必要修改清单与回滚方法

| 修改文件 | 修改字段 / 位置 | 原值 | 新值 | 修改目的 | 回滚方式 |
| --- | --- | --- | --- | --- | --- |
| `scx/scx_feather.h` | `struct ft_scx_cfg` | 25 字段（无 `ime_tgid`） | 末尾新增 `__ft_u32 ime_tgid`（26 字段，向后兼容） | 向 BPF 传递当前活跃输入法主进程 TGID | `git checkout v6.0.0 -- scx/ rust/` 并重编，或从备份恢复二进制 |
| `scx/scx_loader.c` | `cfg` 解析（`sscanf`） | `24..25` 字段 | `24..26` 字段（可选 `ime_tgid`，缺省 0） | 解析并热更新 `ime_tgid` 至 `cfg_map` | 同上 |
| `scx/scx_feather.bpf.c` | `feather_ops.flags` / `classify_task` / `feather_enqueue` | `SCX_OPS_KEEP_BUILTIN_IDLE \| SCX_OPS_ENQ_LAST`；无 `is_ime_app`；无 `SCX_KICK_IDLE`；统一 `100µs` 保护 | 移除 `SCX_OPS_ENQ_LAST`；`feather_enqueue` 新增 O(1) 目标簇 `SCX_KICK_IDLE`；`is_ime_app` 主/渲染/高优线程常驻 `CRIT`、交互/短突发 IPC 升 `CRIT`、低优子线程永不降 `BG`；交互期紧急 `CRIT` 抢占保护收紧至 `40µs` | 100% 根除 `R+ → swapper` 444ms 滞留与输入法子线程 `BG` 降档优先级反转 | 真机 1 命令回滚：`sh /data/adb/modules/feather_tune/service.sh stop && cp -f /data/adb/feather/backup_v600_pre_ime_fix/* /data/adb/modules/feather_tune/bin/ && sh /data/adb/modules/feather_tune/service.sh start` |
| `rust/scx.rs` | `find_ime_tgid()` / `build_cfg_line()` | 未探测 IME | 15s 缓存探测 `default_input_method` → PID，下发第 26 字段并在 `feather scx` 展示 | 实时向内核同步活跃输入法进程 | 同上 |
| `rust/hub.rs` | `sample_fg_load()` | 仅扫描 `fg_tgid` | 通过 `FdLru` 联合扫描 `fg_tgid` + `active_ime_tgid()` | 打字期间中枢准确感知输入法负载，不误降 `T0_ECO` | 同上 |
| `/data/system/NoActive_gY12vPE0/config/MasterConfig.json` | `systemAppSet` | `[]` | 加入 `"com.sohu.inputmethod.sogouoem"` 等 7 个用户态系统级关键应用 | 彻底豁免冻结、`startLimit` 与 `screenOff` 深度睡眠 | `sh /data/adb/modules/feather_tune/bin/noactive_sync.sh restore` |
| `/data/system/NoActive_gY12vPE0/config/FreezerConfig.json` | `whiteUidSet` | `[10393, 10405]` | 新增 `10391`（搜狗输入法）等 16 项关键白名单 UID | 运行期双重免冻兜底 | 同上 |

### 1.3 修复前后一加 15 实机输入法验证对比（设置搜索框：切换弹出 + 3 轮连续高频打字与候选词选择 + 84 字符长文本 + 连续退格）

| 指标（`com.sohu.inputmethod.sogouoem`, PID `9862`） | 修复前（原 `v6.0.0`） | **修复后（实机复测）** | 变化幅度 |
| --- | :---: | :---: | :---: |
| **`ftrace` 全局 `R/R+ → swapper` 异常次数** | `386` 次 | **`0` 次** | **`-100%`（彻底清零）** |
| **`ftrace` 输入法主线程最大排队滞留** | **`444.282 ms`** | **`2.323 ms`** | **`-99.5%`（快 `191×`）** |
| **主线程 `schedstat` 等待 / 执行耗时比** | `447.38 ms / 119.5 ms` (**`3.74×`**) | **`15.27 ms / 599.5 ms` (`0.025×`)** | **等待占比降 `-99.3%`（`147×`）** |
| **主线程平均单次唤醒等待** | **`1,331 µs`** | **`16.2 µs`** | **`-98.8%`（快 `82×`）** |
| **`ThreadProvider:` (`ni=10`) 等待 / 执行比** | `7.84 ms / 3.36 ms` (`2.33×`) | **`5.21 ms / 38.22 ms` (`0.136×`)** | **降 `-94.2%`（消除 `BG` 反转）** |
| **`binder:9862_3` IPC 等待 / 执行比** | `2.21 ms / 2.17 ms` (`1.02×`) | **`0.38 ms / 11.62 ms` (`0.033×`)** | **降 `-96.8%`** |
| **`gfxinfo` 掉帧率 / `P90` / `P95` / `P99`** | `6.25%` / `12ms` / **`48ms`** / **`48ms`**（历史 `400ms`） | **`2.79%` / `7ms` / `10ms` / `34ms`**（179 帧） | **P95 `-79%`，P90 `-42%`，掉帧 `-55%`** |
| **`Hub` 负载识别与饥饿护栏误触** | `fg=3%`（盲区），`guard_hits=10` | **`fg=27% crit_max=12%`，`guard_hits=0`** | 零饥饿报警 |

---

## 2. 全量已装应用扫描与冻结策略评估（共 120 用户应用 + 427 系统应用）

> 严格遵守稳定性红线：**系统应用（`pm list packages -s`，共 427 个）0 项写入 `userAppSet`**；所有写入 `userAppSet` 的 **83 个应用均为真实已装纯用户应用（`pm list packages -3`）**，并经脚本与 `verify_json.py` 程序化 100% 校验无交集、无缺失。

### 2.1 已纳入 `MasterConfig.json -> userAppSet` 的 83 个纯用户应用（高省电收益、不影响核心功能）

| 分类 | 数量 | 包名与用途说明 | 后台特征 | 冻结必要性与影响评估 |
| --- | :---: | --- | --- | --- |
| **OEM 可卸载非关键用户应用**（`/data/app`, `-3`，因带 OEM 签名原会被 NoActive 忽略） | 15 | `com.heytap.themestore`(主题商店)、`com.nearme.gamecenter`(游戏中心)、`com.oneplus.member`(一加会员)、`com.oppo.store`(OPPO商城)、`com.coloros.weather2`(天气UI；系统服务 `weather.service` 保留)、`com.coloros.note`(便签)、`com.coloros.filemanager`(文件管理)、`com.coloros.calculator`(计算器)、`com.coloros.compass2`(指南针)、`com.coloros.ocrscanner`(扫一扫)、`andes.oplus.documentsreader`(文档阅读器)、`com.oplus.consumerIRApp`(红外遥控)、`com.oplus.phonemanagerlite`(管家精简)、`com.oplus.riderMode`(骑行模式)、`com.redteamobile.roaming`(国际漫游) | 主题/游戏中心/商城/会员常驻营销推送与闹钟唤醒 | **高**：补齐 NoActive 默认漏冻的 OEM 营销应用；打开即瞬时解冻，不影响任何系统服务 |
| **智能家居与物联网** | 2 | `com.xiaomi.smarthome`(米家)、`com.midea.ai.appliances`(美的美居) | 后台心跳长连与局域网发现 | **高**：按需控制家电时解冻即可，无日常常驻必要 |
| **电商、外卖、物流与本地生活** | 10 | `com.taobao.taobao`(淘宝)、`com.taobao.idlefish`(闲鱼)、`com.jingdong.app.mall`(京东)、`com.jd.jrapp`(京东金融)、`com.xunmeng.pinduoduo`(拼多多)、`com.sankuai.meituan`(美团)、`com.hupu.shihuo`(识货)、`com.xiaomi.shop`(小米商城)、`com.fcbox.hiveconsumer`(丰巢)、`com.sf.activity`(顺丰速运) | 高频后台保活、唤醒与广告 SDK | **极高**：省电收益最大的一类应用；收货通知走厂商/FCM 推送 |
| **金融、银行、加密与运营商** | 9 | `com.eg.android.AlipayGphone`(支付宝)、`com.unionpay`(云闪付；底层 NFC `tsmservice` 已独立保护)、`com.android.bankabc`(农行)、`com.nbbank`(宁波银行)、`cn.com.hsbc.hsbcchina`(汇丰中国)、`com.binance.dev`(Binance)、`io.gramwallet.app`(MyTonWallet)、`com.ct.client`(电信)、`com.sinovatech.unicom.ui`(联通) | 安全 SDK 轮询与后台推送服务 | **高**：支付/查账切回前台立即解冻；支付宝置于 `medium_mem` 减少冷启 |
| **影音、阅读、社区与游戏** | 18 | `tv.danmaku.bili`(B站，已配 `playUidSet`)、`com.tencent.qqmusic`(QQ音乐，已配 `playUidSet`)、`com.phoenix.read`(番茄/阅读，实测 3 进程占 **1,860 MB**)、`xyz.kejiyu.hongguo`(红果短剧)、`com.ss.android.ugc.livelite`(抖音极速/火山)、`com.google.android.youtube`(YouTube)、`com.coolapk.market`(酷安)、`com.xmcy.hykb`(好游快爆)、`net.afdian.afdian`(爱发电)、`com.valvesoftware.android.steam.community`(Steam)、`com.github.android`(GitHub)、`com.tencent.tmgp.sgame`(王者)、`com.tencent.tmgp.pubgmhd`(和平精英)、`com.tencent.tmgp.dfm`(三角洲行动)、`com.tencent.tmgp.supercell.clashofclans`(部落冲突)、`com.bilibili.nslg`(三国谋定天下)、`com.happyelements.AndroidAnimal`(开心消消乐)、`com.rovio.angrybirdstransformers`(小鸟变形金刚) | 视频/阅读/游戏后台进程多、内存占用大、推送频繁 | **极高**：音视频类配合 `playUidSet` 播放期免冻、暂停 10s 后冻结；游戏类后台零价值 |
| **出行、政务、办公、浏览器与网盘工具** | 29 | `com.autonavi.minimap`(高德地图，导航定位期免冻+配 `ongoingUidSet`)、`com.sdu.didi.psnger`(滴滴)、`com.MobileTicket`(12306)、`com.tmri.app.main`(交管12123)、`com.handsgo.jiakao.android`(驾考宝典)、`com.neusoft.smartcity.henan`(豫事办)、`cn.cyberIdentity.certification`(国家网证)、`cn.wps.moffice_eng`(WPS)、`com.google.android.apps.docs.editors.docs`(Docs)、`com.google.android.apps.translate`(Google翻译)、`com.google.android.apps.bard`(Gemini)、`com.google.android.apps.subscriptions.red`(Google One)、`com.google.android.googlequicksearchbox`(Google搜索)、`com.android.chrome`(Chrome)、`com.microsoft.emmx`(Edge)、`com.quark.browser`(夸克)、`com.UCMobile`(UC)、`com.chinamobile.mcloud`(移动云盘，配 `netTransUidSet`)、`com.mfcloudcalculate.networkdisk`(云算网盘，配 `netTransUidSet`)、`com.xunlei.downloadprovider`(迅雷，配 `netTransUidSet`)、`bin.mt.plus.canary`(MT管理器，配 `netTransUidSet`)、`com.futuremark.dmandroid.application`(3DMark)、`com.idaodan.clean.master`(清理工具)、`com.itos.coui.demo`(COUI Demo)、`com.rcmiku.payload.dumper.compose`(Payload Dumper)、`com.roogoo.wap`、`com.scdetector.app`、`flar2.devcheck`(DevCheck)、`io.github.qwq233.keyattestation` | 浏览器多渲染进程、网盘后台同步、工具偶发自启 | **中-高**：传输类配 `netTransUidSet`（≥32/64KB/s 免冻，停传 2s 后冻结），兼顾不中断传输与深度省电 |

### 2.2 明确未冻结（受保护）的 37 个用户应用及原因

| 类别 | 包名（UID） | 保护策略与未冻结原因 |
| --- | --- | --- |
| **关键输入法** | `com.sohu.inputmethod.sogouoem` (`10391`) | 加入 `systemAppSet` + `whiteUidSet` + `highPriorityUidSet`：防止弹出/息屏深睡卡顿 |
| **闹钟、日历、NFC、耳机与翻译** | `com.coloros.alarmclock` (`10355`)、`com.coloros.calendar` (`10360`)、`com.finshell.wallet` (`10362`)、`com.oplus.melody` (`10365`)、`com.unionpay.tsmservice` (`10381`)、`com.coloros.translate` (`10378`)、`com.coloros.backuprestore` (`10354`)、`com.coloros.shortcuts` (`10384`)、`com.coloros.soundrecorder` (`10370`) | 加入 `systemAppSet` / `whiteUidSet`：防漏闹钟、息屏 NFC 刷卡失效、蓝牙耳机弹窗失灵与系统通知监听中断 |
| **即时通讯与邮件推送** | `com.tencent.mm` (`10423`, 微信)、`com.tencent.mobileqq` (`10422`, QQ)、`xyz.nextalone.nagram` (`10404`, Nagram)、`com.google.android.gm` (`10434`)、`com.android.email` (`10373`)、`com.netease.mail` (`10356`) | 不入 `userAppSet`；IM 走 `packetUidSet`（ReKernel-X 网络解冻）+ `autoStartUidSet` + `highPriorityUidSet`，邮件走 `autoStartUidSet` + 全局 FCM，兼顾秒收消息与极低待机耗电 |
| **VPN / 网络代理 / 加速器** | `com.kit.YLNDK2` (`10393`)、`com.appshub.bettbox` (`10401`)、`com.etalien.booster` (`10472`)、`com.woapp.hebei` (`10463`)、`com.arashivision.insta360akiko` (`10467`) | 均声明 `android.net.VpnService`（前 3 项已入 `whiteUidSet`），防断网与路由异常 |
| **蓝牙穿戴、健康与散热外设** | `com.heytap.health` (`10368`)、`com.mi.health` (`10446`)、`com.xiaomi.hm.health` (`10427`)、`com.cooler.control` (`10477`) | 加入 `whiteUidSet`：维持手表/手环蓝牙断连重连、来电提醒与散热背夹温控 |
| **2FA 身份验证与远程协助** | `com.azure.authenticator` (`10456`)、`com.google.android.apps.authenticator2` (`10394`)、`com.google.android.apps.credentialmanager` (`10398`)、`com.oray.sunlogin` (`10451`) | 2FA 认证推送入 `autoStartUidSet`；向日葵（`AccessibilityService`）配 `ongoingUidSet` |
| **Root / Xposed / 墓碑 / 调试核心** | `cn.myflv.noactive` (`10389`)、`com.omarea.vtools` (`10405`)、`org.rouyashiki.yukisu` (`10367`)、`org.frknkrc44.hma_oss` (`10482`)、`com.op.lspdoze` (`10415`)、`io.github.a13e300.fusefixer` (`10366`)、`rp.rkp` (`10397`)、`com.happymax.fcmpushviewer` (`10402`) | `skipXposed=true` + `whiteUidSet` 保护管理器与核心框架，防 Root/WebUI 挂死 |

### 2.3 疑似高后台系统应用候选说明（仅记录评估，**严格不写入冻结配置**）

以下均为 `pm list packages -s`（含 `FLAG_SYSTEM`）的系统应用，遵守稳定性红线 **未写入 `userAppSet`**：
- `com.heytap.htms`（欢太核心/多进程服务，实测常驻 **5 进程 / 779 MB**）：系 OPPO 账号/云/服务总线，冻结易导致主题/云同步/应用商店异常；仅建议在系统设置关闭非必要云服务。
- `com.coloros.assistantscreen`（负一屏/Breeno 速览，实测 **3 进程 / 718 MB**）：与桌面 `com.android.launcher` 强耦合，冻结会导致负一屏卡顿或桌面 ANR；建议在桌面设置直接关闭负一屏。
- `com.nearme.instant.platform` + `com.nearme.instant.card`（快应用引擎，**3 进程 / 489 MB**）与 `com.opos.ads`（商业广告组件，**1 进程 / 134 MB**）：后台较活跃，但属系统签名应用；建议通过系统设置关闭广告推荐与快应用服务，而非强行冻结。
- `com.heytap.market`（软件商店，实测有后台唤醒闹钟）、`com.heytap.browser`（系统浏览器）、`com.heytap.pictorial`（乐划锁屏）：属系统应用，严禁写入冻结配置，建议在应用设置中关闭通知与自动更新即可。
- `com.oplus.metis`（79 个待定闹钟）、`com.oplus.deepthinker`（场景感知）、`com.oplus.athena`、`com.heytap.mcs`（系统推送通道）、`com.google.android.gms`（GMS）：核心框架/推送基础组件，绝不可冻结。

---

## 3. NoActive 配置变更、权限审计与模块内置释放脚本

### 3.1 配置文件变更汇总（备份路径：`/data/system/NoActive_gY12vPE0/config/backup_feathertune_20261231_175054/`）

| 文件 | 变更字段 | 原值 → 新值 | 目的与影响 |
| --- | --- | --- | --- |
| `MasterConfig.json` | `backgroundOptimize` | `false → true` | 启用 NoActive `oom_adj` 600–999 分层后台优先级，配合 `MemConfig.json` 优先保活微信/QQ/输入法 |
| `MasterConfig.json` | `skipLockedApp` | `false → true` | ColorOS 官方支持：跳过冻结用户在最近任务中显式上锁的应用 |
| `MasterConfig.json` | `commandInject` | `false → true` | 注入 `pm freezer query/temporaryThaw` 便于实时排查状态 |
| `MasterConfig.json` | `systemAppSet` | `[] → 7 项` | 保护用户态输入法、闹钟、日历、NFC 钱包/银联 TSM、蓝牙耳机、系统翻译 |
| `MasterConfig.json` | `userAppSet` | `[] → 83 项` | 精准覆盖 15 项 OEM 非关键用户应用 + 68 项高后台三方用户应用（**零系统应用**） |
| `MasterConfig.json` | 其余字段 | 全部保留（`dozeType="screenOff"`, `freezeBinder=false`, `memoryOptimize=false`, `netLink=0`, `skipXposed=true`, `startLimit=true`） | 保持 ReKernel-X 自动检测与保守安全边界（不冒进开 `freezeBinder`/`memoryOptimize`） |
| `FreezerConfig.json` | 6 组 UID 集合 | 保留原有 `10423/10405/10393`，按功能细化 `white(18)`、`packet(3)`、`autoStart(10)`、`play(2)`、`netTrans(4)`、`ongoing(2)` | 音乐/下载/导航/IM 精准免误冻，其余场景迅速 V2 冻结省电 |
| `MemConfig.json` | `high(7)/med(8)/low(33)` | 全空 → 分层互斥 UID | 配合 `backgroundOptimize=true` 实现高优保活、低优优先回收 |
| `BaseConfig.json` / `AdvanceConfig.json` | — | 原样保留 | 不覆盖无关配置 |

### 3.2 模块化安装脚本（[`module/bin/noactive_sync.sh`](../module/bin/noactive_sync.sh) + [`module/etc/noactive_policy.conf`](../module/etc/noactive_policy.conf)）

- **自动环境探测**：模块安装（[`module/customize.sh`](../module/customize.sh)）或命令行（`sh /data/adb/modules/feather_tune/bin/ctl.sh noactive apply`）时，动态扫描 `/data/system/NoActive_????????/config/MasterConfig.json`；**未安装 NoActive 的设备直接跳过并退出 0，不建任何目录**。
- **跨设备自适应与零误冻**：实时读取目标机 `pm list packages -3 -U`、`pm list packages -s`、`default_input_method`，只写入本机真实存在的用户应用与 UID，保留原有未知 JSON 键与用户条目。
- **权限与 SELinux 严格保全**：所有写入均经语法校验后原子替换，精确维持 `chown 1000:1000`（`system:system`）、`chmod 0600`（`-rw-------`）与 `u:object_r:system_data_file:s0`；随时可执行 `sh /data/adb/modules/feather_tune/bin/ctl.sh noactive restore` 一键还原备份。
