// ============================================================================
//  corealloc.rs —— 核心分配双引擎（静态规则 + 动态 Top-N + 轻量化 Auto 负载分配）
//
//  吸收 GitHub 主流 Android 核心分配项目精华并针对一加 15（SM8850 / hmbird_II）深度适配：
//    1. 三层统一能力（corealloc.conf 热重载 + WebUI 增删编辑）：
//       - 层 1（AppOptR 范式）：包级兜底 `pkg=<target>` + 线程级通配 `pkg{pat|pat2}=<target>`，
//         支持语义核名（prime/hp-core、prime1/2、perf/p-core、mid、low/e-core、bg、all）与数字范围；
//       - 层 2（thread-opt 范式）：`pkg{top1:prefix}=<target>` / `pkg{top2:prefix}=<t1>|<t2>`，
//         实时统计匿名重线程（如 Thread-xxxx）CPU 占用，自动隔离最重 1/2 条至独立大核；
//       - 层 3（QixiaThreads 范式）：`pkg=auto` / `pkg=auto(5:low|25:perf|60:prime)`，
//         6s 时间加权滑窗 + 容量归一化 + 自身负载扣除 + 连续 2 轮确认 + 8s 迁移驻留防抖；
//    2. 双后端内核协同（核对一加 15 hmbird_II.c 硬约束）：
//       - 非风驰（WALT/EAS）：隔离 /dev/cpuset/feathertune/<mask>（可选）+ sched_setaffinity 双写，
//         读前 sched_getaffinity 短路零开销，过滤 core_ctl_isolated 停放核防绑死；
//       - 风驰生效期（hmbird::live()）：默认 game_mode=official 自动让渡（绝不拆解官方绑核）；
//         用户显式覆盖时单核走 prefer_cpu+affinity、多核走 prefer_cluster，杜绝 SCX 扩掩码失效；
//    3. 零 eBPF 晚改名补偿 + Fail-Closed 双基线租约：
//       - 切前台后在 0s / 1.5s / 5s 增量补扫捕获 prctl(PR_SET_NAME) 晚改名线程；
//       - 严禁触碰 SCHED_FIFO/RR/DEADLINE 实时线程；
//       - 首次修改前将 (pid, tid, starttime, orig_aff, orig_cpuset) 写入 .corealloc.journal，
//         切出/停用/还原/SIGKILL 崩溃恢复均精准迁回原 Android cpuset 并清理空目录。
// ============================================================================
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::time::{Duration, Instant};

use crate::state::st;
use crate::topo;
use crate::util::*;

const CA_JOURNAL_HEADER: &str = "#feather-corealloc-journal v1";
const CA_CPUSET_NAME: &str = "feathertune";
const MAX_CA_RULES: usize = 256;
const MAX_SCAN_TIDS: usize = 256;
const MAX_LEASES: usize = 512;
const ACTIVITY_WINDOW_S: f64 = 6.0;
const PEAK_HALF_LIFE_S: f64 = 2.0;
const DWELL_MS: u64 = 8_000;
const SC_CLK_TCK: CInt = 2;

const SCHED_FIFO: u32 = 1;
const SCHED_RR: u32 = 2;
const SCHED_DEADLINE: u32 = 6;

#[cfg(target_arch = "aarch64")]
const SYS_SCHED_GETATTR: isize = 275;
#[cfg(target_arch = "x86_64")]
const SYS_SCHED_GETATTR: isize = 315;
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
const SYS_SCHED_GETATTR: isize = 275;

