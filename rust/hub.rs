// ============================================================================
//  hub.rs —— 通信与动态负载调度决策中枢（v6.0 零硬限频架构）
//
//  职责边界（严禁写 scaling_max_freq / scaling_min_freq）：
//    1. 实时感知：汇聚前台应用/场景、触控/启动窗口、FdLru 零重开采样得到的前台总负载
//       与关键线程（Render/UI/SurfaceFlinger/Game/Audio）占空比、以及 scx_feather
//       内核反馈的关键线程饥饿速率（starve_rate）与壳温热裕量；
//    2. 流畅硬标准守卫：只要发生触控、启动、关键线程高载或 starve_rate 越线，0ms 即时
//       升档并触发弹性保帧；连续高饥饿自动解除一切软收紧进入 T3_BURST 保护 8s；
//    3. 甜点能效状态机（SM8850 实测四档软目标）：
//         - T0_ECO      : 极轻载/静态/省电（P0 ~1.44G / P6 ~1.50G，息屏封停 P6）
//         - T1_LIGHT    : 日常轻载浏览/视频（P0 ~2.11G / P6 ~2.23G）
//         - T2_BALANCED : 交互滑动/中载并发（P0 ~2.50G~3.63G / P6 ~2.67G~3.65G 避悬崖）
//         - T3_BURST    : 冷启动/重载/游戏/饥饿自愈（双簇软目标全放开）
//       升档 0ms 瞬时响应，降档需满足 2000ms 持续稳定低载与零饥饿并逐级回落，杜绝乒乓抖动。
// ============================================================================
use std::fs;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::state::st;
use crate::topo;
use crate::util::*;

/// 降档防抖迟滞窗口（ms）：需连续稳定低载且零饥饿才允许逐级降 1 档
const DOWN_HOLD_MS: u64 = 2000;
/// 连续严重饥饿告警触发强制流畅护栏解除收紧的持续时间（ms）
const GUARD_OVERRIDE_MS: u64 = 8000;
/// 前台线程采样周期（ms）：与 1s housekeeping 对齐，FdLru 零重开低开销
const SAMPLE_MIN_MS: u64 = 850;
/// 每次最多扫描前台进程内前 64 个活跃线程
const MAX_FG_THREADS: usize = 64;

/// 四级动态甜点档位（升序对应更高性能与更高软目标）
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HubTier {
    Eco = 0,      // T0_ECO      (P0 ~1.44G / P6 ~1.50G)
    Light = 1,    // T1_LIGHT    (P0 ~2.11G / P6 ~2.23G)
    Balanced = 2, // T2_BALANCED (P0 ~2.50G~3.63G / P6 ~2.67G~3.65G)
    Burst = 3,    // T3_BURST    (双簇 100% 全释放)
}

impl HubTier {
    pub fn name(self) -> &'static str {
        match self {
            HubTier::Eco => "T0_ECO",
            HubTier::Light => "T1_LIGHT",
            HubTier::Balanced => "T2_BALANCED",
            HubTier::Burst => "T3_BURST",
        }
    }

    fn step_down(self) -> Self {
        match self {
            HubTier::Burst => HubTier::Balanced,
            HubTier::Balanced => HubTier::Light,
            HubTier::Light => HubTier::Eco,
            HubTier::Eco => HubTier::Eco,
        }
    }
}

/// 中枢输出的动态调度决策（供 scx_feather 软甜点调频与非 SCX cgroup 回退路径消费）
#[derive(Clone, Debug)]
pub struct HubDecision {
    pub tier: HubTier,
    pub reason: String,
    /// 软甜点目标占比（0..1024，直接下发给 scx_bpf_cpuperf_set 软限，绝不写 scaling_max_freq）
    pub perf_soft_cap: u32,
    pub prime_soft_cap: u32,
    pub bg_cap: u32,
    pub touch_floor: u32,
    pub launch_floor: u32,
    pub util_margin_pct: u32,
    pub prime_thresh: u32,
    /// 是否处于流畅度护栏放行态（CRIT/交互优先保帧）
    pub guard_active: bool,
    /// 展示用软目标百分比 (perf_pct, prime_pct)
    pub soft_pct: (i32, i32),
}

