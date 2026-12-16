// ============================================================================
//  tune.rs —— cgroup uclamp.max / 厂商输入加速节点 / I/O 预读
//
//  uclamp：Documentation/scheduler/sched-util-clamp.rst。uclamp.max 限制的是
//  任务能「要到」的算力，不是功率上限；只对 background / system-background /
//  foreground 收紧，top-app 默认不限。所有原值记入还原日志。
// ============================================================================
use crate::journal;
use crate::state::st;
use crate::util::*;

pub const GROUPS: [&str; 4] = ["background", "system-background", "foreground", "top-app"];

fn uclamp_path(group: &str) -> String {
    format!("{}/{}/cpu.uclamp.max", st().p.cpuctl, group)
}

fn is_uclamp(p: &str) -> bool {
    p.ends_with("/cpu.uclamp.max")
}

/// 原值格式：百分比（"max" / "30.00" / "30"）或旧内核的 0..1024 原始值
fn format_of(orig: &str) -> Option<bool> {
    let t = orig.trim();
    let first = t.split_whitespace().last().unwrap_or(t).trim_end_matches('%');
    if t.eq_ignore_ascii_case("max") || first.eq_ignore_ascii_case("max") {
        return Some(true);
    }
    match first.parse::<f64>() {
        Ok(v) if first.contains('.') || v <= 100.0 => Some(true),
        Ok(v) if v > 100.0 && v <= 1024.0 => Some(false),
        _ => None,
    }
}

fn parse_pct(v: &str, percent: bool) -> Option<f64> {
    let t = v.trim();
    let last = t.split_whitespace().last().unwrap_or(t).trim_end_matches('%');
    if last.eq_ignore_ascii_case("max") {
        return Some(100.0);
    }
    let n = last.parse::<f64>().ok()?;
    Some(if percent { n } else { n * 100.0 / 1024.0 })
}

/// 设 cgroup 的 uclamp.max 百分比；pct>=100 等于还原该组
pub fn set_uclamp(group: &str, pct: i32) {
    if !st().uclamp_ok {
        return;
    }
    let path = uclamp_path(group);
    if pct >= 100 {
        journal::restore_where(|p| p == path);
        return;
    }
    let Some(cur) = rdline(&path) else { return }; // 该组不存在：正常，跳过
    let orig = journal::orig_of(&path).unwrap_or_else(|| cur.clone());
    let Some(percent) = format_of(&orig) else {
        logv(&format!("uclamp: {} 原值 '{}' 格式未知，跳过", path, orig));
        return;
    };
    let pct = pct.clamp(0, 100);
    if parse_pct(&cur, percent).map(|v| (v - pct as f64).abs() < 0.6).unwrap_or(false) {
        return; // 已是目标值
    }
    let val = if percent { format!("{}.00", pct) } else { (pct as i64 * 1024 / 100).to_string() };
    if !journal::record(&path, &orig) {
        return;
    }
    if !wrp(&path, &val) || !parse_pct(&rdline(&path).unwrap_or_default(), percent).map(|v| (v - pct as f64).abs() < 1.0).unwrap_or(false) {
        // 仅在写入本身失败或二次重试仍不一致时停用，避免系统服务并发改写偶发竞态导致整次启动永久禁用 uclamp
        if !wrp(&path, &val) || !parse_pct(&rdline(&path).unwrap_or_default(), percent).map(|v| (v - pct as f64).abs() < 1.0).unwrap_or(false) {
            st().uclamp_ok = false;
            uclamp_restore();
            logmsg(&format!("uclamp: {} 写入/读回连续异常，已还原并停用 uclamp 调整", path));
        }
    }
}

pub fn uclamp_restore() {
    journal::restore_where(is_uclamp);
}

pub fn uclamp_touched() -> bool {
    st().journal.iter().any(|e| is_uclamp(&e.path))
}

// ------------------------------------------------------------ 输入加速 ----
/// 只处理「静态配置」类节点。sched_boost 等由厂商 perf HAL 动态改写的瞬态节点
/// 不在名单内：快照到加速中的值再还原，会把加速永久留住。
const STATIC_BOOST: [&str; 4] = [
    "/sys/module/msm_performance/parameters/touch_boost",
    "/sys/devices/system/cpu/cpu_boost/input_boost_enabled",
    "/sys/module/cpu_boost/parameters/input_boost_enabled",
    "/sys/module/cpu_boost/parameters/input_boost_ms",
];
const WALT_BOOST: [&str; 2] = ["input_boost_ms", "sched_boost_on_input"];

