// ============================================================================
//  cvchg.rs —— 多协议恒压充电加速与临界阻尼速度型 PI 温控闭环（OnePlus 15 / 13）
//
//  移植并重构自 aapplle/op13-cvchg，适配一加 15（SM8850 / 7300mAh 硅碳 2S 电芯 /
//  ColorOS 17 / Linux 6.12 GKI），严格遵循 FeatherTune 的安全与可还原原则：
//    1) 默认关闭（cvchg_enable=0），未开启或拔线时零写节点、零额外唤醒；
//    2) 仅接管 UFCS(15) 与 PPS(8)，SVOOC(14) 与 PD(6) 始终旁路交还原厂；
//    3) 从设备树动态读取电芯 OV/FV 标称值（一加 15: vbatt-ov=4600mV / fv=4530mV），
//       自动推导恒压点与 FAILSAFE 安全上限，拒绝照搬一加 13 4560/4575mV 导致过压；
//    4) 速度型 PI 温控闭环（30s 滑窗、I²R 电流缩放、非对称死区、Anti-Windup），
//       >=50.0℃ 立即释放全部强控与内核钩子并交还原厂，降至 <=48.0℃ 才恢复；
//    5) 识别 ColorOS 旁路充电（common/plc status=3/4）并主动让渡；
//    6) 协同可选内核辅助模块 cvchg.ko（4 处运行期可逆 kprobe，默认全关），
//       所有触碰节点记入还原日志，停用/拔线/高温/异常/崩溃均原子还原。
// ============================================================================
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use crate::charge::wired_online;
use crate::journal;
use crate::state::st;
use crate::util::*;

/// 模块主动控制的 9 个 votable（与 op13-cvchg 一致）
const VOT_NODES: [&str; 9] = [
    "UFCS_CURR",
    "PPS_CURR",
    "COOL_DOWN",
    "FV_MAX",
    "GAUGE_UPDATE",
    "UFCS_DISABLE",
    "VOOC_DISABLE",
    "PPS_DISABLE",
    "CHG_DISABLE",
];

/// 防御性交接清理：永不主动写高，仅在全部释放时清零防止遗留限流
const STOCK_HANDOVER_NODES: [&str; 3] = ["VOOC_CURR", "WIRED_FCC", "WIRED_ICL"];

const INTEGRAL_CLAMP: i64 = 200;
const KP: i64 = 2;
const KI: i64 = 1;
const KD: i64 = 6;
const RAMP_COARSE_MA: i64 = 500;
const RAMP_COARSE_BELOW_PCT: i64 = 85;
const MAX_STEP_EMERG_PCT: i64 = 8;
const FAILSAFE_HOLD_TICKS: i32 = 3;
const FAILSAFE_RECOVER_MV: i64 = 4200;
const TERM_SOC: i64 = 100;
const TERM_CURR: i64 = 1100;
const TERM_COUNT: i32 = 3;
const MAX_REENGAGE: i32 = 3;
const GAUGE_RATE: i64 = 1000;
const SOC_CV_ONLY: i64 = 85;
const TIMER_RESET_INTERVAL_S: i64 = 180;
const TIMER_RESET_SOC: i64 = 80;
const TIMER_RESET_MAX: i32 = 8;
const TIMER_RESET_PULSE_MS: u64 = 2000;
const TIMER_RESET_VBAT_MARGIN: i64 = 50;
const PEAK_BOOST_MAX: i32 = 3;
const CELL_DIFF_SAFE_MV: i64 = 60;

// 外部模块（如 AaTempSpoof）周期性清零 UFCS_CURR 强控投票时的自适应补票与抑制窗口
const FORCE_REARM_INTERVAL_MS: u64 = 5000; // 正常巡检间隔
const FORCE_REARM_FAST_MS: u64 = 2000; // 检测到外部清零期间的加速巡检间隔
const FORCE_CLEAR_ACTIVE_MS: u64 = 30_000; // 外部清零「仍活跃」判定窗口（影响巡检间隔与 streak 复位）
const FORCE_CLEAR_SUPPRESS_MS: u64 = 45_000; // 最近一次外部清零后抑制电流凹陷型 Timer Reset 的窗口
const FORCE_CLEAR_LOG_MS: u64 = 30_000; // 「检测到外部清零」日志限频间隔

// 电源毛刺（外部自动伪插拔 / 重协商瞬态）容错：断充脉冲造成 vbus 塌陷与电流骤降时冻结控制输出，
// 电源恢复后保留一段宽限窗，防止断充期间 vbat 瞬降误解锁 CV_ONLY、恢复瞬间过冲误触 FAILSAFE。
const PWR_GLITCH_SETTLE_MS: u64 = 9_000; // 电源恢复后的容错宽限时长
const PWR_GLITCH_PREV_VBUS_MV: i64 = 7000; // 上一拍 vbus 参考门槛
const PWR_GLITCH_LOW_VBUS_MV: i64 = 6500; // vbus 塌陷到此线以下即判毛刺
const PWR_GLITCH_PREV_IBAT_MA: i64 = 1200; // 上一拍 ibat 参考门槛（防止正常 CV 尾段小电流误判）
const PWR_GLITCH_LOW_IBAT_MA: i64 = 500; // ibat 骤降到几百 mA 即判毛刺（仅在上一拍仍 >=1200mA 时）
const PWR_GLITCH_RECOVER_VBUS_MV: i64 = 7000; // 电源恢复判定：vbus 回到高压
const PWR_GLITCH_RECOVER_IBAT_MA: i64 = 800; // 电源恢复判定：电流回到正常水平
const PWR_GLITCH_TICK_MS: u64 = 500; // 毛刺活跃期的快速复查周期
// 真机 00:18:58 实测：第 3 次伪插拔恢复 27s 后才出现 type=0（延迟重协商/延迟 PROTO_LOST），
// 超出 9s 容错宽限窗；因此在最近一次毛刺后额外保留一段「会话保持窗」：
// 窗内遇 !online（wired_online()!=false）或 chgtype==0 不 release_session、不打 PROTO_LOST，保持 engaged 与强控等协议回来。
const PWR_GLITCH_HOLD_MS: u64 = 90_000;
// 伪插拔毛刺后协议落到 SVOOC(14) 时，仅限「本会话曾是 UFCS + 最近 120s 内有毛刺」的受控回拉
const GLITCH_FALLBACK_WINDOW_MS: u64 = 120_000; // 毛刺后允许回拉 UFCS 的时间窗
const GLITCH_FALLBACK_MAX_TRIES: i32 = 2; // 毛刺后 SVOOC→UFCS 最大重握手次数，失败即放手交还原厂
const GLITCH_FALLBACK_PULSE_MS: u64 = 4_000; // 回拉用途的 mmi=0 断充脉冲（2s→4s，给适配器/充电栈完整复位重协商）
const GLITCH_FALLBACK_RENEGO_WAIT_MS: u64 = 15_000; // 回拉用途 WaitRenego 等待上限（普通 Timer Reset 仍 12s）

// ------------------------------------------------------------ 运行期状态 ----
#[derive(Clone, Debug, Default)]
pub struct DtSpecs {
    pub probed: bool,
    pub vbatt_ov_mv: i64,     // oplus_spec,vbatt-ov-thr-mv (OP15=4600, OP13=4630)
    pub fv_mv: i64,           // oplus_spec,fv-mv normal (OP15=4530)
    pub ufcs_hw_mv: i64,      // oplus,ufcs_full_normal_hw_vbat (OP15=4580, OP13=4610)
    pub ufcs_curr_max: i64,   // oplus,ufcs_charge/oplus,curr_max_ma (OP15=10900)
    pub pps_curr_max: i64,    // oplus,pps_charge/oplus,curr_max_ma (OP15=5000)
    pub hw_failsafe_cap: i64, // 推导出的硬件安全红线上限 (OP15=4555, OP13=4585)
    pub auto_setpoint: i64,   // 推导出的默认 UFCS 恒压点 (OP15=4530, OP13=4560)
    pub auto_pps_sp: i64,     // 推导出的默认 PPS 恒压点 (OP15=4520, OP13=4550)
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum TimerResetPhase {
    #[default]
    Idle,
    PulseOff,
    WaitRenego,
}

#[derive(Clone, Debug, Default)]
pub struct Sample {
    pub vbat_mv: i64,
    pub vbat_diff_mv: i64,
    pub ibat_ma: i64,   // 充电为正，静默/放电为 0
    pub ibus_ma: i64,   // USB 输入电流 mA（充电为正）
    pub dischg_ma: i64, // 净放电电流 mA（充电/静默为 0）
    pub discharging: bool,
    pub soc: i64,
    pub temp01: i64, // 0.1℃
    pub online: bool,
    pub chgtype: i64, // 8=PPS, 14=SVOOC, 15=UFCS
    pub vbus_mv: i64,
    pub adapter_power_mw: i64,
    pub cpa_power_mw: i64,
}

#[derive(Clone, Copy, Default)]
pub struct EffThresholds {
    setpoint: i64,
    warn: i64,
    stop: i64,
    volt_max: i64,
    hard_red: i64,
    failsafe: i64,
    instant_fs: i64,
    fv_target: i64,
    ladder_mv: i64,
}

#[derive(Default)]
pub struct CvChgState {
    pub dt: DtSpecs,
    pub nodes_checked: bool,
    pub nodes_ok: bool,
    pub head_cols: HashMap<String, usize>,

    pub phase: String,
    pub engaged: bool,
    pub active_proto: i64,
    pub last_chgtype: i64,
    pub cap_current: i64,
    pub cap_valid: bool,
    pub cap_logged: i64,
    pub target_current: i64,
    pub last_written_ma: i64,
    pub ceiling: i64,

    // 速度型 PI 温控闭环
    pub thermal_init: bool,
    pub ith_cur: i64,
    pub th_rem_ma_ms: i64,
    pub th_pred: i64,
    pub th_hist: Vec<(u64, i64)>, // (ms, temp01)
    pub th_hist_last_ms: u64,
    pub thermal_last_ms: u64,
    pub thermal_drop_ms: u64,

    // 温压耦合动态恒压衰减（0 / 15 / 30 / 45 mV，带 1.0℃ 滞回防抖）
    pub tv_derate_mv: i64,
    pub last_fv_mv: i64,

    // 电压 PID & 恒压锁存
    pub pid_integral: i64,
    pub pid_last_error: i64,
    pub pid_last_ms: u64,
    pub freeze_raise: bool,
    pub warn_tick: i32,
    pub cv_only: bool,
    pub cv_unlock_hits: i32,

    // 电量计新鲜度追踪
    pub gauge_last_vbat: i64,
    pub gauge_last_ibat: i64,
    pub gauge_change_ms: u64,
    pub gauge_dv_mv: i64,
    pub gauge_dt_ms: u64,
    pub gauge_fresh: bool,
    pub gauge_seen_fresh: bool,
    pub gauge_stale: bool,
    pub gauge_slow_mode: bool,
    pub gauge_rearm_ms: u64,
    pub gauge_engage_ms: u64,

    // 安全锁存与状态机
    pub failsafe_hits: i32,
    pub failsafe_latched: bool,
    pub failsafe_since_ms: u64,
    pub failsafe_last_hit_ms: u64,
    pub high_temp_hold: bool,
    pub high_temp_logged: bool,
    pub plc_hold: bool,
    pub plc_clear_hits: i32,
    pub plc_timeout_hits: i32,
    pub done_full: bool,
    pub term_hits: i32,
    pub dropped_to_5v: bool,
    pub drop_count: i32,
    pub drop_limit_logged: bool,
    pub last_drop_ms: u64,
    pub drop_soc_ref: i64,
    pub drop_temp_ref: i64,
    pub drop_lo_since_ms: u64,
    pub saw_high_v: bool,
    pub fetch_fail: i32,
    pub write_fail: bool,

    // 非阻塞 Timer Reset
    pub tr_phase: TimerResetPhase,
    pub tr_until_ms: u64,
    pub last_timer_reset_ms: u64,
    pub timer_reset_count: i32,
    pub peak_boost_count: i32,
    pub tr_is_peak_boost: bool,
    pub tr_eval_is_peak_boost: bool,
    pub adapter_peak_ibat: i64,
    pub tr_peak_ready_ms: u64,
    pub tr_pre_ibat: i64,
    pub tr_eval_due_ms: u64,
    pub tr_ineffective_streak: i32,
    pub throttle_hits: i32,
    pub renegotiate_until_ms: u64,
    pub vooc_temp_disabled: bool,
    pub mmi_stuck_zero: bool,
    pub tr_wakelock_held: bool,

    // 会话级协议追踪（仅在真实拔线 / 停用时清零，用于 45℃/掉档后回落至 QC2/PD 的低温自愈）
    pub session_fast_proto: i64,
    pub session_peak_cap_ma: i64,
    pub fallback_since_ms: u64,
    pub fallback_cool_hits: i32,
    pub fallback_recover_tried: i32,

    // 内核辅助模块 & 进程保活看门狗 & 周期自检
    pub ctl_fd: Option<fs::File>,
    pub kmod_attempts: u8,
    pub kmod_next_try_ms: u64,
    pub kmod_last_err: String,
    pub last_kmod_en: i32,
    pub last_cv_en: i32,
    pub full_hook_on: bool,
    pub ladder_hook_on: bool,
    pub warm_hook_on: bool,
    pub pdo_hook_on: bool,
    pub ladder_dead: bool,
    pub ladder_mv_last: i64,
    pub health_check_ms: u64,
    pub force_check_ms: u64,
    // 外部清零强控追踪：最近一次检测到 force_active 被外部清零的单调毫秒（0=从未/已复位）
    pub force_external_clear_ms: u64,
    pub force_clear_streak: u32,
    pub force_clear_log_ms: u64,
    // 电源毛刺容错：active=电源尚未回来；until_ms=恢复后宽限截止；prev=上一拍参考
    pub pwr_glitch_active: bool,
    pub pwr_glitch_until_ms: u64,
    pub pwr_glitch_log_ms: u64,
    pub pwr_prev_vbus_mv: i64,
    pub pwr_prev_ibat_ma: i64,
    // 最近一次毛刺时刻（release_session 不失效，仅真实拔线/停用时清零）与毛刺后 SVOOC→UFCS 回拉计数
    pub pwr_last_glitch_ms: u64,
    pub glitch_fallback_tried: i32,
    // 当前 Timer Reset 是否为「拉回 UFCS」用途：SVOOC(14) 回来时不立即判失败，等待脉冲后重协商
    pub tr_fallback_to_ufcs: bool,

    // 协议开关变更检测
    pub proto_synced: bool,
    pub last_ufcs_en: i32,
    pub last_vooc_en: i32,
    pub last_pps_en: i32,

    // 采样缓存 & 下次调度时间
    pub last_sample: Sample,
    pub last_eff: EffThresholds,
    pub next_due: Option<Instant>,
}

// ------------------------------------------------------------ 路径与底层 IO ----
fn vot_root() -> String {
    format!("{}/oplus-votable", st().p.proc_)
}

fn oplus_batt_dir() -> String {
    let p = format!("{}/class/oplus_chg/battery", st().p.sys);
    if is_dir(&p) {
        p
    } else {
        format!("{}/devices/virtual/oplus_chg/battery", st().p.sys)
    }
}

fn oplus_common_dir() -> String {
    let p = format!("{}/class/oplus_chg/common", st().p.sys);
    if is_dir(&p) {
        p
    } else {
        format!("{}/devices/virtual/oplus_chg/common", st().p.sys)
    }
}

fn kmod_param_dir() -> String {
    format!("{}/module/cvchg/parameters", st().p.sys)
}

fn ht_hold_path() -> String {
    format!("{}/.cvchg_ht_hold", st().p.data)
}

fn now_ms() -> u64 {
    now_boottime_ms()
}

/// 带临时 chmod 回退的安全节点写入（优先直接 wrp，仅失败且原权限无写位时才临时 chmod 0644 并还原），
/// 写完可选回读校验（verify=true 且不可读时视作校验失败，只写节点必须显式传 verify=false）。
pub fn write_node_chmod(path: &str, val: &str, verify: bool) -> bool {
    let mut ok = wrp(path, val);
    if !ok {
        let orig_mode = match fs::metadata(path) {
            Ok(md) => md.permissions().mode(),
            Err(_) => return false,
        };
        if (orig_mode & 0o200) == 0 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o644));
            ok = wrp(path, val);
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(orig_mode & 0o7777));
        }
    }
    if !ok {
        return false;
    }
    if !verify {
        return true;
    }
    match rdline(path) {
        Some(got) => {
            let norm = match got.as_str() {
                "Y" | "y" => "1",
                "N" | "n" => "0",
                other => other,
            };
            norm == val
        }
        None => false,
    }
}

/// 激活一个 votable 强控：先记 force_val 再记 force_active 到 journal，
/// 确保 journal 逆序回放时先撤 force_active=0 再清 force_val=0。
fn vot_force(name: &str, val: i64) -> bool {
    let root = vot_root();
    let p_val = format!("{}/{}/force_val", root, name);
    let p_act = format!("{}/{}/force_active", root, name);
    if !exists(&p_val) || !exists(&p_act) {
        return false;
    }
    if !journal::record(&p_val, "0") || !journal::record(&p_act, "0") {
        return false;
    }
    let vs = val.to_string();
    write_node_chmod(&p_val, &vs, true) && write_node_chmod(&p_act, "1", true)
}

fn vot_clear(name: &str) -> bool {
    let root = vot_root();
    let p_val = format!("{}/{}/force_val", root, name);
    let p_act = format!("{}/{}/force_active", root, name);
    if !exists(&p_val) && !exists(&p_act) {
        return true;
    }
    if exists(&p_act) {
        let cur = rdline(&p_act).unwrap_or_default();
        if cur != "0" && !write_node_chmod(&p_act, "0", true) {
            // force_active=0 失败时绝不能把 force_val 置 0（避免 FV_MAX/UFCS_CURR 强控 0mV/0mA！）
            return false;
        }
    }
    if exists(&p_val) {
        let cur = rdline(&p_val).unwrap_or_default();
        if cur != "0" && !write_node_chmod(&p_val, "0", true) {
            return false;
        }
    }
    journal::drop_where(|p| p == p_act || p == p_val);
    true
}

fn set_disable_node(name: &str, disable: bool) -> bool {
    if disable {
        let root = vot_root();
        let p_act = format!("{}/{}/force_active", root, name);
        let p_val = format!("{}/{}/force_val", root, name);
        if rdline(&p_act).as_deref() == Some("1") && rdline(&p_val).as_deref() == Some("1") {
            return true;
        }
        vot_force(name, 1)
    } else {
        vot_clear(name)
    }
}

fn cv_param_set(param: &str, val: &str) -> bool {
    let p = format!("{}/{}", kmod_param_dir(), param);
    if !exists(&p) {
        return false;
    }
    if val != "0" {
        let default_restore = if param == "ladder_vbat" { "4545" } else { "0" };
        if !journal::record(&p, default_restore) {
            return false;
        }
    }
    let ok = write_node_chmod(&p, val, true);
    if ok && val == "0" {
        journal::drop_where(|x| x == p);
    }
    ok
}

fn cv_param_bool(param: &str) -> Option<bool> {
    let p = format!("{}/{}", kmod_param_dir(), param);
    rdline(&p).map(|v| matches!(v.as_str(), "1" | "Y" | "y"))
}

fn clear_kernel_hooks() {
    for param in ["full_hook", "ladder_hook", "warm_hook", "pdo_hook"] {
        let p = format!("{}/{}", kmod_param_dir(), param);
        if exists(&p) {
            let cur = rdline(&p).unwrap_or_default();
            let cleared = if matches!(cur.as_str(), "0" | "N" | "n" | "") {
                true
            } else {
                write_node_chmod(&p, "0", true)
            };
            if cleared {
                journal::drop_where(|x| x == p);
            }
        }
    }
    let lv = format!("{}/ladder_vbat", kmod_param_dir());
    if exists(&lv) {
        let cleared = if rdline(&lv).as_deref() == Some("4545") {
            true
        } else {
            write_node_chmod(&lv, "4545", true)
        };
        if cleared {
            journal::drop_where(|x| x == lv);
        }
    }
    let cv = &mut st().cv;
    cv.full_hook_on = false;
    cv.ladder_hook_on = false;
    cv.warm_hook_on = false;
    cv.pdo_hook_on = false;
    cv.ladder_mv_last = 0;
}

// ------------------------------------------------------------ DT 硬件安全标定 ----
fn dt_u32_array(rel: &str) -> Vec<i64> {
    let p = format!("{}/firmware/devicetree/base/{}", st().p.sys, rel);
    let Ok(bytes) = fs::read(&p) else { return Vec::new() };
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]) as i64)
        .collect()
}

fn dt_first(rel: &str) -> Option<i64> {
    dt_u32_array(rel).into_iter().next().filter(|&v| v > 0)
}

pub fn probe_dt_specs() {
    if st().cv.dt.probed {
        return;
    }
    let mut d = DtSpecs { probed: true, ..Default::default() };
    d.vbatt_ov_mv = dt_first("soc/oplus,comm/oplus_spec,vbatt-ov-thr-mv").unwrap_or(0);
    // oplus_spec,fv-mv 为各温区数组，取所有值中合理满充段最大值（OP15=[4520,4530,4500,4130] -> 4530）
    let fvs = dt_u32_array("soc/oplus,comm/oplus_spec,fv-mv");
    d.fv_mv = fvs.into_iter().filter(|&v| (4200..=4650).contains(&v)).max().unwrap_or(0);
    let ufcs_sw_mv = dt_first("soc/oplus,ufcs_charge/oplus,ufcs_full_normal_sw_vbat").unwrap_or(0);
    d.ufcs_hw_mv = dt_first("soc/oplus,ufcs_charge/oplus,ufcs_full_normal_hw_vbat").unwrap_or(0);
    let ufcs_third_sw_mv = dt_first("soc/oplus,ufcs_charge/oplus,ufcs_full_normal_sw_vbat_third").unwrap_or(0);
    let pps_sw_mv = dt_first("soc/oplus,pps_charge/oplus,pps_full_normal_sw_vbat").unwrap_or(0);
    d.ufcs_curr_max = dt_first("soc/oplus,ufcs_charge/oplus,curr_max_ma").unwrap_or(0);
    d.pps_curr_max = dt_first("soc/oplus,pps_charge/oplus,curr_max_ma").unwrap_or(0);

    // 推导硬件绝对安全上限（至少低于电芯 HW OV 45mV，且低于 UFCS HW 满充 20mV）
    let mut fs_cap = 4555i64; // 保守默认（一加 15 硅碳电芯安全基准）
    if d.vbatt_ov_mv >= 4400 {
        fs_cap = (d.vbatt_ov_mv - 45).clamp(4400, 4590);
    } else {
        // DT 缺失时用 power_supply/battery/voltage_max 兜底，防止误用于 4.45V 旧电芯
        let vmax_uv = rdnum(&format!("{}/class/power_supply/battery/voltage_max", st().p.sys));
        if vmax_uv > 3_800_000 {
            let cells = crate::charge::battery_cells().max(1) as i64;
            let cell_mv = if vmax_uv > 6_000_000 { (vmax_uv / 1000) / cells } else { vmax_uv / 1000 };
            if (4100..=4600).contains(&cell_mv) {
                fs_cap = (cell_mv + 20).clamp(4300, 4555);
            }
        }
    }
    if d.ufcs_hw_mv >= 4400 {
        fs_cap = fs_cap.min(d.ufcs_hw_mv - 20);
    }
    d.hw_failsafe_cap = fs_cap.clamp(4300, 4590);

    // 自动恒压点：优先取 DT 标称（三方 SW / FV），严守 <= hw_failsafe_cap - 25
    let nominal = if ufcs_third_sw_mv >= 4300 {
        ufcs_third_sw_mv
    } else if d.fv_mv >= 4300 {
        d.fv_mv
    } else if ufcs_sw_mv >= 4300 {
        ufcs_sw_mv - 40
    } else {
        4530
    };
    d.auto_setpoint = nominal.min(d.hw_failsafe_cap - 25).clamp(4200, 4565);

    let pps_nom = if pps_sw_mv >= 4200 { pps_sw_mv } else { d.auto_setpoint - 10 };
    d.auto_pps_sp = pps_nom.min(d.auto_setpoint - 10).clamp(4200, 4555);

    if d.ufcs_curr_max <= 0 {
        d.ufcs_curr_max = 10900;
    }
    if d.pps_curr_max <= 0 {
        d.pps_curr_max = 5000;
    }

    logmsg(&format!(
        "cvchg: DT 标定 ov={}mV fv={}mV ufcs_hw={}mV -> auto_sp={}mV pps_sp={}mV fs_cap={}mV ufcs_max={}mA",
        d.vbatt_ov_mv, d.fv_mv, d.ufcs_hw_mv, d.auto_setpoint, d.auto_pps_sp, d.hw_failsafe_cap, d.ufcs_curr_max
    ));
    st().cv.dt = d;
}

fn check_nodes() -> bool {
    if st().cv.nodes_checked {
        return st().cv.nodes_ok;
    }
    st().cv.nodes_checked = true;
    let root = vot_root();
    let bdir = oplus_batt_dir();
    let ok = exists(&format!("{}/battery_log_head", bdir))
        && exists(&format!("{}/battery_log_content", bdir))
        && VOT_NODES.iter().all(|v| {
            exists(&format!("{}/{}/force_active", root, v))
                && exists(&format!("{}/{}/force_val", root, v))
        });
    st().cv.nodes_ok = ok;
    if !ok {
        if st().c.cvchg_enable != 0 {
            logmsg("cvchg: 缺少 oplus-votable 或 battery_log 节点，当前固件不支持闭环控充");
        } else {
            logv("cvchg: 缺少 oplus-votable 或 battery_log 节点，跳过内核辅助预加载");
        }
    }
    ok
}

const KMOD_MAX_RETRIES: u8 = 3;
const KMOD_RETRY_BACKOFF_MS: u64 = 30_000;

fn kmod_available() -> bool {
    exists(&format!("{}/full_hook", kmod_param_dir()))
        || exists(&format!("{}/ladder_hook", kmod_param_dir()))
        || exists(&format!("{}/warm_hook", kmod_param_dir()))
        || exists(&format!("{}/pdo_hook", kmod_param_dir()))
}

fn find_kmod_tool(name: &str) -> &'static str {
    match name {
        "insmod" => {
            for p in ["/system/bin/insmod", "/vendor/bin/insmod"] {
                if exists(p) {
                    return p;
                }
            }
            "insmod"
        }
        "rmmod" => {
            for p in ["/system/bin/rmmod", "/vendor/bin/rmmod"] {
                if exists(p) {
                    return p;
                }
            }
            "rmmod"
        }
        _ => "insmod",
    }
}

fn sanitize_single_line(s: &str, max_bytes: usize) -> String {
    let first = s
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let cleaned: String = first
        .chars()
        .map(|c| if c == '\r' || c == '\n' || c == '\t' { ' ' } else { c })
        .collect();
    if cleaned.len() <= max_bytes {
        cleaned
    } else {
        let mut end = max_bytes;
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned[..end].to_string()
    }
}