extern "C" {
    fn syscall(num: isize, ...) -> isize;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SchedAttr {
    size: u32,
    sched_policy: u32,
    sched_flags: u64,
    sched_nice: i32,
    sched_priority: u32,
    sched_runtime: u64,
    sched_deadline: u64,
    sched_period: u64,
    sched_util_min: u32,
    sched_util_max: u32,
}

fn is_rt_or_dl_tid(tid: i64) -> bool {
    if tid <= 0 || st().p.proc_ != "/proc" {
        return false;
    }
    let mut attr = SchedAttr { size: std::mem::size_of::<SchedAttr>() as u32, ..Default::default() };
    let rc = unsafe { syscall(SYS_SCHED_GETATTR, tid as CInt, &mut attr as *mut SchedAttr, attr.size, 0u32) };
    if rc != 0 {
        return false;
    }
    matches!(attr.sched_policy, SCHED_FIFO | SCHED_RR | SCHED_DEADLINE)
}

fn clk_tck() -> f64 {
    let v = unsafe { sysconf(SC_CLK_TCK) };
    if v > 0 && v <= 10_000 { v as f64 } else { 100.0 }
}

// ------------------------------------------------------------ 规则模型与解析 ----
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreRuleKind {
    PkgStatic { target: String },
    PkgAuto { tiers: Vec<(u8, String)> },
    ThreadGlob { pattern: String, target: String },
    Top1 { prefix: String, target: String },
    Top2 { prefix: String, target1: String, target2: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreRule {
    pub pkg: String,
    pub kind: CoreRuleKind,
    pub raw: String,
}

#[derive(Clone, Debug)]
struct Lease {
    pid: i64,
    tid: i64,
    starttime: u64,
    orig_aff: u64,
    orig_cpuset: String, // e.g. "/top-app", "" if cpuset wasn't moved
    cur_mask: u64,
    cur_cpuset_dir: String, // e.g. "0-5" under /dev/cpuset/feathertune/
    hm_prop: Option<(&'static str, String)>,
}

#[derive(Clone, Debug, Default)]
struct ActivityWin {
    samples: VecDeque<(f64, f64)>, // (norm_pct 0..100, dt_s)
    quiet: u8,
}

impl ActivityWin {
    fn observe(&mut self, pct: f64, dt_s: f64) {
        if !pct.is_finite() || !dt_s.is_finite() || !(0.1..=15.0).contains(&dt_s) {
            return;
        }
        let p = pct.clamp(0.0, 100.0);
        if p < 1.0 {
            self.quiet = self.quiet.saturating_add(1);
        } else {
            self.quiet = 0;
        }
        self.samples.push_back((p, dt_s));
        let mut excess = self.samples.iter().map(|v| v.1).sum::<f64>() - ACTIVITY_WINDOW_S;
        while excess > 0.0 {
            let Some((_, dur)) = self.samples.front_mut() else { break };
            if *dur > excess {
                *dur -= excess;
                break;
            }
            excess -= *dur;
            self.samples.pop_front();
        }
    }

    fn avg_pct(&self) -> f64 {
        let dur: f64 = self.samples.iter().map(|v| v.1).sum();
        if dur > 0.0 {
            self.samples.iter().map(|v| v.0 * v.1).sum::<f64>() / dur
        } else {
            0.0
        }
    }

    fn peak_pct(&self) -> f64 {
        let mut age = 0.0;
        let mut peak = 0.0f64;
        for &(p, dt) in self.samples.iter().rev() {
            let mid = age + dt * 0.5;
            let decay = 2.0_f64.powf(-mid / PEAK_HALF_LIFE_S);
            peak = peak.max(p * decay);
            age += dt;
        }
        peak
    }
}

#[derive(Clone, Debug, Default)]
struct PlacementTrack {
    candidate: u64,
    rounds: u8,
    last_migrate_ms: u64,
}

impl PlacementTrack {
    fn choose(&mut self, now_ms: u64, current: u64, desired: u64, schedulable: u64, urgent_upgrade: bool) -> u64 {
        let desired = desired & schedulable;
        if desired == 0 {
            return current;
        }
        // 当前核心池包含离线/停放核：刻不容缓立即迁移，不等驻留期
        if current != 0 && (current & !schedulable) != 0 {
            self.candidate = desired;
            self.rounds = 0;
            self.last_migrate_ms = now_ms;
            return desired;
        }
        // 新接管线程直接落地
        if current == 0 {
            self.candidate = desired;
            self.rounds = 0;
            self.last_migrate_ms = now_ms;
            return desired;
        }
        if desired == current {
            self.candidate = desired;
            self.rounds = 0;
            return current;
        }
        self.rounds = if self.candidate == desired {
            self.rounds.saturating_add(1)
        } else {
            1
        };
        self.candidate = desired;
        // 至少连续 2 轮确认，防单拍抖动
        if self.rounds < 2 {
            return current;
        }
        // 非紧急升级须满足 8s 迁移驻留期，保护 L1/L2 热缓存
        if !urgent_upgrade && self.last_migrate_ms != 0 && now_ms.saturating_sub(self.last_migrate_ms) < DWELL_MS {
            return current;
        }
        self.rounds = 0;
        self.last_migrate_ms = now_ms;
        desired
    }
}

#[derive(Clone, Copy, Default)]
struct TidTickPrev {
    ticks: u64,
    ts_ms: u64,
}

#[derive(Clone, Copy, Default)]
struct CpuStatPrev {
    busy: u64,
    total: u64,
}

pub struct CoreAllocState {
    pub rules: Vec<CoreRule>,
    pub mtime: Option<(i64, i64)>,

    pub active_pkg: String,
    pub active_pid: i64,
    pub mode_label: String, // "off" | "idle" | "yield_hmbird" | "static" | "dynamic" | "auto"
    pub backend: String,    // "cpuset+affinity" | "affinity" | "hmbird" | "none"
    pub parked_mask: u64,
    pub schedulable_mask: u64,
    pub cpuset_ready: bool,
    pub root_mems: String,

    proc_orig_cpuset: String,
    leases: HashMap<i64, Lease>,
    prev_tid: HashMap<i64, TidTickPrev>,
    activity: HashMap<i64, ActivityWin>,
    placement: HashMap<i64, PlacementTrack>,
    prev_cpu: [Option<CpuStatPrev>; 64],
    last_cpu_loads: [Option<f64>; 64],
    fd_lru: FdLru,

    delayed_scans: Vec<Instant>,
    next_due: Option<Instant>,
    journal_dirty: bool,
}

impl Default for CoreAllocState {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            mtime: None,
            active_pkg: String::new(),
            active_pid: 0,
            mode_label: String::new(),
            backend: String::new(),
            parked_mask: 0,
            schedulable_mask: 0,
            cpuset_ready: false,
            root_mems: String::new(),
            proc_orig_cpuset: String::new(),
            leases: HashMap::new(),
            prev_tid: HashMap::new(),
            activity: HashMap::new(),
            placement: HashMap::new(),
            prev_cpu: [None; 64],
            last_cpu_loads: [None; 64],
            fd_lru: FdLru::new(520),
            delayed_scans: Vec::new(),
            next_due: None,
            journal_dirty: false,
        }
    }
}

// ------------------------------------------------------------ 规则校验与解析 ----
fn valid_semantic_token(t: &str) -> bool {
    matches!(
        t,
        "prime" | "hp-core" | "prime1" | "prime2" | "perf" | "p-core" | "mid" | "low" | "e-core" | "bg" | "all" | "all-core"
    )
}

pub fn valid_target_spec(spec: &str) -> bool {
    let s = spec.trim();
    if s.is_empty() || s.len() > 64 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let mut any = false;
    for part in s.split([',', '+']) {
        let p = part.trim();
        if p.is_empty() {
            return false;
        }
        any = true;
        if valid_semantic_token(p) {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            let Ok(lo) = a.parse::<u32>() else { return false };
            let Ok(hi) = b.parse::<u32>() else { return false };
            if lo > hi || hi >= 64 {
                return false;
            }
        } else {
            let Ok(c) = p.parse::<u32>() else { return false };
            if c >= 64 {
                return false;
            }
        }
    }
    any
}

fn parse_auto_spec(val: &str) -> Option<Vec<(u8, String)>> {
    if val == "auto" {
        return Some(Vec::new());
    }
    let inner = val.strip_prefix("auto(")?.strip_suffix(')')?;
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut tiers = Vec::new();
    for seg in inner.split('|') {
        let (pct_s, tgt) = seg.split_once(':')?;
        let pct: u8 = pct_s.trim().parse().ok()?;
        let tgt = tgt.trim();
        if !(1..=100).contains(&pct) || !valid_target_spec(tgt) {
            return None;
        }
        tiers.push((pct, tgt.to_string()));
    }
    if tiers.is_empty() || tiers.len() > 8 {
        return None;
    }
    tiers.sort_by_key(|(p, _)| *p);
    tiers.dedup_by_key(|(p, _)| *p);
    Some(tiers)
}

fn valid_pattern(pat: &str) -> bool {
    !pat.is_empty()
        && pat.len() <= 64
        && !pat.chars().any(|c| c.is_control() || c == '{' || c == '}' || c == '=' || c == '#')
}

pub fn parse_rule_line(raw_line: &str) -> Option<CoreRule> {
    let line = raw_line.split('#').next().unwrap_or("").trim();
    if line.is_empty() || line.len() > 220 {
        return None;
    }
    let (lhs_raw, rhs_raw) = line.split_once('=')?;
    let lhs = lhs_raw.trim();
    let rhs = rhs_raw.trim();
    if lhs.is_empty() || rhs.is_empty() {
        return None;
    }

    if let Some(ob) = lhs.find('{') {
        let pkg = lhs[..ob].trim();
        let rest = lhs[ob + 1..].strip_suffix('}')?.trim();
        if (pkg != "*" && !pkg_ok(pkg)) || !valid_pattern(rest) {
            return None;
        }
        if let Some(prefix) = rest.strip_prefix("top1:") {
            let prefix = prefix.trim();
            if !valid_pattern(prefix) || !valid_target_spec(rhs) {
                return None;
            }
            let raw = format!("{}{{top1:{}}}={}", pkg, prefix, rhs);
            return Some(CoreRule {
                pkg: pkg.to_string(),
                kind: CoreRuleKind::Top1 { prefix: prefix.to_string(), target: rhs.to_string() },
                raw,
            });
        }
        if let Some(prefix) = rest.strip_prefix("top2:") {
            let prefix = prefix.trim();
            if !valid_pattern(prefix) {
                return None;
            }
            let (t1, t2) = match rhs.split_once('|') {
                Some((a, b)) => (a.trim(), b.trim()),
                None => (rhs, rhs),
            };
            if !valid_target_spec(t1) || !valid_target_spec(t2) {
                return None;
            }
            let raw = if t1 == t2 {
                format!("{}{{top2:{}}}={}", pkg, prefix, t1)
            } else {
                format!("{}{{top2:{}}}={}|{}", pkg, prefix, t1, t2)
            };
            return Some(CoreRule {
                pkg: pkg.to_string(),
                kind: CoreRuleKind::Top2 {
                    prefix: prefix.to_string(),
                    target1: t1.to_string(),
                    target2: t2.to_string(),
                },
                raw,
            });
        }
        if !valid_target_spec(rhs) {
            return None;
        }
        let raw = format!("{}{{{}}}={}", pkg, rest, rhs);
        return Some(CoreRule {
            pkg: pkg.to_string(),
            kind: CoreRuleKind::ThreadGlob { pattern: rest.to_string(), target: rhs.to_string() },
            raw,
        });
    }

    // 包级规则（不允许 * 包级兜底误伤全部系统进程；全局通配仅允许线程级 `*{pat}=target`）
    if !pkg_ok(lhs) {
        return None;
    }
    if let Some(tiers) = parse_auto_spec(rhs) {
        let raw = if tiers.is_empty() {
            format!("{}=auto", lhs)
        } else {
            let ts: Vec<String> = tiers.iter().map(|(p, t)| format!("{}:{}", p, t)).collect();
            format!("{}=auto({})", lhs, ts.join("|"))
        };
        return Some(CoreRule {
            pkg: lhs.to_string(),
            kind: CoreRuleKind::PkgAuto { tiers },
            raw,
        });
    }
    if !valid_target_spec(rhs) {
        return None;
    }
    let raw = format!("{}={}", lhs, rhs);
    Some(CoreRule {
        pkg: lhs.to_string(),
        kind: CoreRuleKind::PkgStatic { target: rhs.to_string() },
        raw,
    })
}

pub fn load_rules() -> bool {
    let path = st().p.corealloc.clone();
    let mt = Some(mtime(&path));
    if st().ca.mtime == mt {
        return false;
    }
    let was_loaded = st().ca.mtime.is_some();
    st().ca.mtime = mt;
    let mut rules = Vec::new();
    if let Ok(text) = fs::read_to_string(&path) {
        for line in text.lines() {
            if rules.len() >= MAX_CA_RULES {
                break;
            }
            if let Some(r) = parse_rule_line(line) {
                rules.push(r);
            }
        }
    }
    st().ca.rules = rules;
    if was_loaded && st().daemon {
        st().rt.cfg_changed = true;
    }
    true
}

/// 支持 `|` 多分支、`*` 任意长、`?` 单字符的零递归 glob 匹配
pub fn glob_match(pattern: &str, text: &str) -> bool {
    pattern.split('|').any(|alt| {
        let p = alt.trim().as_bytes();
        let s = text.as_bytes();
        let (mut pi, mut si) = (0usize, 0usize);
        let mut star: Option<usize> = None;
        let mut match_si = 0usize;
        while si < s.len() {
            if pi < p.len() && (p[pi] == b'?' || p[pi] == s[si]) {
                pi += 1;
                si += 1;
            } else if pi < p.len() && p[pi] == b'*' {
                star = Some(pi);
                match_si = si;
                pi += 1;
            } else if let Some(st_idx) = star {
                pi = st_idx + 1;
                match_si += 1;
                si = match_si;
            } else {
                return false;
            }
        }
        while pi < p.len() && p[pi] == b'*' {
            pi += 1;
        }
        pi == p.len()
    })
}

fn prefix_match(prefix: &str, comm: &str) -> bool {
    if prefix == "*" {
        return true;
    }
    if prefix.contains('*') || prefix.contains('?') || prefix.contains('|') {
        glob_match(prefix, comm)
    } else {
        comm.starts_with(prefix)
    }
}

/// Auto / Top-N 自动豁免实时敏感音频与系统 IPC 线程（显式静态线程规则仍按用户意图生效）
fn is_auto_exempt_comm(comm: &str) -> bool {
    const EXEMPT: &[&str] = &[
        "AudioTrack", "AudioOut_", "AudioThread", "AudioWorker", "AAudio", "oboe",
        "FMOD", "Wwise", "AkSound", "Binder:", "binder:", "Signal Catcher", "HeapTaskDaemon",
    ];
    EXEMPT.iter().any(|p| comm.starts_with(p))
}

// ------------------------------------------------------------ 拓扑与停核过滤 ----
fn all_topo_mask() -> u64 {
    let mut m = 0u64;
    for p in st().pol.iter() {
        m |= mask_of_cpus(&p.cpus);
    }
    if m == 0 {
        if let Some(s) = rdline(&format!("{}/present", st().p.cpu)) {
            m = cpulist_mask(&s);
        }
    }
    if m == 0 { 0xff } else { m }
}

fn read_online_and_parked() -> (u64, u64) {
    let topo_m = all_topo_mask();
    let online = rdline(&format!("{}/online", st().p.cpu))
        .map(|s| cpulist_mask(&s))
        .filter(|&m| m != 0)
        .unwrap_or(topo_m);
    let parked = rdline(&format!("{}/core_ctl_isolated", st().p.cpu))
        .map(|s| cpulist_mask(&s))
        .unwrap_or(0);
    let sched = online & !parked;
    (if sched != 0 { sched } else { online }, parked)
}

fn resolve_token_raw(tok: &str) -> u64 {
    let mapped = match tok {
        "hp-core" => "prime",
        "p-core" => "perf",
        "e-core" => "low",
        "all-core" => "all",
        other => other,
    };
    if let Some(hex) = topo::target_mask(mapped) {
        return parse_hex(&hex);
    }
    cpulist_mask(tok)
}

/// 解析目标规格并结合可调度掩码（online & !core_ctl_isolated）安全收敛，绝不返回 0 或把线程绑进停放核
pub fn resolve_target_mask(spec: &str, schedulable: u64) -> u64 {
    let mut raw = 0u64;
    for part in spec.split([',', '+']) {
        let p = part.trim();
        if !p.is_empty() {
            raw |= resolve_token_raw(p);
        }
    }
    let filtered = raw & schedulable;
    if filtered != 0 {
        return filtered;
    }
    // 目标核恰好全部被 core_ctl 停放或离线：按同簇 -> perf -> 全部可调度核逐级安全放宽
    for p in st().pol.iter() {
        let cm = mask_of_cpus(&p.cpus);
        if (cm & raw) != 0 && (cm & schedulable) != 0 {
            return cm & schedulable;
        }
    }
    let perf_m = mask_of_cpus(&topo::perf_cpus()) & schedulable;
    if perf_m != 0 {
        return perf_m;
    }
    schedulable
}

fn cluster_bit_of(mask: u64) -> u32 {
    let mut bit = 0u32;
    for (i, p) in st().pol.iter().enumerate() {
        if (mask_of_cpus(&p.cpus) & mask) != 0 {
            bit |= 1 << i;
        }
    }
    bit.max(1)
}

// ------------------------------------------------------------ 隔离 cpuset 与租约 ----
fn cpuset_root() -> String {
    format!("{}/{}", st().p.cpuset, CA_CPUSET_NAME)
}

fn cpuset_node_name() -> String {
    st().p.cset_node.clone()
}

fn mems_node_name() -> &'static str {
    if st().p.cset_node == "cpus" { "mems" } else { "cpuset.mems" }
}

fn ensure_cpuset_base() -> bool {
    if st().ca.cpuset_ready {
        return true;
    }
    let root = st().p.cpuset.clone();
    if !is_dir(&root) {
        return false;
    }
    let mems = rdline(&format!("{}/{}", root, mems_node_name()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0".into());
    st().ca.root_mems = mems.clone();
    let base = cpuset_root();
    if fs::create_dir_all(&base).is_err() {
        return false;
    }
    let all_str = mask_to_cpulist(all_topo_mask());
    let ok_c = write_or_create_node(&format!("{}/{}", base, cpuset_node_name()), &all_str);
    let ok_m = write_or_create_node(&format!("{}/{}", base, mems_node_name()), &mems);
    st().ca.cpuset_ready = ok_c && ok_m;
    st().ca.cpuset_ready
}

fn write_or_create_node(path: &str, val: &str) -> bool {
    if wrp(path, val) {
        return true;
    }
    // 测试假 cgroup 目录中 mkdir 后 cpus/mems 文件尚未存在时创建（真实 cgroupfs 由内核自动生成）
    if st().p.cpuset != "/dev/cpuset" && st().p.cpuset != "/sys/fs/cgroup" {
        return fs::write(path, format!("{}\n", val)).is_ok();
    }
    false
}

fn ensure_cpuset_subdir(mask: u64) -> Option<String> {
    if !ensure_cpuset_base() {
        return None;
    }
    let range = mask_to_cpulist(mask);
    if range.is_empty() {
        return None;
    }
    let dir = format!("{}/{}", cpuset_root(), range);
    if fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let mems = st().ca.root_mems.clone();
    let ok_c = write_or_create_node(&format!("{}/{}", dir, cpuset_node_name()), &range);
    let ok_m = write_or_create_node(&format!("{}/{}", dir, mems_node_name()), &mems);
    if ok_c && ok_m {
        Some(range)
    } else {
        None
    }
}

fn write_tid_to_cpuset_dir(dir: &str, tid: i64) -> bool {
    let tasks = format!("{}/tasks", dir);
    let procs = format!("{}/cgroup.procs", dir);
    let is_fake = st().p.cpuset != "/dev/cpuset" && st().p.cpuset != "/sys/fs/cgroup";
    if is_fake {
        return fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&tasks)
            .and_then(|mut f| writeln!(f, "{}", tid))
            .is_ok();
    }
    if exists(&tasks) {
        return fs::OpenOptions::new()
            .append(true)
            .open(&tasks)
            .and_then(|mut f| writeln!(f, "{}", tid))
            .is_ok();
    }
    if exists(&procs) {
        return fs::OpenOptions::new()
            .append(true)
            .open(&procs)
            .and_then(|mut f| writeln!(f, "{}", tid))
            .is_ok();
    }
    false
}

fn is_owned_cpuset_path(rel: &str) -> bool {
    let prefix = format!("/{}", CA_CPUSET_NAME);
    rel == prefix || rel.starts_with(&format!("{}/", prefix))
}

fn valid_cpuset_rel(rel: &str) -> bool {
    rel.starts_with('/') && !rel.contains("..") && !rel.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// 防止将子线程继承的自建 `/feathertune/...` 误当成原始恢复基线
fn normalize_orig_cpuset(raw: Option<&str>, proc_fallback: &str, topapp_exists: bool) -> String {
    if let Some(r) = raw.map(str::trim).filter(|s| valid_cpuset_rel(s)) {
        if !is_owned_cpuset_path(r) {
            return r.to_string();
        }
    }
    if !proc_fallback.is_empty() && valid_cpuset_rel(proc_fallback) && !is_owned_cpuset_path(proc_fallback) {
        return proc_fallback.to_string();
    }
    if topapp_exists {
        "/top-app".into()
    } else {
        "/".into()
    }
}

fn read_tid_cpuset(pid: i64, tid: i64) -> Option<String> {
    rdline(&format!("{}/{}/task/{}/cpuset", st().p.proc_, pid, tid))
        .or_else(|| rdline(&format!("{}/{}/cpuset", st().p.proc_, tid)))
}

fn cleanup_empty_cpuset_dirs() {
    let base = cpuset_root();
    if !is_dir(&base) {
        return;
    }
    if let Ok(rd) = fs::read_dir(&base) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if st().p.cpuset != "/dev/cpuset" && st().p.cpuset != "/sys/fs/cgroup" {
                    // 假测试目录包含合成文件，空 tasks 或全部还原时可直接清子目录
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_dir(&p);
                }
            }
        }
    }
    if st().p.cpuset != "/dev/cpuset" && st().p.cpuset != "/sys/fs/cgroup" {
        let _ = fs::remove_dir_all(&base);
    } else {
        let _ = fs::remove_dir(&base);
    }
    st().ca.cpuset_ready = false;
}

