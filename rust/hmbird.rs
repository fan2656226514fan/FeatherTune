// ============================================================================
//  hmbird.rs —— 风驰（hmbird_II / sched_ext）协同：探测、实验参数、线程属性
//
//  依据 vendor/oplus/kernel/cpu/sched_ext/hmbird_II/：
//    * 默认 official：什么都不写，频率与任务放置完全交给风驰；
//    * 任务属性写 "<tid> <val>"，val=0 清除（cfg_task_sched_prop_handler）；
//    * 多核亲和在 SCX 下会被扩到全核，只有单核掩码与 prefer_* 生效；
//    * cpus_reserved 的写入走 proc_dointvec 却给了 8 字节 maxlen，高 32 位来自
//      未初始化栈变量——v2.0 不再写这个节点。
// ============================================================================
use std::fs;

use crate::journal;
use crate::state::{st, MAX_SEEN};
use crate::topo::*;
use crate::util::*;

pub fn detect() {
    st().hm.present = is_dir(&st().p.hm);
}

/// 任一 policy 的 governor 是 hmbird/scx 即视为风驰正在接管选频
pub fn live() -> bool {
    (0..st().pol.len()).any(|i| {
        let g = gov_of(i as isize);
        g.contains("hmbird") || g.contains("scx")
    })
}

pub fn scx_ops() -> String {
    let sys = st().p.sys.clone();
    for rel in ["kernel/sched_ext/root/ops", "kernel/sched_ext/state"] {
        if let Some(v) = rdline(&format!("{}/{}", sys, rel)) {
            if !v.is_empty() {
                return v;
            }
        }
    }
    "-".into()
}

fn node(n: &str) -> String {
    format!("{}/{}", st().p.hm, n)
}

/// 读取线程 starttime（/proc/<tid>/stat 第 22 字段），用于防 TID 复用误改它进程线程
fn tid_starttime(tid: i64) -> Option<u64> {
    let txt = read_all(&format!("{}/{}/stat", st().p.proc_, tid))?;
    let (_, rest) = txt.rsplit_once(')')?;
    rest.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// 把读回格式转换成写入格式；看不懂就返回 None（宁可不改，也不能改了还原不回去）
fn normalize(name: &str, raw: &str) -> Option<String> {
    let nums: Vec<i64> = raw
        .split(|c: char| !c.is_ascii_hexdigit() && c != 'x' && c != 'X')
        .filter(|t| !t.is_empty() && t.as_bytes()[0].is_ascii_digit())
        .filter_map(|t| {
            if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                i64::from_str_radix(h, 16).ok()
            } else {
                t.parse::<i64>().ok()
            }
        })
        .collect();
    match name {
        "coefficient" | "perf_high_ratio" if nums.len() >= 2 => {
            Some(nums.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(","))
        }
        "heavy_boost" if nums.len() == 3 => Some(format!("{} {} {}", nums[0], nums[1], nums[2])),
        "frame_per_sec" if nums.len() == 1 && (1..=480).contains(&nums[0]) => Some(nums[0].to_string()),
        _ => None,
    }
}

fn write_param(name: &str, val: &str) -> bool {
    let p = node(name);
    if !journal::has(&p) {
        let Some(raw) = rdline(&p) else { return false };
        let Some(orig) = normalize(name, &raw) else {
            logv(&format!("hmbird: {} 读回 '{}' 无法解析，跳过", name, raw));
            return false;
        };
        if orig == val {
            return true;
        }
        if !journal::record(&p, &orig) {
            return false;
        }
    }
    wrp(&p, val)
}

fn target_fps() -> i64 {
    match st().c.hmbird_frame {
        f if f > 0 => f as i64,
        0 => st().refresh,
        _ => 0,
    }
}

pub fn restore_frame() {
    let fp = node("frame_per_sec");
    journal::restore_where(|p| p == fp);
}