fn ensure_ctl_fd() {
    if !st().daemon || st().p.sys != "/sys" || st().cv.ctl_fd.is_some() || !kmod_available() {
        return;
    }
    let dev = "/dev/cvchg_ctl";
    if !exists(dev) {
        return;
    }
    match fs::File::open(dev) {
        Ok(f) => {
            st().cv.ctl_fd = Some(f);
            logmsg("cvchg: 已绑定 /dev/cvchg_ctl 进程保活看门狗（异常退出将自动清零全部内核钩子）");
        }
        Err(e) => {
            logv(&format!("cvchg: 打开 {} 失败: {}", dev, e));
        }
    }
}

fn close_ctl_fd() {
    st().cv.ctl_fd = None;
}

fn release_tr_wakelock() {
    if st().cv.tr_wakelock_held {
        let _ = release_wakelock("feathertune_tr");
        st().cv.tr_wakelock_held = false;
    }
}

fn unload_kmod_if_loaded(reason: &str) {
    clear_kernel_hooks();
    close_ctl_fd();
    if !st().daemon || st().p.sys != "/sys" || !kmod_available() {
        return;
    }
    let tool = find_kmod_tool("rmmod");
    match run_argv_merged(&[tool, "cvchg"], 5000, 2048) {
        Some((out, code)) if code == 0 || !kmod_available() => {
            st().cv.kmod_last_err.clear();
            let _ = out;
            logmsg(&format!("cvchg: 已卸载内核辅助模块 cvchg.ko（{}）", reason));
        }
        Some((out, code)) => {
            let msg = sanitize_single_line(&out, 120);
            logmsg(&format!(
                "cvchg: rmmod cvchg 失败 rc={} ({})，全部钩子已清零",
                code,
                if msg.is_empty() { "unknown" } else { &msg }
            ));
        }
        None => {
            logmsg("cvchg: 无法执行 rmmod，全部钩子已清零");
        }
    }
}

/// 统一管理 cvchg.ko 的按需延迟加载、看门狗绑定、退避重试与安全卸载：
/// - 仅在 enable=1 && cvchg_enable=1 && cvchg_kmod_enable=1 且具备一加充电节点时才加载 cvchg.ko；
///   未开启闭环控充时绝不预加载内核模块（零内核内存与探测开销）。
/// - 加载成功后立即打开 /dev/cvchg_ctl 持有 fd，守护进程被 SIGKILL/OOM 时内核 release 回调自动归零全部钩子。
/// - 当 enable=0 / cvchg_enable=0 / cvchg_kmod_enable=0 时，若正在有线充电则仅清零全部钩子与看门狗，
///   延后至拔线或守护进程退出时再 rmmod，避免高功率热拔除内核模块。
fn sync_kmod_lifecycle() {
    if !st().daemon {
        return;
    }
    if st().c.enable == 0 || st().c.cvchg_enable == 0 || st().c.cvchg_kmod_enable == 0 {
        let why = if st().c.enable == 0 {
            "模块已停用"
        } else if st().c.cvchg_enable == 0 {
            "闭环控充已关闭"
        } else {
            "内核协同已关闭"
        };
        if kmod_available() {
            if wired_online() == Some(true) {
                clear_kernel_hooks();
                close_ctl_fd();
            } else {
                unload_kmod_if_loaded(why);
            }
        } else {
            close_ctl_fd();
        }
        st().cv.kmod_attempts = 0;
        st().cv.kmod_next_try_ms = 0;
        st().cv.kmod_last_err.clear();
        return;
    }
    if !check_nodes() {
        return;
    }
    if kmod_available() {
        st().cv.kmod_last_err.clear();
        ensure_ctl_fd();
        if st().cv.health_check_ms == 0 {
            st().cv.health_check_ms = now_ms();
            check_ladder_health();
        }
        return;
    }
    // 单元测试使用假 sysfs 根目录时，绝不对宿主机内核执行 insmod
    if st().p.sys != "/sys" {
        return;
    }
    let now = now_ms();
    if st().cv.kmod_attempts >= KMOD_MAX_RETRIES {
        return;
    }
    if st().cv.kmod_next_try_ms > 0 && now < st().cv.kmod_next_try_ms {
        return;
    }
    let ko = format!("{}/bin/cvchg.ko", st().p.moddir);
    if !exists(&ko) {
        st().cv.kmod_attempts = KMOD_MAX_RETRIES;
        st().cv.kmod_last_err = format!("missing {}", ko);
        logmsg(&format!("cvchg: 未找到 {}，运行于纯用户态模式", ko));
        return;
    }
    st().cv.kmod_attempts += 1;
    st().cv.kmod_next_try_ms = now + KMOD_RETRY_BACKOFF_MS;
    let tool = find_kmod_tool("insmod");
    let res = run_argv_merged(&[tool, &ko], 5000, 4096);
    if kmod_available() {
        st().cv.kmod_last_err.clear();
        ensure_ctl_fd();
        st().cv.health_check_ms = now;
        check_ladder_health();
        let kdir = kmod_param_dir();
        let puc = rdline(&format!("{}/puc_stat", kdir)).unwrap_or_default();
        let full = rdline(&format!("{}/full_stat", kdir)).unwrap_or_default();
        let warm = rdline(&format!("{}/warm_stat", kdir)).unwrap_or_default();
        let pdo = rdline(&format!("{}/pdo_stat", kdir)).unwrap_or_default();
        let ctl = rdline(&format!("{}/ctl_stat", kdir)).unwrap_or_default();
        logmsg(&format!(
            "cvchg: 已按需加载内核辅助模块 cvchg.ko（4 处钩子默认全关; puc=[{}] full=[{}] warm=[{}] pdo=[{}] ctl=[{}]）",
            puc, full, warm, pdo, ctl
        ));
    } else {
        let err = match res {
            Some((out, code)) => {
                let msg = sanitize_single_line(&out, 110);
                if msg.is_empty() {
                    format!("insmod rc={}", code)
                } else {
                    format!("rc={}: {}", code, msg)
                }
            }
            None => "exec insmod failed".into(),
        };
        st().cv.kmod_last_err = err.clone();
        if st().cv.kmod_attempts < KMOD_MAX_RETRIES {
            logmsg(&format!(
                "cvchg: cvchg.ko 加载失败 ({}/{}, {}s 后重试): {}",
                st().cv.kmod_attempts,
                KMOD_MAX_RETRIES,
                KMOD_RETRY_BACKOFF_MS / 1000,
                err
            ));
        } else {
            logmsg(&format!(
                "cvchg: cvchg.ko 加载失败 ({}/{}), 自动回退纯用户态模式: {}",
                st().cv.kmod_attempts, KMOD_MAX_RETRIES, err
            ));
        }
    }
}

// ------------------------------------------------------------ 遥测与功率上限 ----
fn load_head_cols() -> bool {
    if !st().cv.head_cols.is_empty() {
        return true;
    }
    let p = format!("{}/battery_log_head", oplus_batt_dir());
    let Some(text) = read_all(&p) else { return false };
    let mut map = HashMap::new();
    for (i, raw) in text.split(',').enumerate() {
        let k = raw.trim();
        if !k.is_empty() {
            map.insert(k.to_string(), i);
        }
    }
    if !map.contains_key("vbat_mv") || !map.contains_key("batt_temp") {
        return false;
    }
    st().cv.head_cols = map;
    true
}

fn fetch_sample_core(read_power: bool) -> Option<Sample> {
    if !load_head_cols() {
        return None;
    }
    let p = format!("{}/battery_log_content", oplus_batt_dir());
    let content = rdline(&p)?;
    let fields: Vec<&str> = content.split(',').collect();
    let get = |name: &str| -> Option<i64> {
        let &idx = st().cv.head_cols.get(name)?;
        fields.get(idx)?.trim().parse::<i64>().ok()
    };

    let vbat_mv = get("vbat_mv")?;
    let vbat_min_mv = get("vbat_min_mv").unwrap_or(0);
    let ibat_raw = get("ibat_ma")?;
    let ibus_ma = get("wired_ibus_ma").unwrap_or(0).max(0);
    let soc = get("ui_soc")?;
    let temp01 = get("batt_temp")?;
    let online_n = get("wired_online")?;
    let chgtype = get("charge_type")?;
    let vbus_mv = get("wired_vbus_mv")?;

    if vbat_mv <= 0 || !(-200..=800).contains(&temp01) || !(0..=100).contains(&soc) || (online_n != 0 && online_n != 1) {
        return None;
    }
    let vbat_diff_mv = if vbat_min_mv > 2000 && vbat_mv >= vbat_min_mv {
        vbat_mv - vbat_min_mv
    } else {
        0
    };
    let (ibat_ma, dischg_ma, discharging) = if ibat_raw < 0 {
        (-ibat_raw, 0, false)
    } else if ibat_raw > 50 {
        (0, ibat_raw, true)
    } else {
        (0, 0, false)
    };
    let (adapter_power_mw, cpa_power_mw) = if read_power {
        let cdir = oplus_common_dir();
        (
            rdnum(&format!("{}/adapter_power", cdir)).max(0),
            rdnum(&format!("{}/cpa_power", cdir)).max(0),
        )
    } else {
        (0, 0)
    };

    Some(Sample {
        vbat_mv,
        vbat_diff_mv,
        ibat_ma,
        ibus_ma,
        dischg_ma,
        discharging,
        soc,
        temp01,
        online: online_n == 1,
        chgtype,
        vbus_mv,
        adapter_power_mw,
        cpa_power_mw,
    })
}

fn fetch_sample() -> Option<Sample> {
    fetch_sample_core(true)
}

fn read_adapter_imax() -> i64 {
    let p = format!("{}/UFCS_CURR/status", vot_root());
    let Some(text) = read_all(&p) else { return 0 };
    for line in text.lines() {
        if line.contains("ADAPTER_IMAX_VOTER") && !line.contains("en=0") {
            if let Some((_, tail)) = line.rsplit_once("v=") {
                return parse_leading_num(tail).max(0);
            }
        }
    }
    0
}

fn cap_from_power(mw: i64) -> i64 {
    if mw <= 0 {
        return 0;
    }
    match (mw + 500) / 1000 {
        18 => 1636,
        20 => 1818,
        25 => 2272,
        30 => 2727,
        33 => 3000,
        40 => 3636,
        44 => 4000,
        45 => 4090,
        50 => 4545,
        55 => 5000,
        65 => 5909,
        67 => 6090,
        75 => 6818,
        80 => 7300,
        88 => 8000,
        100 => 9100,
        120 => 10909,
        150 => 13636,
        _ => mw / 11,
    }
}

fn compute_cap(s: &Sample) -> Option<i64> {
    if s.adapter_power_mw <= 0 || s.cpa_power_mw <= 0 {
        return None;
    }
    let dt_ufcs_max = st().cv.dt.ufcs_curr_max.clamp(500, 13700);
    let cfg_cap_max = if st().c.cvchg_cap_max > 0 {
        (st().c.cvchg_cap_max as i64).clamp(500, dt_ufcs_max)
    } else {
        dt_ufcs_max
    };
    let cfg_pps_max = (st().c.cvchg_pps_cap_max as i64).clamp(500, st().cv.dt.pps_curr_max.clamp(500, 5000));
    let proto_max = match s.chgtype {
        8 => cfg_cap_max.min(cfg_pps_max),
        15 => cfg_cap_max.min(13700),
        _ => return None,
    };
    let mw = s.adapter_power_mw.min(s.cpa_power_mw);
    let mut cap = cap_from_power(mw).min(proto_max);
    if s.chgtype == 15 {
        let aimax = read_adapter_imax();
        if mw <= 100_000 {
            if aimax > 0 {
                cap = cap.min(aimax);
            }
        } else if aimax > 9100 {
            cap = cap.min(aimax);
        }
        cap = cap.min(13700);
    }
    (cap > 0).then_some(cap)
}

/// 温压耦合动态恒压衰减（单位 mV，带 1.0℃ 降温滞回）：
/// 当温度 >=45.0℃ 时同步收紧有效恒压点与 FV_MAX（-15/-30/-45mV），保护高温高压硅碳电芯；
/// 温度回落 >=1.0℃ 后平滑恢复，确保充电功率始终严格遵循「温度 × 电压」双安全包络。
fn calc_tv_derate(cur: i64, temp01: i64) -> i64 {
    if temp01 >= 485 {
        45
    } else if temp01 >= 470 {
        if cur >= 45 && temp01 > 475 { 45 } else { 30 }
    } else if temp01 >= 450 {
        if cur >= 30 && temp01 > 460 { 30 } else { 15 }
    } else if cur >= 15 && temp01 > 440 {
        15
    } else {
        0
    }
}

fn update_tv_derate(temp01: i64) -> i64 {
    let cur = st().cv.tv_derate_mv;
    let next = calc_tv_derate(cur, temp01);
    if next != cur {
        st().cv.tv_derate_mv = next;
        logmsg(&format!(
            "cvchg: 温压耦合恒压调节 temp={:.1}℃ -> 恒压衰减 -{}mV",
            temp01 as f64 / 10.0,
            next
        ));
    }
    next
}

fn screen_settled(now_inst: Instant) -> bool {
    match st().rt.screen_since {
        Some(t) => now_inst.saturating_duration_since(t) >= Duration::from_secs(15),
        None => true,
    }
}

fn compute_eff_thresholds(chgtype: i64, tv_derate_mv: i64) -> EffThresholds {
    let dt = &st().cv.dt;
    let c = &st().c;
    let derate = tv_derate_mv.clamp(0, 60);
    let fs_cap = dt.hw_failsafe_cap.clamp(4300, 4590);
    let sp_hi = (fs_cap - 15).max(4200);
    let base_sp = if c.cvchg_setpoint > 0 {
        (c.cvchg_setpoint as i64).clamp(4200, sp_hi)
    } else {
        dt.auto_setpoint.clamp(4200, sp_hi)
    };
    let ladder_usable = c.cvchg_kmod_enable != 0 && c.cvchg_ladder_hook != 0 && kmod_available() && !st().cv.ladder_dead;
    let mut pps_base_sp = if c.cvchg_pps_setpoint > 0 {
        (c.cvchg_pps_setpoint as i64).clamp(4200, base_sp)
    } else {
        dt.auto_pps_sp.clamp(4200, base_sp)
    };
    // 阶梯钩子未启用或不可用时，PPS 恒压点自动压至 <=4480mV，避开原厂 4500mV curve exit
    if !ladder_usable && pps_base_sp > 4480 {
        pps_base_sp = 4480;
    }

    // 温压耦合动态收紧当前恒压包络；硬件红线 failsafe/instant_fs 与阶梯表锚点保持静态基准，
    // 既保证高温高压平滑降流保护电芯，又不误触发 CHG_DISABLE=1 锁存停充或频繁改写阶梯表。
    let eff_ufcs_sp = (base_sp - derate).clamp(4200, sp_hi);
    let eff_pps_sp = (pps_base_sp - derate).clamp(4200, eff_ufcs_sp);

    let (setpoint, warn, stop, volt_max, hard_red, base_hard_red) = if chgtype == 8 {
        let w = (eff_pps_sp - 55).max(4150);
        let stp = (eff_pps_sp - 20).max(w + 1);
        let bhr = (pps_base_sp + 10).min(fs_cap - 5);
        (eff_pps_sp, w, stp, (eff_pps_sp + 5).min(fs_cap - 10), (eff_pps_sp + 10).min(fs_cap - 5), bhr)
    } else {
        let stp = (eff_ufcs_sp - 30).max(4171);
        let w = (stp - 30).max(4150);
        let bhr = (base_sp + 10).min(fs_cap - 5);
        (eff_ufcs_sp, w, stp, (eff_ufcs_sp + 5).min(fs_cap - 10), (eff_ufcs_sp + 10).min(fs_cap - 5), bhr)
    };

    let failsafe = (base_hard_red + 10).min(fs_cap).max(base_hard_red + 5);
    let ov_guard = if dt.vbatt_ov_mv >= 4400 { dt.vbatt_ov_mv - 20 } else { 4580 };
    let instant_fs = (failsafe + 25).min(ov_guard);
    let fv_target = (setpoint + 5).min(fs_cap - 10).max(setpoint);
    let ladder_mv = (base_sp + 15).min(failsafe - 5).clamp(4300, 4590);

    EffThresholds {
        setpoint,
        warn,
        stop,
        volt_max,
        hard_red,
        failsafe,
        instant_fs,
        fv_target,
        ladder_mv,
    }
}

fn high_v_mv(chgtype: i64) -> i64 {
    match chgtype {
        8 => 5500,
        15 => 6500,
        _ => 5000,
    }
}

fn v_high_ok(s: &Sample) -> bool {
    s.vbus_mv > high_v_mv(s.chgtype)
}

// ------------------------------------------------------------ 旁路充电 PLC 检测 ----
fn read_plc_status() -> Option<String> {
    let p = format!("{}/plc", oplus_common_dir());
    if let Some(raw) = rdline(&p) {
        let v = raw.strip_prefix("status=").unwrap_or(&raw).trim();
        if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
            return Some(v.to_string());
        }
    }
    None
}

fn plc_bypass_active() -> (bool, String) {
    if let Some(code) = read_plc_status() {
        let active = code == "3" || code == "4";
        return (active, code);
    }
    let p = format!("{}/WIRED_CHARGING_DISABLE/status", vot_root());
    if let Some(txt) = read_all(&p) {
        for line in txt.lines() {
            if line.contains("PLC_VOTER") && line.contains("en=1") {
                return (true, "voter".into());
            }
        }
    }
    (false, String::new())
}

// ------------------------------------------------------------ 协议开关 & 强控 ----
fn effective_proto_switches() -> (bool, bool, bool) {
    let ufcs = st().c.cvchg_ufcs_enable != 0;
    let vooc = st().c.cvchg_vooc_enable != 0;
    let mut pps = st().c.cvchg_pps_enable != 0;
    if !ufcs && !vooc && !pps {
        // fail-closed：绝不允许三协议全关
        pps = true;
    }
    (ufcs, vooc, pps)
}

fn apply_protocol_switches() {
    let (ufcs, vooc, pps) = effective_proto_switches();
    let _ = set_disable_node("UFCS_DISABLE", !ufcs);
    if !st().cv.vooc_temp_disabled {
        let _ = set_disable_node("VOOC_DISABLE", !vooc);
    }
    let _ = set_disable_node("PPS_DISABLE", !pps);
    st().cv.proto_synced = true;
    st().cv.last_ufcs_en = st().c.cvchg_ufcs_enable;
    st().cv.last_vooc_en = st().c.cvchg_vooc_enable;
    st().cv.last_pps_en = st().c.cvchg_pps_enable;
}

fn restore_vooc_temp_disable() {
    if st().cv.vooc_temp_disabled {
        st().cv.vooc_temp_disabled = false;
        if !st().cv.high_temp_hold {
            apply_protocol_switches();
        } else {
            let _ = set_disable_node("VOOC_DISABLE", false);
        }
    }
}

fn mmi_path() -> String {
    format!("{}/mmi_charging_enable", oplus_batt_dir())
}

fn mmi_restore() -> bool {
    let p = mmi_path();
    if !exists(&p) {
        st().cv.mmi_stuck_zero = false;
        release_tr_wakelock();
        return true;
    }
    if rdline(&p).as_deref() == Some("1") {
        journal::drop_where(|x| x == p);
        st().cv.mmi_stuck_zero = false;
        release_tr_wakelock();
        return true;
    }
    let ok = write_node_chmod(&p, "1", true);
    if ok {
        journal::drop_where(|x| x == p);
        st().cv.mmi_stuck_zero = false;
        release_tr_wakelock();
    } else {
        st().cv.mmi_stuck_zero = true;
    }
    ok
}

fn apply_forces(eff: &EffThresholds) -> bool {
    let ok = vot_force("COOL_DOWN", 0)
        && vot_force("FV_MAX", eff.fv_target)
        && vot_force("GAUGE_UPDATE", GAUGE_RATE);
    if ok {
        st().cv.last_fv_mv = eff.fv_target;
    }
    if !st().cv.high_temp_hold {
        apply_protocol_switches();
    }
    ok
}

fn write_current(val_ma_in: i64, chgtype: i64, force_wr: bool) -> bool {
    let mut val_ma = val_ma_in.max(0);
    let cap = st().cv.cap_current;
    if cap > 0 && val_ma > cap {
        val_ma = cap;
    }
    // UFCS 硬件按 50mA 步进：向下对齐到 50mA 并去重，消除同档冗余写对 ADSP 竞态的反复触发
    if chgtype == 15 && val_ma > 0 {
        let mut min_u = if st().cv.cv_only { 300 } else { 500 };
        if cap > 0 && min_u > cap {
            min_u = cap;
        }
        val_ma = (val_ma / 50) * 50;
        if val_ma < min_u {
            val_ma = min_u;
        }
        if !force_wr && val_ma == st().cv.last_written_ma {
            let fa = rdline(&format!("{}/UFCS_CURR/force_active", vot_root()));
            if fa.as_deref() == Some("1") {
                return true;
            }
        }
    }
    let node = match chgtype {
        8 => "PPS_CURR",
        15 => "UFCS_CURR",
        _ => return false,
    };
    if !vot_force(node, val_ma) {
        logmsg(&format!("cvchg: 写 {}={} 失败", node, val_ma));
        st().cv.write_fail = true;
        return false;
    }
    st().cv.last_written_ma = val_ma;
    true
}

fn force_external_clear_active(now: u64, last_clear_ms: u64) -> bool {
    last_clear_ms != 0 && now.saturating_sub(last_clear_ms) <= FORCE_CLEAR_ACTIVE_MS
}

/// 列出实际被复位的强控节点名（逗号连接）。三元组任一节点 force_active 被外部置 0 都视为外部复位；
/// 实测外部温度伪装模块周期伪插拔时，OPLUS 充电栈真正反复复位的是 `COOL_DOWN/force_active`，
/// `UFCS_CURR`/`FV_MAX` 通常保持为 1。此处只修正日志文案，三个节点仍全部必检，任一被复位即补票。
fn force_reset_nodes(cur_ok: bool, cool_ok: bool, fv_ok: bool, cnode: &str) -> String {
    let mut v: Vec<&str> = Vec::new();
    if !cur_ok {
        v.push(cnode);
    }
    if !cool_ok {
        v.push("COOL_DOWN");
    }
    if !fv_ok {
        v.push("FV_MAX");
    }
    v.join(",")
}

fn rearm_active_forces(now: u64, chgtype: i64, eff: &EffThresholds) {
    if !st().cv.engaged || st().cv.failsafe_latched || st().cv.high_temp_hold {
        return;
    }
    // 外部清零活跃期间加速巡检（5s -> 2s），压缩强控缺失造成的电流凹陷窗口；停止后自动回落 5s
    let interval = if force_external_clear_active(now, st().cv.force_external_clear_ms) {
        FORCE_REARM_FAST_MS
    } else {
        FORCE_REARM_INTERVAL_MS
    };
    if st().cv.force_check_ms != 0 && now.saturating_sub(st().cv.force_check_ms) < interval {
        return;
    }
    st().cv.force_check_ms = now;
    let cnode = match chgtype {
        8 => "PPS_CURR",
        15 => "UFCS_CURR",
        _ => return,
    };
    let root = vot_root();
    let cur_ok = rdline(&format!("{}/{}/force_active", root, cnode)).as_deref() == Some("1");
    let cool_ok = rdline(&format!("{}/COOL_DOWN/force_active", root)).as_deref() == Some("1");
    let fv_ok = rdline(&format!("{}/FV_MAX/force_active", root)).as_deref() == Some("1");
    let ok = cur_ok && cool_ok && fv_ok;
    if ok {
        // 外部清零已停止且超过活跃窗口：复位连续计数，下次再出现时按新一轮首次检测处理
        if st().cv.force_external_clear_ms != 0
            && now.saturating_sub(st().cv.force_external_clear_ms) > FORCE_CLEAR_ACTIVE_MS
        {
            st().cv.force_clear_streak = 0;
        }
        return;
    }
    // 仅 COOL_DOWN 被复位（实测 OPLUS 充电栈每 ~2s 复位它）：只是正常回收，不算"外部清零"。
    // 静默补回 COOL_DOWN=0 强控即可，不更新 force_external_clear_ms、不告警、不切 2s 快巡，避免日志刷屏。
    if cur_ok && fv_ok && !cool_ok {
        if st().cv.force_external_clear_ms != 0
            && now.saturating_sub(st().cv.force_external_clear_ms) > FORCE_CLEAR_ACTIVE_MS
        {
            st().cv.force_clear_streak = 0;
        }
        let _ = vot_force("COOL_DOWN", 0);
        return;
    }
    st().cv.force_external_clear_ms = now;
    st().cv.force_clear_streak = st().cv.force_clear_streak.saturating_add(1);
    // 日志限频：新一轮首次检测立即打印，之后每 30s 最多一条，避免 feather.log 被刷爆
    if st().cv.force_clear_streak == 1
        || st().cv.force_clear_log_ms == 0
        || now.saturating_sub(st().cv.force_clear_log_ms) >= FORCE_CLEAR_LOG_MS
    {
        st().cv.force_clear_log_ms = now;
        let nodes = force_reset_nodes(cur_ok, cool_ok, fv_ok, cnode);
        logmsg(&format!(
            "cvchg: 检测到外部复位 {} 强控，重新补票 target={}mA (连续 {} 次)",
            nodes, st().cv.target_current, st().cv.force_clear_streak
        ));
    }
    let _ = apply_forces(eff);
    st().cv.last_written_ma = -1;
    let tgt = st().cv.target_current;
    let _ = write_current(tgt, chgtype, true);
}

// ------------------------------------------------------------ 内核钩子同步 ----
fn check_ladder_health() {
    let p = format!("{}/puc_stat", kmod_param_dir());
    let Some(line) = rdline(&p) else { return };
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 4 {
        return;
    }
    let kp_ok = parts[2] == "1";
    let poisoned = parts[3] == "1";
    if kp_ok && !poisoned {
        st().cv.ladder_dead = false;
        return;
    }
    let was_dead = st().cv.ladder_dead;
    st().cv.ladder_dead = true;
    if st().cv.ladder_hook_on {
        logmsg(&format!("cvchg: puc_stat 异常 [{}] -> 关闭 ladder_hook", line));
        let _ = cv_param_set("ladder_hook", "0");
        st().cv.ladder_hook_on = false;
    } else if !was_dead {
        logmsg(&format!("cvchg: puc_stat 异常 [{}] -> 禁用 ladder_hook 并按低恒压包络保护", line));
    }
}