impl Default for HubDecision {
    fn default() -> Self {
        Self {
            tier: HubTier::Balanced,
            reason: "init".into(),
            perf_soft_cap: 1024,
            prime_soft_cap: 810,
            bg_cap: 230,
            touch_floor: 420,
            launch_floor: 860,
            util_margin_pct: 116,
            prime_thresh: 680,
            guard_active: false,
            soft_pct: (100, 79),
        }
    }
}

pub struct HubState {
    pub tier: HubTier,
    pub cand_down_since: Option<Instant>,
    pub guard_until: Option<Instant>,
    pub guard_hits: u64,
    pub consec_starve: u32,
    pub fg_load_pct: u32,      // 前台进程总 CPU 负载 %（单核=100，多核可 >100）
    pub crit_max_pct: u32,     // 前台关键线程最高单线程占空比 %（0..100）
    pub heavy_threads: u32,    // 占空比 >= 45% 的重线程数
    pub starve_rate: u32,      // 每秒 BPF CRIT 饥饿事件数
    pub crit_rate: u32,        // 每秒 BPF CRIT 分发数
    pub last_tgid: i64,
    pub last_sample: Option<Instant>,
    pub prev_tid_ticks: HashMap<i64, u64>,
    pub last_scx_sample: Option<Instant>,
    pub prev_starve_cnt: u64,
    pub prev_crit_cnt: u64,
    pub decision: HubDecision,
    fd_lru: FdLru,
}

impl HubState {
    pub fn fresh() -> Self {
        Self {
            tier: HubTier::Balanced,
            cand_down_since: None,
            guard_until: None,
            guard_hits: 0,
            consec_starve: 0,
            fg_load_pct: 0,
            crit_max_pct: 0,
            heavy_threads: 0,
            starve_rate: 0,
            crit_rate: 0,
            last_tgid: -1,
            last_sample: None,
            prev_tid_ticks: HashMap::new(),
            last_scx_sample: None,
            prev_starve_cnt: 0,
            prev_crit_cnt: 0,
            decision: HubDecision::default(),
            fd_lru: FdLru::new(140),
        }
    }
}

fn is_crit_thread_comm(comm: &str) -> bool {
    comm.starts_with("Render")
        || comm.starts_with("hwui")
        || comm.starts_with("Choreo")
        || comm.starts_with("UI")
        || comm.starts_with("Unity")
        || comm.starts_with("GameT")
        || comm.starts_with("RHI")
        || comm.starts_with("Audio")
        || comm.starts_with("AAudio")
        || comm.starts_with("CrRenderer")
        || comm == "main"
}

/// 解析 `/proc/<pid>/task/<tid>/stat` 得到 (comm, utime + stime ticks)
fn parse_task_stat(line: &str) -> Option<(&str, u64)> {
    let lp = line.find('(')?;
    let rp = line.rfind(')')?;
    if rp <= lp {
        return None;
    }
    let comm = &line[lp + 1..rp];
    let rest = line[rp + 1..].trim_start();
    // rest 字段从 state(索引 0) 开始：utime=11, stime=12
    let mut it = rest.split_whitespace();
    let utime: u64 = it.nth(11)?.parse().ok()?;
    let stime: u64 = it.next()?.parse().ok()?;
    Some((comm, utime.saturating_add(stime)))
}

