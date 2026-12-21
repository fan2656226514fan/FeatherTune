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

// -------------------------------------------------- OPLUS 内核按场景协同 ----
// 所有写入节点严格 fail-closed 记入 .restore.journal；无节点（非一加机型）静默跳过。

fn bouncing_enable_path() -> String {
    format!("{}/module/cpufreq_bouncing/parameters/enable", st().p.sys)
}

fn gameopt_unlimit_path() -> String {
    format!("{}/game_opt/disable_cpufreq_limit", st().p.proc_)
}

fn skip_gameself_aff_path() -> String {
    format!("{}/game_opt/skip_gameself_setaffinity", st().p.proc_)
}

fn is_oplus_synergy(p: &str) -> bool {
    p.ends_with("/module/cpufreq_bouncing/parameters/enable")
        || p.ends_with("/game_opt/disable_cpufreq_limit")
        || p.ends_with("/game_opt/skip_gameself_setaffinity")
}

fn apply_journaled_toggle(path: &str, active: bool, target_val: &str, tag: &str) {
    if !active {
        if journal::has(path) {
            journal::restore_where(|p| p == path);
            logv(&format!("oplus: 已还原 {}", tag));
        }
        return;
    }
    if !exists(path) {
        return;
    }
    let Some(cur) = rdline(path) else { return };
    if cur == target_val {
        return;
    }
    if !writable(path) || !journal::record_current(path) {
        return;
    }
    if wrp(path, target_val) {
        logv(&format!("oplus: {} 设为 {}（原值 {} 已入账）", tag, target_val, cur));
    }
}

/// P1: 仅在 perf 满速或 game(adpf/aggressive) 场景暂关 cpufreq_bouncing 50ms 弹跳限频；
/// 日常/省电/熄屏/官方风驰档立即按日志还原原厂开启态（绝不触碰任何温控节点）。
pub fn sync_bouncing_guard(scene: &str, game_mode: &str) {
    let want = st().c.enable != 0
        && st().c.bouncing_guard != 0
        && !st().rt.sched_paused
        && st().rt.screen
        && (scene == "perf" || (scene == "game" && matches!(game_mode, "adpf" | "aggressive")));
    apply_journaled_toggle(&bouncing_enable_path(), want, "0", "cpufreq_bouncing");
}

/// P2a: 仅在非 official 游戏档（adpf/aggressive）暂清 oplus_bsp_game_opt 自身 freq_qos 限频，
/// 防止与 FeatherTune ADPF 闭环双头限频互搏；退出后写回原值触发内核 __freq_qos_request_restore。
pub fn sync_game_opt_unlimit(scene: &str, game_mode: &str) {
    let want = st().c.enable != 0
        && st().c.game_opt_unlimit != 0
        && !st().rt.sched_paused
        && st().rt.screen
        && scene == "game"
        && matches!(game_mode, "adpf" | "aggressive");
    apply_journaled_toggle(&gameopt_unlimit_path(), want, "1", "game_opt/disable_cpufreq_limit");
}

/// P2b: 核心分配接管游戏线程期间，可选开启内核 sched_setaffinity_early_hook 阻止游戏自身覆写绑核
/// （实机反汇编确认：仅当 current->tgid == p->tgid == game_pid 时跳过，外部 root 守护完全放行）。
pub fn sync_skip_gameself_affinity(active: bool) {
    let want = active
        && st().c.enable != 0
        && st().c.core_alloc != 0
        && st().c.core_alloc_skip_self != 0
        && !st().rt.sched_paused
        && st().rt.screen;
    apply_journaled_toggle(&skip_gameself_aff_path(), want, "1", "game_opt/skip_gameself_setaffinity");
}

pub fn oplus_synergy_restore_all() {
    journal::restore_where(is_oplus_synergy);
}

fn read_tri_flag(path: &str) -> i32 {
    if !exists(path) {
        return -1;
    }
    match rdline(path).as_deref() {
        Some("1") | Some("Y") | Some("y") => 1,
        Some("0") | Some("N") | Some("n") => 0,
        _ => -1,
    }
}

pub fn oplus_status_lines() -> String {
    let c = &st().c;
    let bp = bouncing_enable_path();
    let gp = gameopt_unlimit_path();
    let sp = skip_gameself_aff_path();
    format!(
        "cfg_bouncing_guard={}\ncfg_game_opt_unlimit={}\ncfg_core_alloc_skip_self={}\noplus_bouncing_node={}\noplus_bouncing_act={}\noplus_gameopt_node={}\noplus_gameopt_act={}\noplus_skipaff_node={}\noplus_skipaff_act={}\n",
        c.bouncing_guard,
        c.game_opt_unlimit,
        c.core_alloc_skip_self,
        read_tri_flag(&bp),
        journal::has(&bp) as i32,
        read_tri_flag(&gp),
        journal::has(&gp) as i32,
        read_tri_flag(&sp),
        journal::has(&sp) as i32,
    )
}

