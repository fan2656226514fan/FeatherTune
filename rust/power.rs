// ============================================================================
//  power.rs —— 电池只读遥测（只读，不写任何节点）
//
//  仅读取内核标准 power_supply/battery 的容量、温度与状态，供 ADPF 热裕量外环、
//  场景判定与状态展示使用。本分支（sched-only）不接管、不写入任何电源/电池节点。
// ============================================================================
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