pub fn restore_tunables() {
    let hm = st().p.hm.clone();
    let n = journal::restore_where(|p| {
        p == format!("{}/coefficient", hm)
            || p == format!("{}/perf_high_ratio", hm)
            || p == format!("{}/heavy_boost", hm)
    });
    if n > 0 {
        logv(&format!("hmbird: 已还原 {} 个实验系数", n));
    }
    st().hm.tuned = false;
}

/// light：只对齐 frame_per_sec（实验项），清理实验系数与线程属性
pub fn apply_light() {
    restore_tunables();
    clear_threads();
    if !st().hm.present {
        return;
    }
    let fps = target_fps();
    if fps > 0 {
        if write_param("frame_per_sec", &fps.to_string()) {
            logv(&format!("hmbird: frame_per_sec={}（light）", fps));
        }
    } else {
        restore_frame();
    }
}

/// aggressive：frame_per_sec + 可选系数（hmbird_tune=1）
pub fn apply_aggressive() {
    if st().c.thread_opt == 0 {
        clear_threads();
    }
    if !st().hm.present {
        return;
    }
    let fps = target_fps();
    if fps > 0 {
        if write_param("frame_per_sec", &fps.to_string()) {
            logv(&format!("hmbird: frame_per_sec={}（aggressive）", fps));
        }
    } else {
        restore_frame();
    }
    if st().c.hmbird_tune == 0 {
        restore_tunables();
        return;
    }
    let c = st().c.clone();
    let ok1 = write_param("coefficient", &c.hm_coeff);
    let ok2 = write_param("perf_high_ratio", &c.hm_high);
    let ok3 = write_param("heavy_boost", &c.hm_heavy.replace(',', " "));
    st().hm.tuned = ok1 || ok2 || ok3;
    if st().hm.tuned {
        logv("hmbird: 实验系数已写入（hmbird_tune=1）");
    }
}

pub fn restore() {
    let hm = st().p.hm.clone();
    let n = journal::restore_where(|p| p.starts_with(&format!("{}/", hm)));
    if n > 0 {
        logv(&format!("hmbird: 已还原 {} 个参数", n));
    }
    st().hm.tuned = false;
    clear_threads();
}

/// hmbird 读回格式 "<leader>::<comm>::<值>"（prefer_cpu/cluster 为十六进制）
pub fn selftest(name: &str, val: &str, me: i64) -> bool {
    let p = node(name);
    if !wrp(&p, &format!("{} {}", me, val)) {
        return false;
    }
    let hv = parse_hex(val);
    let want = if name == "prefer_preempt" { format!("::{}", hv) } else { format!("::{:x}", hv) };
    let ok = read_all(&p).map(|b| b.contains(&want)).unwrap_or(false);
    wrp(&p, &format!("{} 0", me));
    ok
}

// ------------------------------------------------------------ 线程属性 ----
pub fn target_valid(t: &str) -> bool {
    t.split('+').all(|part| {
        if let Some(v) = part.strip_prefix("uclamp:") {
            return v.parse::<i32>().map(|n| (1..=1024).contains(&n)).unwrap_or(false);
        }
        matches!(part, "preempt" | "idle" | "prime" | "prime1" | "prime2" | "perf" | "mid" | "low" | "bg" | "all")
            || (part.starts_with("0x") && parse_hex(part) != 0)
    })
}

fn cluster_bit_of(mask: u64) -> u32 {
    let mut bit = 0u32;
    for (i, p) in st().pol.iter().enumerate() {
        if mask_of_cpus(&p.cpus) & mask != 0 {
            bit |= 1 << i;
        }
    }
    bit.max(1)
}

fn set_prop(name: &str, tid: i64, val: &str) -> bool {
    let ok = wrp(&node(name), &format!("{} {}", tid, val));
    if ok && !st().hm.prop_tids.iter().any(|(n, t, _)| n == name && *t == tid) {
        let stime = tid_starttime(tid).unwrap_or(0);
        st().hm.prop_tids.push((name.to_string(), tid, stime));
    }
    ok
}

