// ============================================================================
//  charge.rs —— 电池读数 / 功率采样 / 可选的充电限流（只降不升，默认关闭）
//
//  v2.0 移除了旧版「充电加速」：它向充电驱动写伪造的电池/机身温度来换取更高
//  电流，会绕过充电温度保护，存在电池安全风险。
//  保留的限流功能只会降低电流或暂停充电，所有写入记入还原日志。
// ============================================================================
use std::fs;

use crate::journal;
use crate::state::{st, ChgNode};
use crate::util::*;

fn ps(node: &str) -> String {
    format!("{}/class/power_supply/{}", st().p.sys, node)
}

pub fn battery_cap() -> i64 {
    rdnum(&ps("battery/capacity"))
}

pub fn battery_temp() -> i64 {
    match rdline(&ps("battery/temp")).and_then(|s| s.trim().parse::<i64>().ok()) {
        Some(v) if (-400..=1000).contains(&v) => v / 10,
        _ => -1,
    }
}

pub fn battery_status() -> String {
    rdline(&ps("battery/status")).unwrap_or_default()
}

/// 仅检查有线供电口在线状态（供 cvchg.rs 区分有线拔线与切换无线充）
pub fn wired_online() -> Option<bool> {
    let mut found = false;
    for n in ["usb/online", "ac/online", "dc/online"] {
        let p = ps(n);
        if let Some(v) = rdline(&p) {
            found = true;
            if parse_leading_num(&v) == 1 {
                return Some(true);
            }
        }
    }
    if found { Some(false) } else { None }
}

/// 检查任意外接供电是否在线（用于在 input_suspend=1 暂停充电时区分「主动停充」和「拔线」）
pub fn usb_online() -> Option<bool> {
    let mut found = false;
    for n in ["usb/online", "ac/online", "wireless/online", "dc/online"] {
        let p = ps(n);
        if let Some(v) = rdline(&p) {
            found = true;
            if parse_leading_num(&v) == 1 {
                return Some(true);
            }
        }
    }
    if found { Some(false) } else { None }
}

fn dt_prop(dir: &str, depth: i32, name: &str, budget: &mut i32) -> Option<Vec<u8>> {
    if depth > 5 || *budget <= 0 {
        return None;
    }
    *budget -= 1;
    let p = format!("{}/{}", dir, name);
    if let Ok(md) = fs::metadata(&p) {
        if md.is_file() && md.len() > 0 && md.len() <= 256 {
            return fs::read(&p).ok();
        }
    }
    for e in fs::read_dir(dir).ok()?.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with('.') || n == "aliases" || n == "__symbols__" {
            continue;
        }
        let sub = format!("{}/{}", dir, n);
        if is_dir(&sub) {
            if let Some(v) = dt_prop(&sub, depth + 1, name, budget) {
                return Some(v);
            }
        }
    }
    None
}

/// 电芯串联数：配置 → DT oplus,batt_num → voltage_max 推断
pub fn battery_cells() -> i32 {
    if st().chg.cells != 0 {
        return st().chg.cells;
    }
    let mut n = st().c.battery_cells;
    if n <= 0 {
        let mut budget = 4000;
        if let Some(b) = dt_prop(&format!("{}/firmware/devicetree/base", st().p.sys), 0, "oplus,batt_num", &mut budget) {
            if b.len() >= 4 {
                n = i32::from_be_bytes([b[0], b[1], b[2], b[3]]);
            }
        }
    }
    if n <= 0 {
        let vmax = rdnum(&ps("battery/voltage_max"));
        n = if vmax > 9_000_000 {
            3
        } else if vmax > 6_000_000 {
            2
        } else {
            1
        };
    }
    st().chg.cells = n.clamp(1, 4);
    st().chg.cells
}

/// 有的机型 voltage_now 是 µV，有的是 mV：>20V（20000）一律按 µV 归一到 mV
pub fn voltage_mv(uv: i64) -> i64 {
    if uv > 20000 {
        uv / 1000
    } else {
        uv
    }
}

/// 有的机型 current_now 是 µA，有的是 mA：绝对值 >20A 一律按 µA 归一
pub fn current_ma(ma: i64) -> i64 {
    if ma.abs() > 20000 {
        ma / 1000
    } else {
        ma
    }
}

/// 0.1W 单位（voltage_now 为单芯电压，乘串联数）
pub fn power_w10(uv: i64, ma: i64) -> i64 {
    let mv = voltage_mv(uv);
    if mv <= 0 {
        return 0;
    }
    mv * battery_cells() as i64 * current_ma(ma).abs() / 100000
}