// ------------------------------------------------------------ 双基线持久化日志 ----
fn journal_path() -> String {
    format!("{}/.corealloc.journal", st().p.data)
}

fn persist_journal() -> bool {
    let p = journal_path();
    if st().ca.leases.is_empty() {
        let _ = fs::remove_file(&p);
        st().ca.journal_dirty = false;
        return true;
    }
    let mut s = format!("{} boot={}\n", CA_JOURNAL_HEADER, boot_id());
    for l in st().ca.leases.values() {
        let cs = if l.orig_cpuset.is_empty() { "-" } else { l.orig_cpuset.as_str() };
        s.push_str(&format!("{}\t{}\t{}\t{:x}\t{}\n", l.pid, l.tid, l.starttime, l.orig_aff, cs));
    }
    let ok = write_atomic(&p, s.as_bytes(), false);
    if ok {
        st().ca.journal_dirty = false;
    }
    ok
}

fn tid_stat_info(pid: i64, tid: i64) -> Option<(u64, u64, usize)> {
    let p1 = format!("{}/{}/task/{}/stat", st().p.proc_, pid, tid);
    let txt = if st().p.proc_ != "/proc" && !exists(&p1) {
        st().ca.fd_lru.invalidate_contains(&format!("/task/{}/", tid));
        let p2 = format!("{}/{}/stat", st().p.proc_, tid);
        if !exists(&p2) {
            return None;
        }
        st().ca.fd_lru.read_line(&p2, 1024)?
    } else {
        st().ca.fd_lru.read_line(&p1, 1024).or_else(|| {
            let p2 = format!("{}/{}/stat", st().p.proc_, tid);
            st().ca.fd_lru.read_line(&p2, 1024)
        })?
    };
    let (_, rest) = txt.rsplit_once(')')?;
    let mut it = rest.split_whitespace();
    // 紧随 ')' 之后第 0 项是 state(field 3)，utime=11(f14), stime=12(f15), starttime=19(f22), processor=36(f39)
    let utime: u64 = it.nth(11)?.parse().ok()?;
    let stime: u64 = it.next()?.parse().ok()?;
    let starttime: u64 = it.nth(6)?.parse().ok()?;
    let processor: usize = it.nth(16).and_then(|v| v.parse().ok()).unwrap_or(0);
    Some((starttime, utime.saturating_add(stime), processor.min(63)))
}

fn tid_starttime(pid: i64, tid: i64) -> Option<u64> {
    tid_stat_info(pid, tid).map(|(st, _, _)| st)
}

fn restore_single_lease(l: &Lease) -> bool {
    // 校验 starttime 防止 TID 复用误伤无关进程；已退出的线程视为无需还原
    let cur_st = tid_starttime(l.pid, l.tid);
    let alive = match cur_st {
        Some(s) => l.starttime == 0 || s == l.starttime,
        None => false,
    };
    if !alive {
        return true;
    }
    let mut ok = true;
    if let Some((prop, _)) = l.hm_prop {
        let _ = wrp(&format!("{}/{}", st().p.hm, prop), &format!("{} 0", l.tid));
    }
    if !l.orig_cpuset.is_empty() && !is_owned_cpuset_path(&l.orig_cpuset) && valid_cpuset_rel(&l.orig_cpuset) {
        let target_dir = if l.orig_cpuset == "/" {
            st().p.cpuset.clone()
        } else {
            format!("{}{}", st().p.cpuset, l.orig_cpuset)
        };
        if is_dir(&target_dir) && !write_tid_to_cpuset_dir(&target_dir, l.tid) {
            ok = false;
        }
    }
    let aff = if l.orig_aff != 0 { l.orig_aff } else { all_topo_mask() };
    if st().p.proc_ == "/proc" && !set_affinity(l.tid, aff) {
        // 若刚好退出则不再报错
        if tid_starttime(l.pid, l.tid) == Some(l.starttime) {
            ok = false;
        }
    }
    ok
}