// -------------------------------------------- P0: fqm_dump 实时限频归因 ----
fn classify_fqm_source(comm: &str, stack: &str) -> String {
    if stack.contains("msm_performance") {
        if comm.contains("Urcc") || comm.contains("Uah") {
            "URCC/msm_performance".into()
        } else {
            format!("msm_performance({})", comm)
        }
    } else if stack.contains("cpufreq_bouncing") {
        "cpufreq_bouncing".into()
    } else if stack.contains("qti_cpufreq_cdev") || stack.contains("cpufreq_cdev") {
        "thermal_cdev".into()
    } else if stack.contains("scmi_limit_notify_cb") {
        "scmi_limit".into()
    } else if stack.contains("oplus_bsp_game_opt") {
        "game_opt".into()
    } else if stack.contains("store_scaling_max_freq") {
        format!("sysfs({})", comm)
    } else {
        comm.to_string()
    }
}

/// 纯只读解析 `/proc/oplus_freqreq_monitor/fqm_dump`，按集群汇总当前真实生效的限频归因。
/// 返回每簇限频源列表 `(cluster, [(max_khz, source_label)])`（已按频率升序排列，最紧限频在前）。
pub fn parse_fqm_caps(raw: &str, cluster_hw_max: &[i64]) -> Vec<(usize, Vec<(i64, String)>)> {
    use std::collections::BTreeMap;
    // key = (cluster, req_id) -> (ts, idx, max_khz, source)
    let mut latest: BTreeMap<(usize, u64), (u64, u64, i64, String)> = BTreeMap::new();
    for line in raw.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with("cnt") || s.starts_with("req,") {
            continue;
        }
        let mut it = s.splitn(13, ',');
        let Some(req_s) = it.next() else { continue };
        let Some(idx_s) = it.next() else { continue };
        let Some(ts_s) = it.next() else { continue };
        let Some(cl_s) = it.next() else { continue };
        let _pid = it.next();
        let _lmin = it.next();
        let _smax = it.next();
        let _min = it.next();
        let Some(max_s) = it.next() else { continue };
        let _mcl = it.next();
        let Some(comm_s) = it.next() else { continue };
        let _utc = it.next();
        let stack_s = it.next().unwrap_or("");
        let (Ok(req), Ok(idx), Ok(ts), Ok(cl), Ok(max_khz)) = (
            req_s.trim().parse::<u64>(),
            idx_s.trim().parse::<u64>(),
            ts_s.trim().parse::<u64>(),
            cl_s.trim().parse::<usize>(),
            max_s.trim().parse::<i64>(),
        ) else {
            continue;
        };
        if max_khz <= 0 || cl >= 8 {
            continue; // max=0 属于 MIN 请求，跳过
        }
        let key = (cl, req);
        let replace = match latest.get(&key) {
            Some(&(pts, pidx, _, _)) => (ts, idx) >= (pts, pidx),
            None => true,
        };
        if replace {
            let src = classify_fqm_source(comm_s.trim(), stack_s.trim());
            latest.insert(key, (ts, idx, max_khz, src));
        }
    }

    let mut per_cl: BTreeMap<usize, BTreeMap<String, i64>> = BTreeMap::new();
    for (&(cl, _), &(_, _, max_khz, ref src)) in latest.iter() {
        if max_khz >= 2_000_000_000 {
            continue; // INT_MAX 未限频哨兵
        }
        let hw_max = cluster_hw_max.get(cl).copied().unwrap_or(0);
        if hw_max > 0 && max_khz >= hw_max {
            continue; // 等于或高于该簇硬件满频，说明未压频
        }
        let entry = per_cl.entry(cl).or_default().entry(src.clone()).or_insert(max_khz);
        if max_khz < *entry {
            *entry = max_khz;
        }
    }

    let mut out = Vec::new();
    for (cl, map) in per_cl {
        let mut items: Vec<(i64, String)> = map.into_iter().map(|(src, f)| (f, src)).collect();
        items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        out.push((cl, items));
    }
    out
}

