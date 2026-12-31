// ============================================================================
//  topo.rs —— CPU 拓扑与频率表（全部运行时探测，不写死机型）
// ============================================================================
use std::fs;

use crate::state::{st, Policy, MAX_POL};
use crate::util::*;

pub fn detect_topology() {
    let dir = format!("{}/cpufreq", st().p.cpu);
    let mut pols: Vec<Policy> = Vec::new();
    if let Ok(rd) = fs::read_dir(&dir) {
        let mut names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("policy"))
            .collect();
        names.sort_by_key(|n| n.trim_start_matches("policy").parse::<u32>().unwrap_or(999));
        for name in names {
            if pols.len() >= MAX_POL {
                break;
            }
            let path = format!("{}/{}", dir, name);
            let max = rdnum(&format!("{}/cpuinfo_max_freq", path));
            if max <= 0 {
                continue;
            }
            let min = rdnum(&format!("{}/cpuinfo_min_freq", path)).max(0);
            let mut freq: Vec<i64> = rdline(&format!("{}/scaling_available_frequencies", path))
                .map(|s| s.split_whitespace().map(parse_leading_num).filter(|&v| v > 0).collect())
                .unwrap_or_default();
            if freq.is_empty() {
                freq.push(max);
            }
            freq.sort_unstable_by(|a, b| b.cmp(a));
            freq.dedup();
            freq.truncate(96);
            let mut cpus: Vec<u32> = Vec::new();
            for node in ["affected_cpus", "related_cpus"] {
                if let Some(s) = rdline(&format!("{}/{}", path, node)) {
                    let m = cpulist_mask(&s);
                    cpus = (0..64u32).filter(|c| m & (1u64 << c) != 0).collect();
                }
                if !cpus.is_empty() {
                    break;
                }
            }
            if cpus.is_empty() {
                cpus.push(name.trim_start_matches("policy").parse::<u32>().unwrap_or(0));
            }
            let capacity = rdnum(&format!("{}/cpu{}/cpu_capacity", st().p.cpu, cpus[0]));
            pols.push(Policy { path, name, max, min, freq, cpus, capacity });
        }
    }
    st().pol = pols;
    let n = st().pol.len();
    // prime = 最高频簇；perf = 次高频簇（只有一个簇时两者相同）；low = 最低频簇
    let key = |i: usize| (st().pol[i].max, st().pol[i].capacity);
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(key(i)));
    st().idx_prime = order.first().map(|&i| i as isize).unwrap_or(-1);
    st().idx_perf = order.get(1).or(order.first()).map(|&i| i as isize).unwrap_or(-1);
    st().idx_low = order.last().map(|&i| i as isize).unwrap_or(-1);
}

pub fn pol(idx: isize) -> Option<&'static Policy> {
    if idx < 0 {
        return None;
    }
    st().pol.get(idx as usize)
}

/// 不超过 target 的最高档；没有更低档时取最低档
pub fn freq_le(idx: usize, target: i64) -> i64 {
    let p = &st().pol[idx];
    p.freq.iter().copied().filter(|&f| f <= target).max().unwrap_or_else(|| p.freq.iter().copied().min().unwrap_or(target))
}

/// 不低于 target 的最低档；没有更高档时取最高档
pub fn freq_ge(idx: usize, target: i64) -> i64 {
    let p = &st().pol[idx];
    p.freq.iter().copied().filter(|&f| f >= target).min().unwrap_or(p.max)
}

pub fn pct_to_khz(idx: usize, pct: i32) -> i64 {
    let max = st().pol[idx].max;
    max.saturating_mul(pct.clamp(1, 100) as i64) / 100
}

pub fn gov_of(idx: isize) -> String {
    pol(idx).and_then(|p| rdline(&format!("{}/scaling_governor", p.path))).unwrap_or_default()
}

pub fn cur_max(idx: isize) -> i64 {
    pol(idx).map(|p| rdnum(&format!("{}/scaling_max_freq", p.path))).unwrap_or(-1)
}

pub fn cur_min(idx: isize) -> i64 {
    pol(idx).map(|p| rdnum(&format!("{}/scaling_min_freq", p.path))).unwrap_or(-1)
}

pub fn cur_freq(idx: isize) -> i64 {
    pol(idx).map(|p| rdnum(&format!("{}/scaling_cur_freq", p.path))).unwrap_or(-1)
}

pub fn pol_cpus(idx: isize) -> Vec<u32> {
    pol(idx).map(|p| p.cpus.clone()).unwrap_or_default()
}

pub fn perf_cpus() -> Vec<u32> {
    pol_cpus(st().idx_perf)
}