pub fn restore_all() {
    let leases: Vec<Lease> = st().ca.leases.drain().map(|(_, v)| v).collect();
    let mut remain = HashMap::new();
    for l in leases {
        if !restore_single_lease(&l) {
            remain.insert(l.tid, l);
        }
    }
    st().ca.leases = remain;
    st().ca.active_pkg.clear();
    st().ca.active_pid = 0;
    st().ca.proc_orig_cpuset.clear();
    st().ca.prev_tid.clear();
    st().ca.activity.clear();
    st().ca.placement.clear();
    st().ca.delayed_scans.clear();
    st().ca.next_due = None;
    st().ca.fd_lru.close_all();
    crate::tune::sync_skip_gameself_affinity(false);
    st().ca.mode_label = if st().c.enable == 0 || st().c.core_alloc == 0 {
        "off".into()
    } else {
        "idle".into()
    };
    st().ca.backend = "none".into();
    if st().ca.leases.is_empty() {
        cleanup_empty_cpuset_dirs();
    }
    let _ = persist_journal();
}

/// 崩溃 / 卸载离线回放 `.corealloc.journal`
pub fn replay_leftover_journal() -> usize {
    let p = journal_path();
    let Ok(text) = fs::read_to_string(&p) else {
        cleanup_empty_cpuset_dirs();
        return 0;
    };
    let cur_boot = boot_id();
    let header_boot = text.lines().next().and_then(|l| l.split("boot=").nth(1)).unwrap_or("").trim();
    if cur_boot.is_empty() || header_boot != cur_boot {
        let _ = fs::remove_file(&p);
        cleanup_empty_cpuset_dirs();
        return 0;
    }
    let mut restored = 0usize;
    let mut remain_lines = Vec::new();
    for line in text.lines().skip(1) {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 5 {
            continue;
        }
        let (Ok(pid), Ok(tid), Ok(starttime)) = (
            parts[0].parse::<i64>(),
            parts[1].parse::<i64>(),
            parts[2].parse::<u64>(),
        ) else {
            continue;
        };
        let orig_aff = u64::from_str_radix(parts[3], 16).unwrap_or(0);
        let orig_cpuset = if parts[4] == "-" { String::new() } else { parts[4].to_string() };
        let l = Lease {
            pid,
            tid,
            starttime,
            orig_aff,
            orig_cpuset,
            cur_mask: 0,
            cur_cpuset_dir: String::new(),
            hm_prop: None,
        };
        if restore_single_lease(&l) {
            restored += 1;
        } else {
            remain_lines.push(line.to_string());
        }
    }
    if remain_lines.is_empty() {
        let _ = fs::remove_file(&p);
        cleanup_empty_cpuset_dirs();
    } else {
        let mut s = format!("{} boot={}\n", CA_JOURNAL_HEADER, cur_boot);
        for ln in remain_lines {
            s.push_str(&ln);
            s.push('\n');
        }
        let _ = write_atomic(&p, s.as_bytes(), false);
    }
    if restored > 0 {
        logmsg(&format!("corealloc: 崩溃回放已还原 {} 条线程核心租约", restored));
    }
    st().ca.fd_lru.close_all();
    restored
}

// ------------------------------------------------------------ CPU 负载采样与扣除 ----
fn sample_cpu_loads() {
    let stat_p = format!("{}/stat", st().p.proc_);
    let Some(text) = st().ca.fd_lru.read_all(&stat_p, 32 * 1024) else { return };
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("cpu") else { continue };
        let Some((id_s, nums_s)) = rest.split_once(' ') else { continue };
        if id_s.is_empty() {
            continue;
        }
        let Ok(cpu) = id_s.parse::<usize>() else { continue };
        if cpu >= 64 {
            continue;
        }
        let nums: Vec<u64> = nums_s.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if nums.len() < 4 {
            continue;
        }
        let idle = nums[3].saturating_add(nums.get(4).copied().unwrap_or(0));
        let total: u64 = nums.iter().copied().sum();
        let busy = total.saturating_sub(idle);
        if let Some(prev) = st().ca.prev_cpu[cpu] {
            let dt = total.saturating_sub(prev.total);
            let db = busy.saturating_sub(prev.busy);
            if dt > 0 {
                st().ca.last_cpu_loads[cpu] = Some((db as f64 / dt as f64).clamp(0.0, 1.0));
            }
        }
        st().ca.prev_cpu[cpu] = Some(CpuStatPrev { busy, total });
    }
}

/// 扣除已固定在单核上的受管线程自身产生的 CPU 负载，避免追逐自身负载产生乒乓迁移
pub fn subtract_self_loads(mut raw: [Option<f64>; 64], pinned_busy: &[f64; 64]) -> [Option<f64>; 64] {
    for (cpu, &own) in pinned_busy.iter().enumerate() {
        if own <= 0.0 || !own.is_finite() {
            continue;
        }
        if let Some(load) = raw[cpu] {
            raw[cpu] = Some((load - own).max(0.0));
        }
    }
    raw
}

fn cpu_capacity_ratio(cpu: usize) -> f64 {
    let mut max_cap = 0i64;
    let mut my_cap = 0i64;
    for p in st().pol.iter() {
        let c = if p.capacity > 0 { p.capacity } else { p.max };
        if c > max_cap {
            max_cap = c;
        }
        if p.cpus.contains(&(cpu as u32)) {
            my_cap = c;
        }
    }
    if max_cap > 0 && my_cap > 0 {
        (my_cap as f64 / max_cap as f64).clamp(0.25, 1.0)
    } else {
        1.0
    }
}

/// 在给定候选核掩码内选择外部负载最低的单核（用于 Top1/Top2 或单核分离）
fn pick_least_loaded_cpu(mask: u64, ext_loads: &[Option<f64>; 64], exclude: u64) -> u64 {
    let cand = if (mask & !exclude) != 0 { mask & !exclude } else { mask };
    let mut best_cpu = None;
    let mut best_load = f64::INFINITY;
    for (c, &slot) in ext_loads.iter().enumerate() {
        if (cand & (1u64 << c)) == 0 {
            continue;
        }
        let l = slot.unwrap_or(0.0);
        if l < best_load {
            best_load = l;
            best_cpu = Some(c);
        }
    }
    best_cpu.map(|c| 1u64 << c).unwrap_or(cand)
}

// ------------------------------------------------------------ 单线程施加与还原 ----
fn apply_lease_for_tid(pid: i64, tid: i64, starttime: u64, desired_mask: u64, hmbird_live: bool) -> bool {
    if desired_mask == 0 || is_rt_or_dl_tid(tid) {
        return false;
    }
    let use_cpuset = !hmbird_live && st().c.core_alloc_cpuset != 0;
    let cur_lease = st().ca.leases.get(&tid).cloned();

    // 若尚未建租约：先采双基线并 Fail-Closed 持久化
    let mut lease = match cur_lease {
        Some(l) if l.starttime == starttime => l,
        _ => {
            if st().ca.leases.len() >= MAX_LEASES {
                return false;
            }
            let orig_aff = if st().p.proc_ == "/proc" {
                get_affinity(tid).unwrap_or_else(all_topo_mask)
            } else {
                all_topo_mask()
            };
            let topapp_exists = is_dir(&format!("{}/top-app", st().p.cpuset));
            let orig_cpuset = if use_cpuset {
                let raw_cs = read_tid_cpuset(pid, tid);
                normalize_orig_cpuset(raw_cs.as_deref(), &st().ca.proc_orig_cpuset, topapp_exists)
            } else {
                String::new()
            };
            let new_lease = Lease {
                pid,
                tid,
                starttime,
                orig_aff,
                orig_cpuset,
                cur_mask: 0,
                cur_cpuset_dir: String::new(),
                hm_prop: None,
            };
            st().ca.leases.insert(tid, new_lease.clone());
            if !persist_journal() {
                st().ca.leases.remove(&tid);
                return false;
            }
            new_lease
        }
    };

    if hmbird_live {
        if lease.cur_mask == desired_mask && lease.hm_prop.is_some() {
            return true;
        }
        // 清理旧 hmbird 属性再写新属性
        if let Some((old_p, _)) = lease.hm_prop {
            let _ = wrp(&format!("{}/{}", st().p.hm, old_p), &format!("{} 0", tid));
        }
        if desired_mask.count_ones() == 1 {
            let val = format!("0x{:x}", desired_mask);
            let _ = wrp(&format!("{}/prefer_cpu", st().p.hm), &format!("{} {}", tid, val));
            if st().p.proc_ == "/proc" {
                let _ = set_affinity(tid, desired_mask);
            }
            lease.hm_prop = Some(("prefer_cpu", val));
        } else {
            let val = format!("0x{:x}", cluster_bit_of(desired_mask));
            let _ = wrp(&format!("{}/prefer_cluster", st().p.hm), &format!("{} {}", tid, val));
            lease.hm_prop = Some(("prefer_cluster", val));
        }
        lease.cur_mask = desired_mask;
        st().ca.leases.insert(tid, lease);
        return true;
    }

    // 非风驰（WALT/EAS）：隔离 cpuset + sched_setaffinity 双写 + 读前短路
    // 若用户运行中关闭了隔离 cpuset，先将线程平滑迁回原 Android cpuset 再走纯亲和
    if !use_cpuset && !lease.cur_cpuset_dir.is_empty() {
        if !lease.orig_cpuset.is_empty() && !is_owned_cpuset_path(&lease.orig_cpuset) && valid_cpuset_rel(&lease.orig_cpuset) {
            let target_dir = if lease.orig_cpuset == "/" {
                st().p.cpuset.clone()
            } else {
                format!("{}{}", st().p.cpuset, lease.orig_cpuset)
            };
            if is_dir(&target_dir) {
                let _ = write_tid_to_cpuset_dir(&target_dir, tid);
            }
        }
        lease.cur_cpuset_dir.clear();
    }
    let want_range = if use_cpuset {
        ensure_cpuset_subdir(desired_mask).unwrap_or_default()
    } else {
        String::new()
    };
    let aff_matches = if st().p.proc_ == "/proc" {
        get_affinity(tid) == Some(desired_mask)
    } else {
        lease.cur_mask == desired_mask
    };
    let cs_matches = !use_cpuset || want_range.is_empty() || lease.cur_cpuset_dir == want_range;
    if aff_matches && cs_matches {
        lease.cur_mask = desired_mask;
        st().ca.leases.insert(tid, lease);
        return true;
    }
    if use_cpuset && !want_range.is_empty() {
        let dir = format!("{}/{}", cpuset_root(), want_range);
        if write_tid_to_cpuset_dir(&dir, tid) {
            lease.cur_cpuset_dir = want_range;
        }
    }
    if st().p.proc_ == "/proc" {
        let _ = set_affinity(tid, desired_mask);
    }
    lease.cur_mask = desired_mask;
    st().ca.leases.insert(tid, lease);
    true
}