pub fn chg_read_power() -> (i64, i64) {
    (rdnum(&ps("battery/voltage_now")), rdnum(&ps("battery/current_now")))
}

fn oplus_adapter_power_mw() -> i64 {
    let sys = st().p.sys.clone();
    for rel in ["class/oplus_chg/common/adapter_power", "devices/virtual/oplus_chg/common/adapter_power"] {
        let v = rdnum(&format!("{}/{}", sys, rel));
        if v > 0 {
            return v;
        }
    }
    0
}

pub fn adapter_power_w10() -> i64 {
    let ap_mw = oplus_adapter_power_mw();
    if ap_mw >= 5_000 {
        return ap_mw / 100;
    }
    let v = rdnum(&ps("usb/voltage_max"));
    let i = rdnum(&ps("usb/current_max"));
    if v <= 0 || i <= 0 {
        0
    } else {
        (v / 1000) * (i / 1000) / 100000
    }
}

/// 读取当前在线外接电源的类型名（如 USB / USB_DCP / USB_PD / Wireless）
pub fn supply_type_name() -> String {
    for (on_n, tp_n) in [
        ("usb/online", "usb/type"),
        ("ac/online", "ac/type"),
        ("wireless/online", "wireless/type"),
        ("dc/online", "dc/type"),
    ] {
        if let Some(v) = rdline(&ps(on_n)) {
            if parse_leading_num(&v) == 1 {
                if let Some(t) = rdline(&ps(tp_n)) {
                    if !t.is_empty() && t != "Unknown" {
                        return t;
                    }
                }
            }
        }
    }
    if !st().uev.last_type.is_empty() && st().uev.last_type != "Battery" && st().uev.last_type != "Unknown" {
        return st().uev.last_type.clone();
    }
    String::new()
}

/// 统一电源三态模型（唯一真源）：严格区分 未插电 / 插电充电中 / 插电慢充净耗
#[derive(Clone, Debug, Default)]
pub struct PowerState {
    pub plugged: bool,
    pub charging: bool,
    pub net_dischg: bool,
    pub status: String,
    pub proto: String,
    pub vbat_mv: i64,
    pub ibat_ma: i64,
    pub chg_w10: i64,
    pub in_w10: i64,
    pub dischg_w10: i64,
    pub vbus_mv: i64,
    pub chgtype: i64,
    pub soc: i64,
    pub temp01: i64,
}

/// 对齐一加 15 oplus_wired_chg_type_text 权威枚举，与 cvchg::proto_name 完全一致
fn proto_from_chgtype(t: i64) -> &'static str {
    match t {
        1 => "USB",
        2 => "DCP",
        3 => "CDP",
        6 => "PD",
        8 => "PPS",
        11 => "QC2",
        12 => "QC3",
        13 => "VOOC",
        14 => "SVOOC",
        15 => "UFCS",
        _ => "",
    }
}

fn normalize_supply_type(raw: &str) -> String {
    match raw.trim() {
        "USB" | "USB_SDP" => "USB".into(),
        "USB_CDP" => "CDP".into(),
        "USB_DCP" | "Mains" => "DCP".into(),
        "USB_PD" | "USB_PD_DRP" => "PD".into(),
        "USB_PD_PPS" => "PPS".into(),
        "Wireless" => "无线".into(),
        "" | "Unknown" | "Battery" => String::new(),
        other => other.to_string(),
    }
}

