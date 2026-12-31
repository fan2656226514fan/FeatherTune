// ============================================================================
//  tune.rs —— cgroup cpu.uclamp.max 与只读 freq_qos 限频归因诊断
//
//  v6.0 精简原则：移除 kill_boost / io_tune / bouncing_guard / game_opt_unlimit 等
//  多余开关；仅保留安全温和的 cgroup uclamp.max（top-app 保持 max，仅约束后台与
//  非关键前台组）及按需只读解析 /proc/oplus_freqreq_monitor/fqm_dump 诊断归因。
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
    let Some(cur) = rdline(&path) else { return };
    let orig = journal::orig_of(&path).unwrap_or_else(|| cur.clone());
    let Some(percent) = format_of(&orig) else {
        logv(&format!("uclamp: {} 原值 '{}' 格式未知，跳过", path, orig));
        return;
    };
    let pct = pct.clamp(0, 100);
    if parse_pct(&cur, percent).map(|v| (v - pct as f64).abs() < 0.6).unwrap_or(false) {
        return;
    }
    let val = if percent { format!("{}.00", pct) } else { (pct as i64 * 1024 / 100).to_string() };
    if !journal::record(&path, &orig) {
        return;
    }
    let apply_once = || {
        wrp(&path, &val)
            && parse_pct(&rdline(&path).unwrap_or_default(), percent)
                .map(|v| (v - pct as f64).abs() < 1.0)
                .unwrap_or(false)
    };
    if !apply_once() && !apply_once() {
        st().uclamp_ok = false;
        uclamp_restore();
        logmsg(&format!("uclamp: {} 写入/读回连续异常，已还原并停用 uclamp 调整", path));
    }
}

pub fn uclamp_restore() {
    journal::restore_where(is_uclamp);
}

pub fn uclamp_touched() -> bool {
    st().journal.iter().any(|e| is_uclamp(&e.path))
}

// ------------------------------------------------ 只读 freq_qos 归因诊断 ----
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FqmLimitter {
    pub cluster: i32,
    pub val_khz: i64,
    pub source: String,
    pub comm: String,
}

fn classify_fqm_source(comm: &str, stack: &str) -> String {
    if stack.contains("cpu_max_freq_store") || comm.contains("Urcc") || comm.contains("urcc") {
        "URCC/msm_performance".into()
    } else if stack.contains("cb_do_ceiling") || stack.contains("cpufreq_bouncing") {
        "cpufreq_bouncing".into()
    } else if stack.contains("cpufreq_set_cur_state") || stack.contains("thermal") {
        "thermal_cdev".into()
    } else if stack.contains("scmi_limit") || stack.contains("qcom_lmh") {
        "scmi_limit".into()
    } else if stack.contains("game_opt") || stack.contains("ch_freq_qos") {
        "game_opt".into()
    } else if stack.contains("store_scaling_max_freq") {
        format!("sysfs({})", if comm.is_empty() { "?" } else { comm })
    } else if !comm.is_empty() {
        comm.to_string()
    } else {
        "kernel_qos".into()
    }
}

/// 纯只读解析 `/proc/oplus_freqreq_monitor/fqm_dump`，找出每个集群当前最低有效 max 限频来源
pub fn parse_fqm_dump(raw: &str) -> Vec<FqmLimitter> {
    let mut best: Vec<FqmLimitter> = Vec::new();
    let mut cur_cluster: i32 = -1;
    let mut is_max = false;
    let mut val: i64 = -1;
    let mut comm = String::new();
    let mut stack = String::new();

    let flush = |best: &mut Vec<FqmLimitter>, cluster: i32, is_max: bool, val: i64, comm: &str, stack: &str| {
        if cluster < 0 || !is_max || val <= 0 || val >= 20_000_000 {
            return;
        }
        let item = FqmLimitter {
            cluster,
            val_khz: val,
            source: classify_fqm_source(comm, stack),
            comm: comm.to_string(),
        };
        if let Some(slot) = best.iter_mut().find(|x| x.cluster == cluster) {
            if item.val_khz < slot.val_khz {
                *slot = item;
            }
        } else {
            best.push(item);
        }
    };

    for line in raw.lines() {
        let s = line.trim();
        if let Some(rest) = s.strip_prefix("cluster:") {
            flush(&mut best, cur_cluster, is_max, val, &comm, &stack);
            cur_cluster = parse_leading_num(rest) as i32;
            is_max = false;
            val = -1;
            comm.clear();
            stack.clear();
            continue;
        }
        if s.starts_with("req ") || s.starts_with("qos_req") {
            flush(&mut best, cur_cluster, is_max, val, &comm, &stack);
            is_max = s.contains("MAX") || s.contains("type=2") || s.contains("max");
            val = -1;
            comm.clear();
            stack.clear();
            if let Some(pos) = s.find("val=") {
                val = parse_leading_num(&s[pos + 4..]);
            } else if let Some(pos) = s.find("value:") {
                val = parse_leading_num(&s[pos + 6..]);
            }
            if let Some(pos) = s.find("comm=") {
                comm = s[pos + 5..].split_whitespace().next().unwrap_or("").to_string();
            }
            continue;
        }
        if s.contains("val=") && val < 0 {
            if let Some(pos) = s.find("val=") {
                val = parse_leading_num(&s[pos + 4..]);
            }
        }
        if s.contains("comm=") && comm.is_empty() {
            if let Some(pos) = s.find("comm=") {
                comm = s[pos + 5..].split_whitespace().next().unwrap_or("").to_string();
            }
        }
        if s.contains('+') || s.contains("store_") || s.contains("cb_do_ceiling") || s.contains("cpufreq_") {
            if !stack.is_empty() {
                stack.push(' ');
            }
            stack.push_str(s);
        }
    }
    flush(&mut best, cur_cluster, is_max, val, &comm, &stack);
    best.sort_by_key(|x| x.cluster);
    best
}

pub fn fqm_doctor_lines() -> String {
    let fqm_path = format!("{}/oplus_freqreq_monitor/fqm_dump", st().p.proc_);
    let Some(raw) = read_all(&fqm_path) else {
        return String::new();
    };
    let lims = parse_fqm_dump(&raw);
    if lims.is_empty() {
        return "fqm_dump: 无活跃外部限频\n".into();
    }
    let mut o = String::from("fqm_dump (只读外部限频归因):\n");
    for l in lims {
        o.push_str(&format!("  cluster{} <= {}kHz by {} (comm={})\n", l.cluster, l.val_khz, l.source, l.comm));
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fqm_parser_attributes_urcc_bouncing_and_ignores_released_or_min() {
        let sample = "\
cluster: 0
req type=MAX val=3033600 comm=UrccWorker
  cpu_max_freq_store+0x120
req type=MAX val=2147483647 comm=released
req type=MIN val=787200 comm=boost
cluster: 1
req type=MAX val=3129600 comm=kworker
  cb_do_ceiling+0x44
";
        let lims = parse_fqm_dump(sample);
        assert_eq!(lims.len(), 2);
        assert_eq!((lims[0].cluster, lims[0].val_khz, lims[0].source.as_str()), (0, 3033600, "URCC/msm_performance"));
        assert_eq!((lims[1].cluster, lims[1].val_khz, lims[1].source.as_str()), (1, 3129600, "cpufreq_bouncing"));
    }
}