/// 使用 FdLru 零重开采样当前前台进程的线程负载与关键线程压力
pub fn sample_fg_load(now: Instant, tgid: i64) {
    if st().c.hub_dynamic == 0 || tgid <= 0 {
        if st().hub.last_tgid != -1 {
            st().hub.last_tgid = -1;
            st().hub.prev_tid_ticks.clear();
            st().hub.fd_lru.close_all();
        }
        st().hub.fg_load_pct = 0;
        st().hub.crit_max_pct = 0;
        st().hub.heavy_threads = 0;
        return;
    }
    if tgid != st().hub.last_tgid {
        st().hub.last_tgid = tgid;
        st().hub.prev_tid_ticks.clear();
        st().hub.fd_lru.close_all();
        st().hub.last_sample = None;
    }
    let dt_ms = st()
        .hub
        .last_sample
        .map(|t| now.duration_since(t).as_millis() as u64)
        .unwrap_or(0);
    if st().hub.last_sample.is_some() && dt_ms < SAMPLE_MIN_MS {
        return;
    }

    let proc_root = st().p.proc_.clone();
    let ime_tgid = crate::scx::active_ime_tgid();
    let mut cur_ticks: HashMap<i64, u64> = HashMap::with_capacity(48);
    let mut total_delta: u64 = 0;
    let mut max_crit_delta: u64 = 0;
    let mut heavy_n: u32 = 0;
    // Android USER_HZ = 100 (10ms / tick)
    let window_ticks = ((dt_ms as f64) / 10.0).max(1.0);
    let have_prev = st().hub.last_sample.is_some() && dt_ms >= SAMPLE_MIN_MS;

    let targets: [(i64, usize); 2] = [(tgid, MAX_FG_THREADS), (if ime_tgid > 0 && ime_tgid != tgid { ime_tgid } else { 0 }, 32)];
    let mut any_dir = false;
    for (target_pid, limit) in targets {
        if target_pid <= 0 {
            continue;
        }
        let task_dir = format!("{}/{}/task", proc_root, target_pid);
        let Ok(rd) = fs::read_dir(&task_dir) else { continue };
        any_dir = true;
        let mut scanned = 0usize;
        for entry in rd.flatten() {
            if scanned >= limit {
                break;
            }
            let Ok(tid) = entry.file_name().to_string_lossy().parse::<i64>() else { continue };
            scanned += 1;
            let sp = format!("{}/{}/stat", task_dir, tid);
            let Some(line) = st().hub.fd_lru.read_line(&sp, 512) else { continue };
            let Some((comm, ticks)) = parse_task_stat(&line) else { continue };
            cur_ticks.insert(tid, ticks);
            if have_prev {
                if let Some(&prev) = st().hub.prev_tid_ticks.get(&tid) {
                    let d = ticks.saturating_sub(prev);
                    total_delta = total_delta.saturating_add(d);
                    let pct = ((d as f64) * 100.0 / window_ticks) as u32;
                    if pct >= 45 {
                        heavy_n += 1;
                    }
                    if (tid == target_pid || is_crit_thread_comm(comm)) && d > max_crit_delta {
                        max_crit_delta = d;
                    }
                }
            }
        }
    }
    if !any_dir {
        st().hub.fg_load_pct = 0;
        st().hub.crit_max_pct = 0;
        st().hub.heavy_threads = 0;
        return;
    }

    st().hub.prev_tid_ticks = cur_ticks;
    st().hub.last_sample = Some(now);
    if have_prev {
        let fg_pct = (((total_delta as f64) * 100.0 / window_ticks) as u32).min(800);
        let crit_pct = (((max_crit_delta as f64) * 100.0 / window_ticks) as u32).min(100);
        // 轻度 EWMA 平滑防止单拍毛刺，但升载立即跟进不延迟
        st().hub.fg_load_pct = if fg_pct > st().hub.fg_load_pct {
            fg_pct
        } else {
            (st().hub.fg_load_pct + fg_pct) / 2
        };
        st().hub.crit_max_pct = if crit_pct > st().hub.crit_max_pct {
            crit_pct
        } else {
            (st().hub.crit_max_pct + crit_pct) / 2
        };
        st().hub.heavy_threads = heavy_n;
    }
}