fn sync_kernel_hooks(s: &Sample, eff: &EffThresholds) {
    let kmod_en = st().c.cvchg_kmod_enable != 0;
    let max_t = st().c.cvchg_max_temp as i64;
    let proto_managed = s.chgtype == 8 || s.chgtype == 15;
    let allow = kmod_en
        && st().cv.engaged
        && !st().cv.high_temp_hold
        && !st().cv.plc_hold
        && !st().cv.failsafe_latched
        && s.temp01 < max_t
        && proto_managed;
    // 严格限定仅在受控协议（UFCS/PPS）且未触发掉压熔断时才允许 warm_hook；
    // 避免 PD(6)/5V 或 drop_latched 交还原厂后原厂 44℃ 温控被失效。
    let warm_allow = s.online
        && proto_managed
        && st().cv.drop_count < MAX_REENGAGE
        && (st().cv.engaged || st().cv.cap_valid)
        && !st().cv.high_temp_hold
        && !st().cv.plc_hold
        && !st().cv.failsafe_latched
        && !st().cv.done_full
        && s.temp01 < max_t;

    // 1. full_hook
    if let Some(cur) = cv_param_bool("full_hook") {
        let want = allow && st().c.cvchg_full_hook != 0;
        if want {
            if (!st().cv.full_hook_on || !cur) && cv_param_set("full_hook", "1") {
                st().cv.full_hook_on = true;
                logmsg(&format!("cvchg: full_hook=1 type={}", s.chgtype));
            }
        } else if st().cv.full_hook_on || cur {
            let _ = cv_param_set("full_hook", "0");
            st().cv.full_hook_on = false;
        }
    } else {
        st().cv.full_hook_on = false;
    }

    // 2. ladder_hook & ladder_vbat
    if let Some(cur) = cv_param_bool("ladder_hook") {
        let want = allow
            && st().c.cvchg_ladder_hook != 0
            && eff.setpoint >= 4500
            && !st().cv.ladder_dead;
        if want {
            if eff.ladder_mv != st().cv.ladder_mv_last {
                // 下调 ladder_vbat 时先关钩子原子还原旧表，再以新值重开，确保下调立即生效
                if st().cv.ladder_hook_on && eff.ladder_mv < st().cv.ladder_mv_last {
                    let _ = cv_param_set("ladder_hook", "0");
                    st().cv.ladder_hook_on = false;
                }
                if cv_param_set("ladder_vbat", &eff.ladder_mv.to_string()) {
                    st().cv.ladder_mv_last = eff.ladder_mv;
                }
            }
            if (!st().cv.ladder_hook_on || !cur)
                && cv_param_set("ladder_vbat", &eff.ladder_mv.to_string())
                && cv_param_set("ladder_hook", "1")
            {
                st().cv.ladder_mv_last = eff.ladder_mv;
                st().cv.ladder_hook_on = true;
                logmsg(&format!("cvchg: ladder_hook=1 ladder_vbat={}mV sp={}mV", eff.ladder_mv, eff.setpoint));
                check_ladder_health();
            }
        } else if st().cv.ladder_hook_on || cur {
            let _ = cv_param_set("ladder_hook", "0");
            st().cv.ladder_hook_on = false;
        }
    } else {
        st().cv.ladder_hook_on = false;
    }

    // 3. warm_hook（44.0℃ -> 50.0℃，保留 51.0℃+ 原厂过温强杀）
    if let Some(cur) = cv_param_bool("warm_hook") {
        let want = kmod_en && warm_allow && st().c.cvchg_warm_hook != 0;
        if want {
            if (!st().cv.warm_hook_on || !cur) && cv_param_set("warm_hook", "1") {
                st().cv.warm_hook_on = true;
                logmsg(&format!("cvchg: warm_hook=1 temp={:.1}℃", s.temp01 as f64 / 10.0));
            }
        } else if st().cv.warm_hook_on || cur {
            let _ = cv_param_set("warm_hook", "0");
            st().cv.warm_hook_on = false;
        }
    } else {
        st().cv.warm_hook_on = false;
    }

    // 4. pdo_hook（仅 UFCS 接管期自愈 ADSP ufcs_power_ready 超时）
    if let Some(cur) = cv_param_bool("pdo_hook") {
        let want = allow && s.chgtype == 15 && st().c.cvchg_pdo_hook != 0;
        if want {
            if (!st().cv.pdo_hook_on || !cur) && cv_param_set("pdo_hook", "1") {
                st().cv.pdo_hook_on = true;
                logmsg("cvchg: pdo_hook=1 (UFCS ADSP ufcs_power_ready 自愈)");
            }
        } else if st().cv.pdo_hook_on || cur {
            let _ = cv_param_set("pdo_hook", "0");
            st().cv.pdo_hook_on = false;
        }
    } else {
        st().cv.pdo_hook_on = false;
    }
}

// ------------------------------------------------------------ 释放与全部还原 ----
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseMode {
    Full,
    KeepThermal,
    KeepChgDisable,
}

fn release_session(mode: ReleaseMode) {
    // 安全软移交顺序（防止高功率充电中被打断）：
    // 1. 先确保 mmi_charging_enable=1（防打断 TIMER_RESET 2s 脉冲导致永久不充电）
    let _ = mmi_restore();
    // 2. 再释放电流/电压/温控 votable，让原厂策略先平滑接管稳态电流与浮充电压
    for v in VOT_NODES.iter().chain(STOCK_HANDOVER_NODES.iter()) {
        if mode == ReleaseMode::KeepChgDisable && *v == "CHG_DISABLE" {
            continue;
        }
        let _ = vot_clear(v);
    }
    // 3. 最后清零 4 处可逆内核钩子与临时 VOOC 禁用
    clear_kernel_hooks();
    restore_vooc_temp_disable();

    let cv = &mut st().cv;
    cv.engaged = false;
    cv.active_proto = 0;
    cv.last_chgtype = 0;
    cv.cv_only = false;
    cv.cv_unlock_hits = 0;
    cv.term_hits = 0;
    cv.drop_lo_since_ms = 0;
    cv.freeze_raise = false;
    cv.pid_integral = 0;
    cv.pid_last_error = 0;
    cv.failsafe_hits = 0;
    cv.failsafe_since_ms = 0;
    cv.failsafe_last_hit_ms = 0;
    if mode != ReleaseMode::KeepChgDisable {
        cv.failsafe_latched = false;
    }
    cv.write_fail = false;
    cv.gauge_last_vbat = 0;
    cv.gauge_last_ibat = -1;
    cv.gauge_change_ms = 0;
    cv.gauge_dv_mv = 0;
    cv.gauge_dt_ms = 1000;
    cv.gauge_fresh = false;
    cv.gauge_seen_fresh = false;
    cv.gauge_stale = false;
    cv.gauge_slow_mode = false;
    cv.gauge_rearm_ms = 0;
    cv.gauge_engage_ms = 0;
    cv.saw_high_v = false;
    cv.adapter_peak_ibat = 0;
    cv.tr_peak_ready_ms = 0;
    cv.tr_pre_ibat = 0;
    cv.tr_eval_due_ms = 0;
    cv.tr_is_peak_boost = false;
    cv.tr_eval_is_peak_boost = false;
    cv.tr_fallback_to_ufcs = false;
    cv.throttle_hits = 0;
    cv.renegotiate_until_ms = 0;
    cv.tr_phase = TimerResetPhase::Idle;
    cv.tr_until_ms = 0;
    cv.last_written_ma = -1;
    cv.force_check_ms = 0;
    cv.force_external_clear_ms = 0;
    cv.force_clear_streak = 0;
    cv.force_clear_log_ms = 0;
    cv.pwr_glitch_active = false;
    cv.pwr_glitch_until_ms = 0;
    cv.pwr_glitch_log_ms = 0;
    cv.pwr_prev_vbus_mv = 0;
    cv.pwr_prev_ibat_ma = 0;
    cv.last_fv_mv = 0;
    cv.tv_derate_mv = 0;
    cv.th_hist.clear();
    cv.th_hist_last_ms = 0;
    cv.th_pred = 0;

    if mode == ReleaseMode::KeepThermal {
        cv.dropped_to_5v = true;
    } else {
        cv.thermal_init = false;
        cv.dropped_to_5v = false;
        cv.target_current = 0;
        cv.thermal_drop_ms = 0;
        cv.ceiling = 0;
        cv.ith_cur = 0;
        cv.th_rem_ma_ms = 0;
    }
}

/// 真实拔线 / 停用 / 退出时清空本次插线会话级状态（协议记忆、重协商计数、退档自愈计数）
fn reset_plug_session() {
    let cv = &mut st().cv;
    cv.proto_synced = false;
    cv.plc_hold = false;
    cv.done_full = false;
    cv.drop_count = 0;
    cv.drop_limit_logged = false;
    cv.timer_reset_count = 0;
    cv.peak_boost_count = 0;
    cv.tr_is_peak_boost = false;
    cv.tr_eval_is_peak_boost = false;
    cv.tr_ineffective_streak = 0;
    cv.session_fast_proto = 0;
    cv.session_peak_cap_ma = 0;
    cv.fallback_since_ms = 0;
    cv.fallback_cool_hits = 0;
    cv.fallback_recover_tried = 0;
    cv.force_check_ms = 0;
    cv.force_external_clear_ms = 0;
    cv.force_clear_streak = 0;
    cv.force_clear_log_ms = 0;
    cv.pwr_glitch_active = false;
    cv.pwr_glitch_until_ms = 0;
    cv.pwr_glitch_log_ms = 0;
    cv.pwr_prev_vbus_mv = 0;
    cv.pwr_prev_ibat_ma = 0;
    cv.pwr_last_glitch_ms = 0;
    cv.glitch_fallback_tried = 0;
    cv.tr_fallback_to_ufcs = false;
    cv.tv_derate_mv = 0;
    cv.last_fv_mv = 0;
}

fn has_any_active_artifact() -> bool {
    let cv = &st().cv;
    cv.engaged
        || cv.proto_synced
        || cv.full_hook_on
        || cv.ladder_hook_on
        || cv.warm_hook_on
        || cv.pdo_hook_on
        || cv.failsafe_latched
        || cv.high_temp_hold
        || cv.plc_hold
        || cv.done_full
        || cv.dropped_to_5v
        || cv.drop_count > 0
        || cv.session_fast_proto != 0
        || cv.timer_reset_count > 0
        || cv.peak_boost_count > 0
        || cv.fallback_recover_tried > 0
        || cv.glitch_fallback_tried > 0
        || cv.tr_phase != TimerResetPhase::Idle
        || cv.mmi_stuck_zero
        || cv.tr_wakelock_held
}

pub fn is_failsafe_guard_active() -> bool {
    st().cv.failsafe_latched
}

/// 供守护进程停止、enable=0、restore 命令或 cvchg_enable=0 调用：
/// 采用安全软移交：若正处 FAILSAFE 过压期且插电高压，保留 CHG_DISABLE=1 不裸奔；
/// 若仍插着充电线，仅归零全部 4 处钩子（0000 纯旁路），延后至拔线或守护退出时再 rmmod cvchg。
pub fn cvchg_restore_all() {
    let wired_on = wired_online() == Some(true);
    let live_vbat = fetch_sample_core(false).map(|s| s.vbat_mv).unwrap_or(st().cv.last_sample.vbat_mv);
    let keep_ov_guard = st().cv.failsafe_latched && wired_on && live_vbat >= FAILSAFE_RECOVER_MV;

    if has_any_active_artifact() {
        if keep_ov_guard {
            logmsg(&format!(
                "cvchg: 安全软移交——电芯仍处 FAILSAFE 过压期 ({}mV >= {}mV)，释放其余强控与钩子但保留 CHG_DISABLE=1 直至拔线/回落",
                live_vbat, FAILSAFE_RECOVER_MV
            ));
        } else {
            logmsg("cvchg: 安全软移交——先归还 votable 再清零内核钩子，交还原厂充电策略");
        }
    }
    if keep_ov_guard {
        let _ = vot_force("CHG_DISABLE", 1);
    }
    release_session(if keep_ov_guard { ReleaseMode::KeepChgDisable } else { ReleaseMode::Full });
    if st().c.enable == 0 || st().c.cvchg_enable == 0 || st().c.cvchg_kmod_enable == 0 {
        if wired_on && kmod_available() {
            close_ctl_fd();
            logmsg("cvchg: 检测到外接充电在线，4 处钩子已归零旁路，延后至拔线或退出时卸载 cvchg.ko");
        } else {
            unload_kmod_if_loaded(if st().c.enable == 0 {
                "模块停用/还原"
            } else if st().c.cvchg_enable == 0 {
                "闭环控充关闭"
            } else {
                "内核协同关闭"
            });
        }
    }
    reset_plug_session();
    st().cv.high_temp_hold = false;
    st().cv.high_temp_logged = false;
    st().cv.phase = if keep_ov_guard { "failsafe".into() } else { "off".into() };
    st().cv.next_due = if keep_ov_guard || st().cv.mmi_stuck_zero {
        Some(Instant::now() + Duration::from_secs(1))
    } else {
        None
    };
}

/// 守护进程退出时调用：先释放全部强控（含 CHG_DISABLE，避免无守护进程守望时永久禁充）与钩子，
/// 再干净卸载 cvchg.ko，保证零内核残留。
pub fn cvchg_shutdown() {
    release_session(ReleaseMode::Full);
    release_tr_wakelock();
    reset_plug_session();
    st().cv.high_temp_hold = false;
    st().cv.high_temp_logged = false;
    st().cv.phase = "off".into();
    st().cv.next_due = None;
    unload_kmod_if_loaded("守护进程退出");
}

// ------------------------------------------------------------ 速度型 PI 温控闭环 ----
fn thermal_reset_window(temp01: i64, now: u64) {
    let cv = &mut st().cv;
    cv.thermal_last_ms = now;
    cv.th_rem_ma_ms = 0;
    cv.th_hist.clear();
    cv.th_hist.push((now, temp01));
    cv.th_hist_last_ms = now;
    cv.th_pred = temp01;
}

/// 临界阻尼速度型 PI 温控外环：dI/dt = -(Kp*dT/dt + Ki*(T - T*))*scale(I)
fn thermal_step(s: &Sample, eff: &EffThresholds, cap: i64, floor: i64, target: i64, now: u64) -> (i64, i64) {
    let temp01 = s.temp01;
    let cv_only = st().cv.cv_only;
    let discharging = s.discharging;
    let high_v = v_high_ok(s);
    let ibat_ma = s.ibat_ma;
    if cap <= 0 {
        st().cv.th_pred = temp01;
        return (0, temp01);
    }
    if !st().cv.thermal_init {
        st().cv.ith_cur = cap;
        thermal_reset_window(temp01, now);
        st().cv.thermal_init = true;
    } else if st().cv.th_hist.is_empty() || now.saturating_sub(st().cv.thermal_last_ms) > 15_000 {
        // 深度休眠唤醒或采样断档 >15s 时重置滑窗，避免跨越休眠算出虚假温升斜率
        thermal_reset_window(temp01, now);
    }

    if now.saturating_sub(st().cv.th_hist_last_ms) >= 5000 {
        st().cv.th_hist.push((now, temp01));
        st().cv.th_hist_last_ms = now;
    }
    st().cv.th_hist.retain(|(ts, _)| now.saturating_sub(*ts) <= 30_000);
    if st().cv.th_hist.is_empty() {
        st().cv.th_hist.push((now, temp01));
    }
    if cap < floor {
        st().cv.thermal_last_ms = now;
        st().cv.th_pred = temp01;
        st().cv.ith_cur = cap;
        return (cap, temp01);
    }
    let (ref_ts, ref_t) = st().cv.th_hist[0];
    let span_ms = now.saturating_sub(ref_ts);
    let mut slope60 = if span_ms >= 15_000 {
        let denom = span_ms.max(20_000) as i64;
        (temp01 - ref_t) * 60_000 / denom
    } else {
        0
    };
    slope60 = slope60.clamp(-30, 40);

    // 单向正向外推 [0, +0.8℃]
    let pred_add = (slope60 * 25 / 60).clamp(0, 8);
    let pred = temp01 + pred_add;
    st().cv.th_pred = pred;

    let dt_ms = now.saturating_sub(st().cv.thermal_last_ms).min(5000) as i64;
    st().cv.thermal_last_ms = now;
    if dt_ms > 0 {
        let err = temp01 - target;
        let ith = st().cv.ith_cur;
        // 显著回温到安全区（比目标低 >=2.0℃、<=44.0℃ 且电芯电压留有 >=20mV 裕量）：允许快速恢复天花板，避免长驻低功率
        let vbat_safe_raise = s.soc < SOC_CV_ONLY && s.vbat_mv < eff.setpoint - 20 && temp01 <= 440;
        let cool_recover = err <= -20 && temp01 <= 440 && !discharging && high_v && s.vbat_mv < eff.setpoint - 20;
        let rate_ma_s = if err >= -8 || ith < cap {
            // 非对称死区 [-0.4℃, +0.1℃]
            let eff_err = if err >= 2 {
                err - 1
            } else if err <= -5 {
                err + 4
            } else {
                0
            };
            let slope_term = if slope60 > 0 {
                if err < -6 {
                    0
                } else if err < -2 {
                    5 * slope60 / 2
                } else {
                    5 * slope60
                }
            } else {
                10 * slope60
            };
            let min_scale = if cool_recover { 10 } else { 5 };
            let scale10 = (ith * 10 / 5000).clamp(min_scale, 18);
            let mut raw_rate = -(slope_term + 2 * eff_err) * scale10 / 10;
            // 严苛升流门控 + Anti-Windup（显著降温恢复区放宽斜率与 4A 以下低流滞后死锁，且电压安全时允许天花板恢复）
            let block_cv = cv_only && !vbat_safe_raise;
            let block_slope = if cool_recover { slope60 > 5 } else { slope60 > 0 };
            let windup_floor = if cool_recover { 4000 } else { 2500 };
            let block_windup = ith >= windup_floor && ibat_ma < ith - 600;
            let block_span = !cool_recover && span_ms < 15_000;
            if raw_rate > 0
                && (err > -3 || block_span || block_slope || block_cv || discharging || !high_v || block_windup)
            {
                raw_rate = 0;
            }
            // 重度超温兜底：超目标 >=1.5℃ 且未降温时保底 -80 mA/s
            if err >= 15 && slope60 >= 0 && raw_rate > -80 {
                raw_rate = -80;
            }
            let max_up = if cool_recover { 80 } else { 22 };
            raw_rate.clamp(-120, max_up)
        } else {
            0
        };
        let delta = if rate_ma_s == 0 {
            st().cv.th_rem_ma_ms = 0;
            0
        } else {
            let accum = st().cv.th_rem_ma_ms + rate_ma_s * dt_ms;
            st().cv.th_rem_ma_ms = accum % 1000;
            accum / 1000
        };
        if delta < 0 {
            st().cv.thermal_drop_ms = now;
        }
        let next_ith = (ith + delta).clamp(floor, cap);
        if next_ith == floor || next_ith == cap {
            st().cv.th_rem_ma_ms = 0;
        }
        st().cv.ith_cur = next_ith;
        if st().cv.thermal_drop_ms > 0
            && !cv_only
            && next_ith >= cap * 90 / 100
            && st().cv.target_current >= cap * 80 / 100
            && temp01 <= target - 20
        {
            st().cv.thermal_drop_ms = 0;
        }
    } else {
        st().cv.ith_cur = st().cv.ith_cur.clamp(floor, cap);
    }
    (st().cv.ith_cur, pred)
}

// ------------------------------------------------------------ 电量计新鲜度 & CV_ONLY ----
fn update_gauge_freshness(s: &Sample, now: u64) {
    let cv = &mut st().cv;
    if cv.gauge_change_ms == 0 {
        cv.gauge_last_vbat = s.vbat_mv;
        cv.gauge_last_ibat = s.ibat_ma;
        cv.gauge_change_ms = now;
        cv.gauge_dv_mv = 0;
        cv.gauge_dt_ms = 1000;
        cv.gauge_fresh = false;
        cv.gauge_seen_fresh = false;
        cv.gauge_stale = false;
        cv.gauge_slow_mode = false;
        return;
    }
    if s.vbat_mv != cv.gauge_last_vbat || s.ibat_ma != cv.gauge_last_ibat {
        let dt = now.saturating_sub(cv.gauge_change_ms).clamp(100, 60_000);
        cv.gauge_dv_mv = s.vbat_mv - cv.gauge_last_vbat;
        cv.gauge_dt_ms = dt;
        cv.gauge_last_vbat = s.vbat_mv;
        cv.gauge_last_ibat = s.ibat_ma;
        cv.gauge_change_ms = now;
        cv.gauge_fresh = true;
        cv.gauge_seen_fresh = true;
        cv.gauge_stale = false;
        if cv.gauge_engage_ms == 0 || now.saturating_sub(cv.gauge_engage_ms) >= 6000 {
            if dt >= 3500 {
                cv.gauge_slow_mode = true;
            } else if dt <= 2200 {
                cv.gauge_slow_mode = false;
            }
        }
    } else {
        cv.gauge_fresh = false;
        cv.gauge_stale = now.saturating_sub(cv.gauge_change_ms) >= 2500;
    }

    let need_rearm = st().cv.engaged
        && !st().cv.failsafe_latched
        && s.online
        && (s.chgtype == 8 || s.chgtype == 15)
        && st().cv.gauge_slow_mode
        && (st().cv.gauge_engage_ms == 0 || now.saturating_sub(st().cv.gauge_engage_ms) >= 6000)
        && (st().cv.gauge_rearm_ms == 0 || now.saturating_sub(st().cv.gauge_rearm_ms) >= 15_000);
    if need_rearm {
        let _ = vot_clear("GAUGE_UPDATE");
        if !vot_force("GAUGE_UPDATE", GAUGE_RATE) {
            st().cv.write_fail = true;
        }
        st().cv.gauge_rearm_ms = now;
        logv(&format!("cvchg: GAUGE_REARM dt={}ms -> GAUGE_UPDATE={}", st().cv.gauge_dt_ms, GAUGE_RATE));
    }
}

fn update_cv_only(s: &Sample, eff: &EffThresholds) {
    let th_target = st().c.cvchg_thermal_target as i64;
    if st().cv.cv_only {
        // 电压优先防抖：
        // - 正常恒压降流阶段保持严格 40mV 滞回（4490mV，6 拍确认），消除 4510mV 误解锁反冲撞 HARD_RED；
        // - 仅当此前真实经历过温控降流（thermal_drop_ms > 0）且已回落至安全低温区（<=44.0℃）与低电流时，
        //   才放宽至 setpoint-20mV（4510mV，3 拍确认）以便降温后顺着电压裕量平滑恢复功率。
        let thermal_recovering = st().cv.thermal_drop_ms > 0
            && s.temp01 <= th_target - 15
            && s.temp01 <= 440
            && st().cv.cap_current > 0
            && st().cv.target_current < st().cv.cap_current * 55 / 100;
        let unlatch_vbat = if thermal_recovering {
            eff.setpoint - 20
        } else {
            eff.setpoint - 40
        };
        if s.soc < SOC_CV_ONLY && s.vbat_mv < unlatch_vbat {
            st().cv.cv_unlock_hits += 1;
            let need = if thermal_recovering { 3 } else { 6 };
            if st().cv.cv_unlock_hits >= need {
                st().cv.cv_only = false;
                st().cv.cv_unlock_hits = 0;
                st().cv.freeze_raise = false;
                logmsg(&format!(
                    "cvchg: CV_UNLATCH soc={} vbat={}mV sp={}mV temp={:.1}℃ -> 按电压裕量恢复升流",
                    s.soc,
                    s.vbat_mv,
                    eff.setpoint,
                    s.temp01 as f64 / 10.0
                ));
            }
        } else {
            st().cv.cv_unlock_hits = 0;
        }
        return;
    }
    if s.soc >= SOC_CV_ONLY || s.vbat_mv >= eff.setpoint {
        st().cv.cv_only = true;
        if st().cv.engaged {
            if !s.discharging && s.ibat_ma > 0 && st().cv.target_current > s.ibat_ma {
                st().cv.target_current = s.ibat_ma;
            }
            if st().cv.target_current > st().cv.cap_current {
                st().cv.target_current = st().cv.cap_current;
            }
            if st().cv.target_current < 300 && s.vbat_mv < eff.setpoint {
                st().cv.target_current = 300;
            }
            let tgt = st().cv.target_current;
            let _ = write_current(tgt, s.chgtype, false);
            logmsg(&format!("cvchg: CV_ONLY soc={} vbat={}mV target={}mA", s.soc, s.vbat_mv, tgt));
        }
    }
}

/// 计算 UFCS 接管初始目标电流（按电压/温度/双芯压差裕量分层：低电压宽裕量直接贴合 120W 30s 峰值窗口，
/// 物理斜率由内核 oplus_ufcs_current_work +200mA/200ms 平滑约束；近恒压或双芯压差偏大则保守起步）。
fn calc_ufcs_init_target(
    s: &Sample,
    eff: &EffThresholds,
    cap: i64,
    ceil: i64,
    th_target: i64,
    cv_only: bool,
) -> i64 {
    let mut tc = if s.vbus_mv >= high_v_mv(s.chgtype) && !s.discharging && s.ibat_ma > 0 {
        s.ibat_ma
    } else {
        0
    };
    if !cv_only {
        if s.chgtype == 15 && cap > 0 && s.vbat_diff_mv < CELL_DIFF_SAFE_MV {
            let margin = eff.setpoint - s.vbat_mv;
            let init_pct = if margin >= 350 && s.soc < 70 && s.temp01 <= (th_target - 20).min(435) {
                80
            } else if margin >= 220 && s.soc < 75 && s.temp01 <= (th_target - 15).min(440) {
                60
            } else if margin >= 120 && s.soc < 80 && s.temp01 <= (th_target - 10).min(445) {
                40
            } else {
                0
            };
            let ufcs_init = if init_pct > 0 { (cap * init_pct / 100).max(2000) } else { 2000 };
            tc = tc.max(ufcs_init);
            // 高 SOC / 电压裕量偏小起步保护：按实测 IR 压升（~41mΩ）取保守 18mA/mV 限流，
            // 避免高 SOC 直接插枪时大电流起步把 vbat 顶过 FAILSAFE 红线（低 SOC 裕量大时不生效）。
            if s.soc >= 65 && margin < 400 {
                let ir_safe = (margin.max(0) * 18).clamp(1200, 5600);
                tc = tc.min(ir_safe);
            }
        } else {
            tc = tc.max(2000);
        }
    } else if tc < 300 && s.vbat_mv < eff.setpoint {
        tc = 300;
    }
    tc.min(cap).min(ceil).max(0)
}

fn set_initial_target(s: &Sample, eff: &EffThresholds, now: u64) {
    let floor = st().c.cvchg_derate_floor as i64;
    let target = st().c.cvchg_thermal_target as i64;
    let (ceil_init, _) = thermal_step(s, eff, st().cv.cap_current, floor, target, now);
    st().cv.ceiling = ceil_init;
    if s.chgtype == 8 {
        let mut tc = if s.vbus_mv >= high_v_mv(s.chgtype) && !s.discharging && s.ibat_ma > 0 {
            s.ibat_ma
        } else {
            0
        };
        if !st().cv.cv_only {
            if s.vbat_mv >= 4300 || s.soc >= 75 {
                let pps_init = (s.ibat_ma + 500).clamp(1200, 2000);
                tc = tc.max(pps_init);
            } else {
                tc = tc.max(1500);
            }
        } else if tc < 300 && s.vbat_mv < eff.setpoint {
            tc = 300;
        }
        st().cv.target_current = tc.min(st().cv.cap_current).min(ceil_init).max(0);
    } else {
        st().cv.target_current =
            calc_ufcs_init_target(s, eff, st().cv.cap_current, ceil_init, target, st().cv.cv_only);
    }
}