// ------------------------------------------------------------ 主控制入口 ----
pub fn has_explicit_pkg_rule(pkg: &str) -> bool {
    !pkg.is_empty() && st().ca.rules.iter().any(|r| r.pkg == pkg)
}

pub fn on_app_switch(now: Instant, pid: i64, pkg: &str) {
    if st().c.enable == 0 || st().c.core_alloc == 0 {
        return;
    }
    if pid != st().ca.active_pid || pkg != st().ca.active_pkg {
        // 切走旧应用：立即释放旧进程租约，将其迁回原 Android cpuset 并恢复亲和
        if !st().ca.leases.is_empty() {
            restore_all();
        }
        st().ca.active_pkg = pkg.to_string();
        st().ca.active_pid = pid;
        st().ca.proc_orig_cpuset.clear();
        st().ca.prev_tid.clear();
        st().ca.activity.clear();
        st().ca.placement.clear();
        st().ca.fd_lru.close_all();
        // 0s / 1.5s / 5s 三次增量补扫，无 eBPF 捕获 prctl(PR_SET_NAME) 晚改名线程
        st().ca.delayed_scans = vec![
            now,
            now + Duration::from_millis(1500),
            now + Duration::from_millis(5000),
        ];
        st().ca.next_due = Some(now);
    }
}

pub fn next_wake(now: Instant) -> Option<Instant> {
    if st().c.enable == 0 || st().c.core_alloc == 0 || st().rt.sched_paused || !st().rt.screen {
        return None;
    }
    let d1 = st().ca.next_due;
    let d2 = st().ca.delayed_scans.iter().min().copied();
    match (d1, d2) {
        (Some(a), Some(b)) => Some(a.min(b).max(now)),
        (Some(a), None) | (None, Some(a)) => Some(a.max(now)),
        (None, None) => None,
    }
}

pub fn tick(now: Instant) {
    load_rules();
    if st().c.enable == 0 || st().c.core_alloc == 0 || st().rt.sched_paused || !st().rt.screen || st().rt.cur == "off" || st().rt.cur == "sleep" {
        if !st().ca.leases.is_empty() || !st().ca.active_pkg.is_empty() {
            restore_all();
        }
        crate::tune::sync_skip_gameself_affinity(false);
        st().ca.mode_label = if st().c.enable == 0 || st().c.core_alloc == 0 { "off".into() } else { "idle".into() };
        st().ca.next_due = None;
        return;
    }

    st().ca.delayed_scans.retain(|&t| t > now);
    let pkg = st().rt.last_fg.clone();
    if pkg.is_empty() {
        if !st().ca.leases.is_empty() {
            restore_all();
        }
        crate::tune::sync_skip_gameself_affinity(false);
        st().ca.mode_label = "idle".into();
        st().ca.next_due = None;
        return;
    }

    let explicit = has_explicit_pkg_rule(&pkg);
    let in_game_official = st().rt.cur == "game" && st().c.game_mode == "official";
    let hm_live = crate::hmbird::live();
    // 风驰 official 默认让渡：仅用户为该游戏显式配置了独立规则，或关闭了自动让渡时才接管
    if in_game_official && st().c.core_alloc_game_yield != 0 && !explicit {
        if !st().ca.leases.is_empty() {
            restore_all();
        }
        crate::tune::sync_skip_gameself_affinity(false);
        st().ca.mode_label = "yield_hmbird".into();
        st().ca.backend = "none".into();
        st().ca.next_due = None;
        return;
    }

    // 收集与当前应用匹配的规则（包精确规则 + `*` 全局线程规则）
    let mut pkg_static: Option<String> = None;
    let mut pkg_auto: Option<Vec<(u8, String)>> = None;
    let mut glob_rules: Vec<(String, String, bool)> = Vec::new(); // (pattern, target, is_pkg_specific)
    let mut top1_rules: Vec<(String, String)> = Vec::new();
    let mut top2_rules: Vec<(String, String, String)> = Vec::new();

    for r in st().ca.rules.iter() {
        if r.pkg != pkg && r.pkg != "*" {
            continue;
        }
        let specific = r.pkg == pkg;
        match &r.kind {
            CoreRuleKind::PkgStatic { target } if specific => pkg_static = Some(target.clone()),
            CoreRuleKind::PkgAuto { tiers } if specific => pkg_auto = Some(tiers.clone()),
            CoreRuleKind::ThreadGlob { pattern, target } => glob_rules.push((pattern.clone(), target.clone(), specific)),
            CoreRuleKind::Top1 { prefix, target } => top1_rules.push((prefix.clone(), target.clone())),
            CoreRuleKind::Top2 { prefix, target1, target2 } => top2_rules.push((prefix.clone(), target1.clone(), target2.clone())),
            _ => {}
        }
    }

    let has_any = pkg_static.is_some()
        || pkg_auto.is_some()
        || !glob_rules.is_empty()
        || !top1_rules.is_empty()
        || !top2_rules.is_empty();
    if !has_any {
        if !st().ca.leases.is_empty() {
            restore_all();
        }
        crate::tune::sync_skip_gameself_affinity(false);
        st().ca.mode_label = "idle".into();
        st().ca.backend = "none".into();
        st().ca.next_due = None;
        return;
    }

    let pid = {
        let top = crate::fg::top_pid();
        if top > 0 && crate::hmbird::find_pid(&pkg) == top {
            top
        } else {
            let p = crate::hmbird::find_pid(&pkg);
            if p > 0 { p } else { top }
        }
    };
    if pid <= 0 {
        st().ca.next_due = Some(now + Duration::from_secs(2));
        return;
    }
    if pid != st().ca.active_pid || pkg != st().ca.active_pkg {
        on_app_switch(now, pid, &pkg);
    }

    // 记录进程级非自建 cpuset 基线，防止子线程继承 /feathertune/... 污染恢复基线
    if st().ca.proc_orig_cpuset.is_empty() {
        let topapp_exists = is_dir(&format!("{}/top-app", st().p.cpuset));
        let raw = rdline(&format!("{}/{}/cpuset", st().p.proc_, pid));
        st().ca.proc_orig_cpuset = normalize_orig_cpuset(raw.as_deref(), "", topapp_exists);
    }

    let (schedulable, parked) = read_online_and_parked();
    st().ca.schedulable_mask = schedulable;
    st().ca.parked_mask = parked;

    let need_dynamic = pkg_auto.is_some() || !top1_rules.is_empty() || !top2_rules.is_empty();
    let now_m = now_boottime_ms();
    let hz = clk_tck();

    // 读取进程全部活跃线程
    let tdir = format!("{}/{}/task", st().p.proc_, pid);
    let Ok(rd) = fs::read_dir(&tdir) else {
        st().ca.next_due = Some(now + Duration::from_secs(2));
        return;
    };
    let mut tids: Vec<i64> = rd
        .flatten()
        .map(|e| parse_leading_num(&e.file_name().to_string_lossy()))
        .filter(|&t| t > 0)
        .collect();
    tids.sort_unstable();
    tids.truncate(MAX_SCAN_TIDS);
    let live_set: HashSet<i64> = tids.iter().copied().collect();

    // 清理已退出线程的租约与缓存
    let dead_leased: Vec<i64> = st().ca.leases.keys().copied().filter(|t| !live_set.contains(t)).collect();
    for t in dead_leased {
        st().ca.leases.remove(&t);
        st().ca.journal_dirty = true;
    }
    st().ca.prev_tid.retain(|t, _| live_set.contains(t));
    st().ca.activity.retain(|t, _| live_set.contains(t));
    st().ca.placement.retain(|t, _| live_set.contains(t));
    let proc_stat_p = format!("{}/stat", st().p.proc_);
    st().ca.fd_lru.retain_keys(|k| {
        if k == proc_stat_p {
            return true;
        }
        k.rsplit_once("/task/")
            .and_then(|(_, tail)| tail.split('/').next())
            .and_then(|s| s.parse::<i64>().ok())
            .map(|t| live_set.contains(&t))
            .unwrap_or(false)
    });

    // 采集每个线程的 (tid, comm, starttime, norm_pct, avg_pct, peak_pct)
    struct ThreadInfo {
        tid: i64,
        comm: String,
        starttime: u64,
        avg_pct: f64,
        peak_pct: f64,
        dormant: bool,
    }
    let mut infos: Vec<ThreadInfo> = Vec::with_capacity(tids.len());
    let mut pinned_busy = [0.0f64; 64];

    if need_dynamic {
        sample_cpu_loads();
    }

    for tid in tids {
        let comm_p = format!("{}/{}/comm", tdir, tid);
        let Some(comm) = st().ca.fd_lru.read_line(&comm_p, 128) else { continue };
        let Some((starttime, ticks, last_cpu)) = tid_stat_info(pid, tid) else { continue };
        let (mut avg_pct, mut peak_pct, mut dormant) = (0.0, 0.0, false);
        if need_dynamic {
            if let Some(prev) = st().ca.prev_tid.get(&tid).copied() {
                let dt_ms = now_m.saturating_sub(prev.ts_ms);
                if dt_ms >= 200 && ticks >= prev.ticks {
                    let dt_s = dt_ms as f64 / 1000.0;
                    let busy = ((ticks - prev.ticks) as f64 / hz / dt_s).clamp(0.0, 1.0);
                    let norm_pct = (busy * 100.0 * cpu_capacity_ratio(last_cpu)).clamp(0.0, 100.0);
                    let win = st().ca.activity.entry(tid).or_default();
                    win.observe(norm_pct, dt_s);
                    avg_pct = win.avg_pct();
                    peak_pct = win.peak_pct();
                    dormant = win.quiet >= 3;
                    if let Some(lease) = st().ca.leases.get(&tid) {
                        if lease.cur_mask.count_ones() == 1 {
                            let c = lease.cur_mask.trailing_zeros() as usize;
                            if c < 64 {
                                pinned_busy[c] += busy;
                            }
                        }
                    }
                    st().ca.prev_tid.insert(tid, TidTickPrev { ticks, ts_ms: now_m });
                } else if let Some(win) = st().ca.activity.get(&tid) {
                    avg_pct = win.avg_pct();
                    peak_pct = win.peak_pct();
                    dormant = win.quiet >= 3;
                }
            } else {
                st().ca.prev_tid.insert(tid, TidTickPrev { ticks, ts_ms: now_m });
            }
        }
        infos.push(ThreadInfo { tid, comm, starttime, avg_pct, peak_pct, dormant });
    }

    let ext_loads = subtract_self_loads(st().ca.last_cpu_loads, &pinned_busy);

    // 解析动态 Top1 / Top2 目标表
    let mut dynamic_pin: HashMap<i64, u64> = HashMap::new();
    let mut used_single_cpus = 0u64;

    for (prefix, target) in top1_rules.iter() {
        let best = infos
            .iter()
            .filter(|i| !is_auto_exempt_comm(&i.comm) && prefix_match(prefix, &i.comm) && i.avg_pct >= 3.0)
            .max_by(|a, b| a.avg_pct.total_cmp(&b.avg_pct).then_with(|| a.tid.cmp(&b.tid)));
        if let Some(th) = best {
            let mut m = resolve_target_mask(target, schedulable);
            if m.count_ones() > 1 && target.contains("prime") {
                m = pick_least_loaded_cpu(m, &ext_loads, used_single_cpus);
            }
            if m.count_ones() == 1 {
                used_single_cpus |= m;
            }
            let cur = st().ca.leases.get(&th.tid).map(|l| l.cur_mask).unwrap_or(0);
            let chosen = st().ca.placement.entry(th.tid).or_default().choose(now_m, cur, m, schedulable, false);
            dynamic_pin.insert(th.tid, chosen);
        }
    }

    for (prefix, t1, t2) in top2_rules.iter() {
        let mut cands: Vec<&ThreadInfo> = infos
            .iter()
            .filter(|i| !is_auto_exempt_comm(&i.comm) && prefix_match(prefix, &i.comm) && i.avg_pct >= 3.0)
            .collect();
        cands.sort_by(|a, b| b.avg_pct.total_cmp(&a.avg_pct).then_with(|| a.tid.cmp(&b.tid)));
        if let Some(th1) = cands.first() {
            let mut m1 = resolve_target_mask(t1, schedulable);
            if m1.count_ones() > 1 && t1 == t2 {
                m1 = pick_least_loaded_cpu(m1, &ext_loads, used_single_cpus);
            }
            if m1.count_ones() == 1 {
                used_single_cpus |= m1;
            }
            let cur1 = st().ca.leases.get(&th1.tid).map(|l| l.cur_mask).unwrap_or(0);
            let c1 = st().ca.placement.entry(th1.tid).or_default().choose(now_m, cur1, m1, schedulable, false);
            dynamic_pin.insert(th1.tid, c1);
        }
        if let Some(th2) = cands.get(1) {
            let mut m2 = resolve_target_mask(t2, schedulable);
            if m2.count_ones() > 1 && t1 == t2 {
                m2 = pick_least_loaded_cpu(m2, &ext_loads, used_single_cpus);
            }
            if m2.count_ones() == 1 {
                used_single_cpus |= m2;
            }
            let cur2 = st().ca.leases.get(&th2.tid).map(|l| l.cur_mask).unwrap_or(0);
            let c2 = st().ca.placement.entry(th2.tid).or_default().choose(now_m, cur2, m2, schedulable, false);
            dynamic_pin.insert(th2.tid, c2);
        }
    }

    let default_auto_tiers: [(u8, &str); 3] = [(5, "low"), (20, "perf"), (50, "prime")];
    let pkg_fallback_mask = pkg_static.as_deref().map(|s| resolve_target_mask(s, schedulable)).unwrap_or(0);

    let mut desired_tids: HashSet<i64> = HashSet::new();
    for info in infos.iter() {
        // 优先级：1) 显式静态线程规则（包精确优先于 *，多条命中按位 OR 合并）-> 2) 动态 Top1/Top2 -> 3) Auto 负载阶梯 -> 4) 包级静态兜底
        let mut static_m = 0u64;
        let mut hit_pkg_glob = false;
        for (pat, tgt, specific) in glob_rules.iter() {
            if *specific && glob_match(pat, &info.comm) {
                static_m |= resolve_target_mask(tgt, schedulable);
                hit_pkg_glob = true;
            }
        }
        if !hit_pkg_glob {
            for (pat, tgt, specific) in glob_rules.iter() {
                if !*specific && glob_match(pat, &info.comm) {
                    static_m |= resolve_target_mask(tgt, schedulable);
                }
            }
        }

        let target_mask = if static_m != 0 {
            static_m & schedulable
        } else if let Some(&dm) = dynamic_pin.get(&info.tid) {
            dm
        } else if let Some(tiers) = pkg_auto.as_ref() {
            if is_auto_exempt_comm(&info.comm) {
                0
            } else {
                let min_thr = tiers.first().map(|(p, _)| *p as f64).unwrap_or(5.0);
                if info.avg_pct >= min_thr {
                    let chosen_spec: &str = if tiers.is_empty() {
                        default_auto_tiers
                            .iter()
                            .rev()
                            .find(|(p, _)| info.avg_pct >= *p as f64)
                            .map(|(_, t)| *t)
                            .unwrap_or("low")
                    } else {
                        tiers
                            .iter()
                            .rev()
                            .find(|(p, _)| info.avg_pct >= *p as f64)
                            .map(|(_, t)| t.as_str())
                            .unwrap_or("low")
                    };
                    let raw_m = resolve_target_mask(chosen_spec, schedulable);
                    let cur = st().ca.leases.get(&info.tid).map(|l| l.cur_mask).unwrap_or(0);
                    let urgent = info.peak_pct >= 65.0 && (raw_m & mask_of_cpus(&topo::prime_cpus())) != 0;
                    st().ca.placement.entry(info.tid).or_default().choose(now_m, cur, raw_m, schedulable, urgent)
                } else if !info.dormant && pkg_fallback_mask != 0 {
                    pkg_fallback_mask
                } else {
                    0
                }
            }
        } else {
            pkg_fallback_mask
        };

        if target_mask != 0 {
            if apply_lease_for_tid(pid, info.tid, info.starttime, target_mask, hm_live) {
                desired_tids.insert(info.tid);
            }
        } else if let Some(old_lease) = st().ca.leases.remove(&info.tid) {
            // Auto 线程进入静默期：主动归还回原 Android cpuset 与原亲和
            if !restore_single_lease(&old_lease) {
                st().ca.leases.insert(info.tid, old_lease);
            } else {
                st().ca.journal_dirty = true;
            }
        }
    }

    if st().c.core_alloc_cpuset == 0 && st().ca.cpuset_ready {
        cleanup_empty_cpuset_dirs();
    }
    if st().ca.journal_dirty {
        let _ = persist_journal();
    }

    st().ca.backend = if hm_live {
        "hmbird".into()
    } else if st().c.core_alloc_cpuset != 0 && st().ca.cpuset_ready {
        "cpuset+affinity".into()
    } else {
        "affinity".into()
    };
    st().ca.mode_label = if pkg_auto.is_some() {
        "auto".into()
    } else if !top1_rules.is_empty() || !top2_rules.is_empty() {
        "dynamic".into()
    } else {
        "static".into()
    };
    let _ = desired_tids;
    let skip_self_want = !st().ca.leases.is_empty() && (st().rt.cur == "game" || crate::cfg::is_game(&pkg));
    crate::tune::sync_skip_gameself_affinity(skip_self_want);

    let interval = Duration::from_secs(if need_dynamic { 1 } else { 3 });
    st().ca.next_due = Some(now + interval);
}