fn find_dirs(root: &str, name: &str, max_depth: i32, out: &mut Vec<String>) {
    fn walk(dir: &str, name: &str, depth: i32, max_depth: i32, budget: &mut i32, out: &mut Vec<String>) {
        if depth > max_depth || out.len() >= 8 || *budget <= 0 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            if out.len() >= 8 || *budget <= 0 {
                return;
            }
            let p = e.path();
            // 跳过符号链接：sysfs 的 subsystem/driver 链会绕回 /sys/bus 甚至成环
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
                _ => continue,
            }
            *budget -= 1;
            let s = p.display().to_string();
            if e.file_name().to_string_lossy() == name {
                out.push(s.clone());
            }
            walk(&s, name, depth + 1, max_depth, budget, out);
        }
    }
    let mut budget = 20000;
    walk(root, name, 0, max_depth, &mut budget, out);
}

pub fn boost_targets() -> Vec<String> {
    if let Some(t) = st().boost.targets.as_ref() {
        return t.clone();
    }
    let sys = st().p.sys.clone();
    let mut t: Vec<String> = STATIC_BOOST.iter().map(|s| s.replacen("/sys", &sys, 1)).collect();
    for n in WALT_BOOST {
        t.push(format!("{}/sys/walt/{}", st().p.proc_, n));
    }
    let mut dirs = Vec::new();
    find_dirs(&format!("{}/devices/platform", sys), "touch_boost", 6, &mut dirs);
    for d in dirs {
        t.push(format!("{}/touch_boost_ms", d));
    }
    st().boost.targets = Some(t.clone());
    t
}

fn is_boost(p: &str) -> bool {
    p.ends_with("/touch_boost_ms")
        || p.ends_with("/sys/walt/input_boost_ms")
        || p.ends_with("/sys/walt/sched_boost_on_input")
        || p.ends_with("/msm_performance/parameters/touch_boost")
        || p.ends_with("/input_boost_enabled")
        || p.ends_with("/cpu_boost/parameters/input_boost_ms")
}

pub fn boost_off() {
    let targets = boost_targets();
    let (mut n, mut probed, mut mode) = (0, 0, 0);
    for p in targets.iter() {
        if !exists(p) {
            continue;
        }
        probed += 1;
        if mode == 0 {
            mode = if p.contains("/sys/walt/") {
                1
            } else if p.contains("touch_boost") {
                2
            } else {
                3
            };
        }
        if rdline(p).map(|v| v == "0").unwrap_or(false) {
            continue;
        }
        if !writable(p) || !journal::record_current(p) {
            continue;
        }
        if wrp(p, "0") {
            n += 1;
        }
    }
    st().boost.killed = n;
    st().boost.probed = probed;
    st().boost.mode = mode;
    st().boost.attempted = true;
    logv(&format!("boost: 候选 {} 存在 {} 已关 {}（1=WALT 2=oplus_touch 3=legacy, mode={}）", targets.len(), probed, n, mode));
}

pub fn boost_restore() {
    let n = journal::restore_where(is_boost);
    if n > 0 {
        logv(&format!("boost: 已还原 {} 个加速节点", n));
    }
    st().boost.killed = 0;
    st().boost.attempted = false;
}

pub fn boost_touched() -> bool {
    st().journal.iter().any(|e| is_boost(&e.path))
}

pub fn boost_attempted() -> bool {
    st().boost.attempted
}

// ---------------------------------------------------------------- I/O ----
/// UFS 预读 256KB、关 iostats（默认关闭的可选项）
pub fn io_tune(on: bool) {
    if !on {
        if st().journal.iter().any(|e| e.path.contains("/queue/read_ahead_kb") || e.path.contains("/queue/iostats")) {
            journal::restore_where(|p| p.contains("/queue/read_ahead_kb") || p.contains("/queue/iostats"));
        }
        return;
    }
    let sys = st().p.sys.clone();
    for i in 0..8u8 {
        let d = format!("{}/block/sd{}/queue", sys, (b'a' + i) as char);
        if !is_dir(&d) {
            continue;
        }
        for (p, v) in [(format!("{}/read_ahead_kb", d), "256"), (format!("{}/iostats", d), "0")] {
            if rdline(&p).map(|c| c != v).unwrap_or(false) && journal::record_current(&p) {
                wrp(&p, v);
            }
        }
    }
}