// ------------------------------------------------------------ 电压 PID 与 PPS 包络 ----
fn pid_step(s: &Sample, eff: &EffThresholds, dt_ms_in: u64, pps_env: i64) -> bool {
    let dt_ms = dt_ms_in.max(1) as i64;
    let error = eff.setpoint - s.vbat_mv;
    let cv = &mut st().cv;

    let pps_db = s.chgtype == 8
        && !s.discharging
        && cv.gauge_seen_fresh
        && s.vbat_mv < eff.stop
        && cv.target_current < s.ibat_ma + 220
        && (!cv.gauge_slow_mode || s.vbat_mv < eff.warn);

    if error > 0 && !cv.freeze_raise && (!cv.gauge_stale || pps_db) {
        cv.pid_integral += error * dt_ms / 1000;
    } else if error < 0 {
        if cv.pid_integral > 0 {
            cv.pid_integral /= 4;
        }
        let mut step = error * dt_ms / 1000;
        if step == 0 {
            step = -1;
        }
        cv.pid_integral += step;
    } else if error == 0 {
        cv.pid_integral = cv.pid_integral * 3 / 4;
    }
    cv.pid_integral = cv.pid_integral.clamp(-INTEGRAL_CLAMP, INTEGRAL_CLAMP);

    let mut deriv_dt = dt_ms;
    if cv.gauge_fresh && (cv.gauge_dt_ms as i64) > deriv_dt {
        deriv_dt = (cv.gauge_dt_ms as i64).min(10_000);
    }
    let raw_deriv = (error - cv.pid_last_error) * 10_000 / deriv_dt;
    cv.pid_last_error = error;
    // 深度恒流区（UFCS 且 vbat < eff.warn 且前瞻电压 vbat+dv < eff.stop）：
    // 屏蔽 500ms 快速爬坡期间正常 IR 压升触发的负向微分踢腿；逼近 warn 或大压升冲向 stop 时完整保留微分制动。
    let deriv = if s.chgtype == 15
        && s.vbat_mv < eff.warn
        && s.vbat_mv + cv.gauge_dv_mv.max(0) < eff.stop
        && raw_deriv < 0
    {
        0
    } else {
        raw_deriv
    };
    let p = KP * error + KI * cv.pid_integral + KD * deriv;

    let mut adjust: i64 = if p > 0 { 1 } else if p < 0 { -1 } else { 0 };
    if s.vbat_mv > eff.setpoint && adjust > 0 {
        adjust = 0;
    }
    if s.vbat_mv < eff.setpoint
        && adjust < 0
        && (s.vbat_mv < eff.stop
            || !cv.gauge_fresh
            || cv.gauge_dv_mv < 8
            || s.vbat_mv + cv.gauge_dv_mv < eff.setpoint)
    {
        adjust = 0;
    }
    let ceil_cap = cv.ceiling.min(cv.cap_current);
    // 温控降温恢复通道：仅在确实经历过温控降流且已回落至安全低温区（<=44.0℃）与安全电压裕量（< setpoint-20mV）时，
    // 放行温和恢复升流，避免被 eff.stop 或 UFCS 50mA 向下取整量化长期卡死在低功率；正常恒压段绝不绕过 eff.stop。
    let cool_recovery_raise = s.soc < SOC_CV_ONLY
        && !cv.cv_only
        && !cv.freeze_raise
        && cv.thermal_drop_ms > 0
        && s.temp01 <= 440
        && s.vbat_mv < eff.setpoint - 20
        && ceil_cap > 0
        && cv.target_current < ceil_cap * 80 / 100;

    if adjust > 0 {
        if s.vbat_mv >= eff.stop && !cool_recovery_raise {
            adjust = 0;
        }
        if s.vbat_mv >= eff.warn && !cv.freeze_raise && !cool_recovery_raise {
            cv.warn_tick = (cv.warn_tick + 1) % 2;
            if cv.warn_tick == 1 {
                adjust = 0;
            }
        }
        if (cv.gauge_stale && !pps_db) || cv.freeze_raise || cv.cv_only {
            adjust = 0;
        }
    }

    if cv.cv_only && cv.target_current < 300 && s.vbat_mv < eff.setpoint && adjust == 0 {
        let mut tc = 300i64.min(cv.ceiling).min(cv.cap_current);
        if pps_env > 0 {
            tc = tc.min(pps_env);
        }
        cv.target_current = tc.max(0);
        return cv.target_current != cv.last_written_ma;
    }
    if adjust != 0 {
        let mut coarse_step = RAMP_COARSE_MA;
        let mut coarse_ok = false;
        if adjust > 0 && !cv.gauge_stale && cv.cap_current > 0 {
            if s.chgtype == 8 {
                if coarse_step > 0
                    && cv.gauge_seen_fresh
                    && cv.target_current < cv.cap_current * RAMP_COARSE_BELOW_PCT / 100
                {
                    if cv.gauge_slow_mode {
                        if cv.gauge_fresh && s.vbat_mv < eff.warn {
                            coarse_step = coarse_step.min(150);
                            coarse_ok = true;
                        }
                    } else if s.vbat_mv < eff.setpoint - 220 && s.soc < 75 {
                        coarse_step = coarse_step.min(300);
                        coarse_ok = true;
                    } else if s.vbat_mv < eff.warn {
                        coarse_step = coarse_step.min(200);
                        coarse_ok = true;
                    } else if cool_recovery_raise {
                        coarse_step = coarse_step.min(100);
                        coarse_ok = true;
                    }
                }
            } else {
                // UFCS：移除 85% 断崖，低电压宽裕量下全程以电压分层步进快速爬满 100% cap（物理斜率由内核 +200mA/200ms 护航）；
                // 宽裕量冷启动期允许先于首帧 gauge_seen_fresh 爬坡（gauge_stale 仍 2.5s 强熔断）；近 warn 自动退回精细 +1%/半频。
                let ufcs_margin = eff.setpoint - s.vbat_mv;
                let ufcs_balanced = s.vbat_diff_mv < CELL_DIFF_SAFE_MV;
                let ufcs_cold_ok = ufcs_balanced && ufcs_margin >= 220 && s.soc < 75 && s.temp01 <= 435;
                if cv.gauge_seen_fresh || ufcs_cold_ok {
                    if ufcs_balanced && s.vbat_mv < eff.warn {
                        if ufcs_margin >= 220 && s.temp01 <= 440 {
                            coarse_step = 1000;
                        } else if ufcs_margin >= 120 {
                            coarse_step = 500;
                        } else {
                            coarse_step = 250;
                        }
                        coarse_ok = true;
                    } else if !ufcs_balanced
                        && cv.gauge_seen_fresh
                        && s.vbat_mv < eff.warn
                        && cv.target_current < cv.cap_current * RAMP_COARSE_BELOW_PCT / 100
                    {
                        coarse_step = 200;
                        coarse_ok = true;
                    } else if cool_recovery_raise && cv.gauge_seen_fresh {
                        coarse_step = 150;
                        coarse_ok = true;
                    }
                }
            }
        }
        let mut next = if coarse_ok {
            cv.target_current + coarse_step
        } else {
            cv.target_current * (100 + adjust) / 100
        };
        if adjust > 0 {
            // UFCS 按 50mA 向下取整量化：确保正向步进至少 +50mA，防止 +1% 被截断归零
            let min_inc = if s.chgtype == 15 { 50 } else { 1 };
            if next < cv.target_current + min_inc {
                next = cv.target_current + min_inc;
            }
        }
        if adjust < 0 && next >= cv.target_current && cv.target_current > 0 {
            next = cv.target_current - 1;
        }
        if !cv.cv_only && next < 500 {
            next = 500;
        } else if cv.cv_only && next < 300 && s.vbat_mv < eff.setpoint {
            next = 300;
        }
        next = next.min(cv.ceiling).min(cv.cap_current);
        if pps_env > 0 {
            next = next.min(pps_env);
        }
        cv.target_current = next.max(0);
        return cv.target_current != cv.last_written_ma;
    }
    if pps_env > 0 && cv.target_current > pps_env {
        cv.target_current = pps_env.min(cv.ceiling).min(cv.cap_current).max(0);
        return cv.target_current != cv.last_written_ma;
    }
    if cv.last_written_ma < 0 {
        let mut tc = cv.target_current.min(cv.ceiling).min(cv.cap_current);
        if pps_env > 0 {
            tc = tc.min(pps_env);
        }
        cv.target_current = tc.max(0);
        return true;
    }
    false
}

fn compute_pps_envelope(s: &Sample, eff: &EffThresholds) -> i64 {
    if s.chgtype != 8 || s.discharging || !v_high_ok(s) {
        return 0;
    }
    let cv = &st().cv;
    if s.vbat_mv >= eff.stop
        && s.ibat_ma >= 300
        && cv.gauge_fresh
        && cv.gauge_dv_mv >= 10
        && s.vbat_mv + cv.gauge_dv_mv >= eff.setpoint
    {
        return (s.ibat_ma - 250).max(500);
    }
    if cv.gauge_slow_mode && s.vbat_mv >= eff.warn {
        return if s.ibat_ma >= 300 { s.ibat_ma + 100 } else { 0 };
    }
    if s.vbat_mv >= eff.stop {
        return if s.ibat_ma >= 300 { (s.ibat_ma + 100).max(500) } else { 0 };
    }
    if s.vbat_mv >= eff.warn {
        return if s.ibat_ma >= 300 { s.ibat_ma + 250 } else { 0 };
    }
    let env = s.ibat_ma + if cv.gauge_slow_mode { 300 } else { 500 };
    if s.vbat_mv >= 4300 || s.soc >= 75 {
        env.max(1200)
    } else {
        env.max(1500)
    }
}

// ------------------------------------------------------------ 非阻塞 Timer Reset ----
/// 计算 TIMER_RESET 重协商完成瞬间的安全重入电流，杜绝盲目写回 10900mA 导致高电量撞 4548mV HARD_RED。
#[allow(clippy::too_many_arguments)]
fn calc_tr_reentry_target(
    s: &Sample,
    eff: &EffThresholds,
    cap: i64,
    ceil: i64,
    pre_ibat: i64,
    cv_only: bool,
    is_peak_boost: bool,
    cur_target: i64,
) -> i64 {
    if cap <= 0 {
        return 0;
    }
    let lim = if ceil > 0 { ceil.min(cap) } else { cap };
    if s.chgtype != 15 || cv_only {
        return cur_target.min(lim).max(300).min(lim);
    }
    let margin = eff.setpoint - s.vbat_mv;
    let balanced = s.vbat_diff_mv < CELL_DIFF_SAFE_MV;
    let base = pre_ibat.max(s.ibat_ma).max(1500);
    let safe = if s.vbat_mv >= eff.stop {
        base.min(cap * 50 / 100)
    } else if is_peak_boost && balanced && s.soc < 60 && margin >= 140 && s.temp01 <= 420 {
        (cap * 85 / 100).max(base)
    } else if balanced && s.soc < 65 && margin >= 240 && s.temp01 <= 435 {
        (cap * 80 / 100).max(base)
    } else if balanced && s.soc < 72 && margin >= 160 {
        (base + 1500).min(cap * 75 / 100)
    } else {
        (base + 800).min(cap * 60 / 100)
    };
    safe.min(lim).max(500).min(lim)
}

fn start_timer_reset(reason: &str, s: &Sample, now_inst: Instant, now: u64) {
    let is_peak = reason == "peak_burst_hold";
    // 「拉回 UFCS」用途（慢协议自愈 / 毛刺后 SVOOC 回拉）：WaitRenego 期间即使看到 SVOOC(14) 也不立即判失败，
    // 而是等 VOOC_DISABLE 脉冲生效后按 12s 超时或重协商回 UFCS/PPS 判定
    let is_fallback = reason == "fallback_to_ufcs" || reason == "glitch_fallback_to_ufcs";
    logmsg(&format!(
        "cvchg: TIMER_RESET #{} ({}) soc={} temp={:.1}℃ vbat={}mV ibat={}mA peak={}mA",
        st().cv.timer_reset_count + 1,
        reason,
        s.soc,
        s.temp01 as f64 / 10.0,
        s.vbat_mv,
        s.ibat_ma,
        st().cv.adapter_peak_ibat
    ));
    let _ = vot_clear("UFCS_CURR");
    st().cv.last_written_ma = -1;
    if is_fallback {
        // 拉回 UFCS 用途：显式确保 UFCS/PPS 未被禁用（清 disable 票），并无条件临时禁用 VOOC/SVOOC
        //（与 cvchg_vooc_enable 配置无关；脉冲结束后由 restore_vooc_temp_disable → apply_protocol_switches 还原）。
        let _ = set_disable_node("UFCS_DISABLE", false);
        let _ = set_disable_node("PPS_DISABLE", false);
        st().cv.vooc_temp_disabled = true;
        let _ = set_disable_node("VOOC_DISABLE", true);
    } else if st().c.cvchg_vooc_enable != 0 {
        st().cv.vooc_temp_disabled = true;
        let _ = set_disable_node("VOOC_DISABLE", true);
    }
    if st().p.sys == "/sys" && acquire_wakelock("feathertune_tr") {
        st().cv.tr_wakelock_held = true;
    }
    let mmi = mmi_path();
    if !journal::record(&mmi, "1") || !write_node_chmod(&mmi, "0", true) {
        logmsg("cvchg: TIMER_RESET mmi=0 写入失败，立即恢复");
        let _ = mmi_restore();
        release_tr_wakelock();
        restore_vooc_temp_disable();
        st().cv.tr_is_peak_boost = false;
        st().cv.tr_fallback_to_ufcs = false;
        st().cv.last_timer_reset_ms = now;
        thermal_reset_window(s.temp01, now);
        return;
    }
    st().cv.tr_is_peak_boost = is_peak;
    st().cv.tr_fallback_to_ufcs = is_fallback;
    st().cv.tr_pre_ibat = if !s.discharging { s.ibat_ma } else { 0 };
    st().cv.tr_eval_due_ms = 0;
    st().cv.tr_eval_is_peak_boost = false;
    st().cv.tr_phase = TimerResetPhase::PulseOff;
    // 毛刺后 SVOOC→UFCS 回拉使用更长的断充脉冲（4s），给适配器/充电栈完整复位后再重协商
    let pulse_ms = if reason == "glitch_fallback_to_ufcs" { GLITCH_FALLBACK_PULSE_MS } else { TIMER_RESET_PULSE_MS };
    st().cv.tr_until_ms = now + pulse_ms;
    st().cv.next_due = Some(now_inst + Duration::from_millis(pulse_ms));
}

fn step_timer_reset(s: &Sample, eff: &EffThresholds, now_inst: Instant, now: u64) -> bool {
    match st().cv.tr_phase {
        TimerResetPhase::Idle => false,
        TimerResetPhase::PulseOff => {
            if now < st().cv.tr_until_ms {
                let left = (st().cv.tr_until_ms - now).min(1000);
                st().cv.next_due = Some(now_inst + Duration::from_millis(left.max(100)));
                return true;
            }
            if !mmi_restore() && !mmi_restore() {
                logmsg("cvchg: TIMER_RESET 恢复 mmi=1 失败 -> 保持唤醒并持续重试");
                st().cv.mmi_stuck_zero = true;
                restore_vooc_temp_disable();
                st().cv.tr_is_peak_boost = false;
                st().cv.tr_fallback_to_ufcs = false;
                st().cv.tr_phase = TimerResetPhase::Idle;
                st().cv.write_fail = true;
                st().cv.next_due = Some(now_inst + Duration::from_millis(500));
                return true;
            }
            st().cv.timer_reset_count += 1;
            st().cv.saw_high_v = false;
            st().cv.tr_phase = TimerResetPhase::WaitRenego;
            // 回拉用途等待更久（15s）：真机 SVOOC 回拉后 12s 仍停在 5V 协商中，提前超时会恢复 VOOC 让 SVOOC 抢回
            let wait_ms = if st().cv.tr_fallback_to_ufcs { GLITCH_FALLBACK_RENEGO_WAIT_MS } else { 12_000 };
            st().cv.tr_until_ms = now + wait_ms;
            st().cv.next_due = Some(now_inst + Duration::from_secs(1));
            true
        }
        TimerResetPhase::WaitRenego => {
            let mut done = false;
            let mut renego_ok = false;
            let allow_svooc_wait = st().cv.tr_fallback_to_ufcs;
            if wired_online() == Some(false) {
                done = true;
            } else if s.online && (s.chgtype == 8 || s.chgtype == 15) && v_high_ok(s) {
                renego_ok = true;
                st().cv.saw_high_v = true;
                done = true;
            } else if s.chgtype == 14 && !allow_svooc_wait {
                // 正常 Timer Reset 重协商回来是原厂 SVOOC(14) 时立即结束交还；
                // 仅「拉回 UFCS」用途（fallback_to_ufcs / glitch_fallback_to_ufcs）才继续等到脉冲生效或 12s 超时
                done = true;
            } else if now >= st().cv.tr_until_ms {
                done = true;
            }
            if !done {
                st().cv.next_due = Some(now_inst + Duration::from_secs(1));
                return true;
            }
            restore_vooc_temp_disable();
            let is_peak = st().cv.tr_is_peak_boost;
            let was_fallback = st().cv.tr_fallback_to_ufcs;
            st().cv.tr_is_peak_boost = false;
            st().cv.tr_fallback_to_ufcs = false;
            st().cv.tr_phase = TimerResetPhase::Idle;
            st().cv.tr_until_ms = 0;
            st().cv.last_timer_reset_ms = now;
            st().cv.adapter_peak_ibat = 0;
            st().cv.tr_peak_ready_ms = now + 45_000;
            if is_peak && renego_ok {
                st().cv.peak_boost_count += 1;
                st().cv.tr_eval_is_peak_boost = true;
                // 120W 峰值窗口约 30s，在重协商后 18s 核验是否恢复满载，避免适配器过热时反复无效重协商
                st().cv.tr_eval_due_ms = now + 18_000;
            } else {
                st().cv.tr_eval_is_peak_boost = false;
                st().cv.tr_eval_due_ms = if renego_ok && st().cv.tr_pre_ibat > 0 { now + 45_000 } else { 0 };
            }
            st().cv.throttle_hits = 0;
            st().cv.renegotiate_until_ms = if !renego_ok && s.online && s.chgtype != 14 {
                now + 8000
            } else {
                0
            };
            thermal_reset_window(s.temp01, now);
            st().cv.pid_last_ms = now;
            // 重协商成功且仍处接管态时立即按电压/SOC 安全重入，消除等待 rearm_active_forces 的 5s 空窗与 10900mA 盲写过冲
            if renego_ok && st().cv.engaged && (s.chgtype == 8 || s.chgtype == 15) && st().cv.cap_current > 0 {
                let safe_tgt = calc_tr_reentry_target(
                    s,
                    eff,
                    st().cv.cap_current,
                    st().cv.ceiling,
                    st().cv.tr_pre_ibat,
                    st().cv.cv_only,
                    is_peak,
                    st().cv.target_current,
                );
                st().cv.target_current = safe_tgt;
                st().cv.pid_integral = 0;
                st().cv.pid_last_error = eff.setpoint - s.vbat_mv;
                st().cv.last_written_ma = -1;
                let _ = apply_forces(eff);
                let _ = write_current(safe_tgt, s.chgtype, true);
                st().cv.force_check_ms = now;
            }
            crate::chglog::note_event(if is_peak && renego_ok { "PEAK_HOLD" } else { "TIMER_DONE" });
            if was_fallback && !renego_ok {
                logmsg(&format!(
                    "cvchg: 拉回 UFCS 重握手未成功 type={} ({}) -> 等待冷却后重试或交还原厂",
                    s.chgtype,
                    proto_name(s.chgtype)
                ));
            }
            logmsg(&format!(
                "cvchg: TIMER_RESET 完成 renego={} peak={} vbus={}mV type={} reentry={}mA",
                renego_ok as i32, is_peak as i32, s.vbus_mv, s.chgtype, st().cv.target_current
            ));
            false
        }
    }
}

// ------------------------------------------------------------ 主控制入口 ----
/// 供 charge.rs / chglog.rs 复用 oplus_chg 高精度遥测（不改动 cvchg 控制状态，不读冗余功率文件）
pub fn sample_for_log() -> Option<crate::chglog::LiveTelemetry> {
    let s = fetch_sample_core(false)?;
    Some(crate::chglog::LiveTelemetry {
        soc: s.soc,
        vbat_mv: s.vbat_mv,
        ibat_ma: s.ibat_ma,
        ibus_ma: s.ibus_ma,
        dischg_ma: s.dischg_ma,
        temp01: s.temp01,
        vbus_mv: s.vbus_mv,
        chgtype: s.chgtype,
        online: s.online,
        discharging: s.discharging,
    })
}

pub fn next_wake(now: Instant) -> Option<Instant> {
    if (st().c.enable == 0 || st().c.cvchg_enable == 0)
        && !st().cv.failsafe_latched
        && !st().cv.mmi_stuck_zero
    {
        return None;
    }
    st().cv.next_due.map(|d| d.max(now))
}

pub fn on_config_changed() {
    let kmod_en = st().c.cvchg_kmod_enable;
    let cv_en = st().c.cvchg_enable;
    if kmod_en != st().cv.last_kmod_en || cv_en != st().cv.last_cv_en {
        st().cv.last_kmod_en = kmod_en;
        st().cv.last_cv_en = cv_en;
        // 用户切换开关时重置重试计数，立即重新探测/加载或卸载
        st().cv.kmod_attempts = 0;
        st().cv.kmod_next_try_ms = 0;
        st().cv.kmod_last_err.clear();
    }
    if st().c.enable == 0 {
        cvchg_restore_all();
        return;
    }
    sync_kmod_lifecycle();
    if st().c.cvchg_enable == 0 {
        cvchg_restore_all();
        return;
    }
    if st().cv.nodes_ok && !st().cv.high_temp_hold {
        if st().c.cvchg_ufcs_enable != st().cv.last_ufcs_en
            || st().c.cvchg_vooc_enable != st().cv.last_vooc_en
            || st().c.cvchg_pps_enable != st().cv.last_pps_en
        {
            apply_protocol_switches();
        }
        if st().cv.engaged {
            let eff = compute_eff_thresholds(st().cv.active_proto, st().cv.tv_derate_mv);
            if vot_force("FV_MAX", eff.fv_target) {
                st().cv.last_fv_mv = eff.fv_target;
            }
        }
    }
}

fn update_phase_label() {
    let cv = &mut st().cv;
    cv.phase = if st().c.enable == 0 || st().c.cvchg_enable == 0 {
        if cv.failsafe_latched { "failsafe".into() } else { "off".into() }
    } else if cv.failsafe_latched {
        "failsafe".into()
    } else if cv.high_temp_hold {
        "high_temp".into()
    } else if cv.plc_hold {
        "bypass".into()
    } else if cv.done_full {
        "done_full".into()
    } else if cv.engaged {
        if cv.cv_only { "cv_only".into() } else { "engaged".into() }
    } else if cv.drop_count >= MAX_REENGAGE {
        "drop_latched".into()
    } else {
        "idle".into()
    };
}

/// 原子锁存 FAILSAFE 过压保护：先置 CHG_DISABLE=1 再释放其余强控与内核钩子，杜绝释放瞬间裸奔窗口
fn latch_failsafe(reason: &str) {
    st().cv.failsafe_latched = true;
    crate::chglog::note_event("FAILSAFE");
    let chg_dis_ok = vot_force("CHG_DISABLE", 1);
    release_session(ReleaseMode::KeepChgDisable);
    if !chg_dis_ok {
        st().cv.write_fail = true;
    }
    logmsg(reason);
}

/// 停用态/关闭态下的 FAILSAFE 守望：仅在拔线或电压回落 <4200mV 且 vot_clear("CHG_DISABLE") 真正成功后才解除锁存
fn handle_disabled_failsafe(tag: &str, now_inst: Instant) -> bool {
    if !st().cv.failsafe_latched {
        return false;
    }
    let unplugged = wired_online() == Some(false);
    let live_vbat = fetch_sample_core(false).map(|s| s.vbat_mv).unwrap_or(0);
    if unplugged || (live_vbat > 0 && live_vbat < FAILSAFE_RECOVER_MV) {
        if vot_clear("CHG_DISABLE") {
            st().cv.failsafe_latched = false;
            st().cv.phase = "off".into();
            logmsg(&format!("cvchg: {} FAILSAFE 过压保护已解除（已拔线或电芯电压安全）", tag));
            return false;
        }
        logmsg(&format!("cvchg: {} 清除 CHG_DISABLE 失败，1s 后重试", tag));
    }
    st().cv.phase = "failsafe".into();
    st().cv.next_due = Some(now_inst + Duration::from_secs(1));
    true
}

/// 统一拔线清理（同时复位内存 high_temp_hold 打破空转循环，磁盘 .cvchg_ht_hold 保留供热插拔保护）
fn handle_unplug() {
    if has_any_active_artifact() {
        logmsg("cvchg: 检测到拔线，释放全部强控与钩子");
        release_session(ReleaseMode::Full);
        reset_plug_session();
        st().cv.high_temp_hold = false;
        st().cv.high_temp_logged = false;
    }
    if (st().c.enable == 0 || st().c.cvchg_enable == 0 || st().c.cvchg_kmod_enable == 0) && kmod_available() {
        unload_kmod_if_loaded("拔线后延迟卸载");
    }
    st().cv.phase = "unplugged".into();
    st().cv.next_due = None;
}

// ------------------------------------------------------------ 电源毛刺容错 ----
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PwrGlitchEvent {
    None,
    Enter,
    Recover,
}

/// 毛刺门控：
/// - `active`：电源尚未回来（vbus 塌陷 / ibat 骤降仍在持续），冻结一切控制输出；
/// - `grace`：电源已回来处于恢复宽限窗，允许 PID / HARD_RED / EMERG 的安全降流，
///   但抑制 CV_UNLATCH、FAILSAFE 计数与压制、Timer Reset、peak 统计、BUS_DROP 与满充终止。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PwrGlitchGate {
    active: bool,
    grace: bool,
}

impl PwrGlitchGate {
    fn evaluate(active: bool, until_ms: u64, now: u64) -> Self {
        PwrGlitchGate { active, grace: until_ms != 0 && now < until_ms }
    }
    fn any(&self) -> bool {
        self.active || self.grace
    }
    /// 毛刺活跃期冻结全部控制输出（PID 积分/微分、温度外环、HARD_RED/EMERG、write_current 升流）；宽限窗内不冻结
    fn control_frozen(&self) -> bool {
        self.active
    }
    /// 实时过压 FAILSAFE 判定是否生效：毛刺活跃期与恢复宽限窗内一律抑制（由 EMERG/HARD_RED/PID 降流收敛，宽限后照常捕获）
    fn failsafe_enabled(&self) -> bool {
        !self.any()
    }
    /// CV_ONLY 状态机（CV_UNLATCH / CV_ONLY latch）是否允许推进：活跃期与宽限窗内均冻结，保持断充前状态
    fn cv_only_enabled(&self) -> bool {
        !self.any()
    }
    /// Timer Reset / 峰值统计 / BUS_DROP / 满充终止 / 功率上限重算等统计判定是否允许推进
    fn stats_enabled(&self) -> bool {
        !self.any()
    }
}