// ------------------------------------------------------------ 命令与配置编辑 ----
pub struct CorePreset {
    pub id: &'static str,
    pub title: &'static str,
    pub desc: &'static str,
    pub rules: &'static [&'static str],
}

/// 经 SM8850 拓扑与主流游戏引擎线程结构验证的可选一键预设（100% 按需启用，绝不默认写入）
pub const PRESETS: &[CorePreset] = &[
    CorePreset {
        id: "unity_dual",
        title: "Unity 双核隔离",
        desc: "原神/崩铁/绝区零/金铲铲：UnityMain 与 UnityGfx 分置双超大核，音频归能效核",
        rules: &[
            "{pkg}=perf",
            "{pkg}{UnityMain}=prime1",
            "{pkg}{UnityGfx*}=prime2",
            "{pkg}{AudioOut_*|AudioTrack}=low",
        ],
    },
    CorePreset {
        id: "unity_single",
        title: "Unity 主线程优先",
        desc: "王者荣耀/碧蓝航线/FGO：UnityMain 独占超大核，其余线程归性能核",
        rules: &["{pkg}=perf", "{pkg}{UnityMain}=prime1"],
    },
    CorePreset {
        id: "ue_game",
        title: "虚幻 Game 优先",
        desc: "鸣潮/和平精英/PUBGM：GameThread 占 prime1、RenderThread 占 prime2",
        rules: &[
            "{pkg}=perf",
            "{pkg}{GameThread}=prime1",
            "{pkg}{RenderThread*}=prime2",
        ],
    },
    CorePreset {
        id: "ue_render",
        title: "虚幻 Render 优先",
        desc: "三角洲行动：RenderThread 占 prime1、GameThread 占 prime2",
        rules: &[
            "{pkg}=perf",
            "{pkg}{RenderThread*}=prime1",
            "{pkg}{GameThread}=prime2",
        ],
    },
    CorePreset {
        id: "ue_rhi",
        title: "虚幻 RHI 优先",
        desc: "无限暖暖/幻塔/堡垒之夜：RHIThread 占 prime1、GameThread 占 prime2",
        rules: &[
            "{pkg}=perf",
            "{pkg}{RHIThread}=prime1",
            "{pkg}{GameThread}=prime2",
        ],
    },
    CorePreset {
        id: "ue_game_rhi",
        title: "虚幻 Game+RHI",
        desc: "暗区突围/尘白禁区/无畏契约/极品飞车：GameThread 与 RHIThread 分置双超大核",
        rules: &[
            "{pkg}=perf",
            "{pkg}{GameThread}=prime1",
            "{pkg}{RHIThread}=prime2",
        ],
    },
    CorePreset {
        id: "anon_top2",
        title: "匿名重线程 Top2",
        desc: "燕云十六声/第五人格/荒野乱斗：动态追踪最重 2 条 Thread- 匿名线程分置双超大核",
        rules: &["{pkg}=perf", "{pkg}{top2:Thread-}=prime1|prime2"],
    },
    CorePreset {
        id: "daily_eco",
        title: "日常应用省电稳帧",
        desc: "抖音/B站/微信：常规线程限性能核省电，RenderThread/UIThread 放行全核保跟手",
        rules: &["{pkg}=perf", "{pkg}{RenderThread|UIThread}=all"],
    },
];