/// 读取权威电源状态：以内核 power_supply (usb/online + battery/status) 为硬真源，
/// 仅当 oplus_chg/battery_log_content 与内核在线态一致时采信其高精度电流与协议，
/// 彻底避免：1) 拔线后旧快照误录功耗；2) 电脑 USB 连接时旧快照误否决「充电中」。
pub fn read_power_state() -> PowerState {
    let usb_on = usb_online();
    let status_live = battery_status();
    let status = if !status_live.is_empty() {
        status_live
    } else {
        st().rt.last_status.clone()
    };
    let status_charging = status == "Charging";
    let status_discharging = status == "Discharging";
    let plugged = match usb_on {
        Some(v) => v,
        None => status_charging,
    };

    let (uv, raw_i) = chg_read_power();
    let base_vbat = voltage_mv(uv).max(0);
    let base_soc = battery_cap().clamp(0, 100);
    let raw_t = rdnum(&ps("battery/temp"));
    let base_temp01 = if (-400..=1000).contains(&raw_t) && raw_t != -1 { raw_t } else { 0 };
    let cells = battery_cells() as i64;

    if !plugged {
        return PowerState {
            plugged: false,
            charging: false,
            net_dischg: false,
            status,
            proto: String::new(),
            vbat_mv: base_vbat,
            ibat_ma: 0,
            chg_w10: 0,
            in_w10: 0,
            dischg_w10: 0,
            vbus_mv: 0,
            chgtype: 0,
            soc: base_soc,
            temp01: base_temp01,
        };
    }

    // 外接供电确实在线：仅在 oplus 快照本身也显示在线时采信其高精度遥测；
    // 若刚插上电脑 USB 且 oplus 日志尚未刷新（wired_online=0），不让陈旧快照否决内核在线态！
    let oplus = crate::cvchg::sample_for_log();
    let oplus_fresh = oplus.as_ref().filter(|t| t.online);
    let vbus_raw = rdnum(&ps("usb/voltage_now"));
    let vbus_max = rdnum(&ps("usb/voltage_max"));
    let sys_vbus = if vbus_raw > 0 {
        voltage_mv(vbus_raw)
    } else if vbus_max > 0 {
        voltage_mv(vbus_max)
    } else {
        5000
    };
    let sup_type = normalize_supply_type(&supply_type_name());

    let (vbat_mv, soc, temp01, vbus_mv, ibus_ma, chgtype, ibat_ma, dischg_ma, net_dischg) = if let Some(t) = oplus_fresh {
        let net_d = t.discharging || (status_discharging && t.ibat_ma == 0);
        let d_ma = if net_d {
            if t.dischg_ma > 0 { t.dischg_ma } else { current_ma(raw_i).max(0) }
        } else {
            0
        };
        let c_ma = if net_d || (!status_charging && !st().cv.engaged && t.ibat_ma < 50) {
            0
        } else {
            t.ibat_ma
        };
        let in_ma = if t.ibus_ma > 0 {
            t.ibus_ma
        } else {
            current_ma(rdnum(&ps("usb/current_now"))).max(0)
        };
        (
            if t.vbat_mv > 0 { t.vbat_mv } else { base_vbat },
            t.soc,
            t.temp01,
            if t.vbus_mv > 0 { t.vbus_mv } else { sys_vbus },
            in_ma,
            t.chgtype,
            c_ma,
            d_ma,
            net_d,
        )
    } else {
        // 电脑 USB 刚插入或非一加机型：直接读取内核 power_supply 实时节点
        let raw_ma = current_ma(raw_i);
        // 若存在 oplus_chg 节点（一加体系 current_now 负为充、正为放），准确识别插线净放电
        let oplus_sign = oplus.is_some();
        let (c_ma, d_ma, net_d) = if status_discharging {
            (0, raw_ma.abs(), true)
        } else if status_charging || st().cv.engaged {
            if oplus_sign && raw_ma > 50 {
                (0, raw_ma, true)
            } else {
                (raw_ma.abs(), 0, false)
            }
        } else {
            (0, 0, false)
        };
        let in_ma = current_ma(rdnum(&ps("usb/current_now"))).max(0);
        (base_vbat, base_soc, base_temp01, sys_vbus, in_ma, 0, c_ma, d_ma, net_d)
    };

    let charging = status_charging || st().cv.engaged || (!net_dischg && ibat_ma >= 50 && status != "Full" && status != "Not charging");
    let chg_w10 = if charging && !net_dischg && vbat_mv > 0 {
        vbat_mv * cells * ibat_ma / 100000
    } else {
        0
    };
    let raw_in_w10 = if vbus_mv > 0 && ibus_ma > 0 {
        vbus_mv * ibus_ma / 100000
    } else {
        0
    };
    // 能量守恒校验：1:1 直充期若 wired_ibus_ma 仅计量 buck 支路（小于电池实充功率），置 0 避免展示失真端口功率
    let in_w10 = if charging && !net_dischg && raw_in_w10 < chg_w10 {
        0
    } else {
        raw_in_w10
    };
    let dischg_w10 = if net_dischg && vbat_mv > 0 {
        vbat_mv * cells * dischg_ma / 100000
    } else {
        0
    };
    let proto = {
        let p_t = proto_from_chgtype(chgtype);
        if !p_t.is_empty() {
            p_t.to_string()
        } else if !sup_type.is_empty() {
            sup_type
        } else {
            "已插线".into()
        }
    };

    PowerState {
        plugged: true,
        charging,
        net_dischg,
        status,
        proto,
        vbat_mv,
        ibat_ma,
        chg_w10,
        in_w10,
        dischg_w10,
        vbus_mv,
        chgtype,
        soc,
        temp01,
    }
}