/// 「能否进入毛刺」的严格条件：真实接管 PPS/UFCS、有线在线、且不处于 Timer Reset 脉宽脉冲中。
/// 注意不再用 `discharging` 把关：`Sample.discharging` 只是 `ibat_raw > 50` 的派生标志，而 AaTempSpoof
/// 伪插拔断充时 `ibat_raw` 会变正/0（被当成放电），真机 15:11:40 那次 vbus 仍 8746mV 没塌、只有 ibat 4995→93
/// 骤降，若要求 `!discharging` 就会漏判毛刺、导致 CV_UNLATCH 复发。误判防线由 `pwr_glitch_detect` 的
/// 「上一拍仍 ≥1200mA 的阶跃式骤降」保证（正常 CV 尾段缓慢降到几百 mA 不满足），真实拔枪（online=false /
/// wired_online=false）仍在进入前被排除。
fn pwr_glitch_eligible(engaged: bool, online: bool, chgtype: i64, tr_idle: bool) -> bool {
    engaged && online && (chgtype == 8 || chgtype == 15) && tr_idle
}

/// 单拍毛刺触发判定（纯函数）：
/// - 总线塌陷：上一拍 vbus >= 7000mV 且本拍 <= 6500mV（断充/重协商瞬态，高压直充掉回 5V 档）；
/// - 电流骤降：上一拍 ibat >= 1200mA 且本拍 <= 500mA。
/// 注意：不单凭 ibat 绝对值判定——正常 CV 尾段 ibat 会缓慢降到几百 mA 而 vbus 始终维持高压；
/// 这里要求上一拍仍 >=1200mA 的阶跃式骤降，真实的温控降流 / 恒压缓慢降流都不满足该阶跃条件。
fn pwr_glitch_detect(prev_vbus_mv: i64, prev_ibat_ma: i64, vbus_mv: i64, ibat_ma: i64) -> bool {
    (prev_vbus_mv >= PWR_GLITCH_PREV_VBUS_MV && vbus_mv <= PWR_GLITCH_LOW_VBUS_MV)
        || (prev_ibat_ma >= PWR_GLITCH_PREV_IBAT_MA && ibat_ma <= PWR_GLITCH_LOW_IBAT_MA)
}

/// 电源恢复判定：必须回到在线的 UFCS/PPS 协议，且 vbus >=7000mV、ibat >=800mA。
/// （仅 vbus 回来但协议仍是 0/SVOOC/QC2 不算「恢复」，由调用方继续等待或转入 SVOOC 回拉逻辑。）
fn pwr_glitch_recovered(online: bool, chgtype: i64, vbus_mv: i64, ibat_ma: i64) -> bool {
    online
        && (chgtype == 8 || chgtype == 15)
        && vbus_mv >= PWR_GLITCH_RECOVER_VBUS_MV
        && ibat_ma >= PWR_GLITCH_RECOVER_IBAT_MA
}

/// 断充/重协商瞬态中采样可能出现的「暂时不可信」状态：online 掉 0、放电标志为真（ibat_raw 变正/0）、协议号掉 0。
fn pwr_glitch_transient_sample(s: &Sample) -> bool {
    !s.online || s.discharging || s.chgtype == 0
}

/// 毛刺后「会话保持窗」（90s，自 `pwr_last_glitch_ms` 起算）：
/// 超出 9s 容错宽限窗后仍可能发生延迟重协商（真机第 3 次伪插拔后 27s 才出现 type=0），
/// 此窗口内遇 `!online`（物理仍插着）或 `chgtype==0` 也不得 release_session / 打 PROTO_LOST。
/// 未发生过毛刺（`pwr_last_glitch_ms==0`）时恒为 false，不影响正常场景。
fn pwr_glitch_hold_active(now: u64, last_glitch_ms: u64) -> bool {
    last_glitch_ms != 0 && now >= last_glitch_ms && now - last_glitch_ms <= PWR_GLITCH_HOLD_MS
}

/// 单拍电源毛刺状态机（纯函数，不读写全局状态）：
/// - `can_enter`：严格进入条件（`pwr_glitch_eligible` 的结果），只在非毛刺状态下用于判定“进入”；
/// - `hard_unplug`：真实拔线（`wired_online()==Some(false)`），只有它才会立即清空毛刺与宽限。
///
/// 与旧版的区别：一旦已处于毛刺活跃期或恢复宽限窗内，遇到 `!online` / `discharging` / `chgtype==0`
/// 这类 MMI 断充/重协商瞬态时 **不再清状态**，而是保持 active 并每拍续期 `until=now+SETTLE_MS`，
/// 直到回到「在线 + UFCS/PPS + vbus>=7000 + ibat>=800」才返回 `Recover`。
/// 电源未回来（vbus<7000 或 ibat<800）时协议号即使抖动成 0/DCP(2)/SVOOC(14) 也继续保持 active 续期；
/// 只有电源已回来且协议落定为非 UFCS/PPS 时才结束 active 并保留 9s 宽限窗，由协议分支处理
/// （慢协议走既有 fallback，SVOOC 14 走毛刺后回拉判定）。
///
/// 返回 Enter 时调用方打印「检测到电源毛刺」日志；返回 Recover 时调用方打印恢复日志并重置 PID/FAILSAFE 计数。
fn pwr_glitch_step(cv: &mut CvChgState, now: u64, s: &Sample, can_enter: bool, hard_unplug: bool) -> PwrGlitchEvent {
    let prev_vbus = cv.pwr_prev_vbus_mv;
    let prev_ibat = cv.pwr_prev_ibat_ma;
    cv.pwr_prev_vbus_mv = s.vbus_mv;
    cv.pwr_prev_ibat_ma = s.ibat_ma;
    if hard_unplug {
        // 真拔线：立即结束毛刺与宽限，不残留状态
        cv.pwr_glitch_active = false;
        cv.pwr_glitch_until_ms = 0;
        return PwrGlitchEvent::None;
    }
    if !cv.pwr_glitch_active && can_enter && pwr_glitch_detect(prev_vbus, prev_ibat, s.vbus_mv, s.ibat_ma) {
        cv.pwr_glitch_active = true;
        cv.pwr_glitch_until_ms = now + PWR_GLITCH_SETTLE_MS;
        cv.pwr_glitch_log_ms = now;
        cv.pwr_last_glitch_ms = now;
        return PwrGlitchEvent::Enter;
    }
    if cv.pwr_glitch_active {
        // 断充/重协商瞬态（!online / discharging / 协议号抖动 0/2/14 等）保持 active 并续期，绝不因 can_enter=false 清状态
        cv.pwr_glitch_until_ms = now + PWR_GLITCH_SETTLE_MS;
        cv.pwr_last_glitch_ms = now;
        if pwr_glitch_recovered(s.online, s.chgtype, s.vbus_mv, s.ibat_ma) {
            cv.pwr_glitch_active = false;
            cv.pwr_glitch_log_ms = now;
            return PwrGlitchEvent::Recover;
        }
        // 电源尚未回来（vbus 仍塌陷或 ibat 仍低迷）：协议号无论怎么抖（0 / 2 / 14）都继续等，不结束毛刺。
        // 实测伪插拔重协商瞬间可能出现 15 -> 2 -> 14 的短暂协议号跳变，此时不能把它当成真实协议切换交还原厂。
        if s.vbus_mv < PWR_GLITCH_RECOVER_VBUS_MV || s.ibat_ma < PWR_GLITCH_RECOVER_IBAT_MA {
            return PwrGlitchEvent::None;
        }
        // 电源已回来但协议号仍为 0（重协商未完成）：继续保持 active 等协议落定
        if !s.online || s.chgtype == 0 {
            return PwrGlitchEvent::None;
        }
        // 回到在线 + 电源回来 + 协议落定为非 UFCS/PPS（SVOOC 14 / QC2 11 等）：毛刺结束但保留宽限窗，交由协议分支处理
        cv.pwr_glitch_active = false;
        return PwrGlitchEvent::None;
    }
    // 宽限窗内再次出现断充/重协商瞬态或再次塌陷：刷新宽限窗，避免宽限被提前耗尽
    if cv.pwr_glitch_until_ms != 0 && now < cv.pwr_glitch_until_ms && pwr_glitch_transient_sample(s) {
        cv.pwr_glitch_until_ms = now + PWR_GLITCH_SETTLE_MS;
        cv.pwr_last_glitch_ms = now;
    }
    PwrGlitchEvent::None
}

// ------------------------------------------------------------ 毛刺后 SVOOC→UFCS 回拉判定 ----
/// 毛刺后协议落到 SVOOC(14) 时是否允许发起受控重握手拉回 UFCS 的输入（纯数据结构，便于单测）。
#[derive(Clone, Copy)]
struct GlitchFallbackInput {
    chgtype: i64,
    session_fast_proto: i64,
    last_glitch_ms: u64,
    now: u64,
    tries: i32,
    timer_reset_en: bool,
    ufcs_en: bool,
    /// !high_temp_hold && !plc_hold && !failsafe_latched && !done_full && drop_count < MAX_REENGAGE && timer_reset_count < TIMER_RESET_MAX
    safety_ok: bool,
    temp01: i64,
    th_target: i64,
    soc: i64,
    vbat_mv: i64,
    eff_setpoint: i64,
    screen_ok: bool,
    /// now - fallback_since_ms（fallback_since_ms==0 视为冷却已满足；重试间隔 20s，避免与连续重握手叠拍）
    since_fallback_ms: u64,
}

/// 是否属于「毛刺后 SVOOC 回拉候选」（只含基本前提：曾是 UFCS 会话、最近 120s 有毛刺、还有尝试次数、开关允许）。
/// 冷却/安全门禁暂不满足时调用方据此保持会话等待，而不是立刻交还原厂；次数用尽或超窗后返回 false 即放手。
fn glitch_fallback_wanted(inp: &GlitchFallbackInput) -> bool {
    inp.chgtype == 14
        && inp.session_fast_proto == 15
        && inp.last_glitch_ms != 0
        && inp.now.saturating_sub(inp.last_glitch_ms) <= GLITCH_FALLBACK_WINDOW_MS
        && inp.tries < GLITCH_FALLBACK_MAX_TRIES
        && inp.timer_reset_en
        && inp.ufcs_en
}

/// 毛刺后 SVOOC(14)→UFCS 回拉门禁（纯函数）：
/// 在 `glitch_fallback_wanted` 基础上还要求温度/SOC/电压/亮屏静默/冷却等安全门禁全部满足；
/// 正常原厂 SVOOC 快充（无毛刺历史或会话非 UFCS）绝不触发。
fn glitch_fallback_allowed(inp: &GlitchFallbackInput) -> bool {
    glitch_fallback_wanted(inp)
        && inp.safety_ok
        && inp.temp01 <= (inp.th_target - 20).min(420)
        && inp.soc < TIMER_RESET_SOC
        && inp.vbat_mv < inp.eff_setpoint - 50
        && inp.screen_ok
        && (inp.since_fallback_ms == 0 || inp.since_fallback_ms >= 20_000)
}