/// 按包名给出可选预设推荐提示（仅用于 UI 推荐标识，绝不自动写入或生效）
pub fn suggest_preset_for_pkg(pkg: &str) -> &'static str {
    match pkg {
        "com.miHoYo.Yuanshen"
        | "com.miHoYo.GenshinImpact"
        | "com.miHoYo.ys.bilibili"
        | "com.miHoYo.ys.mi"
        | "com.miHoYo.hkrpg"
        | "com.HoYoverse.hkrpgoversea"
        | "com.miHoYo.hkrpgcb"
        | "com.miHoYo.Nap"
        | "com.HoYoverse.Nap"
        | "com.miHoYo.enterprise.NGHSoD"
        | "com.miHoYo.bh3.bilibili"
        | "com.miHoYo.bh3oversea"
        | "com.tencent.jkchess"
        | "com.riotgames.league.teamfighttactics"
        | "com.tencent.lolm"
        | "com.riotgames.league.wildrift"
        | "com.tencent.tmgp.cod"
        | "com.activision.callofduty.shooter"
        | "com.garena.game.codm"
        | "com.hypergryph.arknights"
        | "com.hypergryph.arknights.bilibili"
        | "com.hypergryph.endfield"
        | "com.kurogame.haru.hero"
        | "com.kurogame.haru.bilibili"
        | "com.netease.nshm"
        | "com.netease.party"
        | "com.netease.l22" => "unity_dual",
        "com.tencent.tmgp.sgame"
        | "com.levelinfinite.sgameGlobal"
        | "com.garena.game.kgvn"
        | "com.garena.game.kgtw"
        | "com.bilibili.azurlane"
        | "com.bilibili.fatego"
        | "com.RoamingStar.BlueArchive"
        | "com.nexon.bluearchive"
        | "com.tencent.tmgp.speedmobile"
        | "com.tencent.KiHan"
        | "com.tencent.tmgp.cf" => "unity_single",
        "com.kurogame.mingchao"
        | "com.kurogame.wutheringwaves.global"
        | "com.kurogame.mingchao.bilibili"
        | "com.tencent.tmgp.pubgmhd"
        | "com.tencent.ig"
        | "com.pubg.krmobile"
        | "com.rekoo.pubgm"
        | "com.vng.pubgmobile"
        | "com.tencent.tmgp.gnyx"
        | "com.tencent.toaa" => "ue_game",
        "com.tencent.tmgp.dfm" | "com.garena.game.df" | "com.proxima.dfm" => "ue_render",
        "com.papegames.infinitynikki"
        | "com.infoldgames.infinitynikkien"
        | "com.pwrd.hotta.laohu"
        | "com.levelinfinite.hotta.gp"
        | "com.epicgames.fortnite"
        | "com.pwrd.nte" => "ue_rhi",
        "com.tencent.mf.uam"
        | "com.proximabeta.mf.uamo"
        | "com.dragonli.projectsnow.lhm"
        | "com.seasun.snowbreak.google"
        | "com.tencent.tmgp.valm"
        | "com.riotgames.valorant.mobile"
        | "com.tencent.nfsonline"
        | "com.idreamsky.strinova" => "ue_game_rhi",
        "com.netease.yyslscn"
        | "com.netease.yysls"
        | "com.netease.dwrg"
        | "com.netease.dwrg5.netease"
        | "com.netease.idv.googleplay"
        | "com.supercell.brawlstars"
        | "com.supercell.clashofclans"
        | "com.supercell.clashroyale"
        | "com.netease.racerna"
        | "com.netease.onmyoji" => "anon_top2",
        "com.ss.android.ugc.aweme"
        | "com.smile.gifmaker"
        | "com.xingin.xhs"
        | "tv.danmaku.bili"
        | "com.tencent.mm"
        | "com.tencent.mobileqq"
        | "com.sina.weibo"
        | "com.taobao.taobao"
        | "com.coolapk.market" => "daily_eco",
        _ => "",
    }
}

fn expand_preset_rules(pkg: &str, preset: &CorePreset) -> Vec<String> {
    preset
        .rules
        .iter()
        .filter_map(|tpl| parse_rule_line(&tpl.replace("{pkg}", pkg)).map(|r| r.raw))
        .collect()
}

fn match_preset_for_rules(pkg: &str, pkg_rules: &[&str]) -> &'static str {
    if pkg_rules.is_empty() {
        return "";
    }
    let mut cur: Vec<&str> = pkg_rules.to_vec();
    cur.sort_unstable();
    for p in PRESETS {
        let mut exp = expand_preset_rules(pkg, p);
        exp.sort_unstable();
        if exp.len() == cur.len() && exp.iter().zip(cur.iter()).all(|(a, b)| a == b) {
            return p.id;
        }
    }
    ""
}

pub fn cmd_presets_list() -> String {
    let mut out = String::new();
    for p in PRESETS {
        out.push_str(&format!("PRESET={}|{}|{}\n", p.id, p.title, p.desc));
    }
    out
}

pub fn cmd_rules_raw() -> String {
    fs::read_to_string(&st().p.corealloc).unwrap_or_default()
}

pub fn cmd_app_info(pkg: &str) -> String {
    if !pkg_ok(pkg) {
        return "err=bad_pkg\n".into();
    }
    load_rules();
    let mut pkg_mode = "follow".to_string();
    let mut pkg_spec = String::new();
    let mut thr_count = 0usize;
    let mut pkg_raws: Vec<&str> = Vec::new();
    for r in st().ca.rules.iter().filter(|r| r.pkg == pkg) {
        pkg_raws.push(r.raw.as_str());
        match &r.kind {
            CoreRuleKind::PkgStatic { target } => {
                pkg_spec = target.clone();
                pkg_mode = match target.as_str() {
                    "perf" | "p-core" => "perf".into(),
                    "low" | "e-core" => "low".into(),
                    "prime" | "hp-core" => "prime".into(),
                    "all" | "all-core" => "all".into(),
                    _ => "custom".into(),
                };
            }
            CoreRuleKind::PkgAuto { tiers } => {
                pkg_mode = "auto".into();
                pkg_spec = if tiers.is_empty() {
                    "auto".into()
                } else {
                    let ts: Vec<String> = tiers.iter().map(|(p, t)| format!("{}:{}", p, t)).collect();
                    format!("auto({})", ts.join("|"))
                };
            }
            _ => thr_count += 1,
        }
    }
    let found = if pkg_mode != "follow" || thr_count > 0 { 1 } else { 0 };
    let suggested = suggest_preset_for_pkg(pkg);
    let active_preset = match_preset_for_rules(pkg, &pkg_raws);
    format!(
        "found={}\npkg={}\nmode={}\nspec={}\nthread_rules={}\nsuggested={}\npreset={}\n",
        found, pkg, pkg_mode, pkg_spec, thr_count, suggested, active_preset
    )
}