// ------------------------------------------------------------- 充电限流 ----
/// kind 0=µA 通用节点；1=mA oplus v1；2=charger v2 的 battery/current_now
/// （HIDL 智能充电投票，仅息屏生效，写 0 = 取消投票）
const CUR_CANDS: [(&str, i32); 8] = [
    ("battery/constant_charge_current_max", 0),
    ("battery/constant_charge_current", 0),
    ("battery/current_max", 0),
    ("battery/input_current_limit", 0),
    ("../oplus_chg/battery/current_max", 1),
    ("../oplus_chg/battery/chg_current_max", 1),
    ("../oplus_chg/battery/fastchg_current_max", 1),
    ("battery/current_now", 2),
];
const SUSPEND_CANDS: [&str; 4] = [
    "battery/input_suspend",
    "battery/charge_disable",
    "battery/charging_enabled",
    "../oplus_chg/battery/input_suspend",
];

fn resolve(rel: &str) -> String {
    match rel.strip_prefix("../") {
        Some(r) => format!("{}/class/{}", st().p.sys, r),
        None => ps(rel),
    }
}

pub fn chg_kind_name(kind: i32) -> &'static str {
    match kind {
        1 => "mA",
        2 => "v2-current-now",
        _ => "uA",
    }
}

pub fn charge_init() {
    if st().chg.ready {
        return;
    }
    st().chg.ready = true;
    for (rel, kind) in CUR_CANDS {
        let p = resolve(rel);
        if writable(&p) && rdline(&p).is_some() {
            // 不在探测阶段冻结 orig：拔线时节点可能为 0 或待机值，真正限流前再采样
            st().chg.cur = ChgNode { path: p, valid: true, kind };
            break;
        }
    }
    for rel in SUSPEND_CANDS {
        let p = resolve(rel);
        if writable(&p) && rdline(&p).is_some() {
            st().chg.suspend = ChgNode { path: p, valid: true, kind: 0 };
            break;
        }
    }
}

fn gear_pct(g: i32) -> i32 {
    match g {
        g if g <= 0 => 100,
        1 => 75,
        2 => 50,
        _ => 0,
    }
}

fn gear_for_temp(t: i64) -> i32 {
    let wall = st().c.charge_temp_wall as i64;
    let resume = st().c.charge_resume_temp as i64;
    let g = st().chg.gear;
    if t >= wall + 4 {
        3
    } else if t >= wall + 2 {
        g.max(2)
    } else if t >= wall {
        g.max(1)
    } else if t <= resume {
        0
    } else {
        g
    }
}

fn pct_for_temp(temp: i64) -> i32 {
    let mut pct = 100;
    for tok in st().c.chg_curve.split(',') {
        if let Some((a, b)) = tok.split_once(':') {
            if let (Ok(t), Ok(p)) = (a.parse::<i64>(), b.parse::<i32>()) {
                if temp >= t {
                    pct = p.clamp(20, 100);
                }
            }
        }
    }
    pct
}

fn base_ma() -> i64 {
    if st().chg.base_ma >= 1500 {
        return st().chg.base_ma;
    }
    // 优先读取一加适配器功率推算，兼容 /class 与 /devices/virtual 路径
    let ap_mw = oplus_adapter_power_mw();
    if ap_mw >= 15_000 {
        return (ap_mw / 11).clamp(1500, 10900);
    }
    let ua = rdnum(&ps("usb/current_max"));
    if ua >= 1_500_000 {
        ua / 1000
    } else {
        st().chg.base_ma.max(3000)
    }
}

fn set_pct(pct: i32) {
    if pct == st().chg.last_pct || !st().chg.cur.valid {
        return;
    }
    let n = st().chg.cur.clone();
    // 回到 100% 且使用 charger v2 (current_now) 时，直接彻底取消投票并清 journal，保证完整恢复原厂满功率
    if n.kind == 2 && pct >= 100 {
        release_cur();
        st().chg.last_pct = 100;
        return;
    }
    let release_val = if n.kind == 2 {
        "0".to_string()
    } else if let Some(orig) = journal::orig_of(&n.path) {
        if st().chg.orig_cur <= 0 {
            st().chg.orig_cur = parse_leading_num(&orig).abs();
        }
        orig
    } else {
        let Some(live) = rdline(&n.path) else { return };
        st().chg.orig_cur = parse_leading_num(&live).abs();
        live
    };
    let v: i64 = match n.kind {
        2 => (base_ma() * pct as i64 / 100).max(500),
        1 => ((if st().chg.orig_cur > 0 { st().chg.orig_cur } else { 3000 }) * pct as i64 / 100).max(500),
        _ => ((if st().chg.orig_cur > 0 { st().chg.orig_cur } else { 3_000_000 }) / 100 * pct as i64).max(100_000),
    };
    if !journal::record(&n.path, &release_val) {
        return;
    }
    if wrl(&n.path, v) {
        st().chg.last_pct = pct;
        if n.kind == 2 {
            st().chg.v2_written = v;
        }
    }
}