/// 消费 scx_feather BPF 统计，计算每秒关键线程饥饿速率与活跃度（内核 <-> 中枢双向闭环）
pub fn ingest_scx_feedback(now: Instant, starve_cnt: u64, crit_cnt: u64) {
    let dt_ms = st()
        .hub
        .last_scx_sample
        .map(|t| now.duration_since(t).as_millis() as u64)
        .unwrap_or(0);
    if st().hub.last_scx_sample.is_none() || starve_cnt < st().hub.prev_starve_cnt {
        st().hub.prev_starve_cnt = starve_cnt;
        st().hub.prev_crit_cnt = crit_cnt;
        st().hub.last_scx_sample = Some(now);
        st().hub.starve_rate = 0;
        st().hub.crit_rate = 0;
        return;
    }
    if dt_ms < 400 {
        return;
    }
    let ds = starve_cnt.saturating_sub(st().hub.prev_starve_cnt);
    let dc = crit_cnt.saturating_sub(st().hub.prev_crit_cnt);
    let s_rate = ((ds * 1000) / dt_ms.max(1)).min(10_000) as u32;
    let c_rate = ((dc * 1000) / dt_ms.max(1)).min(100_000) as u32;
    st().hub.prev_starve_cnt = starve_cnt;
    st().hub.prev_crit_cnt = crit_cnt;
    st().hub.last_scx_sample = Some(now);
    st().hub.starve_rate = s_rate;
    st().hub.crit_rate = c_rate;

    let crit_r = st().hub.crit_rate.max(1);
    let severe_starve = s_rate >= 60 || (s_rate >= 25 && (s_rate * 100 / crit_r) >= 12);
    if st().c.hub_starve_guard != 0 && severe_starve {
        st().hub.consec_starve = st().hub.consec_starve.saturating_add(1);
        if st().hub.consec_starve >= 3 {
            let until = now + Duration::from_millis(GUARD_OVERRIDE_MS);
            let newly = st().hub.guard_until.map(|t| now >= t).unwrap_or(true);
            st().hub.guard_until = Some(until);
            if newly {
                st().hub.guard_hits = st().hub.guard_hits.saturating_add(1);
                logmsg(&format!(
                    "hub: 流畅护栏触发（starve={}/s 占 CRIT {}% 连续 {} 拍），临时全放开 T3_BURST {}s 保帧",
                    s_rate,
                    (s_rate * 100 / crit_r).min(100),
                    st().hub.consec_starve,
                    GUARD_OVERRIDE_MS / 1000
                ));
            }
        }
    } else if s_rate < 12 {
        st().hub.consec_starve = 0;
    }
}

