// ============================================================================
//  battery.rs —— 只读电池遥测（供低电省电场景、sched_ext 热裕量兜底与概览展示）
//
//  严格只读 /sys/class/power_supply/battery/{capacity,temp,status}，
//  不写入任何供电/充电节点（充电控制由独立项目 OP15Charge 负责）。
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