fn rewrite_corealloc_file_multi<F: Fn(&CoreRule) -> bool>(drop_rule: F, append_lines: &[String]) -> bool {
    let path = st().p.corealloc.clone();
    let old = fs::read_to_string(&path).unwrap_or_default();
    let mut out = String::new();
    for line in old.lines() {
        if let Some(parsed) = parse_rule_line(line) {
            if drop_rule(&parsed) {
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    for a in append_lines {
        out.push_str(a);
        out.push('\n');
    }
    if !write_atomic(&path, out.as_bytes(), true) {
        return false;
    }
    st().ca.mtime = Some((-1, -1));
    load_rules();
    true
}

fn rewrite_corealloc_file<F: Fn(&CoreRule) -> bool>(drop_rule: F, append: Option<String>) -> bool {
    match append {
        Some(line) => rewrite_corealloc_file_multi(drop_rule, &[line]),
        None => rewrite_corealloc_file_multi(drop_rule, &[]),
    }
}

/// 一键套用或清空指定包名的全部核心分配预设规则（原子替换该包既有规则）
pub fn cmd_apply_preset(pkg: &str, preset_id: &str) -> String {
    if !pkg_ok(pkg) {
        return "err=bad_pkg\n".into();
    }
    load_rules();
    if preset_id == "clear" {
        if !rewrite_corealloc_file_multi(|r| r.pkg == pkg, &[]) {
            return "err=write\n".into();
        }
        if st().daemon && st().ca.active_pkg == pkg {
            restore_all();
        }
        return format!("ok=preset_cleared:{}\n", pkg);
    }
    let Some(preset) = PRESETS.iter().find(|p| p.id == preset_id) else {
        return "err=bad_preset\n".into();
    };
    let new_lines = expand_preset_rules(pkg, preset);
    if new_lines.is_empty() {
        return "err=bad_preset\n".into();
    }
    let other_count = st().ca.rules.iter().filter(|r| r.pkg != pkg).count();
    if other_count + new_lines.len() > MAX_CA_RULES {
        return "err=too_many_rules\n".into();
    }
    if !rewrite_corealloc_file_multi(|r| r.pkg == pkg, &new_lines) {
        return "err=write\n".into();
    }
    if st().daemon && st().ca.active_pkg == pkg {
        restore_all();
    }
    format!("ok=preset:{}:{}:{}\n", pkg, preset.id, new_lines.len())
}

/// 设置或删除包级核心分配（保留该应用已有的线程级规则）
pub fn cmd_set_pkg(pkg: &str, spec: &str) -> String {
    if !pkg_ok(pkg) {
        return "err=bad_pkg\n".into();
    }
    if spec == "follow" || spec == "off" || spec == "none" {
        if !rewrite_corealloc_file(
            |r| r.pkg == pkg && matches!(r.kind, CoreRuleKind::PkgStatic { .. } | CoreRuleKind::PkgAuto { .. }),
            None,
        ) {
            return "err=write\n".into();
        }
        if st().daemon && st().ca.active_pkg == pkg {
            restore_all();
        }
        return format!("ok=cleared:{}\n", pkg);
    }
    let cand = format!("{}={}", pkg, spec);
    let Some(parsed) = parse_rule_line(&cand) else {
        return "err=bad_spec\n".into();
    };
    if !matches!(parsed.kind, CoreRuleKind::PkgStatic { .. } | CoreRuleKind::PkgAuto { .. }) {
        return "err=bad_spec\n".into();
    }
    if !rewrite_corealloc_file(
        |r| r.pkg == pkg && matches!(r.kind, CoreRuleKind::PkgStatic { .. } | CoreRuleKind::PkgAuto { .. }),
        Some(parsed.raw.clone()),
    ) {
        return "err=write\n".into();
    }
    format!("ok=set:{}\n", parsed.raw)
}

pub fn cmd_add_rule(rule_str: &str) -> String {
    load_rules();
    let Some(parsed) = parse_rule_line(rule_str) else {
        return "err=bad_rule\n".into();
    };
    if st().ca.rules.len() >= MAX_CA_RULES {
        return "err=too_many_rules\n".into();
    }
    let replace_same = |r: &CoreRule| -> bool {
        if r.raw == parsed.raw {
            return true;
        }
        if r.pkg == parsed.pkg
            && matches!(parsed.kind, CoreRuleKind::PkgStatic { .. } | CoreRuleKind::PkgAuto { .. })
            && matches!(r.kind, CoreRuleKind::PkgStatic { .. } | CoreRuleKind::PkgAuto { .. })
        {
            return true;
        }
        false
    };
    if !rewrite_corealloc_file(replace_same, Some(parsed.raw.clone())) {
        return "err=write\n".into();
    }
    format!("ok=added:{}\n", parsed.raw)
}

pub fn cmd_del_rule(rule_str: &str) -> String {
    let Some(parsed) = parse_rule_line(rule_str) else {
        return "err=bad_rule\n".into();
    };
    if !rewrite_corealloc_file(|r| r.raw == parsed.raw, None) {
        return "err=write\n".into();
    }
    if st().daemon && (parsed.pkg == "*" || parsed.pkg == st().ca.active_pkg) {
        restore_all();
    }
    format!("ok=deleted:{}\n", parsed.raw)
}

// ------------------------------------------------------------ 状态与诊断 ----
pub fn status_lines() -> String {
    let ca = &st().ca;
    let c = &st().c;
    let mode = if ca.mode_label.is_empty() {
        if c.core_alloc != 0 { "idle" } else { "off" }
    } else {
        ca.mode_label.as_str()
    };
    let backend = if ca.backend.is_empty() { "none" } else { ca.backend.as_str() };
    format!(
        "cfg_core_alloc={}\ncfg_core_alloc_cpuset={}\ncfg_core_alloc_game_yield={}\ncore_alloc_mode={}\ncore_alloc_backend={}\ncore_alloc_pkg={}\ncore_alloc_leased={}\ncore_alloc_rules={}\ncore_alloc_parked=0x{:x}\n",
        c.core_alloc,
        c.core_alloc_cpuset,
        c.core_alloc_game_yield,
        mode,
        backend,
        ca.active_pkg,
        ca.leases.len(),
        ca.rules.len(),
        ca.parked_mask
    )
}

pub fn doctor_lines() -> String {
    load_rules();
    let (sched, parked) = read_online_and_parked();
    let ca = &st().ca;
    let mut o = format!(
        "corealloc enable={} cpuset={} game_yield={} mode={} backend={} rules={} leased={} active_pkg={} schedulable={} parked={} fd_lru={}/{}({})\n",
        st().c.core_alloc,
        st().c.core_alloc_cpuset,
        st().c.core_alloc_game_yield,
        if ca.mode_label.is_empty() { "idle" } else { ca.mode_label.as_str() },
        if ca.backend.is_empty() { "none" } else { ca.backend.as_str() },
        ca.rules.len(),
        ca.leases.len(),
        if ca.active_pkg.is_empty() { "-" } else { ca.active_pkg.as_str() },
        mask_to_cpulist(sched),
        if parked == 0 { "none".into() } else { mask_to_cpulist(parked) },
        ca.fd_lru.hits,
        ca.fd_lru.misses,
        ca.fd_lru.len(),
    );
    for r in ca.rules.iter().take(16) {
        o.push_str(&format!("  ca_rule: {}\n", r.raw));
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rules_supports_static_glob_topn_auto_and_rejects_bad() {
        assert_eq!(
            parse_rule_line("com.ss.android.ugc.aweme = perf # 抖音").unwrap().raw,
            "com.ss.android.ugc.aweme=perf"
        );
        assert_eq!(
            parse_rule_line("com.tencent.mm{RenderThread|UIThread}=all").unwrap().kind,
            CoreRuleKind::ThreadGlob { pattern: "RenderThread|UIThread".into(), target: "all".into() }
        );
        assert_eq!(
            parse_rule_line("com.tencent.tmgp.pubgmhd{top1:Thread-}=prime1").unwrap().kind,
            CoreRuleKind::Top1 { prefix: "Thread-".into(), target: "prime1".into() }
        );
        assert_eq!(
            parse_rule_line("com.netease.yyslscn{top2:Thread-}=prime1|prime2").unwrap().kind,
            CoreRuleKind::Top2 { prefix: "Thread-".into(), target1: "prime1".into(), target2: "prime2".into() }
        );
        assert_eq!(
            parse_rule_line("com.tencent.mm=auto(60:prime|5:low|25:perf)").unwrap().raw,
            "com.tencent.mm=auto(5:low|25:perf|60:prime)"
        );
        assert!(parse_rule_line("*=low").is_none()); // 禁止全局包级通配误伤全部系统进程
        assert!(parse_rule_line("*{AudioOut_*}=low").is_some());
        assert!(parse_rule_line("bad pkg=perf").is_none());
        assert!(parse_rule_line("com.a.b=99").is_none());
        assert!(parse_rule_line("com.a.b=auto(0:low)").is_none());
    }

    #[test]
    fn glob_and_prefix_matching() {
        assert!(glob_match("RenderThread|Job.worker*", "RenderThread"));
        assert!(glob_match("RenderThread|Job.worker*", "Job.worker 0"));
        assert!(glob_match("AudioOut_?", "AudioOut_3"));
        assert!(!glob_match("AudioOut_?", "AudioOut_12"));
        assert!(prefix_match("Thread-", "Thread-42"));
        assert!(prefix_match("*", "Anything"));
    }

    #[test]
    fn self_load_subtraction_and_dwell_hysteresis() {
        let mut raw = [None; 64];
        raw[6] = Some(0.82);
        raw[7] = Some(0.40);
        let mut own = [0.0; 64];
        own[6] = 0.65; // 线程自己在 cpu6 上产生了 65% 负载
        let ext = subtract_self_loads(raw, &own);
        // 扣除自身后 cpu6 实际外部负载仅 0.17 < cpu7 的 0.40，绝不乒乓迁移
        assert!((ext[6].unwrap() - 0.17).abs() < 1e-6);
        assert!((ext[7].unwrap() - 0.40).abs() < 1e-6);

        let mut pt = PlacementTrack::default();
        let sched = 0xffu64;
        // 首次接管立即生效
        assert_eq!(pt.choose(1000, 0, 1 << 7, sched, false), 1 << 7);
        // 单拍变化不迁移
        assert_eq!(pt.choose(2000, 1 << 7, 1 << 6, sched, false), 1 << 7);
        // 连续 2 轮但仍在 8s 驻留期内：保持原核保护 L1/L2 缓存
        assert_eq!(pt.choose(3000, 1 << 7, 1 << 6, sched, false), 1 << 7);
        // 满 8s 驻留期且连续确认：允许平滑迁移
        assert_eq!(pt.choose(9500, 1 << 7, 1 << 6, sched, false), 1 << 6);
        // 但若当前核 (cpu6) 被 core_ctl 停放：无视驻留期立刻迁走！
        let sched_no6 = sched & !(1 << 6);
        assert_eq!(pt.choose(10000, 1 << 6, 1 << 7, sched_no6, false), 1 << 7);
    }

    #[test]
    fn normalize_orig_cpuset_blocks_owned_path_pollution() {
        assert_eq!(normalize_orig_cpuset(Some("/top-app"), "", true), "/top-app");
        assert_eq!(normalize_orig_cpuset(Some("/feathertune/0-5"), "/foreground", true), "/foreground");
        assert_eq!(normalize_orig_cpuset(Some("/feathertune/0-5"), "", true), "/top-app");
        assert_eq!(normalize_orig_cpuset(Some("/../evil"), "", false), "/");
    }

    #[test]
    fn presets_expand_parse_and_suggest_accurately() {
        let pkg = "com.tencent.tmgp.dfm";
        for p in PRESETS {
            let expanded = expand_preset_rules(pkg, p);
            assert_eq!(expanded.len(), p.rules.len(), "preset {} failed parse", p.id);
            let refs: Vec<&str> = expanded.iter().map(|s| s.as_str()).collect();
            assert_eq!(match_preset_for_rules(pkg, &refs), p.id);
        }
        assert_eq!(suggest_preset_for_pkg("com.tencent.tmgp.dfm"), "ue_render");
        assert_eq!(suggest_preset_for_pkg("com.miHoYo.Yuanshen"), "unity_dual");
        assert_eq!(suggest_preset_for_pkg("com.kurogame.mingchao"), "ue_game");
        assert_eq!(suggest_preset_for_pkg("com.netease.yyslscn"), "anon_top2");
        assert_eq!(suggest_preset_for_pkg("com.tencent.mm"), "daily_eco");
        assert_eq!(suggest_preset_for_pkg("com.unknown.randomapp"), "");
    }
}