/// 综合场景、交互、前台负载、BPF 饥饿反馈与热裕量，输出当前最优动态调度决策（纯函数内核 + 迟滞状态机）
pub fn evaluate(now: Instant, headroom_pct: i32) -> HubDecision {
    let cur = st().rt.cur.clone();
    let iv = st().c.intensity.clamp(0, 100);
    let launching = st().rt.burst_until.map(|t| now < t).unwrap_or(false);
    let interactive = st().rt.interactive || launching;
    let batt = st().rt.last_batt;
    let bstat = st().rt.last_status.clone();
    let low_batt = batt > 0 && batt <= 20 && bstat != "Charging" && bstat != "Full";
    let dynamic_on = st().c.hub_dynamic != 0;
    let guard_on = st().c.hub_starve_guard != 0;
    let guard_override = guard_on && st().hub.guard_until.map(|t| now < t).unwrap_or(false);

    let fg_load = st().hub.fg_load_pct;
    let crit_load = st().hub.crit_max_pct;
    let heavy_n = st().hub.heavy_threads;
    let starve_r = st().hub.starve_rate;
    let crit_r = st().hub.crit_rate.max(1);
    let starve_pct = (starve_r * 100) / crit_r;
    let starve_high = guard_on && (starve_r >= 50 || (starve_r >= 25 && starve_pct >= 12));
    let starve_mod = guard_on && (starve_r >= 15 && starve_pct >= 8);

    // ---- 1. 计算即时目标档位与原因 ----
    let (want_tier, reason): (HubTier, &str) = match cur.as_str() {
        "off" | "camera" => (HubTier::Balanced, "yield_or_off"),
        "sleep" => (HubTier::Eco, "screen_off"),
        "perf" => (HubTier::Burst, "mode_perf"),
        "game" => (HubTier::Burst, "mode_game"),
        "battery" => {
            if launching {
                (HubTier::Balanced, "battery_launch")
            } else if guard_override || starve_high {
                (HubTier::Balanced, "battery_starve_guard")
            } else if interactive || (dynamic_on && (crit_load >= 40 || fg_load >= 65)) {
                (HubTier::Light, "battery_active")
            } else {
                (HubTier::Eco, "battery_eco")
            }
        }
        "custom" => {
            let (ap, apr) = if st().rt.app_idx >= 0 {
                st().apps.get(st().rt.app_idx as usize).map(|a| (a.perf, a.prime)).unwrap_or((100, 100))
            } else {
                (100, 100)
            };
            let t = if ap >= 90 || apr >= 90 {
                HubTier::Burst
            } else if ap >= 68 {
                HubTier::Balanced
            } else if ap >= 52 {
                HubTier::Light
            } else {
                HubTier::Eco
            };
            (t, "app_custom")
        }
        _ => {
            // daily 主场景（SM8850 动态负载决策核心）
            if launching {
                (HubTier::Burst, "launch_burst")
            } else if guard_override {
                (HubTier::Burst, "starve_guard_override")
            } else if starve_high {
                (HubTier::Burst, "starve_instant_boost")
            } else if dynamic_on && (fg_load >= 180 || heavy_n >= 3) {
                (HubTier::Burst, "fg_heavy_multithread")
            } else if interactive {
                (HubTier::Balanced, "touch_interactive")
            } else if starve_mod {
                (HubTier::Balanced, "starve_recover")
            } else if dynamic_on && (crit_load >= 40 || fg_load >= 60 || heavy_n >= 1) {
                (HubTier::Balanced, "fg_active_load")
            } else if low_batt {
                (HubTier::Eco, "low_battery_eco")
            } else if dynamic_on && fg_load >= 15 {
                (HubTier::Light, "fg_light_activity")
            } else {
                (HubTier::Eco, "idle_settled")
            }
        }
    };

    // ---- 2. 非对称迟滞状态机：升档 0ms 即时响应，降档需 2000ms 持续稳定并逐级回落 ----
    let prev_tier = st().hub.tier;
    let instant_drop = matches!(cur.as_str(), "sleep" | "off" | "camera" | "custom");
    let final_tier = if want_tier >= prev_tier || instant_drop {
        st().hub.cand_down_since = None;
        want_tier
    } else {
        let since = *st().hub.cand_down_since.get_or_insert(now);
        if now.duration_since(since) >= Duration::from_millis(DOWN_HOLD_MS) {
            let next_t = prev_tier.step_down().max(want_tier);
            st().hub.cand_down_since = if next_t > want_tier { Some(now) } else { None };
            next_t
        } else {
            prev_tier
        }
    };
    st().hub.tier = final_tier;

    // ---- 3. 映射 SM8850 实测四档软甜点参数（绝不写 scaling_max_freq！）----
    // intensity 50 为基准，0..100 仅对非满速软上限施加 ±14% 温和偏移
    let shift_pct = |base: i32| -> i32 {
        (base + (50 - iv) * 7 / 25).clamp(32, 100)
    };
    let to_cap = |pct: i32| -> u32 {
        if pct <= 0 {
            0
        } else if pct >= 100 {
            1024
        } else {
            ((pct as u32) * 1024) / 100
        }
    };

    let (mut perf_pct, mut prime_pct, mut bg_cap, touch_floor, launch_floor, util_margin_pct) =
        if cur == "custom" {
            let (ap, apr) = if st().rt.app_idx >= 0 {
                st().apps.get(st().rt.app_idx as usize).map(|a| (a.perf, a.prime)).unwrap_or((100, 100))
            } else {
                (100, 100)
            };
            (ap, apr, 260u32, 440u32, 820u32, 118u32)
        } else if cur == "sleep" {
            // 熄屏：性能簇守低频极省电段，彻底封停超大核
            (shift_pct(42), 0, 190u32, 0u32, 0u32, 106u32)
        } else {
            match final_tier {
                // T0_ECO: SM8850 低频极省电甜点 (P0 ~1.67G / P6 ~1.50G)，持续重载由 BPF 弹性直通突破
                HubTier::Eco => (shift_pct(46), shift_pct(33), 200u32, 300u32, 720u32, 108u32),
                // T1_LIGHT: Phase 1 实测最突出日常甜点 (P0 ~2.11G @ 27.6 GOPS/W / P6 ~2.23G)
                HubTier::Light => (shift_pct(58), shift_pct(48), 210u32, 330u32, 800u32, 111u32),
                // T2_BALANCED: 交互滑动稳守 Phase 1 黄金均衡甜点 (P0 ~2.50G / P6 ~2.67G，遇真饥饿由 BPF 弹性上探至 3.03G/3.65G)；
                // 非交互中载/并发锚定 Phase 1 最优能效段 (P0 ~2.11G / P6 ~2.23G)，后台严控 bg_cap=210
                HubTier::Balanced => {
                    if interactive {
                        (shift_pct(69), shift_pct(58), 215u32, 340u32, 860u32, 114u32)
                    } else {
                        (shift_pct(60), shift_pct(50), 210u32, 340u32, 840u32, 112u32)
                    }
                }
                // T3_BURST: 冷启动 / 游戏 / 满速 / 重并发 / 真实流畅护栏：双簇软上限 100% 全释放
                HubTier::Burst => {
                    let bg = if cur == "perf" { 340 } else if cur == "game" { 260 } else { 220 };
                    let tf = if cur == "game" || cur == "perf" { 520 } else { 380 };
                    let lf = if cur == "game" || cur == "perf" { 880 } else { 860 };
                    let mg = if cur == "game" || cur == "perf" { 122 } else { 118 };
                    (100, 100, bg, tf, lf, mg)
                }
            }
        };

    // 超大核晋升阈值（SM8850 全大核 2+6 标定：性能簇能效高 2.39×，日常保持高门槛减少无谓跨簇唤醒）
    let bias = st().c.scx_prime_bias.clamp(0, 100);
    let mut prime_thresh = (880 - bias * 320 / 100).clamp(360, 940) as u32;
    match final_tier {
        HubTier::Burst => {
            if cur == "game" || cur == "perf" || launching {
                prime_thresh = prime_thresh.saturating_sub(140).max(300);
            } else {
                prime_thresh = prime_thresh.saturating_sub(60).max(460);
            }
        }
        HubTier::Balanced => {
            if crit_load >= 55 {
                prime_thresh = prime_thresh.saturating_sub(30).max(520);
            }
        }
        HubTier::Light => prime_thresh = (prime_thresh + 60).min(920),
        HubTier::Eco => prime_thresh = (prime_thresh + 140).min(950),
    }
    if low_batt {
        prime_thresh = (prime_thresh + 100).min(940);
    }

    // 热裕量闭环：优先平滑收紧高功耗超大核并抬升晋升门槛，最后收紧性能簇
    let hr = headroom_pct.clamp(0, 100);
    if st().c.scx_thermal_guard != 0 && hr < 100 {
        let deficit = (100 - hr) as u32;
        if prime_pct > 0 {
            let p_scale = 100u32.saturating_sub(deficit * 45 / 100).max(48);
            prime_pct = ((prime_pct as u32 * p_scale) / 100) as i32;
        }
        prime_thresh = (prime_thresh + deficit * 240 / 100).min(960);
        if hr < 40 {
            let c_scale = (76 + (hr as u32) * 24 / 40).clamp(72, 100);
            perf_pct = ((perf_pct as u32 * c_scale) / 100) as i32;
        }
        bg_cap = bg_cap.min(220 + (hr as u32));
    }

    let dec = HubDecision {
        tier: final_tier,
        reason: if guard_override {
            "starve_guard_override".into()
        } else if final_tier != want_tier {
            format!("hold_from_{}", prev_tier.name())
        } else {
            reason.into()
        },
        perf_soft_cap: to_cap(perf_pct),
        prime_soft_cap: to_cap(prime_pct),
        bg_cap,
        touch_floor,
        launch_floor,
        util_margin_pct,
        prime_thresh,
        guard_active: guard_override || starve_high,
        soft_pct: (perf_pct, prime_pct),
    };

    if prev_tier != final_tier {
        logv(&format!(
            "hub: 档位切换 {} -> {} (reason={} fg={} crit={} heavy={} starve={}/s soft={}%/{}%)",
            prev_tier.name(),
            final_tier.name(),
            dec.reason,
            fg_load,
            crit_load,
            heavy_n,
            starve_r,
            perf_pct,
            prime_pct
        ));
    }
    st().hub.decision = dec.clone();
    dec
}