pub fn cvchg_tick(now_inst: Instant) {
    // 最高优先：若曾因 TIMER_RESET 写回失败卡在 mmi_charging_enable=0，任何状态下均先尝试恢复 mmi=1
    if st().cv.mmi_stuck_zero && !mmi_restore() {
        logmsg("cvchg: 重试恢复 mmi_charging_enable=1 仍失败，500ms 后继续重试");
        st().cv.next_due = Some(now_inst + Duration::from_millis(500));
        return;
    }

    if st().c.enable == 0 {
        let unplugged = wired_online() == Some(false);
        let still_fs = handle_disabled_failsafe("停用态", now_inst);
        if unplugged && kmod_available() {
            unload_kmod_if_loaded("拔线后延迟卸载");
        }
        if still_fs {
            return;
        }
        if has_any_active_artifact() {
            cvchg_restore_all();
        } else {
            st().cv.phase = "off".into();
            st().cv.next_due = None;
        }
        return;
    }

    // 首次只读探测硬件节点与 DT 标定值（不加载内核模块、不写任何节点），供 WebUI/status 准确展示支持性
    if !st().cv.nodes_checked && check_nodes() {
        probe_dt_specs();
    }

    // 按需管理 cvchg.ko 生命周期（仅 enable=1 && cvchg_enable=1 && cvchg_kmod_enable=1 时加载）
    sync_kmod_lifecycle();

    if st().c.cvchg_enable == 0 {
        let still_fs = handle_disabled_failsafe("关闭态", now_inst);
        if still_fs {
            return;
        }
        if has_any_active_artifact() {
            cvchg_restore_all();
        } else {
            st().cv.phase = "off".into();
            st().cv.next_due = None;
        }
        return;
    }

    // 未插有线充时彻底清理全部遗留状态并静默等待（避免从有线切无线充时误判在线）
    if wired_online() == Some(false) {
        handle_unplug();
        return;
    }

    probe_dt_specs();
    if !check_nodes() {
        st().cv.phase = "unsupported".into();
        st().cv.next_due = None;
        return;
    }

    let now = now_ms();
    let Some(s) = fetch_sample() else {
        st().cv.fetch_fail += 1;
        if st().cv.fetch_fail >= 3 {
            let wired_on = wired_online() != Some(false);
            if st().cv.failsafe_latched && wired_on {
                logmsg("cvchg: 遥测连续 3 次失败（FAILSAFE 锁存保留 CHG_DISABLE）");
                let _ = vot_force("CHG_DISABLE", 1);
                release_session(ReleaseMode::KeepChgDisable);
            } else {
                logmsg("cvchg: 遥测连续 3 次失败，安全释放全部强控");
                release_session(ReleaseMode::Full);
            }
            st().cv.proto_synced = false;
            st().cv.fetch_fail = 0;
        }
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_secs(2));
        return;
    };
    st().cv.fetch_fail = 0;
    st().cv.last_sample = s.clone();

    if st().cv.write_fail {
        let wired_on = wired_online() != Some(false);
        if st().cv.failsafe_latched && wired_on {
            let ok = vot_force("CHG_DISABLE", 1);
            release_session(ReleaseMode::KeepChgDisable);
            if !ok {
                st().cv.write_fail = true;
                logmsg("cvchg: FAILSAFE 补写 CHG_DISABLE=1 仍失败，300ms 后急速重试");
                update_phase_label();
                st().cv.next_due = Some(now_inst + Duration::from_millis(300));
                return;
            }
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(1));
            return;
        } else {
            release_session(ReleaseMode::Full);
            st().cv.proto_synced = false;
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(3));
            return;
        }
    }

    // 首次接入同步协议开关（非高温锁存期）
    let max_t = st().c.cvchg_max_temp as i64;
    let res_t = (st().c.cvchg_resume_temp as i64).min(max_t - 10);
    if !st().cv.proto_synced && !st().cv.high_temp_hold {
        let ht_file = exists(&ht_hold_path());
        if s.temp01 >= max_t || (ht_file && s.temp01 > res_t) {
            st().cv.high_temp_hold = true;
            st().cv.high_temp_logged = true;
            let _ = fs::write(ht_hold_path(), b"1\n");
            release_session(ReleaseMode::Full);
            logmsg(&format!("cvchg: 启动高温保护 {:.1}℃ >= {:.1}℃ -> 交还原厂", s.temp01 as f64 / 10.0, max_t as f64 / 10.0));
        } else {
            if ht_file {
                let _ = fs::remove_file(ht_hold_path());
            }
            apply_protocol_switches();
        }
    }

    // ---- 电源毛刺检测与容错宽限（必须在功率上限、FAILSAFE、CV_ONLY、PID、Timer Reset 判定之前）----
    // 外部自动伪插拔 / 重协商会把 MMI 断充约 2s：vbus 从高压塌到 5V 档、ibat 骤降到几百 mA；
    // 断充期间 vbat 瞬降容易误解锁 CV_ONLY，恢复瞬间电流又容易过冲触发 FAILSAFE 并被强压到 910mA。
    let glitch_eligible = pwr_glitch_eligible(
        st().cv.engaged,
        s.online,
        s.chgtype,
        st().cv.tr_phase == TimerResetPhase::Idle,
    );
    // wired_online()==Some(false) 才是真拔线；断充瞬态期间 s.online/discharging/chgtype 会抖动，不能拿它们清毛刺状态
    let glitch_hard_unplug = wired_online() == Some(false);
    let glitch_ev = pwr_glitch_step(&mut st().cv, now, &s, glitch_eligible, glitch_hard_unplug);
    if glitch_ev == PwrGlitchEvent::Enter {
        crate::chglog::note_event("PWR_GLITCH");
        logmsg(&format!(
            "cvchg: 检测到电源毛刺(断充/重协商瞬态) vbus={}mV ibat={}mA -> 进入容错宽限",
            s.vbus_mv, s.ibat_ma
        ));
    }
    let pwr_guard = PwrGlitchGate::evaluate(st().cv.pwr_glitch_active, st().cv.pwr_glitch_until_ms, now);
    // 毛刺后 90s 会话保持窗（超出 9s 宽限后仍可能延迟重协商）：只保护 !online(非真拔线)/type=0 不丢会话，不冻结控制
    let post_glitch_hold = pwr_glitch_hold_active(now, st().cv.pwr_last_glitch_ms);

    // 毛刺/宽限期间冻结功率上限重算：伪插拔时 adapter_power 可能瞬时塌陷或缺失，
    // 若照常更新会把 cap_valid 置 false 或把目标压低，导致 release_session 丢掉整个接管会话。
    if pwr_guard.stats_enabled() {
        if let Some(cap) = compute_cap(&s) {
            st().cv.cap_current = cap;
            st().cv.cap_valid = true;
            if cap != st().cv.cap_logged {
                logmsg(&format!("cvchg: 功率上限 proto={} power={}mW -> {}mA", s.chgtype, s.adapter_power_mw.min(s.cpa_power_mw), cap));
                st().cv.cap_logged = cap;
            }
        } else {
            st().cv.cap_current = 0;
            st().cv.cap_valid = false;
        }
    }

    let tv_derate = if s.online { update_tv_derate(s.temp01) } else { st().cv.tv_derate_mv };
    let eff = compute_eff_thresholds(s.chgtype, tv_derate);
    st().cv.last_eff = eff;
    update_gauge_freshness(&s, now);

    if glitch_ev == PwrGlitchEvent::Recover {
        // 电源回来：保持断充前的 cv_only 与 target_current 不变（不瞬间放流），清 PID 积分/微分与 FAILSAFE 计数；
        // 之后 9s 宽限窗内仍抑制 CV_UNLATCH 与 FAILSAFE 计数，只允许 PID / HARD_RED / EMERG 的安全降流。
        let cv = &mut st().cv;
        cv.pid_integral = 0;
        cv.pid_last_error = eff.setpoint - s.vbat_mv;
        cv.pid_last_ms = now;
        cv.failsafe_hits = 0;
        cv.failsafe_since_ms = 0;
        cv.failsafe_last_hit_ms = 0;
        cv.cv_unlock_hits = 0;
        crate::chglog::note_event("PWR_RECOVER");
        // 恢复后立即重投一次全部强控并重写当前目标电流（不等下一次周期巡检），缩短重新握手后的爬坡空窗
        let _ = apply_forces(&eff);
        st().cv.last_written_ma = -1;
        let rec_tgt = st().cv.target_current;
        let _ = write_current(rec_tgt, s.chgtype, true);
        st().cv.force_check_ms = now;
        logmsg(&format!(
            "cvchg: 电源恢复 vbus={}mV ibat={}mA -> 保持原目标 {}mA，容错宽限 {}s",
            s.vbus_mv,
            s.ibat_ma,
            cv.target_current,
            PWR_GLITCH_SETTLE_MS / 1000
        ));
    }

    // 60s 周期核查内核钩子健康
    if now.saturating_sub(st().cv.health_check_ms) >= 60_000 {
        st().cv.health_check_ms = now;
        check_ladder_health();
    }

    // 1. 协议掉线 / 拔线处理
    if !s.online {
        if wired_online() == Some(false) {
            handle_unplug();
            return;
        }
        if st().cv.failsafe_latched {
            sync_kernel_hooks(&s, &eff);
            if s.vbat_mv > 0 && s.vbat_mv < FAILSAFE_RECOVER_MV {
                if vot_clear("CHG_DISABLE") {
                    logmsg(&format!("cvchg: 离线态 FAILSAFE 解除 vbat={}mV < {}mV", s.vbat_mv, FAILSAFE_RECOVER_MV));
                    st().cv.failsafe_latched = false;
                    st().cv.failsafe_hits = 0;
                    st().cv.failsafe_since_ms = 0;
                    st().cv.failsafe_last_hit_ms = 0;
                    release_session(ReleaseMode::Full);
                    if !st().cv.high_temp_hold {
                        apply_protocol_switches();
                    }
                    st().cv.pid_last_ms = now;
                } else {
                    st().cv.write_fail = true;
                }
                update_phase_label();
                st().cv.next_due = Some(now_inst + Duration::from_secs(2));
                return;
            }
            let _ = vot_force("CHG_DISABLE", 1);
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(1));
            return;
        }
        let (plc_on, _plc_code) = plc_bypass_active();
        if plc_on {
            st().cv.plc_clear_hits = 0;
            st().cv.plc_timeout_hits = 0;
            if !st().cv.plc_hold || st().cv.engaged {
                logmsg("cvchg: 检测到系统旁路充电（PLC），释放全部强控让渡原厂");
                release_session(ReleaseMode::Full);
                if !st().cv.high_temp_hold {
                    apply_protocol_switches();
                }
                st().cv.plc_hold = true;
            } else {
                sync_kernel_hooks(&s, &eff);
            }
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(2));
            return;
        }
        // 毛刺活跃期 / 恢复宽限窗 / 毛刺后 90s 会话保持窗内的 online=false 属于 MMI 断充/延迟重协商瞬态
        // （物理仍插着，wired_online()!=Some(false)；真机实测第 3 次伪插拔恢复 27s 后才出现 type=0）：
        // 保持 engaged 与全部强控/钩子不动，绝不打 PROTO_LOST、不 release_session，500ms 后快速复查，
        // 等 online 与协议回来后再走毛刺恢复（UFCS/PPS）或慢协议/SVOOC 回拉逻辑。
        if (pwr_guard.any() || post_glitch_hold)
            && st().cv.engaged
            && st().cv.tr_phase == TimerResetPhase::Idle
            && !glitch_hard_unplug
        {
            sync_kernel_hooks(&s, &eff);
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_millis(PWR_GLITCH_TICK_MS));
            return;
        }
        if st().cv.engaged && st().cv.tr_phase == TimerResetPhase::Idle {
            release_session(ReleaseMode::Full);
            st().cv.proto_synced = false;
            logmsg(&format!("cvchg: PROTO_LOST type={} vbat={}mV -> 等待重协商", s.chgtype, s.vbat_mv));
        } else {
            sync_kernel_hooks(&s, &eff);
        }
        if step_timer_reset(&s, &eff, now_inst, now) {
            update_phase_label();
            return;
        }
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_secs(2));
        return;
    }

    // 2. 最高优先级安全线：FAILSAFE 锁存 / 实时电芯过压 / 高温交还
    if st().cv.failsafe_latched {
        sync_kernel_hooks(&s, &eff);
        if s.vbat_mv < FAILSAFE_RECOVER_MV {
            if vot_clear("CHG_DISABLE") {
                logmsg(&format!("cvchg: FAILSAFE 解除 vbat={}mV < {}mV", s.vbat_mv, FAILSAFE_RECOVER_MV));
                st().cv.failsafe_latched = false;
                st().cv.failsafe_hits = 0;
                st().cv.failsafe_since_ms = 0;
                st().cv.failsafe_last_hit_ms = 0;
                release_session(ReleaseMode::Full);
                if !st().cv.high_temp_hold {
                    apply_protocol_switches();
                }
                st().cv.pid_last_ms = now;
            } else {
                st().cv.write_fail = true;
            }
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(2));
            return;
        }
        let _ = vot_force("CHG_DISABLE", 1);
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_secs(1));
        return;
    }

    // 毛刺/宽限窗内跳过实时 OVER-VOLT FAILSAFE 的计数与压制（防断充恢复瞬间过冲被误压到 derate_floor=910mA 并累计锁存）；
    // 宽限内过压的安全收敛交给后续 EMERG / HARD_RED / PID 降流方向；真实持续过压会在宽限窗结束后按原逻辑立即被捕获。
    // 走 else 分支也会把残留的 failsafe_hits 清零，避免跨毛刺累计。
    if pwr_guard.failsafe_enabled() && st().cv.engaged && s.vbat_mv >= eff.failsafe {
        let mut fs_tgt = if s.chgtype == 8 {
            if st().cv.failsafe_hits == 0 || st().cv.gauge_fresh {
                if !s.discharging && s.ibat_ma > 0 { s.ibat_ma - 600 } else { st().c.cvchg_derate_floor as i64 }
            } else {
                st().cv.target_current
            }
        } else {
            let mut t = st().c.cvchg_derate_floor as i64;
            if !s.discharging && s.ibat_ma > 600 {
                t = t.min(s.ibat_ma - 600);
            }
            t
        };
        fs_tgt = fs_tgt.max(300);
        if st().cv.target_current > fs_tgt {
            st().cv.target_current = fs_tgt;
        }
        if st().cv.cap_current > 0 {
            st().cv.target_current = st().cv.target_current.min(st().cv.cap_current);
        }
        if s.chgtype == 8 || s.chgtype == 15 {
            let tgt = st().cv.target_current;
            let _ = write_current(tgt, s.chgtype, false);
        }
        st().cv.pid_integral = 0;
        st().cv.freeze_raise = true;
        st().cv.cv_only = true;

        let mut counted = false;
        if s.vbat_mv >= eff.instant_fs {
            st().cv.failsafe_hits = FAILSAFE_HOLD_TICKS;
            if st().cv.failsafe_since_ms == 0 {
                st().cv.failsafe_since_ms = now;
            }
            st().cv.failsafe_last_hit_ms = now;
            counted = true;
        } else if st().cv.failsafe_hits == 0 {
            st().cv.failsafe_hits = 1;
            st().cv.failsafe_since_ms = now;
            st().cv.failsafe_last_hit_ms = now;
            counted = true;
        } else {
            let step_ms = now.saturating_sub(st().cv.failsafe_last_hit_ms);
            let elapsed_ms = now.saturating_sub(st().cv.failsafe_since_ms);
            if (st().cv.gauge_fresh && step_ms >= 500) || (step_ms >= GAUGE_RATE as u64 && elapsed_ms >= 1500) {
                st().cv.failsafe_hits += 1;
                st().cv.failsafe_last_hit_ms = now;
                counted = true;
            }
        }
        if counted {
            logmsg(&format!(
                "cvchg: FAILSAFE vbat={}mV >= {}mV hits={}/{} target={}mA",
                s.vbat_mv, eff.failsafe, st().cv.failsafe_hits, FAILSAFE_HOLD_TICKS, st().cv.target_current
            ));
        }
        if st().cv.failsafe_hits >= FAILSAFE_HOLD_TICKS && !st().cv.failsafe_latched {
            // 先置 CHG_DISABLE=1 再释放其余强控与内核钩子，避免裸奔窗口
            latch_failsafe("cvchg: FAILSAFE 锁存 -> 先置 CHG_DISABLE=1 再释放全部电流/电压强控与钩子，直至电芯回落 <4200mV");
        }
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_millis(500));
        return;
    } else {
        st().cv.failsafe_hits = 0;
        st().cv.failsafe_since_ms = 0;
        st().cv.failsafe_last_hit_ms = 0;
    }

    // 高温保护：>=max_temp(50.0℃) 彻底释放交还原厂，降至 <=resume_temp(48.0℃) 才恢复
    if s.temp01 >= max_t {
        if st().cv.engaged || !st().cv.high_temp_logged || !exists(&ht_hold_path()) {
            crate::chglog::note_event("HIGH_TEMP_RELEASE");
            logmsg(&format!(
                "cvchg: 高温交还原厂 temp={:.1}℃ >= {:.1}℃（需降至 <={:.1}℃ 恢复）",
                s.temp01 as f64 / 10.0,
                max_t as f64 / 10.0,
                res_t as f64 / 10.0
            ));
            release_session(ReleaseMode::Full);
            let _ = fs::write(ht_hold_path(), b"1\n");
            st().cv.high_temp_logged = true;
        } else {
            clear_kernel_hooks();
        }
        st().cv.high_temp_hold = true;
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_secs(5));
        return;
    } else if st().cv.high_temp_hold {
        if s.temp01 <= res_t {
            let _ = fs::remove_file(ht_hold_path());
            st().cv.high_temp_hold = false;
            st().cv.high_temp_logged = false;
            apply_protocol_switches();
            logmsg(&format!("cvchg: 高温保护解除 temp={:.1}℃ <= {:.1}℃", s.temp01 as f64 / 10.0, res_t as f64 / 10.0));
        } else {
            if st().cv.engaged {
                release_session(ReleaseMode::Full);
            } else {
                clear_kernel_hooks();
            }
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(5));
            return;
        }
    }

    // 3. 系统旁路充电（ColorOS PLC）让渡
    let (plc_on, plc_code) = plc_bypass_active();
    if plc_on {
        st().cv.plc_clear_hits = 0;
        st().cv.plc_timeout_hits = 0;
        if !st().cv.plc_hold || st().cv.engaged {
            logmsg(&format!("cvchg: PLC 旁路充电生效 status={} -> 交还原厂", plc_code));
            release_session(ReleaseMode::Full);
            apply_protocol_switches();
            st().cv.plc_hold = true;
        } else {
            sync_kernel_hooks(&s, &eff);
        }
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_secs(2));
        return;
    } else if st().cv.plc_hold {
        if plc_code == "5" {
            st().cv.plc_clear_hits = 0;
            st().cv.plc_timeout_hits += 1;
            if st().cv.plc_timeout_hits < 4 {
                sync_kernel_hooks(&s, &eff);
                update_phase_label();
                st().cv.next_due = Some(now_inst + Duration::from_secs(2));
                return;
            }
            st().cv.plc_hold = false;
            st().cv.plc_timeout_hits = 0;
            logmsg("cvchg: PLC 旁路超时结束，恢复控充");
        } else {
            st().cv.plc_timeout_hits = 0;
            st().cv.plc_clear_hits += 1;
            if st().cv.plc_clear_hits < 2 {
                sync_kernel_hooks(&s, &eff);
                update_phase_label();
                st().cv.next_due = Some(now_inst + Duration::from_secs(2));
                return;
            }
            st().cv.plc_hold = false;
            st().cv.plc_clear_hits = 0;
            logmsg(&format!("cvchg: PLC 旁路退出 status={} -> 恢复控充", plc_code));
        }
    }

    // 4. 非阻塞 Timer Reset 状态推进
    if step_timer_reset(&s, &eff, now_inst, now) {
        sync_kernel_hooks(&s, &eff);
        update_phase_label();
        return;
    }

    // 5. 同步内核可逆钩子
    sync_kernel_hooks(&s, &eff);

    // 毛刺 / 宽限窗 / 毛刺后 90s 会话保持窗内的协议号瞬态（掉 0 重协商中；或毛刺活跃期电源尚未回来时
    // 协议号抖动成 DCP(2)/SVOOC(14) 等）：只要物理仍插着，就保持会话与强控，不当作「非 UFCS/PPS」交还原厂，
    // 也不清 last_chgtype / 旧协议电流票；500ms 后复查，等电源回来且协议落定后再走恢复 / 慢协议 fallback / SVOOC 回拉。
    let transient_proto_wait = st().cv.engaged
        && !glitch_hard_unplug
        && (((pwr_guard.any() || post_glitch_hold) && s.chgtype == 0)
            || (pwr_guard.control_frozen() && s.chgtype != 8 && s.chgtype != 15));
    if transient_proto_wait {
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_millis(PWR_GLITCH_TICK_MS));
        return;
    }

    // 6. 充满终止态滞回
    if st().cv.done_full {
        if s.soc < TERM_SOC - 5 {
            st().cv.done_full = false;
            st().cv.term_hits = 0;
            logmsg(&format!("cvchg: 电量回落至 {}% -> 解除满充驻留", s.soc));
        } else {
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(5));
            return;
        }
    }

    // 重协商窗口门控（SVOOC 立即清零放行释放）
    if st().cv.engaged && st().cv.renegotiate_until_ms != 0 {
        if now >= st().cv.renegotiate_until_ms || s.chgtype == 14 {
            st().cv.renegotiate_until_ms = 0;
        } else if !((s.chgtype == 8 || s.chgtype == 15) && st().cv.cap_valid && v_high_ok(&s)) {
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(1));
            return;
        }
    }

    // 协议切换时清旧协议电流票并重置热切换 PID/峰值状态
    if st().cv.last_chgtype == 0 {
        st().cv.last_chgtype = s.chgtype;
    } else if s.chgtype != st().cv.last_chgtype {
        match st().cv.last_chgtype {
            8 => {
                let _ = vot_clear("PPS_CURR");
            }
            15 => {
                let _ = vot_clear("UFCS_CURR");
            }
            _ => {}
        }
        logmsg(&format!("cvchg: 协议切换 {} -> {}", st().cv.last_chgtype, s.chgtype));
        st().cv.last_chgtype = s.chgtype;
        st().cv.drop_lo_since_ms = 0;
        st().cv.last_written_ma = -1;
        if st().cv.engaged {
            st().cv.active_proto = s.chgtype;
            if (s.chgtype == 8 || s.chgtype == 15) && st().cv.cap_valid {
                st().cv.pid_integral = 0;
                st().cv.pid_last_error = eff.setpoint - s.vbat_mv;
                st().cv.adapter_peak_ibat = 0;
                st().cv.tr_peak_ready_ms = now + 45_000;
                st().cv.ith_cur = st().cv.ith_cur.min(st().cv.cap_current);
                st().cv.ceiling = st().cv.ceiling.min(st().cv.cap_current);
                st().cv.target_current = st().cv.target_current.min(st().cv.cap_current);
                let tgt = st().cv.target_current;
                let _ = write_current(tgt, s.chgtype, true);
            }
        }
    }

    // drop_count 冷却/前进/5min 衰减恢复
    if st().cv.drop_count > 0 {
        if st().cv.drop_temp_ref - s.temp01 >= 30 || s.soc - st().cv.drop_soc_ref >= 10 {
            logmsg("cvchg: BUS_DROP 计数清零（降温或 SOC 前进）");
            st().cv.drop_count = 0;
            st().cv.drop_limit_logged = false;
            st().cv.drop_soc_ref = s.soc;
            st().cv.drop_temp_ref = s.temp01;
            st().cv.last_drop_ms = now;
        } else if now.saturating_sub(st().cv.last_drop_ms) >= 300_000 {
            st().cv.drop_count -= 1;
            st().cv.drop_limit_logged = false;
            st().cv.last_drop_ms = now;
            logmsg(&format!("cvchg: BUS_DROP 计数衰减 -> {}", st().cv.drop_count));
        }
    } else {
        st().cv.drop_soc_ref = s.soc;
        st().cv.drop_temp_ref = s.temp01;
    }

    // 7. 仅接管 PPS(8) / UFCS(15)；SVOOC(14) / PD(6) / QC2(11) 等原厂旁路
    let th_target_now = st().c.cvchg_thermal_target as i64;
    if s.chgtype != 8 && s.chgtype != 15 {
        let is_fallback_slow = matches!(s.chgtype, 2 | 6 | 11 | 12);
        // 伪插拔毛刺（MMI 断充重协商）后协议落到 SVOOC(14)：仅当本会话曾运行 UFCS(15) 且最近 120s 内发生过毛刺时，
        // 允许发起受控重握手（VOOC_DISABLE + mmi 脉冲）把协议拉回 UFCS；最多 2 次，失败即放手交还原厂 SVOOC。
        if s.chgtype == 14 {
            let fb_inp = GlitchFallbackInput {
                chgtype: s.chgtype,
                session_fast_proto: st().cv.session_fast_proto,
                last_glitch_ms: st().cv.pwr_last_glitch_ms,
                now,
                tries: st().cv.glitch_fallback_tried,
                timer_reset_en: st().c.cvchg_timer_reset != 0,
                ufcs_en: st().c.cvchg_ufcs_enable != 0,
                safety_ok: !st().cv.high_temp_hold
                    && !st().cv.plc_hold
                    && !st().cv.failsafe_latched
                    && !st().cv.done_full
                    && st().cv.drop_count < MAX_REENGAGE
                    && st().cv.timer_reset_count < TIMER_RESET_MAX,
                temp01: s.temp01,
                th_target: th_target_now,
                soc: s.soc,
                vbat_mv: s.vbat_mv,
                eff_setpoint: eff.setpoint,
                screen_ok: screen_settled(now_inst),
                since_fallback_ms: if st().cv.fallback_since_ms == 0 { 0 } else { now.saturating_sub(st().cv.fallback_since_ms) },
            };
            if glitch_fallback_allowed(&fb_inp) {
                st().cv.glitch_fallback_tried += 1;
                st().cv.fallback_since_ms = now;
                st().cv.fallback_cool_hits = 0;
                st().cv.throttle_hits = 0;
                logmsg(&format!(
                    "cvchg: 毛刺后协议落到 SVOOC(14)，第 {}/{} 次受控重握手拉回 UFCS soc={} vbat={}mV",
                    st().cv.glitch_fallback_tried,
                    GLITCH_FALLBACK_MAX_TRIES,
                    s.soc,
                    s.vbat_mv
                ));
                // 保持 engaged 不释放：start_timer_reset 会清 UFCS_CURR 并置 VOOC_DISABLE=1 + mmi=0 2s 脉冲，
                // WaitRenego 阶段因 tr_fallback_to_ufcs=true 不会把 SVOOC(14) 当作立即失败，等脉冲后重协商回 UFCS/PPS。
                start_timer_reset("glitch_fallback_to_ufcs", &s, now_inst, now);
                update_phase_label();
                return;
            }
            if glitch_fallback_wanted(&fb_inp) {
                // 仍属毛刺后回拉候选（冷却中 / 温度或电压门禁暂未满足）：保持当前会话等待复查，不立刻交还原厂；
                // 次数用尽或超出 120s 毛刺窗口后 wanted=false，下方按原逻辑交还原厂 SVOOC。
                update_phase_label();
                st().cv.next_due = Some(now_inst + Duration::from_millis(PWR_GLITCH_TICK_MS));
                return;
            }
        }
        if st().cv.engaged {
            logmsg(&format!(
                "cvchg: 协议 type={} ({}) 非 UFCS/PPS -> 交还原厂",
                s.chgtype,
                proto_name(s.chgtype)
            ));
            release_session(ReleaseMode::Full);
            apply_protocol_switches();
            if is_fallback_slow {
                st().cv.fallback_since_ms = now;
                st().cv.fallback_cool_hits = 0;
            }
        } else if is_fallback_slow && st().cv.session_fast_proto == 15 && st().cv.fallback_since_ms == 0 {
            st().cv.fallback_since_ms = now;
            st().cv.fallback_cool_hits = 0;
        }
        // 若本次插线会话原本运行 UFCS，因中途异常或 45℃ 准入限制退档到 QC2/QC3/PD/DCP，
        // 当电池降温至 <=42.0℃ 且电芯电压留有足够安全裕量（< setpoint-50mV）时，自动发起受控重握手恢复 UFCS（最多 3 次）
        let can_recover_ufcs = is_fallback_slow
            && st().cv.session_fast_proto == 15
            && st().c.cvchg_timer_reset != 0
            && st().c.cvchg_ufcs_enable != 0
            && !st().cv.high_temp_hold
            && !st().cv.plc_hold
            && !st().cv.failsafe_latched
            && !st().cv.done_full
            && st().cv.drop_count < MAX_REENGAGE
            && st().cv.fallback_recover_tried < 3
            && st().cv.timer_reset_count < TIMER_RESET_MAX
            && s.temp01 <= (th_target_now - 20).min(420)
            && s.soc < TIMER_RESET_SOC
            && s.vbat_mv < eff.setpoint - 50
            && screen_settled(now_inst)
            && now.saturating_sub(st().cv.fallback_since_ms) >= 20_000
            && (st().cv.last_timer_reset_ms == 0 || now.saturating_sub(st().cv.last_timer_reset_ms) >= 60_000);
        if can_recover_ufcs {
            st().cv.fallback_cool_hits += 1;
            if st().cv.fallback_cool_hits >= 3 {
                st().cv.fallback_cool_hits = 0;
                st().cv.fallback_recover_tried += 1;
                st().cv.fallback_since_ms = now;
                start_timer_reset("fallback_to_ufcs", &s, now_inst, now);
                update_phase_label();
                return;
            }
        } else {
            st().cv.fallback_cool_hits = 0;
        }
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_secs(5));
        return;
    }
    if !st().cv.cap_valid {
        if st().cv.engaged {
            release_session(ReleaseMode::Full);
            apply_protocol_switches();
        }
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_secs(1));
        return;
    }

    // 8. 首次接管（ENGAGE）
    if !st().cv.engaged {
        // 接管前过压刚性护栏：绝不允许在电芯已达 failsafe/instant_fs 过压态时写 COOL_DOWN=0 / FV_MAX 接管
        if s.vbat_mv >= eff.instant_fs {
            latch_failsafe(&format!(
                "cvchg: 接管前电芯瞬时过压 ({}mV >= {}mV) -> 直接锁存 FAILSAFE (CHG_DISABLE=1)",
                s.vbat_mv, eff.instant_fs
            ));
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_millis(500));
            return;
        }
        if s.vbat_mv >= eff.failsafe {
            logmsg(&format!(
                "cvchg: 接管前电芯高压 ({}mV >= {}mV)，拒绝接管等待电压回落",
                s.vbat_mv, eff.failsafe
            ));
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(1));
            return;
        }
        if !v_high_ok(&s) {
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(2));
            return;
        }
        if st().cv.drop_count >= MAX_REENGAGE {
            if !st().cv.drop_limit_logged {
                logmsg(&format!("cvchg: drop_count={} 达上限，暂停接管等待降温/冷却", st().cv.drop_count));
                st().cv.drop_limit_logged = true;
            }
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(5));
            return;
        }
        if !apply_forces(&eff) {
            st().cv.write_fail = true;
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(2));
            return;
        }
        update_cv_only(&s, &eff);
        set_initial_target(&s, &eff, now);
        st().cv.pid_integral = 0;
        st().cv.pid_last_error = eff.setpoint - s.vbat_mv;
        st().cv.pid_last_ms = now;
        st().cv.last_written_ma = -1;
        let tgt = st().cv.target_current;
        if !write_current(tgt, s.chgtype, true) {
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(1));
            return;
        }
        st().cv.engaged = true;
        st().cv.active_proto = s.chgtype;
        if s.chgtype == 15 {
            st().cv.session_fast_proto = 15;
        }
        if st().cv.cap_current > st().cv.session_peak_cap_ma {
            st().cv.session_peak_cap_ma = st().cv.cap_current;
        }
        st().cv.fallback_since_ms = 0;
        st().cv.fallback_cool_hits = 0;
        st().cv.term_hits = 0;
        st().cv.saw_high_v = true;
        st().cv.freeze_raise = false;
        st().cv.drop_lo_since_ms = 0;
        check_ladder_health();
        st().cv.adapter_peak_ibat = 0;
        st().cv.tr_peak_ready_ms = now + 45_000;
        // 保留 fallback_to_ufcs 触发重握手后挂起的 45s 收益评估定时，避免丢失无效重握手计数
        st().cv.throttle_hits = 0;
        st().cv.last_timer_reset_ms = now;
        st().cv.gauge_engage_ms = now;
        st().cv.gauge_rearm_ms = 0;
        st().cv.gauge_fresh = false;
        st().cv.gauge_seen_fresh = false;
        st().cv.gauge_stale = false;
        st().cv.gauge_slow_mode = false;
        if st().cv.dropped_to_5v {
            st().cv.dropped_to_5v = false;
            thermal_reset_window(s.temp01, now);
            crate::chglog::note_event("RE-ENGAGE");
            logmsg(&format!(
                "cvchg: RE-ENGAGE drop={} type={} soc={} vbat={}mV ith={}mA target={}mA",
                st().cv.drop_count, s.chgtype, s.soc, s.vbat_mv, st().cv.ith_cur, tgt
            ));
        } else {
            crate::chglog::note_event("ENGAGE");
            logmsg(&format!(
                "cvchg: ENGAGE type={} soc={} vbat={}mV ibat={}mA cap={}mA sp={}mV target={}mA",
                s.chgtype, s.soc, s.vbat_mv, s.ibat_ma, st().cv.cap_current, eff.setpoint, tgt
            ));
        }
        sync_kernel_hooks(&s, &eff);
    }

    if !pwr_guard.cv_only_enabled() {
        // 毛刺 / 宽限窗内冻结 CV_ONLY 状态机：断充期间 vbat 瞬降不累计 cv_unlock_hits、不 CV_UNLATCH，
        // 也不再新 latch cv_only；保持断充前的 cv_only 状态。
        st().cv.cv_unlock_hits = 0;
    } else {
        update_cv_only(&s, &eff);
    }
    rearm_active_forces(now, s.chgtype, &eff);

    // 温压耦合实时同步 FV_MAX（温度跨过 45/47/48.5℃ 或降温滞回恢复时平滑更新浮充电压上限）
    if st().cv.engaged && eff.fv_target != st().cv.last_fv_mv && vot_force("FV_MAX", eff.fv_target) {
        st().cv.last_fv_mv = eff.fv_target;
    }

    if s.chgtype == 15 && st().cv.cap_valid && st().cv.cap_current > st().cv.session_peak_cap_ma {
        st().cv.session_peak_cap_ma = st().cv.cap_current;
    }

    // 跳过接管/重协商后前 45s 冷启动冲峰，仅记录真实稳态平台峰值，杜绝把 75~82W 正常稳态误判为适配器降档
    // 毛刺 / 宽限窗内 ibat 会塌陷，跳过峰值采样与 Timer Reset 收益评估（避免把断充瞬态当成降档或无效重协商）
    if pwr_guard.stats_enabled()
        && s.chgtype == 15
        && !s.discharging
        && v_high_ok(&s)
        && now >= st().cv.tr_peak_ready_ms
        && s.ibat_ma > st().cv.adapter_peak_ibat
    {
        st().cv.adapter_peak_ibat = s.ibat_ma;
    }

    // 重协商后评估收益：
    // - 120W 峰值续接（18s 窗口）：若适配器过热未能回到 >=9800mA，1 次即收束本轮峰值续接（不影响常规降档自愈）；
    // - 常规降档自愈（45s 窗口）：连续 2 次稳态无显著增益（< +600mA）自动熔断。
    if pwr_guard.stats_enabled() && st().cv.tr_eval_due_ms != 0 && now >= st().cv.tr_eval_due_ms {
        st().cv.tr_eval_due_ms = 0;
        let pre = st().cv.tr_pre_ibat;
        if st().cv.tr_eval_is_peak_boost {
            st().cv.tr_eval_is_peak_boost = false;
            if s.discharging || s.ibat_ma < 9800 {
                st().cv.peak_boost_count = PEAK_BOOST_MAX;
                logmsg(&format!(
                    "cvchg: 120W 峰值续接未达满载 ({}mA < 9800mA)，本轮自动收束至稳态档",
                    s.ibat_ma
                ));
            } else {
                logmsg(&format!(
                    "cvchg: 120W 峰值续接生效 ({}mA, 第 {}/{} 轮)",
                    s.ibat_ma, st().cv.peak_boost_count, PEAK_BOOST_MAX
                ));
            }
        } else if pre > 0 && !s.discharging && s.ibat_ma < pre + 600 {
            st().cv.tr_ineffective_streak += 1;
            logmsg(&format!(
                "cvchg: TIMER_RESET 稳态无显著增益 pre={}mA -> now={}mA (streak={}/2)",
                pre, s.ibat_ma, st().cv.tr_ineffective_streak
            ));
        } else {
            st().cv.tr_ineffective_streak = 0;
        }
        st().cv.tr_pre_ibat = 0;
    }

    // 9. 按需 UFCS Timer Reset（严格门禁：<43.5℃ 防撞 45℃ 内核准入墙、电压 <eff.stop 恒压优先、亮灭屏 15s 静默期、相对暴跌 8 拍防抖）
    // 毛刺 / 宽限窗内不判定、不累计拍数，避免外部断充造成的电流凹陷误触发重协商。
    if st().c.cvchg_timer_reset != 0
        && pwr_guard.stats_enabled()
        && !st().cv.cv_only
        && !s.discharging
        && s.chgtype == 15
        && v_high_ok(&s)
    {
        let inp = TrEvalInput {
            now,
            elapsed: now.saturating_sub(st().cv.last_timer_reset_ms),
            temp01: s.temp01,
            max_t,
            th_target: th_target_now,
            soc: s.soc,
            vbat_mv: s.vbat_mv,
            vbat_diff_mv: s.vbat_diff_mv,
            eff_setpoint: eff.setpoint,
            eff_stop: eff.stop,
            ibat_ma: s.ibat_ma,
            target_current: st().cv.target_current,
            ceiling: st().cv.ceiling,
            cap_current: st().cv.cap_current,
            adapter_peak_ibat: st().cv.adapter_peak_ibat,
            session_peak_cap_ma: st().cv.session_peak_cap_ma,
            thermal_drop_ms: st().cv.thermal_drop_ms,
            timer_reset_count: st().cv.timer_reset_count,
            tr_ineffective_streak: st().cv.tr_ineffective_streak,
            peak_boost_en: st().c.cvchg_peak_boost != 0,
            peak_boost_count: st().cv.peak_boost_count,
            screen_on: st().rt.screen,
            screen_settled: screen_settled(now_inst),
            force_external_clear_ms: st().cv.force_external_clear_ms,
        };
        if let Some((why, need_hits)) = eval_timer_reset_need(&inp) {
            st().cv.throttle_hits += 1;
            if st().cv.throttle_hits >= need_hits {
                st().cv.throttle_hits = 0;
                start_timer_reset(why, &s, now_inst, now);
                update_phase_label();
                return;
            }
        } else {
            st().cv.throttle_hits = 0;
        }
    } else {
        st().cv.throttle_hits = 0;
    }

    if v_high_ok(&s) {
        st().cv.saw_high_v = true;
    }

    if pwr_guard.control_frozen() {
        // 毛刺活跃（电源尚未回来）：冻结 PID 积分/微分、温度外环、HARD_RED / EMERG 与 write_current 升流，
        // 保持断充前的 cv_only 与 target_current；仅保留遥测与钩子同步，500ms 后快速复查电源是否恢复。
        st().cv.throttle_hits = 0;
        st().cv.drop_lo_since_ms = 0;
        st().cv.term_hits = 0;
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_millis(PWR_GLITCH_TICK_MS));
        return;
    }

    // 10. 速度型 PI 温控闭环步进
    let floor = st().c.cvchg_derate_floor as i64;
    let th_target = st().c.cvchg_thermal_target as i64;
    let (ceil, _) = thermal_step(&s, &eff, st().cv.cap_current, floor, th_target, now);
    st().cv.ceiling = ceil;

    // 11. HARD_RED 硬红线降流
    if s.vbat_mv >= eff.hard_red {
        let mut base = st().cv.target_current;
        if !s.discharging && s.ibat_ma > 0 && base > s.ibat_ma {
            base = s.ibat_ma;
        }
        let mut next = base * (100 - MAX_STEP_EMERG_PCT) / 100;
        if s.chgtype == 8 && !s.discharging && s.ibat_ma > 550 {
            next = next.min(s.ibat_ma - 250);
        } else if s.chgtype == 15 && st().cv.last_written_ma >= 350 {
            next = next.min(st().cv.last_written_ma - 50);
        }
        if next >= st().cv.target_current && st().cv.target_current > 0 {
            next = st().cv.target_current - 1;
        }
        st().cv.target_current = next.min(ceil).min(st().cv.cap_current).max(300);
        let tgt = st().cv.target_current;
        let _ = write_current(tgt, s.chgtype, false);
        st().cv.pid_integral = 0;
        st().cv.freeze_raise = true;
        logmsg(&format!("cvchg: HARD_RED vbat={}mV >= {}mV -> target={}mA", s.vbat_mv, eff.hard_red, tgt));
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_millis(500));
        return;
    }
    let unfreeze_mv = if st().cv.thermal_drop_ms > 0 && s.temp01 <= 440 {
        eff.setpoint - 20
    } else {
        eff.warn
    };
    if st().cv.freeze_raise && s.vbat_mv < unfreeze_mv {
        st().cv.freeze_raise = false;
    }

    // 12. BUS_DROP 3.5s 时间防抖检测
    let mut drop_now = false;
    if !pwr_guard.stats_enabled() {
        // 毛刺 / 宽限窗内 vbus 塌到 5V 档属于外部断充瞬态，不计 BUS_DROP（否则 3.5s 就会误判掉压并释放会话）
        st().cv.drop_lo_since_ms = 0;
    } else if st().cv.renegotiate_until_ms == 0 || now >= st().cv.renegotiate_until_ms {
        st().cv.renegotiate_until_ms = 0;
        let check_drop = (!st().cv.cv_only && st().cv.target_current > 1200)
            || (st().cv.cv_only && st().cv.target_current > 2000);
        let low_bus = check_drop
            && if s.chgtype == 8 {
                s.vbus_mv < 5500
            } else {
                s.vbus_mv < 6000 && st().cv.saw_high_v
            };
        if low_bus {
            if st().cv.drop_lo_since_ms == 0 {
                st().cv.drop_lo_since_ms = now;
            } else if now.saturating_sub(st().cv.drop_lo_since_ms) >= 3500 {
                drop_now = true;
            }
        } else {
            st().cv.drop_lo_since_ms = 0;
        }
    } else {
        st().cv.drop_lo_since_ms = 0;
    }
    if drop_now && !st().cv.dropped_to_5v {
        st().cv.drop_lo_since_ms = 0;
        st().cv.drop_count += 1;
        st().cv.last_drop_ms = now;
        st().cv.drop_soc_ref = s.soc;
        st().cv.drop_temp_ref = s.temp01;
        crate::chglog::note_event("BUS_DROP");
        logmsg(&format!(
            "cvchg: BUS_DROP high->5V type={} vbus={}mV count={} -> 暂退并保留温控积分",
            s.chgtype, s.vbus_mv, st().cv.drop_count
        ));
        release_session(ReleaseMode::KeepThermal);
        apply_protocol_switches();
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_secs(2));
        return;
    }

    // 13. 满充终止（毛刺 / 宽限窗内 ibat 会被断充压低，不累计终止拍数）
    if !pwr_guard.stats_enabled() {
        st().cv.term_hits = 0;
    } else if s.soc >= TERM_SOC && !s.discharging && s.ibat_ma <= TERM_CURR {
        st().cv.term_hits += 1;
        if st().cv.term_hits >= TERM_COUNT {
            crate::chglog::note_event("TERMINATE");
            logmsg(&format!("cvchg: 充满终止 soc={}% ibat={}mA -> 交还原厂", s.soc, s.ibat_ma));
            st().cv.done_full = true;
            release_session(ReleaseMode::Full);
            apply_protocol_switches();
            update_phase_label();
            st().cv.next_due = Some(now_inst + Duration::from_secs(5));
            return;
        }
    } else {
        st().cv.term_hits = 0;
    }

    // 14. 应用温控天花板
    if st().cv.target_current > ceil {
        st().cv.target_current = ceil;
        let tgt = st().cv.target_current;
        let _ = write_current(tgt, s.chgtype, false);
        logv(&format!(
            "cvchg: THERMAL t={:.1}℃ pred={:.1}℃ tgt={:.1}℃ ceil={}mA",
            s.temp01 as f64 / 10.0,
            st().cv.th_pred as f64 / 10.0,
            th_target as f64 / 10.0,
            ceil
        ));
    }

    // 15. EMERG 过压应急降流
    let dt_ms = now.saturating_sub(st().cv.pid_last_ms).max(1);
    st().cv.pid_last_ms = now;
    if s.vbat_mv > eff.volt_max {
        let exceed = s.vbat_mv - eff.volt_max;
        let step_pct = (1 + exceed / 3).clamp(1, 8);
        let mut base = st().cv.target_current;
        if !s.discharging && s.ibat_ma > 0 && base > s.ibat_ma {
            base = s.ibat_ma;
        }
        let mut next = base * (100 - step_pct) / 100;
        if s.chgtype == 8 && !s.discharging && s.ibat_ma > 550 && exceed >= 3 {
            next = next.min(s.ibat_ma - 250);
        } else if s.chgtype == 15 && st().cv.last_written_ma >= 350 {
            next = next.min(st().cv.last_written_ma - 50);
        }
        if next >= st().cv.target_current && st().cv.target_current > 0 {
            next = st().cv.target_current - 1;
        }
        st().cv.target_current = next.max(300);
        st().cv.pid_integral = 0;
        st().cv.freeze_raise = true;
        let tgt = st().cv.target_current;
        let _ = write_current(tgt, s.chgtype, false);
        logmsg(&format!("cvchg: EMERG vbat={}mV vmax={}mV -> target={}mA", s.vbat_mv, eff.volt_max, tgt));
        update_phase_label();
        st().cv.next_due = Some(now_inst + Duration::from_millis(500));
        return;
    }

    // 16. PPS 包络 + CV PID 精细步进
    let pps_env = compute_pps_envelope(&s, &eff);
    if pid_step(&s, &eff, dt_ms, pps_env) {
        let tgt = st().cv.target_current;
        let _ = write_current(tgt, s.chgtype, false);
    }

    update_phase_label();
    let ufcs_ramping = s.chgtype == 15
        && !st().cv.cv_only
        && !st().cv.freeze_raise
        && st().cv.cap_current > 0
        && st().cv.target_current < st().cv.ceiling.min(st().cv.cap_current);
    let delay_ms = if s.vbat_mv >= eff.stop {
        200
    } else if s.vbat_mv >= eff.warn || ufcs_ramping {
        500
    } else {
        1000
    };
    st().cv.next_due = Some(now_inst + Duration::from_millis(delay_ms));
}