/// 生成 `feather doctor` 的 OPLUS 内核协同与只读限频归因诊断段（仅按需诊断时读取，平常零开销）
pub fn oplus_doctor_lines() -> String {
    let bp = bouncing_enable_path();
    let gp = gameopt_unlimit_path();
    let sp = skip_gameself_aff_path();
    let msm_p = format!("{}/kernel/msm_performance/parameters/cpu_max_freq", st().p.sys);
    let fqm_p = format!("{}/oplus_freqreq_monitor/fqm_dump", st().p.proc_);
    let has_any = exists(&bp) || exists(&gp) || exists(&sp) || exists(&msm_p) || exists(&fqm_p);
    if !has_any {
        return String::new();
    }
    let mut o = format!(
        "oplus_kernel bouncing_node={} guard={} act={} | game_opt_unlimit_node={} cfg={} act={} | skip_gameself_aff_node={} cfg={} act={}\n",
        read_tri_flag(&bp),
        st().c.bouncing_guard,
        journal::has(&bp) as i32,
        read_tri_flag(&gp),
        st().c.game_opt_unlimit,
        journal::has(&gp) as i32,
        read_tri_flag(&sp),
        st().c.core_alloc_skip_self,
        journal::has(&sp) as i32,
    );
    if let Some(tr) = rdline(&format!("{}/module/cpufreq_bouncing/parameters/trace", st().p.sys)) {
        o.push_str(&format!("  cpufreq_bouncing_trace={}\n", tr));
    }
    if let Some(mp) = rdline(&msm_p) {
        o.push_str(&format!("  msm_perf_cpu_max_freq={}\n", mp));
    }
    if let Some(gpid) = rdline(&format!("{}/game_opt/game_pid", st().p.proc_)) {
        o.push_str(&format!("  game_opt_pid={}\n", gpid));
    }
    if exists(&fqm_p) {
        if let Ok(bytes) = std::fs::read(&fqm_p) {
            let lim = bytes.len().min(256 * 1024);
            let raw = String::from_utf8_lossy(&bytes[..lim]);
            let hw_max: Vec<i64> = st().pol.iter().map(|p| p.max).collect();
            let caps = parse_fqm_caps(&raw, &hw_max);
            if caps.is_empty() {
                o.push_str("  fqm_caps=none (unrestricted)\n");
            } else {
                let parts: Vec<String> = caps
                    .into_iter()
                    .map(|(cl, items)| {
                        let s: Vec<String> = items.into_iter().map(|(f, src)| format!("{}[{}]", f, src)).collect();
                        format!("cluster{}:{}", cl, s.join(","))
                    })
                    .collect();
                o.push_str(&format!("  fqm_caps={}\n", parts.join(" | ")));
            }
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fqm_parser_attributes_urcc_bouncing_and_ignores_released_or_min() {
        let sample = "\
cnt, 4
req, index, timestamp, cluster, pid, larget_min, smallest_max, min, max, max_cluster, comm, utc, stack
19640, 1, 100, 0, 2331, 0, 2745600, 0, 3628800, 1, UrccWorker, 2026-12-21 14:07:22.225, freq_qos_update_request<-set_cpu_max_freq [msm_performance]<-kobj_attr_store<-sysfs_kf_write
19640, 2, 200, 0, 2331, 0, 2745600, 0, 3033600, 1, UrccWorker, 2026-12-21 14:07:22.770, freq_qos_update_request<-set_cpu_max_freq [msm_performance]<-kobj_attr_store<-sysfs_kf_write
51416, 1, 200, 1, 2331, 0, 3129600, 0, 3129600, 1, UrccWorker, 2026-12-21 14:07:22.770, freq_qos_update_request<-set_cpu_max_freq [msm_performance]<-kobj_attr_store<-sysfs_kf_write
81152, 1, 150, 1, 372, 0, 2438400, 0, 2438400, 1, kworker/4:1H, 2026-12-21 14:12:24.832, freq_qos_update_request<-cb_do_boundary_change_work [cpufreq_bouncing]<-process_scheduled_works
81152, 2, 250, 1, 372, 0, 2438400, 0, 4608000, 1, kworker/4:1H, 2026-12-21 14:13:01.744, freq_qos_update_request<-cb_do_boundary_change_work [cpufreq_bouncing]<-process_scheduled_works
30296, 1, 260, 0, 372, 787200, 0, 787200, 0, 1, kworker/4:1H, 2026-12-21 14:07:34.947, freq_qos_update_request<-update_policy_online [sched_walt]
13944, 0, 10, 0, 768, 0, 2147483647, 0, 2147483647, 1, modprobe, 1970-06-22 06:15:31.637, freq_qos_add_request<-__cpufreq_limits_init [oplus_bsp_game_opt]
";
        let caps = parse_fqm_caps(sample, &[3_628_800, 4_608_000]);
        assert_eq!(caps.len(), 2);
        assert_eq!(caps[0], (0, vec![(3_033_600, "URCC/msm_performance".into())]));
        // cpufreq_bouncing 已恢复到 4608000（hw_max），因此 cluster1 仅保留仍生效的 URCC 3129600
        assert_eq!(caps[1], (1, vec![(3_129_600, "URCC/msm_performance".into())]));
    }
}
