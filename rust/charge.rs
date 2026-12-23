// ============================================================================
//  charge.rs —— 电池读数 / 功率采样 / 统一电源状态（只读，不写任何充电节点）
//
//  v2.0 移除了旧版「充电加速」；后续又移除了兼容限流（charge_ctrl）——它与会伪装
//  壳温/电池温度的外部模块抢写同类充电节点，且与 cvchg 多协议闭环职责重叠。
//  本文件现在只保留只读采样与电源状态判别。
// ============================================================================
use std::fs;

use crate::state::st;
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