/// 将中枢软目标占比换算为对应簇的最近硬件频点（kHz，仅供遥测/状态展示，绝不写 sysfs！）
pub fn soft_target_khz(idx: isize) -> i64 {
    let Some(p) = topo::pol(idx) else { return 0 };
    let pct = if idx == st().idx_prime && st().idx_prime != st().idx_perf {
        st().hub.decision.soft_pct.1
    } else {
        st().hub.decision.soft_pct.0
    };
    if pct <= 0 {
        return p.min;
    }
    if pct >= 100 {
        return p.max;
    }
    topo::freq_le(idx as usize, topo::pct_to_khz(idx as usize, pct))
}

pub fn reset_on_stop() {
    st().hub.fd_lru.close_all();
    st().hub.prev_tid_ticks.clear();
    st().hub.last_tgid = -1;
    st().hub.last_sample = None;
    st().hub.cand_down_since = None;
    st().hub.guard_until = None;
    st().hub.consec_starve = 0;
    st().hub.fg_load_pct = 0;
    st().hub.crit_max_pct = 0;
    st().hub.heavy_threads = 0;
    st().hub.starve_rate = 0;
    st().hub.decision = HubDecision {
        tier: HubTier::Balanced,
        reason: "stopped".into(),
        soft_pct: (100, 100),
        ..HubDecision::default()
    };
}

