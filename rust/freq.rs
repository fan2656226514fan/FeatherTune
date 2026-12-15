// ============================================================================
//  freq.rs —— 频率上限 / 地板
//
//  语义（drivers/cpufreq/cpufreq.c）：写 scaling_max_freq 只更新用户态那一个
//  freq QoS 请求；读回的是所有约束（温控、厂商驱动…）聚合后的有效值。
//  所以：
//    * 不能用「读回 == 上次写入」判断归属，温控降频就会让判断失效；
//    * 释放 = 把用户请求还原成默认值 cpuinfo_max/min_freq，温控走独立请求不受影响；
//    * 读回值高于我们的请求，才说明有人改写了同一个用户请求（漂移）。
// ============================================================================
use crate::journal;
use crate::state::{st, MAX_POL};
use crate::topo::*;
use crate::util::*;

fn max_path(i: usize) -> String {
    format!("{}/scaling_max_freq", st().pol[i].path)
}

fn min_path(i: usize) -> String {
    format!("{}/scaling_min_freq", st().pol[i].path)
}

fn valid(idx: isize) -> Option<usize> {
    if idx < 0 || idx as usize >= st().pol.len() || idx as usize >= MAX_POL {
        None
    } else {
        Some(idx as usize)
    }
}

/// 把上限设为 cpuinfo_max 的 pct%（落到不超过目标的最高档）。pct>=100 等于释放。
/// 返回当前生效的请求值（kHz），0 表示没有上限。
pub fn set_cap(idx: isize, pct: i32) -> i64 {
    let Some(i) = valid(idx) else { return 0 };
    if pct >= 100 {
        release_cap(idx);
        return 0;
    }
    let target = freq_le(i, pct_to_khz(i, pct));
    if target >= st().pol[i].max {
        release_cap(idx);
        return 0;
    }
    let path = max_path(i);
    let rd = cur_max(idx);
    if st().req_max[i] == target && rd > 0 && rd <= target {
        return target; // 已生效；读回更低只是温控在压，不需要重写
    }
    if !journal::record(&path, &st().pol[i].max.to_string()) {
        return 0;
    }
    if wrl(&path, target) {
        st().req_max[i] = target;
        target
    } else {
        logv(&format!("freq: {} 写入 {} 失败", path, target));
        0
    }
}

pub fn release_cap(idx: isize) {
    let Some(i) = valid(idx) else { return };
    let path = max_path(i);
    if st().req_max[i] == 0 && !journal::has(&path) {
        return;
    }
    if journal::restore_where(|p| p == path) == 0 {
        wrl(&path, st().pol[i].max);
    }
    st().req_max[i] = 0;
}

/// 地板：不低于目标的最低档
pub fn set_floor(idx: isize, pct: i32) -> i64 {
    let Some(i) = valid(idx) else { return 0 };
    if pct <= 0 {
        release_floor(idx);
        return 0;
    }
    let target = freq_ge(i, pct_to_khz(i, pct));
    let path = min_path(i);
    if st().req_min[i] == target {
        return target;
    }
    if !journal::record(&path, &st().pol[i].min.to_string()) {
        return 0;
    }
    if wrl(&path, target) {
        st().req_min[i] = target;
        target
    } else {
        0
    }
}

pub fn release_floor(idx: isize) {
    let Some(i) = valid(idx) else { return };
    let path = min_path(i);
    if st().req_min[i] == 0 && !journal::has(&path) {
        return;
    }
    if journal::restore_where(|p| p == path) == 0 {
        wrl(&path, st().pol[i].min);
    }
    st().req_min[i] = 0;
}

pub fn release_all() {
    for i in 0..st().pol.len().min(MAX_POL) {
        release_cap(i as isize);
        release_floor(i as isize);
    }
}

/// 有人改写了用户请求（读回高于我们的上限）时重新施加。返回是否重写。
pub fn drift_check() -> bool {
    let mut fixed = false;
    for i in 0..st().pol.len().min(MAX_POL) {
        let req = st().req_max[i];
        if req <= 0 {
            continue;
        }
        let rd = cur_max(i as isize);
        if rd > req + req / 50 {
            let path = max_path(i);
            if wrl(&path, req) {
                logv(&format!("drift: {} 被改写为 {}，已重设 {}", st().pol[i].name, rd, req));
                fixed = true;
            }
        }
    }
    fixed
}

/// 当前模块请求的上限（未设返回 cpuinfo_max），供状态显示
pub fn cap_khz(idx: isize) -> i64 {
    match valid(idx) {
        Some(i) if st().req_max[i] > 0 => st().req_max[i],
        Some(i) => st().pol[i].max,
        None => 0,
    }
}