pub fn prime_cpus() -> Vec<u32> {
    if st().idx_prime == st().idx_perf {
        return Vec::new();
    }
    pol_cpus(st().idx_prime)
}

pub fn mask_str(cpus: &[u32]) -> String {
    format!("0x{:x}", mask_of_cpus(cpus))
}

/// 规则目标 → CPU 掩码（按实际拓扑计算）
pub fn target_mask(t: &str) -> Option<String> {
    let perf = perf_cpus();
    let prime = prime_cpus();
    let low = pol_cpus(st().idx_low);
    let low_base = if !low.is_empty() && st().idx_low != st().idx_perf { &low } else { &perf };
    let pick = |v: &[u32]| if v.is_empty() { None } else { Some(mask_str(v)) };
    match t {
        "prime" => pick(&prime),
        "prime1" => prime.last().map(|c| mask_str(&[*c])),
        "prime2" => {
            if prime.len() >= 2 {
                Some(mask_str(&[prime[prime.len() - 2]]))
            } else {
                None
            }
        }
        "perf" => pick(&perf),
        "mid" => {
            let n = perf.len();
            if n >= 3 {
                pick(&perf[n * 2 / 3..])
            } else {
                pick(&perf)
            }
        }
        "low" => {
            let n = low_base.len();
            if st().idx_low != st().idx_perf {
                pick(low_base)
            } else {
                pick(&low_base[..(n * 2 / 3).max(1).min(n)])
            }
        }
        "bg" => pick(&low_base[..low_base.len().min(2)]),
        "all" => {
            // 合并全部 policy 簇（兼容 2/3/4 簇 SoC，不遗漏小核簇）
            let mut a: Vec<u32> = st().pol.iter().flat_map(|p| p.cpus.iter().copied()).collect();
            a.sort_unstable();
            a.dedup();
            pick(&a)
        }
        _ => None,
    }
}

/// 守护进程自身亲和：最低容量簇的前两个核（通常承接中断，本就更常醒着），
/// 让 1Hz 兜底 tick 与偶发子进程不去唤醒其它核。
pub fn daemon_mask() -> u64 {
    let cpus = pol_cpus(st().idx_low);
    let m = mask_of_cpus(&cpus[..cpus.len().min(2)]);
    if m != 0 {
        m
    } else {
        0x3
    }
}

pub fn masks_lines() -> String {
    let mut o = String::new();
    for (i, p) in st().pol.iter().enumerate() {
        let role = if i as isize == st().idx_prime {
            "prime"
        } else if i as isize == st().idx_perf {
            "perf"
        } else {
            "-"
        };
        let cpus: Vec<String> = p.cpus.iter().map(|c| c.to_string()).collect();
        o.push_str(&format!(
            "pol {} cpus={} max={} min={} cap={} freqs={} role={}\n",
            p.name,
            cpus.join(","),
            p.max,
            p.min,
            p.capacity,
            p.freq.len(),
            role
        ));
    }
    let mut t = String::new();
    for k in ["perf", "prime", "prime1", "prime2", "mid", "low", "bg", "all"] {
        t.push_str(&format!("{}={} ", k, target_mask(k).unwrap_or_else(|| "-".into())));
    }
    o.push_str(&format!("targets: {}\n", t.trim_end()));
    o.push_str(&format!("daemon_mask=0x{:x}\n", daemon_mask()));
    o
}

/// 面板最高刷新率（用于 sched_ext 帧预算推导与 light/aggressive 实验档）
pub fn detect_refresh() {
    if st().refresh != 0 {
        return;
    }
    let sys = st().p.sys.clone();
    for c in ["/class/graphics/fb0/modes", "/class/graphics/fb0/mode"] {
        if let Some(b) = rdline(&format!("{}{}", sys, c)) {
            if let Some(dash) = b.rfind('-') {
                let v = parse_leading_num(&b[dash + 1..]);
                if (30..=240).contains(&v) {
                    st().refresh = v;
                    return;
                }
            }
        }
    }
    for c in ["/class/drm/card0-DSI-1/modes", "/class/drm/card0/modes"] {
        let Some(text) = read_all(&format!("{}{}", sys, c)) else { continue };
        let best = text
            .lines()
            .filter_map(|l| {
                let x1 = l.find('x')?;
                let x2 = l[x1 + 1..].find('x')?;
                Some(parse_leading_num(&l[x1 + 1 + x2 + 1..]))
            })
            .filter(|v| (30..=240).contains(v))
            .max()
            .unwrap_or(0);
        if best > 0 {
            st().refresh = best;
            return;
        }
    }
}