fn pin_tid(tid: i64, mask: u64) {
    if st().hm.present {
        if mask.count_ones() == 1 {
            if set_prop("prefer_cpu", tid, &format!("0x{:x}", mask)) {
                return;
            }
        } else if set_prop("prefer_cluster", tid, &format!("0x{:x}", cluster_bit_of(mask))) {
            return;
        }
    }
    // 风驰不在：退回亲和。多核亲和在 SCX 下会被扩开，只有单核可靠。
    if set_affinity(tid, mask) {
        let stime = tid_starttime(tid).unwrap_or(0);
        st().hm.aff_tids.push((tid, stime));
    }
}

/// aggressive 模式：按 rules.conf 给游戏线程打属性（只处理新线程）
pub fn apply_threads(pid: i64, pkg: &str) {
    if pid != st().hm.seen_pid {
        st().hm.seen_pid = pid;
        st().hm.seen.clear();
    }
    let tdir = format!("{}/{}/task", st().p.proc_, pid);
    let Ok(rd) = fs::read_dir(&tdir) else { return };
    let mut tids: Vec<i64> = rd.flatten().map(|e| parse_leading_num(&e.file_name().to_string_lossy())).filter(|&t| t > 0).collect();
    tids.sort_unstable();
    let mut added = 0;
    for tid in tids {
        if st().hm.seen.contains(&tid) {
            continue;
        }
        if st().hm.seen.len() >= MAX_SEEN {
            break;
        }
        st().hm.seen.push(tid);
        let Some(comm) = rdline(&format!("{}/{}/comm", tdir, tid)) else { continue };
        let target = st()
            .rules
            .iter()
            .find(|r| r.pkg == pkg && r.re.is_match(&comm))
            .or_else(|| st().rules.iter().find(|r| r.pkg == "*" && r.re.is_match(&comm)))
            .map(|r| r.target.clone());
        let Some(t) = target else { continue };
        for part in t.split('+') {
            if let Some(v) = part.strip_prefix("uclamp:") {
                set_prop("set_uclamp", tid, v);
            } else if part == "preempt" || part == "idle" {
                set_prop(&format!("prefer_{}", part), tid, "1");
            } else if let Some(m) = target_mask(part).or_else(|| part.starts_with("0x").then(|| part.to_string())) {
                pin_tid(tid, parse_hex(&m));
            }
        }
        added += 1;
    }
    if added > 0 {
        st().hm.threads_pinned += added;
        logv(&format!("threads: +{} ({}, total {})", added, pkg, st().hm.threads_pinned));
    }
}

/// 退出游戏：先校验 starttime 防 TID 复用误杀它进程，再清除自己打过的线程属性与亲和
pub fn clear_threads() {
    let props = std::mem::take(&mut st().hm.prop_tids);
    for (name, tid, stime) in props.iter() {
        if *stime != 0 && tid_starttime(*tid) != Some(*stime) {
            continue;
        }
        wrp(&node(name), &format!("{} 0", tid));
    }
    let all = mask_of_cpus(&(0..64u32).filter(|c| st().pol.iter().any(|p| p.cpus.contains(c))).collect::<Vec<_>>());
    for (tid, stime) in std::mem::take(&mut st().hm.aff_tids) {
        if stime != 0 && tid_starttime(tid) != Some(stime) {
            continue;
        }
        set_affinity(tid, all);
    }
    st().hm.seen.clear();
    st().hm.seen_pid = -1;
    st().hm.threads_pinned = 0;
}

/// 前台游戏主进程 pid（优先 adj=0，与 fg::top_pid 口径一致）
pub fn find_pid(pkg: &str) -> i64 {
    st().fg
        .cands
        .iter()
        .find(|(_, p, a)| p == pkg && *a == 0)
        .or_else(|| st().fg.cands.iter().find(|(_, p, _)| p == pkg))
        .map(|(pid, _, _)| *pid)
        .unwrap_or(-1)
}