pub fn status_lines() -> String {
    let s = &*st();
    let h = &s.hub;
    let d = &h.decision;
    let p_khz = soft_target_khz(s.idx_perf);
    let pr_khz = soft_target_khz(s.idx_prime);
    format!(
        "no_hard_clamp=1\ncfg_hub_dynamic={}\ncfg_hub_starve_guard={}\nhub_tier={}\nhub_reason={}\nhub_fg_load={}\nhub_crit_load={}\nhub_heavy={}\nhub_starve_rate={}\nhub_guard={}\nhub_guard_hits={}\nhub_perf_soft_khz={}\nhub_prime_soft_khz={}\n",
        s.c.hub_dynamic,
        s.c.hub_starve_guard,
        d.tier.name(),
        d.reason,
        h.fg_load_pct,
        h.crit_max_pct,
        h.heavy_threads,
        h.starve_rate,
        d.guard_active as i32,
        h.guard_hits,
        p_khz,
        pr_khz
    )
}

pub fn doctor_lines() -> String {
    let s = &*st();
    let h = &s.hub;
    let d = &h.decision;
    format!(
        "hub no_hard_clamp=1 dynamic={} starve_guard={} tier={} reason={}\n  load fg={}% crit_max={}% heavy={} starve_rate={}/s crit_rate={}/s guard={} hits={}\n  soft_target perf={}kHz({}%/cap={}) prime={}kHz({}%/cap={}) bg_cap={} margin={}% prime_thresh={}\n",
        s.c.hub_dynamic,
        s.c.hub_starve_guard,
        d.tier.name(),
        d.reason,
        h.fg_load_pct,
        h.crit_max_pct,
        h.heavy_threads,
        h.starve_rate,
        h.crit_rate,
        d.guard_active as i32,
        h.guard_hits,
        soft_target_khz(s.idx_perf),
        d.soft_pct.0,
        d.perf_soft_cap,
        soft_target_khz(s.idx_prime),
        d.soft_pct.1,
        d.prime_soft_cap,
        d.bg_cap,
        d.util_margin_pct,
        d.prime_thresh
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_upshifts_instantly_and_downshifts_with_hysteresis_and_starve_guard() {
        let _guard = crate::state::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::state::state_init();
        let t0 = Instant::now();
        st().rt.cur = "daily".into();
        st().c.hub_dynamic = 1;
        st().c.hub_starve_guard = 1;
        st().hub.tier = HubTier::Eco;
        st().hub.fg_load_pct = 0;
        st().hub.crit_max_pct = 0;
        st().hub.starve_rate = 0;

        // 1. 静态低载稳定在 T0_ECO
        let d0 = evaluate(t0, 100);
        assert_eq!(d0.tier, HubTier::Eco);
        assert!(d0.perf_soft_cap < 600 && d0.prime_soft_cap < 450);

        // 2. 触控交互：0ms 立即升至 T2_BALANCED，软甜点锚定 69%/58%（2.50G/2.67G 均衡段，饥饿时 BPF 弹性突破）
        st().rt.interactive = true;
        let d1 = evaluate(t0 + Duration::from_millis(10), 100);
        assert_eq!(d1.tier, HubTier::Balanced);
        assert_eq!(d1.soft_pct, (69, 58));

        // 3. 离手后 500ms（< DOWN_HOLD_MS=2000ms）：迟滞保持 T2_BALANCED 不乒乓跌频
        st().rt.interactive = false;
        let d2 = evaluate(t0 + Duration::from_millis(500), 100);
        assert_eq!(d2.tier, HubTier::Balanced);

        // 4. 离手满 2100ms：逐级回落 1 档至 T1_LIGHT（不直接断崖跳 T0）
        let d3 = evaluate(t0 + Duration::from_millis(2600), 100);
        assert_eq!(d3.tier, HubTier::Light);

        // 5. 再稳定 2100ms：平滑落至 T0_ECO
        let d4 = evaluate(t0 + Duration::from_millis(4800), 100);
        assert_eq!(d4.tier, HubTier::Eco);

        // 6. 流畅护栏：BPF 报告连续 3 拍严重饥饿（>=25/s 且占比 >=12%）-> 强制 T3_BURST 全放开保护 8s
        st().hub.last_scx_sample = Some(t0 + Duration::from_millis(5000));
        st().hub.prev_starve_cnt = 0;
        ingest_scx_feedback(t0 + Duration::from_millis(6000), 30, 200);
        ingest_scx_feedback(t0 + Duration::from_millis(7000), 60, 400);
        ingest_scx_feedback(t0 + Duration::from_millis(8000), 90, 600);
        let d5 = evaluate(t0 + Duration::from_millis(8100), 100);
        assert_eq!(d5.tier, HubTier::Burst);
        assert!(d5.guard_active);
        assert_eq!(d5.soft_pct, (100, 100));
        assert_eq!(st().hub.guard_hits, 1);

        // 7. 熄屏立即封停超大核软目标 (prime_soft_cap == 0)
        st().rt.cur = "sleep".into();
        let d6 = evaluate(t0 + Duration::from_millis(9000), 100);
        assert_eq!(d6.tier, HubTier::Eco);
        assert_eq!(d6.prime_soft_cap, 0);
    }

    #[test]
    fn parse_task_stat_handles_spaces_and_parens_in_comm() {
        let line = "4301 (Render Thread (1)) R 100 100 100 0 -1 4194304 10 0 0 0 123 45 0 0 20 0 12 0 1000 0 0";
        let (comm, ticks) = parse_task_stat(line).unwrap();
        assert_eq!(comm, "Render Thread (1)");
        assert_eq!(ticks, 168);
        assert!(is_crit_thread_comm(comm));
    }
}