fn release_cur() {
    let p = st().chg.cur.path.clone();
    if !p.is_empty() {
        journal::restore_where(|x| x == p);
    }
    st().chg.v2_written = 0;
    st().chg.last_pct = -1;
    st().chg.orig_cur = 0;
}

fn suspend(on: bool) {
    if st().chg.suspended == on || !st().chg.suspend.valid {
        st().chg.suspended = on && st().chg.suspend.valid;
        return;
    }
    let n = st().chg.suspend.clone();
    if on {
        let orig = journal::orig_of(&n.path)
            .or_else(|| rdline(&n.path))
            .unwrap_or_else(|| if n.path.ends_with("charging_enabled") { "1".into() } else { "0".into() });
        if !journal::record(&n.path, &orig) {
            return;
        }
        let v = if n.path.ends_with("charging_enabled") { "0" } else { "1" };
        if wrp(&n.path, v) {
            st().chg.suspended = true;
        }
    } else {
        journal::restore_where(|x| x == n.path);
        st().chg.suspended = false;
    }
}

/// 每个 tick 调用；停用、不充电或 cvchg 处于接管/过渡态时立即交还，杜绝双控互搏
pub fn charge_tick(charging: bool, screen: bool) {
    if st().c.enable == 0 || st().c.charge_ctrl == 0 || !charging || crate::cvchg::is_managing() {
        if st().chg.active || st().chg.suspended {
            charge_restore();
        }
        return;
    }
    charge_init();
    if !st().chg.cur.valid && !st().chg.suspend.valid {
        return;
    }
    let v2_screen_on = st().chg.cur.valid && st().chg.cur.kind == 2 && screen;
    if st().chg.cur.valid && st().chg.cur.kind == 2 {
        // 仅采信正向充入电流（一加负号为充入，正号为净放电，防止净放电污染基准电流）
        let raw_ma = current_ma(rdnum(&ps("battery/current_now")));
        let chg_ma = if raw_ma < 0 { -raw_ma } else { 0 };
        if chg_ma > 0 {
            st().chg.base_ma = st().chg.base_ma.max(chg_ma);
        }
        if screen && st().chg.v2_written != 0 {
            // 亮屏时内核把 current_now 写入当作取消投票：释放，交还厂商 HAL
            release_cur();
        }
    }
    let soc = battery_cap();
    let temp = battery_temp();
    if soc <= 0 || temp < 0 {
        return;
    }
    if v2_screen_on && !st().chg.suspended && gear_for_temp(temp) < 3 {
        return;
    }
    st().chg.active = true;
    let g = gear_for_temp(temp);
    if g != st().chg.gear {
        logmsg(&format!("charge: {}℃ 档位 {}% → {}%", temp, gear_pct(st().chg.gear), gear_pct(g)));
        st().chg.gear = g;
    }
    if g == 3 {
        suspend(true);
        if !v2_screen_on {
            set_pct(0);
        }
        return;
    }
    suspend(false);
    if v2_screen_on {
        return;
    }
    // 温度已回落至安全恢复线（<= charge_resume_temp）时彻底放开为 100% 取消限流投票，
    // 避免 49℃ 触发温度墙降功率后降回 43℃ 仍被 charge_curve 42℃ 档压在低功率
    let mut pct = if soc >= st().c.charge_knee_soc as i64 && temp > st().c.charge_resume_temp as i64 {
        pct_for_temp(temp)
    } else {
        100
    };
    pct = pct.min(gear_pct(g));
    set_pct(pct);
}

pub fn charge_restore() {
    suspend(false);
    release_cur();
    st().chg.active = false;
    st().chg.gear = 0;
    st().chg.base_ma = 0;
}

/// 功率峰值（亮屏/息屏分开记录，用于判断厂商的亮屏限流）
pub fn power_sample(charging: bool, screen: bool) -> i64 {
    let (mv, ma) = chg_read_power();
    let w = power_w10(mv, ma);
    if charging && w > 0 {
        let c = &mut st().chg;
        c.peak_w10 = c.peak_w10.max(w);
        if screen {
            c.peak_on_w10 = c.peak_on_w10.max(w);
        } else {
            c.peak_off_w10 = c.peak_off_w10.max(w);
        }
    } else if !charging {
        let c = &mut st().chg;
        c.peak_w10 = 0;
        c.peak_on_w10 = 0;
        c.peak_off_w10 = 0;
    }
    w
}