// ------------------------------------------------------------ Timer Reset 判定 ----
#[derive(Clone, Copy)]
struct TrEvalInput {
    now: u64,
    elapsed: u64,
    temp01: i64,
    max_t: i64,
    th_target: i64,
    soc: i64,
    vbat_mv: i64,
    vbat_diff_mv: i64,
    eff_setpoint: i64,
    eff_stop: i64,
    ibat_ma: i64,
    target_current: i64,
    ceiling: i64,
    cap_current: i64,
    adapter_peak_ibat: i64,
    session_peak_cap_ma: i64,
    thermal_drop_ms: u64,
    timer_reset_count: i32,
    tr_ineffective_streak: i32,
    peak_boost_en: bool,
    peak_boost_count: i32,
    screen_on: bool,
    screen_settled: bool,
    /// 最近一次检测到外部模块清零 force_active 的单调毫秒时间戳（0=无）
    force_external_clear_ms: u64,
}

/// 纯函数判定是否需要 UFCS Timer Reset，返回 `Some((原因, 所需连续拍数))`。
/// 刚性安全守则：
///   1. 温度 >= 43.5℃ 绝不中断 UFCS（避免重进 oplus_ufcs_switch_run_flow 撞上 45℃ 准入墙跌至 18W QC2）；
///   2. 电芯电压 >= eff_stop（约 4.50V）绝不重握手（恒压阶段严格遵循电压曲线，不制造冷启动过压尖峰）；
///   3. 亮灭屏切换 15s 内静默，连续 2 次重协商稳态无增益（< +600mA）即熔断；
///   4. 仅在相对占比深度塌陷（熄屏 <=68%/72%，亮屏 <=58%/62%）且绝对缺口 >=2200mA 时才判定适配器降档；
///   5. 最近 45s 内检测到外部模块清零 force_active 时，抑制一切依赖电流凹陷的判定（保留 timeout180m），
///      防止外部补票凹陷被误判为适配器降档而重协商掉到 QC2 慢协议。
fn eval_timer_reset_need(inp: &TrEvalInput) -> Option<(&'static str, i32)> {
    if inp.vbat_mv >= inp.eff_stop
        || inp.soc > 82
        || inp.timer_reset_count >= TIMER_RESET_MAX
        || inp.tr_ineffective_streak >= 2
        || inp.temp01 >= 435
        || inp.temp01 >= inp.max_t - 20
        || !inp.screen_settled
    {
        return None;
    }
    if inp.thermal_drop_ms != 0 && inp.now.saturating_sub(inp.thermal_drop_ms) < 20_000 {
        return None;
    }
    if inp.elapsed >= 10_800_000 {
        return Some(("timeout180m", 1));
    }
    // 外部模块（如 AaTempSpoof）周期性清零 UFCS_CURR 强控投票时，电流会短暂凹陷而不是适配器真实降档；
    // 窗口内抑制所有依赖电流骤降的 Timer Reset 判定，避免误触发重协商掉到 QC2 慢协议。timeout180m 不受影响。
    if inp.force_external_clear_ms != 0
        && inp.now.saturating_sub(inp.force_external_clear_ms) <= FORCE_CLEAR_SUPPRESS_MS
    {
        return None;
    }

    // 降温后恢复通道：兼容「温控降流后电流锁死低档」与「协议功率上限塌陷（如 120W -> 55W）」
    let cooled_safe = inp.temp01 <= (inp.th_target - 15).min(425);
    let cap_downgraded = inp.session_peak_cap_ma >= 7000
        && inp.cap_current > 0
        && inp.cap_current <= inp.session_peak_cap_ma * 65 / 100;
    let curr_stuck_low = inp.thermal_drop_ms > 0
        && inp.target_current >= 2400
        && inp.ceiling >= 2400
        && inp.ibat_ma >= 400
        && inp.ibat_ma * 100 <= inp.target_current * 60
        && inp.target_current - inp.ibat_ma >= 1000;
    if cooled_safe && inp.elapsed >= 60_000 && (cap_downgraded || curr_stuck_low) {
        let why = if cap_downgraded { "cap_collapse_recover" } else { "post_thermal_recover" };
        return Some((why, 5));
    }

    // 可选「120W 峰值短时维持」（默认关闭，显式开启且严格 13 道安全门禁全通过才生效）：
    // 仅限 120W 级 UFCS、熄屏静默 >=15s、电池 <=41.5℃ 且低于目标温 >=3℃、SOC <60%、电压 <setpoint-140mV (<4.39V)、
    // 双芯压差 <60mV、未曾温控降流、每轮插线限 3 次；用于续接 120W 适配器 30s 峰值窗口，过热单次熔断。
    if inp.peak_boost_en
        && !inp.screen_on
        && inp.cap_current >= 10_000
        && inp.target_current >= 10_500
        && inp.ceiling >= 10_500
        && inp.thermal_drop_ms == 0
        && inp.temp01 <= (inp.th_target - 30).min(415)
        && inp.soc < 60
        && inp.vbat_mv < inp.eff_setpoint - 140
        && inp.vbat_diff_mv < CELL_DIFF_SAFE_MV
        && inp.peak_boost_count < PEAK_BOOST_MAX
        && inp.elapsed >= 45_000
        && inp.ibat_ma >= 4000
        && inp.ibat_ma <= 9300
    {
        return Some(("peak_burst_hold", 5));
    }

    // 高功率段适配器真实严重降档（绝不把 8800~9170mA / 80%+ 正常稳态误判为降档）
    let min_ms = ((TIMER_RESET_INTERVAL_S * 1000) as u64).max(30_000);
    let target_ratio_pct = if inp.screen_on { 58 } else { 68 };
    let peak_ratio_pct = if inp.screen_on { 62 } else { 72 };
    if inp.elapsed >= min_ms
        && inp.soc < TIMER_RESET_SOC
        && inp.vbat_mv < inp.eff_setpoint - TIMER_RESET_VBAT_MARGIN
        && inp.target_current >= 5800
        && inp.ceiling >= 5800
        && inp.ibat_ma >= 1500
        && inp.ibat_ma * 100 <= inp.target_current * target_ratio_pct
        && inp.target_current - inp.ibat_ma >= 2200
        && inp.adapter_peak_ibat >= 5000
        && inp.ibat_ma * 100 <= inp.adapter_peak_ibat * peak_ratio_pct
        && inp.adapter_peak_ibat - inp.ibat_ma >= 1800
    {
        return Some(("adapter_throttle", 8));
    }
    None
}

// ------------------------------------------------------------ 状态与诊断 ----
pub fn proto_name(chgtype: i64) -> &'static str {
    match chgtype {
        1 => "SDP",
        2 => "DCP",
        3 => "CDP",
        6 => "PD",
        8 => "PPS",
        11 => "QC2",
        12 => "QC3",
        13 => "VOOC",
        14 => "SVOOC",
        15 => "UFCS",
        _ => "5V/Other",
    }
}

pub fn status_lines() -> String {
    let cv = &st().cv;
    let c = &st().c;
    let phase = if cv.phase.is_empty() {
        if c.cvchg_enable != 0 { "idle" } else { "off" }
    } else {
        cv.phase.as_str()
    };
    let kmod = kmod_available();
    let nodes_ok = if cv.nodes_checked { cv.nodes_ok as i32 } else { -1 };
    let peak_active = cv.engaged
        && !cv.last_sample.discharging
        && cv.cap_current >= 10_000
        && cv.last_sample.ibat_ma >= cv.cap_current * 92 / 100;
    format!(
        "cfg_cvchg_enable={}\ncfg_cvchg_thermal_target={}\ncfg_cvchg_kmod_enable={}\ncfg_cvchg_timer_reset={}\ncfg_cvchg_peak_boost={}\ncvchg_phase={}\ncvchg_engaged={}\ncvchg_proto={}\ncvchg_target_ma={}\ncvchg_ceiling_ma={}\ncvchg_cap_ma={}\ncvchg_setpoint_mv={}\ncvchg_failsafe_mv={}\ncvchg_tv_derate_mv={}\ncvchg_vbat_diff_mv={}\ncvchg_th_pred={}\ncvchg_kmod={}\ncvchg_nodes_ok={}\ncvchg_kmod_err={}\ncvchg_hooks={}{}{}{}\ncvchg_tr_count={}\ncvchg_peak_boost_cnt={}\ncvchg_peak_active={}\ncvchg_plc={}\ncvchg_drops={}\n",
        c.cvchg_enable,
        c.cvchg_thermal_target,
        c.cvchg_kmod_enable,
        c.cvchg_timer_reset,
        c.cvchg_peak_boost,
        phase,
        cv.engaged as i32,
        proto_name(cv.last_sample.chgtype),
        cv.target_current,
        cv.ceiling,
        cv.cap_current,
        if cv.last_eff.setpoint > 0 { cv.last_eff.setpoint } else { cv.dt.auto_setpoint },
        if cv.last_eff.failsafe > 0 { cv.last_eff.failsafe } else { cv.dt.hw_failsafe_cap },
        cv.tv_derate_mv,
        cv.last_sample.vbat_diff_mv,
        cv.th_pred,
        kmod as i32,
        nodes_ok,
        cv.kmod_last_err,
        cv.ladder_hook_on as i32,
        cv.full_hook_on as i32,
        cv.warm_hook_on as i32,
        cv.pdo_hook_on as i32,
        cv.timer_reset_count,
        cv.peak_boost_count,
        peak_active as i32,
        if cv.plc_hold { "1" } else { "0" },
        cv.drop_count,
    )
}

pub fn doctor_lines() -> String {
    probe_dt_specs();
    let ok = check_nodes();
    let d = &st().cv.dt;
    let kdir = kmod_param_dir();
    let kmod = kmod_available();
    let ko_path = format!("{}/bin/cvchg.ko", st().p.moddir);
    let (plc_on, plc_code) = plc_bypass_active();
    let mut o = String::new();
    o.push_str(&format!(
        "cvchg enable={} nodes_ok={} kmod_en={} kmod_loaded={} ko_exists={} phase={} tv_derate={}mV tr_cnt={} peak_boost={}(cnt={})\n",
        st().c.cvchg_enable,
        ok as i32,
        st().c.cvchg_kmod_enable,
        kmod as i32,
        exists(&ko_path) as i32,
        if st().cv.phase.is_empty() { "idle" } else { st().cv.phase.as_str() },
        st().cv.tv_derate_mv,
        st().cv.timer_reset_count,
        st().c.cvchg_peak_boost,
        st().cv.peak_boost_count,
    ));
    if !st().cv.kmod_last_err.is_empty() {
        o.push_str(&format!("cvchg kmod_err={}\n", st().cv.kmod_last_err));
    }
    o.push_str(&format!(
        "cvchg dt ov={}mV fv={}mV ufcs_hw={}mV auto_sp={}mV pps_sp={}mV fs_cap={}mV ufcs_max={}mA\n",
        d.vbatt_ov_mv, d.fv_mv, d.ufcs_hw_mv, d.auto_setpoint, d.auto_pps_sp, d.hw_failsafe_cap, d.ufcs_curr_max
    ));
    o.push_str(&format!(
        "cvchg thermal_tgt={:.1}℃ max_temp={:.1}℃ resume_temp={:.1}℃ plc={}({})\n",
        st().c.cvchg_thermal_target as f64 / 10.0,
        st().c.cvchg_max_temp as f64 / 10.0,
        st().c.cvchg_resume_temp as f64 / 10.0,
        plc_on as i32,
        if plc_code.is_empty() { "-" } else { plc_code.as_str() }
    ));
    if kmod {
        for p in ["puc_stat", "full_stat", "warm_stat", "pdo_stat", "ctl_stat"] {
            if let Some(v) = rdline(&format!("{}/{}", kdir, p)) {
                o.push_str(&format!("  {}={}\n", p, v));
            }
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_tr_input() -> TrEvalInput {
        TrEvalInput {
            now: 300_000,
            elapsed: 200_000,
            temp01: 410,
            max_t: 500,
            th_target: 480,
            soc: 30,
            vbat_mv: 4240,
            vbat_diff_mv: 2,
            eff_setpoint: 4530,
            eff_stop: 4500,
            ibat_ma: 8812,
            target_current: 10900,
            ceiling: 10900,
            cap_current: 10900,
            adapter_peak_ibat: 10904,
            session_peak_cap_ma: 10900,
            thermal_drop_ms: 0,
            timer_reset_count: 0,
            tr_ineffective_streak: 0,
            peak_boost_en: false,
            peak_boost_count: 0,
            screen_on: false,
            screen_settled: true,
            force_external_clear_ms: 0,
        }
    }

    #[test]
    fn external_force_clear_suppresses_dip_based_timer_reset_only_within_window() {
        // 基线：适配器真实降档（电流骤降）→ 判定 adapter_throttle
        let mut inp = base_tr_input();
        inp.ibat_ma = 5000;
        inp.adapter_peak_ibat = 9100;
        assert_eq!(eval_timer_reset_need(&inp), Some(("adapter_throttle", 8)));

        // 外部清零活跃窗口内（最近 5s 刚清过）→ 抑制，不触发 TIMER_RESET
        inp.force_external_clear_ms = inp.now - 5_000;
        assert_eq!(eval_timer_reset_need(&inp), None);

        // 窗口边缘（44s < 45s）仍抑制
        inp.force_external_clear_ms = inp.now - 44_000;
        assert_eq!(eval_timer_reset_need(&inp), None);

        // 超过抑制窗口后恢复 adapter_throttle 真实降档判定
        inp.force_external_clear_ms = inp.now - FORCE_CLEAR_SUPPRESS_MS - 1;
        assert_eq!(eval_timer_reset_need(&inp), Some(("adapter_throttle", 8)));

        // 依赖电流凹陷的恢复通道同样在窗口内被抑制
        let mut cap = base_tr_input();
        cap.elapsed = 65_000;
        cap.cap_current = 5000;
        cap.target_current = 5000;
        cap.ceiling = 5000;
        cap.ibat_ma = 2100;
        cap.temp01 = 420;
        assert_eq!(eval_timer_reset_need(&cap), Some(("cap_collapse_recover", 5)));
        cap.force_external_clear_ms = cap.now - 10_000;
        assert_eq!(eval_timer_reset_need(&cap), None);
        let mut stuck = base_tr_input();
        stuck.elapsed = 80_000;
        stuck.thermal_drop_ms = 1;
        stuck.target_current = 6000;
        stuck.ceiling = 6000;
        stuck.ibat_ma = 3000;
        stuck.temp01 = 410;
        assert_eq!(eval_timer_reset_need(&stuck), Some(("post_thermal_recover", 5)));
        stuck.force_external_clear_ms = stuck.now - 10_000;
        assert_eq!(eval_timer_reset_need(&stuck), None);

        // timeout180m 属于硬超时兜底，不受外部清零窗口抑制
        let mut to = base_tr_input();
        to.elapsed = 10_800_000;
        to.force_external_clear_ms = to.now - 1_000;
        assert_eq!(eval_timer_reset_need(&to), Some(("timeout180m", 1)));
    }

    fn glitch_sample(vbus_mv: i64, ibat_ma: i64, online: bool, chgtype: i64) -> Sample {
        Sample {
            vbat_mv: 4354,
            vbat_diff_mv: 2,
            ibat_ma,
            online,
            chgtype,
            vbus_mv,
            discharging: !online && ibat_ma == 0,
            temp01: 360,
            soc: 82,
            ..Default::default()
        }
    }

    #[test]
    fn pwr_glitch_state_machine_enters_holds_recovers_and_expires_grace() {
        let mut cv = CvChgState::default();
        // 正常 UFCS 高压直充首拍：只记录参考值，不进入毛刺
        let s0 = glitch_sample(9100, 4505, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 1_000, &s0, true, false), PwrGlitchEvent::None);
        assert!(!cv.pwr_glitch_active);
        assert_eq!((cv.pwr_prev_vbus_mv, cv.pwr_prev_ibat_ma), (9100, 4505));
        // 参考值更新后，正常 UA 波动/持续电流都应保持非毛刺
        let s_norm = glitch_sample(9050, 3200, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 2_000, &s_norm, true, false), PwrGlitchEvent::None);
        assert!(!cv.pwr_glitch_active);

        // 伪插拔断充：vbus 9.1V -> 5.2V、ibat -> 几百 mA：进入毛刺（每次进入只产生一次 Enter）
        let s_dip = glitch_sample(5193, 1085, true, 15);
        assert!(pwr_glitch_detect(9050, 3200, 5193, 1085));
        assert_eq!(pwr_glitch_step(&mut cv, 3_000, &s_dip, true, false), PwrGlitchEvent::Enter);
        assert!(cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 3_000 + PWR_GLITCH_SETTLE_MS);

        // 毛刺持续（仍处低总线）：不重复 Enter，每拍续期
        let s_dip2 = glitch_sample(5150, 420, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 5_000, &s_dip2, true, false), PwrGlitchEvent::None);
        assert!(cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 5_000 + PWR_GLITCH_SETTLE_MS);

        // 仅 vbus 恢复但 ibat 仍 <800mA：电源未真正回来，保持 active 并续期
        let s_half = glitch_sample(9050, 700, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 6_000, &s_half, true, false), PwrGlitchEvent::None);
        assert!(cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 6_000 + PWR_GLITCH_SETTLE_MS);

        // 电源回来（vbus>=7000 且 ibat>=800）：退出 active，进入 9s 恢复宽限
        let s_rec = glitch_sample(9050, 3200, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 7_000, &s_rec, true, false), PwrGlitchEvent::Recover);
        assert!(!cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 7_000 + PWR_GLITCH_SETTLE_MS);
        // 恢复后再来一次塌陷（宽限窗内）应立即重新进入毛刺
        let s_dip3 = glitch_sample(5200, 300, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 8_000, &s_rec, true, false), PwrGlitchEvent::None);
        assert_eq!(pwr_glitch_step(&mut cv, 9_000, &s_dip3, true, false), PwrGlitchEvent::Enter);
        assert!(cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 9_000 + PWR_GLITCH_SETTLE_MS);
    }

    #[test]
    fn pwr_glitch_ignores_real_unplug_non_managed_and_normal_cv_tail() {
        // 真实拔枪：online=false / 放电 / 协议掉 0，即使 vbus/ibat 归零也不进入毛刺
        let mut cv = CvChgState::default();
        let s0 = glitch_sample(9100, 4505, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 1_000, &s0, true, false), PwrGlitchEvent::None);
        let unplugged = glitch_sample(0, 0, false, 0);
        assert!(!pwr_glitch_eligible(true, unplugged.online, unplugged.chgtype, true));
        assert_eq!(pwr_glitch_step(&mut cv, 2_000, &unplugged, false, true), PwrGlitchEvent::None);
        assert!(!cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 0);
        assert_eq!((cv.pwr_prev_vbus_mv, cv.pwr_prev_ibat_ma), (0, 0));

        // 正常 CV 尾段：ibat 缓慢降到几百 mA 而 vbus 保持高压，不触发
        assert!(!pwr_glitch_detect(9100, 900, 9100, 300));
        assert!(!pwr_glitch_detect(9100, 4505, 8950, 4300)); // 温控/恒压小幅降流不满足 vbus 塌陷
        // 电流骤降仅在上一拍仍 >=1200mA 时才算阶跃；且需 <=500mA
        assert!(pwr_glitch_detect(9100, 1200, 9100, 500));
        assert!(pwr_glitch_detect(7100, 4500, 6500, 3000)); // 仅 vbus 塌陷也触发
        assert!(!pwr_glitch_detect(9100, 1199, 9100, 500));
        assert!(!pwr_glitch_detect(9100, 4505, 9100, 501));

        // Timer Reset 脉宽/等待中不判毛刺；PD/SVOOC/未接管/离线都不判；PPS 与 UFCS 允许。
        // 注意：`discharging` 不再作为进入门槛——断充瞬态 ibat_raw 变正/0 会被派生成 discharging=true，必须仍允许进入。
        assert!(!pwr_glitch_eligible(true, true, 15, false));
        assert!(!pwr_glitch_eligible(false, true, 15, true));
        assert!(!pwr_glitch_eligible(true, true, 11, true));
        assert!(!pwr_glitch_eligible(true, true, 14, true));
        assert!(!pwr_glitch_eligible(true, false, 15, true));
        assert!(pwr_glitch_eligible(true, true, 8, true));
        assert!(pwr_glitch_eligible(true, true, 15, true));

        // 已在毛刺中遇到真实拔枪：立即清空毛刺与宽限，不残留
        let mut cv2 = CvChgState::default();
        let a = glitch_sample(9100, 4505, true, 15);
        let b = glitch_sample(5193, 1085, true, 15);
        let _ = pwr_glitch_step(&mut cv2, 1_000, &a, true, false);
        assert_eq!(pwr_glitch_step(&mut cv2, 2_000, &b, true, false), PwrGlitchEvent::Enter);
        assert_eq!(pwr_glitch_step(&mut cv2, 3_000, &unplugged, false, true), PwrGlitchEvent::None);
        assert!(!cv2.pwr_glitch_active);
        assert_eq!(cv2.pwr_glitch_until_ms, 0);
    }

    #[test]
    fn pwr_glitch_enters_on_ibat_collapse_even_when_discharging_flag_set() {
        // 真机 15:11:40 场景：MMI 断充 2s，ibat 4995 -> 93mA 骤降但 vbus 仍 8746mV（未塌到 6.5V 以下），
        // 且 ibat_raw 变正/0 被派生为 discharging=true —— 仍必须能进入毛刺宽限，避免 CV_UNLATCH 复发。
        let mut cv = CvChgState::default();
        let before = glitch_sample(9139, 4995, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 1_000, &before, true, false), PwrGlitchEvent::None);

        let mut dip = glitch_sample(8746, 0, true, 15);
        dip.discharging = true; // ibat_raw>50 的派生结果（断充时 ibat_raw 变正/0）
        let can_enter = pwr_glitch_eligible(true, dip.online, dip.chgtype, true);
        assert!(can_enter, "discharging=true 不得挡住断充瞬态的进入判定");
        assert!(pwr_glitch_detect(9139, 4995, 8746, 0), "vbus 8746>6500，仅靠 ibat 阶跃分支触发");
        assert_eq!(pwr_glitch_step(&mut cv, 3_000, &dip, can_enter, false), PwrGlitchEvent::Enter);
        assert!(cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 3_000 + PWR_GLITCH_SETTLE_MS);
        assert_eq!(cv.pwr_last_glitch_ms, 3_000);

        // 正常 CV 尾段：上一拍 900mA、本拍 400mA，vbus 9000 高压 -> 不进入
        let mut cv2 = CvChgState::default();
        let t0 = glitch_sample(9000, 900, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv2, 1_000, &t0, true, false), PwrGlitchEvent::None);
        let t1 = glitch_sample(9000, 400, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv2, 2_000, &t1, true, false), PwrGlitchEvent::None);
        assert!(!cv2.pwr_glitch_active, "正常 CV 尾段缓慢降流不得误判毛刺");
        // 即使尾段 discharging=true（ibat=0），上一拍 <1200mA 也不得误判
        let mut tail_dis = glitch_sample(9000, 0, true, 15);
        tail_dis.discharging = true;
        assert_eq!(pwr_glitch_step(&mut cv2, 3_000, &tail_dis, true, false), PwrGlitchEvent::None);
        assert!(!cv2.pwr_glitch_active);

        // 真实拔枪（wired_online=false -> hard_unplug=true）：即便 ibat 骤降也不进入
        let mut cv3 = CvChgState::default();
        let b0 = glitch_sample(9139, 4995, true, 15);
        let _ = pwr_glitch_step(&mut cv3, 1_000, &b0, true, false);
        let mut u = glitch_sample(0, 0, false, 0);
        u.discharging = true;
        assert!(!pwr_glitch_eligible(true, u.online, u.chgtype, true));
        assert_eq!(pwr_glitch_step(&mut cv3, 2_000, &u, false, true), PwrGlitchEvent::None);
        assert!(!cv3.pwr_glitch_active);
    }

    #[test]
    fn pwr_glitch_grace_suppresses_unlatch_failsafe_and_timer_reset_until_expiry() {
        let now = 300_000;
        let mut cv = CvChgState::default();
        cv.engaged = true;
        cv.cv_only = true;
        cv.target_current = 4400;
        cv.failsafe_hits = 2;

        // 断充塌陷 → Enter：毛刺活跃期门控冻结全部控制输出，保持 cv_only 与 target 原值
        let prev = glitch_sample(9100, 4505, true, 15);
        let dip = glitch_sample(5193, 1085, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, now, &prev, true, false), PwrGlitchEvent::None);
        assert_eq!(pwr_glitch_step(&mut cv, now + 2_000, &dip, true, false), PwrGlitchEvent::Enter);
        let g_active = PwrGlitchGate::evaluate(cv.pwr_glitch_active, cv.pwr_glitch_until_ms, now + 2_500);
        assert!(g_active.any());
        assert!(g_active.control_frozen(), "活跃期冻结 PID/温度外环/HARD_RED/EMERG/write_current");
        assert!(!g_active.failsafe_enabled(), "活跃期抑制 FAILSAFE 计数与压制");
        assert!(!g_active.cv_only_enabled(), "活跃期抑制 CV_UNLATCH/CV_ONLY latch");
        assert!(!g_active.stats_enabled(), "活跃期抑制 Timer Reset/peak/BUS_DROP/满充终止");
        assert!(cv.cv_only && cv.target_current == 4400);

        // 若没有门控，断充塌陷数据会被 eval_timer_reset_need 判成 adapter_throttle（说明门控必要）
        let mut inp = base_tr_input();
        inp.ibat_ma = 2000;
        inp.adapter_peak_ibat = 10904;
        assert_eq!(eval_timer_reset_need(&inp), Some(("adapter_throttle", 8)));

        // 电源恢复 → Recover：保持 cv_only/target，进入宽限窗（不冻结控制，允许安全降流方向）
        let rec = glitch_sample(9050, 3200, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, now + 4_000, &rec, true, false), PwrGlitchEvent::Recover);
        assert!(!cv.pwr_glitch_active);
        assert!(cv.cv_only, "恢复瞬间仍保持 cv_only，不解锁放流");
        assert_eq!(cv.target_current, 4400, "恢复瞬间保持断充前 target，不瞬间放流");
        let g_grace = PwrGlitchGate::evaluate(cv.pwr_glitch_active, cv.pwr_glitch_until_ms, now + 4_100);
        assert!(g_grace.any() && !g_grace.control_frozen());
        assert!(!g_grace.failsafe_enabled(), "宽限窗内恢复瞬间过冲 4568mV 不计 FAILSAFE");
        assert!(!g_grace.cv_only_enabled(), "宽限窗内防 CV_UNLATCH");
        assert!(!g_grace.stats_enabled(), "宽限窗内抑制 Timer Reset/peak/BUS_DROP");

        // 宽限期满前 1ms 仍抑制；到达 until 后 FAILSAFE / CV_ONLY / Timer Reset 逻辑全部恢复
        let until = cv.pwr_glitch_until_ms;
        assert_eq!(until, now + 4_000 + PWR_GLITCH_SETTLE_MS);
        let g_last = PwrGlitchGate::evaluate(false, until, until - 1);
        assert!(!g_last.failsafe_enabled() && !g_last.cv_only_enabled() && !g_last.stats_enabled());
        let g_after = PwrGlitchGate::evaluate(false, until, until);
        assert!(g_after.failsafe_enabled() && g_after.cv_only_enabled() && g_after.stats_enabled() && !g_after.control_frozen());
    }

    #[test]
    fn pwr_glitch_keeps_state_across_offline_discharging_and_type0_transient() {
        let mut cv = CvChgState::default();
        let s0 = glitch_sample(9100, 4505, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 1_000, &s0, true, false), PwrGlitchEvent::None);
        let dip = glitch_sample(5244, 600, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 2_000, &dip, true, false), PwrGlitchEvent::Enter);
        assert!(cv.pwr_glitch_active);
        assert_eq!(cv.pwr_last_glitch_ms, 2_000);
        assert_eq!(cv.pwr_glitch_until_ms, 2_000 + PWR_GLITCH_SETTLE_MS);

        // 断充期间采样抖动：online=false、discharging=true、chgtype=0（协议重协商中）——
        // 此时 can_enter=false（不满足严格进入条件）且不是真拔线：绝不能清 active/until，必须保持并续期
        let mut off = glitch_sample(0, 0, false, 0);
        off.discharging = true;
        assert!(!pwr_glitch_eligible(true, off.online, off.chgtype, true));
        assert_eq!(pwr_glitch_step(&mut cv, 4_000, &off, false, false), PwrGlitchEvent::None);
        assert!(cv.pwr_glitch_active, "!online 瞬态不得清掉毛刺状态");
        assert_eq!(cv.pwr_glitch_until_ms, 4_000 + PWR_GLITCH_SETTLE_MS);
        assert_eq!(cv.pwr_last_glitch_ms, 4_000);

        // online=true 但 discharging=true（断充时 ibat_raw 变正/0）：保持 active 续期，不判 Recovery
        let mut dis = glitch_sample(5200, 0, true, 15);
        dis.discharging = true;
        assert_eq!(pwr_glitch_step(&mut cv, 5_000, &dis, false, false), PwrGlitchEvent::None);
        assert!(cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 5_000 + PWR_GLITCH_SETTLE_MS);

        // online=true、chgtype=0（重协商中）且 vbus/ibat 已回升：协议未回来不算 Recover，保持 active
        let renego = glitch_sample(7500, 900, true, 0);
        assert_eq!(pwr_glitch_step(&mut cv, 6_000, &renego, false, false), PwrGlitchEvent::None);
        assert!(cv.pwr_glitch_active, "chgtype=0 重协商中不算恢复");
        assert_eq!(cv.pwr_glitch_until_ms, 6_000 + PWR_GLITCH_SETTLE_MS);

        // 电源仍塌陷时协议号抖成 DCP(2)（实测 15 -> 2 -> 14 瞬态）：继续保持 active，不结束毛刺
        let dcp = glitch_sample(5244, 900, true, 2);
        assert_eq!(pwr_glitch_step(&mut cv, 6_500, &dcp, false, false), PwrGlitchEvent::None);
        assert!(cv.pwr_glitch_active, "电源未回来时协议号抖动成 DCP 不得结束毛刺");
        assert_eq!(cv.pwr_glitch_until_ms, 6_500 + PWR_GLITCH_SETTLE_MS);

        // 协议回到 UFCS 且 vbus>=7000/ibat>=800：Recover，进入 9s 宽限窗
        let back = glitch_sample(9100, 3000, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 8_000, &back, true, false), PwrGlitchEvent::Recover);
        assert!(!cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 8_000 + PWR_GLITCH_SETTLE_MS);
        assert_eq!(cv.pwr_last_glitch_ms, 8_000);

        // 宽限窗内再次出现短暂 !online 瞬态：宽限窗被刷新（不提前过期）
        let off2 = glitch_sample(0, 0, false, 0);
        assert_eq!(pwr_glitch_step(&mut cv, 9_000, &off2, false, false), PwrGlitchEvent::None);
        assert!(!cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 9_000 + PWR_GLITCH_SETTLE_MS);
        let g_ext = PwrGlitchGate::evaluate(cv.pwr_glitch_active, cv.pwr_glitch_until_ms, 12_000);
        assert!(g_ext.grace && !g_ext.failsafe_enabled() && !g_ext.cv_only_enabled() && !g_ext.stats_enabled());
        let until = cv.pwr_glitch_until_ms;
        assert!(PwrGlitchGate::evaluate(false, until, until - 1).grace);
        let g_end = PwrGlitchGate::evaluate(false, until, until);
        assert!(!g_end.any() && g_end.failsafe_enabled() && g_end.cv_only_enabled() && g_end.stats_enabled());

        // 真拔线（hard_unplug=true）：立即清空 active 与宽限窗
        assert_eq!(pwr_glitch_step(&mut cv, 10_000, &off2, false, true), PwrGlitchEvent::None);
        assert!(!cv.pwr_glitch_active);
        assert_eq!(cv.pwr_glitch_until_ms, 0);

        // 毛刺活跃中真拔线同样立即清空
        let mut cv3 = CvChgState::default();
        let _ = pwr_glitch_step(&mut cv3, 1_000, &s0, true, false);
        assert_eq!(pwr_glitch_step(&mut cv3, 2_000, &dip, true, false), PwrGlitchEvent::Enter);
        assert_eq!(pwr_glitch_step(&mut cv3, 3_000, &off, false, true), PwrGlitchEvent::None);
        assert!(!cv3.pwr_glitch_active);
        assert_eq!(cv3.pwr_glitch_until_ms, 0);
    }

    #[test]
    fn pwr_glitch_post_hold_window_lasts_90s_after_glitch() {
        // 未发生过毛刺：保持窗恒为 false，不影响正常场景的 PROTO_LOST 释放
        assert!(!pwr_glitch_hold_active(500_000, 0));
        let last = 100_000;
        // 9s 容错宽限窗早已过期，但 90s 会话保持窗仍生效
        assert!(pwr_glitch_hold_active(last + 9_000 + 18_000, last));
        assert!(pwr_glitch_hold_active(last + PWR_GLITCH_HOLD_MS, last));
        assert!(!pwr_glitch_hold_active(last + PWR_GLITCH_HOLD_MS + 1, last));
        assert!(!pwr_glitch_hold_active(last.saturating_sub(1), last));

        // 端到端串联（真机 00:18:31 恢复 → 00:18:58 延迟 type=0，间隔 27s）：
        let mut cv = CvChgState::default();
        let s0 = glitch_sample(9100, 4505, true, 15);
        let dip = glitch_sample(5244, 600, true, 15);
        let rec = glitch_sample(9000, 3000, true, 15);
        assert_eq!(pwr_glitch_step(&mut cv, 10_000, &s0, true, false), PwrGlitchEvent::None);
        assert_eq!(pwr_glitch_step(&mut cv, 12_000, &dip, true, false), PwrGlitchEvent::Enter);
        assert_eq!(pwr_glitch_step(&mut cv, 16_000, &rec, true, false), PwrGlitchEvent::Recover);
        assert_eq!(cv.pwr_last_glitch_ms, 16_000);
        // 9s 宽限窗在 25s 结束；27s 时 gate 已过期（旧逻辑此处会走 !online → PROTO_LOST），但 90s 保持窗仍生效
        let gate_at_27 = PwrGlitchGate::evaluate(cv.pwr_glitch_active, cv.pwr_glitch_until_ms, 16_000 + 27_000);
        assert!(!gate_at_27.any(), "9s 宽限窗此时已过期");
        assert!(pwr_glitch_hold_active(16_000 + 27_000, cv.pwr_last_glitch_ms), "27s 延迟重协商仍在 90s 会话保持窗内");
        assert!(pwr_glitch_hold_active(16_000 + PWR_GLITCH_HOLD_MS, cv.pwr_last_glitch_ms));
        assert!(!pwr_glitch_hold_active(16_000 + PWR_GLITCH_HOLD_MS + 1, cv.pwr_last_glitch_ms));
    }

    fn base_glitch_fallback_input() -> GlitchFallbackInput {
        GlitchFallbackInput {
            chgtype: 14,
            session_fast_proto: 15,
            last_glitch_ms: 100_000,
            now: 110_000,
            tries: 0,
            timer_reset_en: true,
            ufcs_en: true,
            safety_ok: true,
            temp01: 380,
            th_target: 470,
            soc: 79,
            vbat_mv: 4350,
            eff_setpoint: 4530,
            screen_ok: true,
            since_fallback_ms: 0,
        }
    }

    #[test]
    fn glitch_fallback_gate_requires_recent_glitch_for_svooc_only() {
        let base = base_glitch_fallback_input();
        // 毛刺后 120s 内协议落到 SVOOC(14)：允许回拉 UFCS
        assert!(glitch_fallback_wanted(&base));
        assert!(glitch_fallback_allowed(&base));

        // 正常原厂 SVOOC：会话从未是 UFCS / 从未发生毛刺 / 协议不是 14 → 绝不触发
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { session_fast_proto: 0, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { session_fast_proto: 14, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { last_glitch_ms: 0, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { chgtype: 15, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { chgtype: 11, ..base }));

        // 毛刺超过 120s 窗口：不再回拉，放手交还原厂
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { now: 100_000 + GLITCH_FALLBACK_WINDOW_MS + 1, ..base }));
        assert!(glitch_fallback_allowed(&GlitchFallbackInput { now: 100_000 + GLITCH_FALLBACK_WINDOW_MS, ..base }));

        // 次数上限 2 次：用尽后连候选都不是，直接交还原厂
        assert!(glitch_fallback_allowed(&GlitchFallbackInput { tries: 1, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { tries: GLITCH_FALLBACK_MAX_TRIES, ..base }));
        assert!(!glitch_fallback_wanted(&GlitchFallbackInput { tries: GLITCH_FALLBACK_MAX_TRIES, ..base }));

        // 安全门禁：高温/高 SOC/高电压/亮屏未静默/未开开关/安全锁存 → 不允许重握手；
        // 但基本候选 wanted 仍为 true（调用方据此保持会话等冷却/降温，而不是立刻交还原厂）
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { temp01: 421, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { soc: 80, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { vbat_mv: 4480, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { screen_ok: false, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { timer_reset_en: false, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { ufcs_en: false, ..base }));
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { safety_ok: false, ..base }));
        assert!(glitch_fallback_wanted(&GlitchFallbackInput { temp01: 421, ..base }));

        // 冷却门禁：上次回拉触发后 20s 内不重复重握手 → 等待；满 20s 才允许第二次
        assert!(!glitch_fallback_allowed(&GlitchFallbackInput { since_fallback_ms: 19_999, ..base }));
        assert!(glitch_fallback_allowed(&GlitchFallbackInput { since_fallback_ms: 20_000, ..base }));

        // 端到端串联：毛刺 Enter → 协议落到 SVOOC(14) → 毛刺结束但留下 last_glitch_ms → 允许回拉；拔线清理后不再允许
        let mut cv = CvChgState::default();
        cv.session_fast_proto = 15;
        let s0 = glitch_sample(9100, 4505, true, 15);
        let dip = glitch_sample(5244, 600, true, 15);
        let _ = pwr_glitch_step(&mut cv, 50_000, &s0, true, false);
        assert_eq!(pwr_glitch_step(&mut cv, 51_000, &dip, true, false), PwrGlitchEvent::Enter);
        let svooc = glitch_sample(9050, 2607, true, 14);
        assert_eq!(pwr_glitch_step(&mut cv, 53_000, &svooc, false, false), PwrGlitchEvent::None);
        assert!(!cv.pwr_glitch_active, "回到在线 SVOOC 后毛刺 active 结束");
        assert!(cv.pwr_glitch_until_ms > 53_000, "仍保留 9s 宽限窗");
        assert_eq!(cv.pwr_last_glitch_ms, 53_000);
        assert!(glitch_fallback_allowed(&GlitchFallbackInput {
            chgtype: 14,
            session_fast_proto: cv.session_fast_proto,
            last_glitch_ms: cv.pwr_last_glitch_ms,
            now: 54_000,
            ..base
        }));
        // 真拔线/会话复位后不再允许
        cv.pwr_last_glitch_ms = 0;
        cv.glitch_fallback_tried = 0;
        cv.session_fast_proto = 0;
        assert!(!glitch_fallback_wanted(&GlitchFallbackInput {
            chgtype: 14,
            session_fast_proto: cv.session_fast_proto,
            last_glitch_ms: cv.pwr_last_glitch_ms,
            now: 54_000,
            ..base
        }));
    }

    #[test]
    fn force_reset_nodes_lists_only_actually_reset_votables() {
        assert_eq!(force_reset_nodes(true, true, true, "UFCS_CURR"), "");
        // 实测外部温度伪装模块伪插拔时真正被复位的是 COOL_DOWN/force_active
        assert_eq!(force_reset_nodes(true, false, true, "UFCS_CURR"), "COOL_DOWN");
        assert_eq!(force_reset_nodes(false, false, true, "UFCS_CURR"), "UFCS_CURR,COOL_DOWN");
        assert_eq!(force_reset_nodes(false, false, false, "PPS_CURR"), "PPS_CURR,COOL_DOWN,FV_MAX");
        assert_eq!(force_reset_nodes(true, true, false, "PPS_CURR"), "FV_MAX");
    }

    #[test]
    fn tv_derate_hysteresis_smooth_envelope() {
        assert_eq!(calc_tv_derate(0, 449), 0);
        assert_eq!(calc_tv_derate(0, 450), 15);
        assert_eq!(calc_tv_derate(15, 445), 15); // 滞回保持
        assert_eq!(calc_tv_derate(15, 440), 0);  // 降温 >=1.0℃ 恢复
        assert_eq!(calc_tv_derate(15, 470), 30);
        assert_eq!(calc_tv_derate(30, 465), 30);
        assert_eq!(calc_tv_derate(30, 460), 15);
        assert_eq!(calc_tv_derate(30, 485), 45);
        assert_eq!(calc_tv_derate(45, 478), 45);
        assert_eq!(calc_tv_derate(45, 475), 30);
    }

    #[test]
    fn healthy_75w_82w_steady_never_false_triggers_timer_reset() {
        // 复现实机 22:49:23 (8812mA) 与 22:52:03 (9073mA) 稳态，绝不误触 TIMER_RESET
        let mut inp = base_tr_input();
        assert_eq!(eval_timer_reset_need(&inp), None);
        inp.ibat_ma = 9073;
        inp.temp01 = 433;
        assert_eq!(eval_timer_reset_need(&inp), None);
    }

    #[test]
    fn hot_435_and_near_4500mv_and_screen_transition_hard_block_timer_reset() {
        let mut severe = base_tr_input();
        severe.ibat_ma = 5000;
        severe.adapter_peak_ibat = 9100;
        assert_eq!(eval_timer_reset_need(&severe), Some(("adapter_throttle", 8)));

        // 45.2℃（复现实机 #3 撞 45℃ 内核准入墙）或 >=43.5℃ 刚性拦截
        let mut hot = TrEvalInput { temp01: 452, ..severe };
        assert_eq!(eval_timer_reset_need(&hot), None);
        hot.temp01 = 435;
        assert_eq!(eval_timer_reset_need(&hot), None);

        // 电池电压逼近 4.50V（>= eff_stop）刚性拦截，遵循电压优先安全原则
        let high_v = TrEvalInput { vbat_mv: 4500, ..severe };
        assert_eq!(eval_timer_reset_need(&high_v), None);

        // 亮灭屏切换 15s 静默期刚性拦截
        let unsettled = TrEvalInput { screen_settled: false, ..severe };
        assert_eq!(eval_timer_reset_need(&unsettled), None);

        // 连续 2 次无效重协商自动熔断
        let futile = TrEvalInput { tr_ineffective_streak: 2, ..severe };
        assert_eq!(eval_timer_reset_need(&futile), None);
    }

    #[test]
    fn cap_collapse_120w_to_55w_recovers_only_after_cooling_and_voltage_safe() {
        let mut inp = base_tr_input();
        inp.elapsed = 65_000;
        inp.cap_current = 5000; // 120W (10900mA) -> 55W (5000mA)
        inp.target_current = 5000;
        inp.ceiling = 5000;
        inp.ibat_ma = 2100;
        inp.temp01 = 450; // 仍高温 -> 绝不重握手
        assert_eq!(eval_timer_reset_need(&inp), None);

        inp.temp01 = 420; // 降温至 <=42.5℃ 且电压 4240mV 安全 -> 触发协议上限自愈
        assert_eq!(eval_timer_reset_need(&inp), Some(("cap_collapse_recover", 5)));

        // 若此时电芯已达 4.50V，则尊重电芯电压不再强行重协商
        inp.vbat_mv = 4505;
        assert_eq!(eval_timer_reset_need(&inp), None);
    }

    #[test]
    fn ufcs_fast_start_respects_voltage_temp_and_cell_balance() {
        let eff = EffThresholds {
            setpoint: 4530,
            warn: 4470,
            stop: 4500,
            volt_max: 4535,
            hard_red: 4540,
            failsafe: 4550,
            instant_fs: 4575,
            fv_target: 4535,
            ladder_mv: 4545,
        };
        let mut s = Sample {
            vbat_mv: 3950,
            vbat_diff_mv: 2,
            ibat_ma: 2800,
            ibus_ma: 2800,
            dischg_ma: 0,
            discharging: false,
            soc: 25,
            temp01: 330,
            online: true,
            chgtype: 15,
            vbus_mv: 9000,
            adapter_power_mw: 120_000,
            cpa_power_mw: 120_000,
        };
        // 低电压宽裕量（margin=580 >= 350）直接 80% 起步贴合 120W 30s 窗口
        assert_eq!(calc_ufcs_init_target(&s, &eff, 10900, 10900, 480, false), 8720);

        // 温度略高（44.0℃ > 43.5℃）自动降档至 60%
        s.temp01 = 440;
        assert_eq!(calc_ufcs_init_target(&s, &eff, 10900, 10900, 480, false), 6540);

        // 中电压裕量（margin=280 >= 220）60% 起步；较小裕量（margin=150 >= 120）40% 起步
        s.temp01 = 360;
        s.vbat_mv = 4250;
        assert_eq!(calc_ufcs_init_target(&s, &eff, 10900, 10900, 480, false), 6540);
        s.vbat_mv = 4380;
        assert_eq!(calc_ufcs_init_target(&s, &eff, 10900, 10900, 480, false), 4360);

        // 逼近恒压（margin=80 < 120）保守按实测电流起步
        s.vbat_mv = 4450;
        assert_eq!(calc_ufcs_init_target(&s, &eff, 10900, 10900, 480, false), 2800);

        // 双芯压差 >=60mV 强制回退保守起步，绝不激进冲流
        s.vbat_mv = 3950;
        s.vbat_diff_mv = 65;
        assert_eq!(calc_ufcs_init_target(&s, &eff, 10900, 10900, 480, false), 2800);
    }

    #[test]
    fn tr_reentry_prevents_high_soc_hard_red_overshoot_and_supports_low_soc_peak() {
        let eff = EffThresholds {
            setpoint: 4530,
            warn: 4470,
            stop: 4500,
            volt_max: 4535,
            hard_red: 4540,
            failsafe: 4550,
            instant_fs: 4575,
            fv_target: 4535,
            ladder_mv: 4545,
        };
        // 复现 12-18/19/20 真机日志：72% SOC、vbat=4380mV、重协商前 ibat=5600mA，绝不再盲目写回 10900mA！
        let hi_soc = Sample {
            vbat_mv: 4380,
            vbat_diff_mv: 2,
            ibat_ma: 2200,
            soc: 72,
            temp01: 390,
            online: true,
            chgtype: 15,
            vbus_mv: 9200,
            ..Default::default()
        };
        assert_eq!(
            calc_tr_reentry_target(&hi_soc, &eff, 10900, 10900, 5600, false, false, 10900),
            6400
        );

        // 电芯已到 eff.stop (4500mV) 时进一步封顶在 50% cap (5450mA)
        let near_stop = Sample { vbat_mv: 4505, ..hi_soc.clone() };
        assert_eq!(
            calc_tr_reentry_target(&near_stop, &eff, 10900, 10900, 6200, false, false, 10900),
            5450
        );

        // 低 SOC + 低温 + 宽电压裕量 120W 峰值续接：85% cap (9265mA) 极速接回峰值窗口
        let lo_peak = Sample {
            vbat_mv: 4180,
            vbat_diff_mv: 2,
            ibat_ma: 2500,
            soc: 35,
            temp01: 380,
            online: true,
            chgtype: 15,
            vbus_mv: 9200,
            ..Default::default()
        };
        assert_eq!(
            calc_tr_reentry_target(&lo_peak, &eff, 10900, 10900, 8800, false, true, 10900),
            9265
        );
    }

    #[test]
    fn peak_burst_hold_enforces_all_safety_gates() {
        let mut ok = base_tr_input();
        ok.peak_boost_en = true;
        ok.elapsed = 50_000;
        ok.temp01 = 410;
        ok.th_target = 460;
        ok.soc = 40;
        ok.vbat_mv = 4320;
        ok.vbat_diff_mv = 10;
        ok.ibat_ma = 8900;
        ok.target_current = 10900;
        ok.ceiling = 10900;
        ok.cap_current = 10900;
        ok.screen_on = false;
        ok.screen_settled = true;
        assert_eq!(eval_timer_reset_need(&ok), Some(("peak_burst_hold", 5)));

        // 逐一验证全部刚性门禁：任一项越界均立刻拒绝
        assert_eq!(eval_timer_reset_need(&TrEvalInput { peak_boost_en: false, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { screen_on: true, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { screen_settled: false, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { cap_current: 9100, target_current: 9100, ceiling: 9100, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { ceiling: 9500, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { thermal_drop_ms: 100_000, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { temp01: 416, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { th_target: 430, temp01: 405, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { soc: 60, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { vbat_mv: 4390, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { vbat_diff_mv: 60, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { peak_boost_count: PEAK_BOOST_MAX, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { elapsed: 44_000, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { ibat_ma: 9500, ..ok }), None);
        assert_eq!(eval_timer_reset_need(&TrEvalInput { ibat_ma: 3900, ..ok }), None);
    }
}
