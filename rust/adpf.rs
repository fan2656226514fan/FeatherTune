// ============================================================================
//  adpf.rs —— Google ADPF 范式主调度闭环引擎（零外部 crate）
//
//  对照 AOSP / Google Pixel Power HAL (PowerHintSession.cpp / PowerSessionManager.cpp /
//  UClampVoter.cpp / SessionTaskMap.cpp / SessionRecords.cpp) 核心机制并针对真机审计加固：
//    1. 单轴 sched_setattr 原语（SCHED_FLAG_KEEP_ALL）：
//       - 关键渲染线程仅写 SCHED_FLAG_UTIL_CLAMP_MIN（绝不破坏外部 MAX 上限）；
//       - 非关键 worker 线程仅写 SCHED_FLAG_UTIL_CLAMP_MAX（绝不污染 MIN 标志）；
//       - 归零/还原强制使用 UCLAMP_RESET_NONE (-1) 清除内核 user_defined 标志位；
//       - 严禁修改 RT (SCHED_FIFO/SCHED_RR) 与 SCHED_DEADLINE 线程。
//    2. 原生 PowerHAL 零 TOCTOU 防踩协同：
//       - 仅记录我们自己写入的 owned_min / owned_max，绝不把外部瞬态高值回写或快照成 orig；
//       - cur_min >= want_min 时零冗余写入；归还时仅在 cur == owned 时重置，永不“诈尸”拉高。
//    3. TID starttime 防复用 + .adpf.journal 崩溃持久化：
//       - 绑定 boot_id 与 /proc/<pid>/task/<tid>/stat 第 22 字段 starttime；
//       - 重扫淘汰线程立即还原，SIGKILL / 崩溃后经 journal-restore 精准归零。
//    4. 归一化非对称速度式 PID + SessionRecords 三级 Heuristic Boost + Thermal Headroom：
//       - 过滤 C-state 微唤醒假延迟（需 d_exec>=2ms/busy>=8% 且 d_delay>=1ms）；
//       - missed==0 或 max<=target 时必回落 LIGHT，杜绝 Moderate 永久卡死；
//       - 亮屏空闲零额外唤醒（复用 1Hz housekeeping），息屏立即休眠归零。
// ============================================================================
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::time::{Duration, Instant};

use crate::state::st;
use crate::util::*;
use crate::{charge, fg};

pub const UCLAMP_MIN_DEFAULT: u32 = 0;
pub const UCLAMP_MAX_DEFAULT: u32 = 1024;
const UCLAMP_RESET_NONE: u32 = u32::MAX;

const SCHED_FLAG_KEEP_POLICY: u64 = 0x08;
const SCHED_FLAG_KEEP_PARAMS: u64 = 0x10;
const SCHED_FLAG_KEEP_ALL: u64 = SCHED_FLAG_KEEP_POLICY | SCHED_FLAG_KEEP_PARAMS;
const SCHED_FLAG_UTIL_CLAMP_MIN: u64 = 0x20;
const SCHED_FLAG_UTIL_CLAMP_MAX: u64 = 0x40;

const SCHED_FIFO: u32 = 1;
const SCHED_RR: u32 = 2;
const SCHED_DEADLINE: u32 = 6;

#[cfg(target_arch = "aarch64")]
const SYS_SCHED_SETATTR: isize = 274;
#[cfg(target_arch = "aarch64")]
const SYS_SCHED_GETATTR: isize = 275;

#[cfg(target_arch = "x86_64")]
const SYS_SCHED_SETATTR: isize = 314;
#[cfg(target_arch = "x86_64")]
const SYS_SCHED_GETATTR: isize = 315;

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
const SYS_SCHED_SETATTR: isize = 274;
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
const SYS_SCHED_GETATTR: isize = 275;

const ESRCH: i32 = 3;
const ADPF_JOURNAL_HEADER: &str = "#feather-adpf-journal v1";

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

const _: () = assert!(std::mem::size_of::<SchedAttr>() == 56);

fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn is_rt_or_dl(policy: u32) -> bool {
    matches!(policy, SCHED_FIFO | SCHED_RR | SCHED_DEADLINE)
}

// ------------------------------------------------------------ 投票与数据结构 ----
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum JankLevel {
    #[default]
    Light = 0,
    Moderate = 1,
    Severe = 2,
}

impl JankLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Moderate => "moderate",
            Self::Severe => "severe",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VoteSlot {
    CpuPid = 0,
    CpuLoadUp = 1,
    CpuLoadReset = 2,
    PowerEfficiency = 3,
}

#[derive(Clone, Copy, Default)]
struct CpuVote {
    active: bool,
    start_ms: u64,
    duration_ms: u64,
    uclamp_min: u32,
    uclamp_max: u32,
}

impl CpuVote {
    fn is_live(&self, now_ms: u64) -> bool {
        self.active && now_ms < self.start_ms.saturating_add(self.duration_ms)
    }
    fn deadline(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms)
    }
}

#[derive(Clone, Copy, Default)]
struct SchedStat {
    exec_ns: u64,
    delay_ns: u64,
    pcount: u64,
    ts_ms: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TouchedTask {
    pid: i64,
    starttime: u64,
    owned_min: Option<u32>,
    owned_max: Option<u32>,
}

#[derive(Clone, Copy)]
enum ClampOp {
    SetMin(u32),
    SetMax(u32),
    ResetMin,
    ResetMax,
}

#[derive(Clone, Copy, Default)]
struct CycleRecord {
    duration_us: i64,
    missed: bool,
}

struct SessionRecords {
    cap: usize,
    ring: Vec<CycleRecord>,
    head: usize,
    len: usize,
    sum_us: i64,
    missed_cycles: i32,
    max_deque: VecDeque<usize>,
    low_activity_streak: i32,
    smooth_streak: i32,
}

impl Default for SessionRecords {
    fn default() -> Self {
        Self::new(12)
    }
}

impl SessionRecords {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            ring: vec![CycleRecord::default(); cap],
            head: 0,
            len: 0,
            sum_us: 0,
            missed_cycles: 0,
            max_deque: VecDeque::with_capacity(cap),
            low_activity_streak: 0,
            smooth_streak: 0,
        }
    }

    fn reset(&mut self) {
        self.head = 0;
        self.len = 0;
        self.sum_us = 0;
        self.missed_cycles = 0;
        self.max_deque.clear();
        self.low_activity_streak = 0;
        self.smooth_streak = 0;
    }

    fn push(&mut self, duration_us: i64, target_us: i64, active: bool) {
        if !active {
            self.low_activity_streak = (self.low_activity_streak + 1).min(10);
            return;
        }
        self.low_activity_streak = 0;
        let idx = if self.len < self.cap {
            let i = (self.head + self.len) % self.cap;
            self.len += 1;
            i
        } else {
            let oldest = self.head;
            self.sum_us -= self.ring[oldest].duration_us;
            if self.ring[oldest].missed {
                self.missed_cycles = (self.missed_cycles - 1).max(0);
            }
            if self.max_deque.front() == Some(&oldest) {
                self.max_deque.pop_front();
            }
            self.head = (self.head + 1) % self.cap;
            oldest
        };
        let missed = duration_us > (target_us * 115 / 100);
        if missed {
            self.smooth_streak = 0;
        } else {
            self.smooth_streak = (self.smooth_streak + 1).min(30);
        }
        self.ring[idx] = CycleRecord { duration_us, missed };
        self.sum_us += duration_us;
        if missed {
            self.missed_cycles += 1;
        }
        while let Some(&back) = self.max_deque.back() {
            if self.ring[back].duration_us <= duration_us {
                self.max_deque.pop_back();
            } else {
                break;
            }
        }
        self.max_deque.push_back(idx);
    }

    fn is_low_activity(&self) -> bool {
        self.low_activity_streak >= 3
    }

    fn max_duration_us(&self) -> i64 {
        self.max_deque.front().map(|&mi| self.ring[mi].duration_us).unwrap_or(0)
    }

    fn max_to_avg_ratio(&self) -> f64 {
        if self.len == 0 || self.sum_us <= 0 {
            return 1.0;
        }
        let Some(&mi) = self.max_deque.front() else { return 1.0 };
        let avg = (self.sum_us as f64) / (self.len as f64);
        if avg <= 1.0 { 1.0 } else { self.ring[mi].duration_us as f64 / avg }
    }
}

#[derive(Clone, Copy)]
struct AdpfProfile {
    // 归一化速度式非对称 PID 增益（输入为千分比误差 / 100，跨 60~240Hz 恒定）
    pid_po: f64,
    pid_pu: f64,
    pid_do: f64,
    pid_du: f64,
    uclamp_min_low: u32,
    uclamp_min_high: u32,
    uclamp_min_load_up: u32,
    uclamp_min_load_reset: u32,
    worker_uclamp_max: u32,
    hboost_mod_jank: i32,
    hboost_sev_jank: i32,
    hboost_sev_pu: f64,
    hboost_floor_max: u32,
    hboost_ceil_max: u32,
    sample_fast_ms: u64,
    sample_idle_ms: u64,
}

#[derive(Default)]
pub struct AdpfState {
    pub active: bool,
    pub mode_tag: String,
    pub fg_pid: i64,
    pub sf_pid: i64,
    pub sf_checked_ms: u64,
    pub scan_last_ms: u64,
    pub sample_last_ms: u64,
    pub thermal_last_ms: u64,
    pub worker_apply_ms: u64,
    pub worker_apply_wmax: u32,
    pub thermal_probed: bool,
    pub shell_zones: Vec<String>,
    pub cpu_zones: Vec<String>,
    pub headroom_pct: i32,
    pub skin_temp_mc: i64,
    pub cpu_temp_mc: i64,

    // 托管线程集合：(pid, tid, starttime)
    pub crit_tids: Vec<(i64, i32, u64)>,
    pub worker_tids: Vec<(i64, i32, u64)>,
    touched: HashMap<i32, TouchedTask>,
    stats: HashMap<i32, SchedStat>,
    journal_dirty: bool,

    // 投票器 & 速度式非对称 PID & Heuristic Boost
    votes: [CpuVote; 4],
    pub pid_uclamp_min: u32,
    pub pid_prev_err: i64,
    pub eff_uclamp_min: u32,
    pub eff_worker_max: u32,
    pub jank_level: JankLevel,
    pub last_delay_us: i64,
    pub last_busy_pct: i32,
    pub syscalls_ok: u64,
    pub syscalls_err: u64,
    pub native_preserved: u64,
    records: SessionRecords,

    // 假环境模拟表（仅 FEATHER_PROC_ROOT != "/proc" 单元测试使用）
    mock_uclamp: HashMap<i32, (u32, u32, u32)>,
    fd_lru: FdLru,
    epoch_base: Option<Instant>,
    pub next_due: Option<Instant>,
}

impl AdpfState {
    pub fn fresh() -> Self {
        Self { headroom_pct: 100, eff_worker_max: UCLAMP_MAX_DEFAULT, fd_lru: FdLru::new(96), ..Default::default() }
    }
}

// ------------------------------------------------------------ 时间、boot_id 与档案 ----
fn now_ms(now: Instant) -> u64 {
    let base = *st().adpf.epoch_base.get_or_insert(now);
    now.saturating_duration_since(base).as_millis() as u64 + 1
}

fn is_real_proc() -> bool {
    st().p.proc_ == "/proc"
}

fn adpf_journal_path() -> String {
    format!("{}/.adpf.journal", st().p.data)
}

fn target_duration_us() -> i64 {
    let fps = if st().c.adpf_target_fps > 0 {
        st().c.adpf_target_fps.clamp(30, 240)
    } else if st().refresh > 0 {
        (st().refresh as i32).clamp(60, 240)
    } else {
        120
    };
    (1_000_000i64 / fps as i64) * 90 / 100
}

fn profile_for(scene: &str, game_adpf: bool) -> Option<AdpfProfile> {
    let c = &st().c;
    let iv = c.intensity.clamp(0, 100);
    // intensity 仅作用于 daily/battery；perf/camera/game-adpf 不受省电强度削弱
    let iv_shift = if matches!(scene, "daily" | "battery") { (50 - iv) * 3 } else { 0 };
    let base_max = c.adpf_uclamp_min_max.clamp(128, 1024) as u32;
    let base_worker = (c.adpf_worker_max + iv_shift).clamp(180, 1024) as u32;
    let base_up = c.adpf_boost_load_up.clamp(0, 1024) as u32;
    let base_launch = c.adpf_boost_launch.clamp(0, 1024) as u32;

    match scene {
        "daily" => Some(AdpfProfile {
            pid_po: 18.0,
            pid_pu: 6.0,
            pid_do: 6.0,
            pid_du: 2.0,
            uclamp_min_low: 0,
            uclamp_min_high: base_max,
            uclamp_min_load_up: base_up,
            uclamp_min_load_reset: base_launch,
            worker_uclamp_max: base_worker,
            hboost_mod_jank: 2,
            hboost_sev_jank: 5,
            hboost_sev_pu: 2.0,
            hboost_floor_max: (base_max / 3).min(240),
            hboost_ceil_max: (base_max + 160).min(896),
            sample_fast_ms: 120,
            sample_idle_ms: 1000,
        }),
        "battery" => Some(AdpfProfile {
            pid_po: 14.0,
            pid_pu: 8.0,
            pid_do: 5.0,
            pid_du: 2.0,
            uclamp_min_low: 0,
            uclamp_min_high: (base_max * 70 / 100).clamp(128, 512),
            uclamp_min_load_up: (base_up * 70 / 100).min(280),
            uclamp_min_load_reset: (base_launch * 70 / 100).min(384),
            worker_uclamp_max: (base_worker * 75 / 100).clamp(180, 448),
            hboost_mod_jank: 3,
            hboost_sev_jank: 6,
            hboost_sev_pu: 3.0,
            hboost_floor_max: 128,
            hboost_ceil_max: (base_max * 80 / 100).clamp(192, 640),
            sample_fast_ms: 160,
            sample_idle_ms: 1000,
        }),
        "perf" | "camera" => Some(AdpfProfile {
            pid_po: 22.0,
            pid_pu: 4.5,
            pid_do: 7.0,
            pid_du: 1.5,
            uclamp_min_low: 0,
            uclamp_min_high: base_max.clamp(768, 1024),
            uclamp_min_load_up: base_up.clamp(384, 768),
            uclamp_min_load_reset: base_launch.clamp(576, 896),
            worker_uclamp_max: (c.adpf_worker_max.clamp(180, 1024) as u32 + 160).min(896),
            hboost_mod_jank: 2,
            hboost_sev_jank: 4,
            hboost_sev_pu: 1.8,
            hboost_floor_max: 320,
            hboost_ceil_max: 1024,
            sample_fast_ms: 100,
            sample_idle_ms: 1000,
        }),
        "custom" => Some(AdpfProfile {
            pid_po: 18.0,
            pid_pu: 6.0,
            pid_do: 6.0,
            pid_du: 2.0,
            uclamp_min_low: 0,
            uclamp_min_high: base_max,
            uclamp_min_load_up: base_up,
            uclamp_min_load_reset: base_launch,
            worker_uclamp_max: c.adpf_worker_max.clamp(180, 1024) as u32,
            hboost_mod_jank: 2,
            hboost_sev_jank: 5,
            hboost_sev_pu: 2.0,
            hboost_floor_max: (base_max / 3).min(240),
            hboost_ceil_max: (base_max + 160).min(896),
            sample_fast_ms: 120,
            sample_idle_ms: 1000,
        }),
        "game" if game_adpf => Some(AdpfProfile {
            pid_po: 24.0,
            pid_pu: 4.0,
            pid_do: 8.0,
            pid_du: 1.5,
            uclamp_min_low: 64,
            uclamp_min_high: base_max.clamp(820, 1024),
            uclamp_min_load_up: base_up.clamp(384, 768),
            uclamp_min_load_reset: base_launch.clamp(640, 920),
            worker_uclamp_max: (c.adpf_worker_max as u32).clamp(384, 680),
            hboost_mod_jank: 2,
            hboost_sev_jank: 4,
            hboost_sev_pu: 1.5,
            hboost_floor_max: 384,
            hboost_ceil_max: 1024,
            sample_fast_ms: 100,
            sample_idle_ms: 250,
        }),
        _ => None,
    }
}

// ------------------------------------------------------------ starttime 防 TID 复用 ----
/// 解析 /proc/<pid>/task/<tid>/stat 第 22 字段 starttime（跳过含括号/空格的 comm）。
/// 假环境未提供 stat 文件时返回 1（退化为仅校验目录存在）。
fn read_task_starttime(pid: i64, tid: i32) -> Option<u64> {
    let tdir = format!("{}/{}/task/{}", st().p.proc_, pid, tid);
    if !exists(&tdir) {
        st().adpf.fd_lru.invalidate_contains(&format!("/task/{}/", tid));
        return None;
    }
    let stat_p = format!("{}/stat", tdir);
    let Some(raw) = st().adpf.fd_lru.read_line(&stat_p, 1024) else {
        return if !is_real_proc() { Some(1) } else { None };
    };
    let after_comm = raw.rsplit_once(')')?.1;
    // ')' 后第 1 项是 state（字段 3），故字段 22 starttime 位于索引 19
    after_comm.split_whitespace().nth(19)?.parse::<u64>().ok()
}

// ------------------------------------------------------------ .adpf.journal 崩溃持久化 ----
fn persist_adpf_journal() {
    if !st().adpf.journal_dirty {
        return;
    }
    let p = adpf_journal_path();
    if st().adpf.touched.is_empty() {
        let _ = fs::remove_file(&p);
        st().adpf.journal_dirty = false;
        return;
    }
    let bid = boot_id();
    let mut s = format!("{} boot={}\n", ADPF_JOURNAL_HEADER, bid);
    for (&tid, rec) in st().adpf.touched.iter() {
        let mn = rec.owned_min.map(|v| v as i64).unwrap_or(-1);
        let mx = rec.owned_max.map(|v| v as i64).unwrap_or(-1);
        s.push_str(&format!("{}\t{}\t{}\t{}\t{}\n", rec.pid, tid, rec.starttime, mn, mx));
    }
    if write_atomic(&p, s.as_bytes(), false) {
        st().adpf.journal_dirty = false;
    }
}

/// 启动 / 崩溃 / 卸载时回放上次遗留的 per-task uclamp（严格校验 boot_id 非空且一致与 starttime）
pub fn replay_leftover_journal() -> usize {
    let p = adpf_journal_path();
    let Ok(text) = fs::read_to_string(&p) else { return 0 };
    let cur_boot = boot_id();
    let header_boot = text.lines().next().and_then(|l| l.split("boot=").nth(1)).unwrap_or("").trim().to_string();
    if cur_boot.is_empty() || header_boot != cur_boot {
        let _ = fs::remove_file(&p);
        logmsg("adpf: 丢弃上一次开机遗留的线程 uclamp 日志");
        return 0;
    }
    let mut restored = 0usize;
    for line in text.lines().skip(1) {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 5 {
            continue;
        }
        let Ok(pid) = parts[0].parse::<i64>() else { continue };
        let Ok(tid) = parts[1].parse::<i32>() else { continue };
        let Ok(st_expected) = parts[2].parse::<u64>() else { continue };
        let Ok(owned_min) = parts[3].parse::<i64>() else { continue };
        let Ok(owned_max) = parts[4].parse::<i64>() else { continue };
        if read_task_starttime(pid, tid) != Some(st_expected) {
            continue; // 线程已退出或 TID 已复用，绝不误操作
        }
        let Ok((cur_min, cur_max, pol)) = get_task_attr(pid, tid) else { continue };
        if is_rt_or_dl(pol) {
            continue;
        }
        let mut did = false;
        if owned_min >= 0 && cur_min == owned_min as u32 {
            let _ = apply_clamp_op(pid, tid, ClampOp::ResetMin);
            did = true;
        }
        if owned_max >= 0 && cur_max == owned_max as u32 {
            let _ = apply_clamp_op(pid, tid, ClampOp::ResetMax);
            did = true;
        }
        if did {
            restored += 1;
        }
    }
    let _ = fs::remove_file(&p);
    st().adpf.fd_lru.close_all();
    if restored > 0 {
        logmsg(&format!("adpf: 崩溃回放已还原 {} 条遗留线程 uclamp", restored));
    }
    restored
}

// ------------------------------------------------------------ 底层单轴 sched_setattr / getattr ----
fn trace_adpf(line: &str) {
    if let Ok(path) = std::env::var("FEATHER_ADPF_TRACE") {
        if !path.is_empty() {
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
                use std::io::Write;
                let _ = writeln!(f, "{}", line);
            }
        }
    }
}

fn mock_file_path(pid: i64, tid: i32) -> String {
    format!("{}/{}/task/{}/uclamp_mock", st().p.proc_, pid, tid)
}

fn read_mock_attr(pid: i64, tid: i32) -> Option<(u32, u32, u32)> {
    // 先校验线程目录是否存在，确保线程退出时精确模拟 ESRCH（绝不返回过期缓存）
    if !exists(&format!("{}/{}/task/{}", st().p.proc_, pid, tid)) {
        st().adpf.mock_uclamp.remove(&tid);
        return None;
    }
    let p = mock_file_path(pid, tid);
    if let Some(line) = rdline(&p) {
        let mut it = line.split_whitespace();
        let mn = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0).min(1024);
        let mx = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(1024).min(1024);
        let pol = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        return Some((mn, mx, pol));
    }
    if let Some(&v) = st().adpf.mock_uclamp.get(&tid) {
        return Some(v);
    }
    Some((0, 1024, 0))
}

fn get_task_attr(pid: i64, tid: i32) -> Result<(u32, u32, u32), i32> {
    if !is_real_proc() {
        return read_mock_attr(pid, tid).ok_or(ESRCH);
    }
    let mut attr = SchedAttr::default();
    let rc = unsafe {
        syscall(
            SYS_SCHED_GETATTR,
            tid as usize,
            &mut attr as *mut SchedAttr as usize,
            std::mem::size_of::<SchedAttr>(),
            0usize,
        )
    };
    if rc != 0 {
        return Err(last_errno());
    }
    Ok((attr.sched_util_min.min(1024), attr.sched_util_max.min(1024), attr.sched_policy))
}

fn apply_clamp_op(pid: i64, tid: i32, op: ClampOp) -> Result<(), i32> {
    if !is_real_proc() {
        let (mut mn, mut mx, pol) = read_mock_attr(pid, tid).ok_or(ESRCH)?;
        match op {
            ClampOp::SetMin(v) => {
                mn = v.min(1024);
                mx = mx.max(mn);
            }
            ClampOp::SetMax(v) => {
                mx = v.min(1024).max(mn);
            }
            ClampOp::ResetMin => mn = 0,
            ClampOp::ResetMax => mx = 1024,
        }
        let p = mock_file_path(pid, tid);
        let _ = fs::write(&p, format!("{} {} {}\n", mn, mx, pol));
        st().adpf.mock_uclamp.insert(tid, (mn, mx, pol));
        trace_adpf(&format!("tid={} min={} max={}", tid, mn, mx));
        return Ok(());
    }

    let mut attr = SchedAttr { size: std::mem::size_of::<SchedAttr>() as u32, ..Default::default() };
    let fallback_val: Option<(u64, u32, u32)> = match op {
        ClampOp::SetMin(v) => {
            attr.sched_flags = SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MIN;
            attr.sched_util_min = v.min(1024);
            None
        }
        ClampOp::SetMax(v) => {
            attr.sched_flags = SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MAX;
            attr.sched_util_max = v.min(1024);
            None
        }
        ClampOp::ResetMin => {
            attr.sched_flags = SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MIN;
            attr.sched_util_min = UCLAMP_RESET_NONE;
            Some((SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MIN, 0, 0))
        }
        ClampOp::ResetMax => {
            attr.sched_flags = SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MAX;
            attr.sched_util_max = UCLAMP_RESET_NONE;
            Some((SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MAX, 0, 1024))
        }
    };
    let mut rc = unsafe {
        syscall(SYS_SCHED_SETATTR, tid as usize, &attr as *const SchedAttr as usize, 0usize)
    };
    if rc != 0 {
        if let Some((fl, mn, mx)) = fallback_val {
            attr.sched_flags = fl;
            attr.sched_util_min = mn;
            attr.sched_util_max = mx;
            rc = unsafe {
                syscall(SYS_SCHED_SETATTR, tid as usize, &attr as *const SchedAttr as usize, 0usize)
            };
        }
    }
    if rc != 0 {
        Err(last_errno())
    } else {
        Ok(())
    }
}

/// 关键线程（仅写 MIN 轴）：不触碰 MAX、不触碰 RT/DL、不冗余回写外部高值、释放发 -1
fn apply_critical_min(pid: i64, tid: i32, starttime: u64, want_min: u32) {
    let own = unsafe { getpid() };
    if tid <= 1 || tid == own {
        return;
    }
    if read_task_starttime(pid, tid) != Some(starttime) {
        drop_dead_tid(tid);
        return;
    }
    let (cur_min, cur_max, pol) = match get_task_attr(pid, tid) {
        Ok(v) => v,
        Err(e) => {
            if e == ESRCH {
                drop_dead_tid(tid);
            }
            return;
        }
    };
    if is_rt_or_dl(pol) {
        return;
    }
    let prev_owned = st().adpf.touched.get(&tid).and_then(|r| r.owned_min);
    // 严格约束 want <= cur_max，避免在内核 uclamp_validate() 中触发 -EINVAL
    let want = want_min.min(cur_max).min(1024);

    if want == 0 {
        let Some(prev) = prev_owned else { return };
        if cur_min > prev {
            // 外部原生 PowerHAL 抬得比我们更高：放手保留外部值，清除我方持有标记
            st().adpf.native_preserved += 1;
            clear_owned_axis(tid, true);
            return;
        }
        if cur_min == prev {
            if apply_clamp_op(pid, tid, ClampOp::ResetMin).is_ok() {
                st().adpf.syscalls_ok += 1;
            } else {
                st().adpf.syscalls_err += 1;
            }
        }
        clear_owned_axis(tid, true);
        return;
    }

    // want > 0：
    // - cur_min == want：已满足，零冗余 syscall；
    // - cur_min > want 且非我方上次所写（prev_owned != Some(cur_min)）：原生 PowerHAL 抬得更高，放手保留；
    // - cur_min > want 且确属我方上次所写（prev_owned == Some(cur_min)）：必须向下回调至 want，
    //   确保 PID 降档、瞬态 boost 到期与热裕量降顶真实生效（杜绝单向锁高棘轮）！
    if cur_min == want {
        return;
    }
    if cur_min > want && prev_owned != Some(cur_min) {
        st().adpf.native_preserved += 1;
        if prev_owned.is_some() {
            clear_owned_axis(tid, true);
        }
        return;
    }
    match apply_clamp_op(pid, tid, ClampOp::SetMin(want)) {
        Ok(()) => {
            st().adpf.syscalls_ok += 1;
            record_owned_axis(pid, tid, starttime, Some(want), None);
        }
        Err(e) => {
            if e == ESRCH {
                drop_dead_tid(tid);
            } else {
                st().adpf.syscalls_err += 1;
            }
        }
    }
}

/// 非关键 worker 线程（仅写 MAX 轴）：不触碰 MIN、不触碰 RT/DL、不覆盖外部更低上限、释放发 -1
fn apply_worker_max(pid: i64, tid: i32, starttime: u64, want_max: u32) {
    let own = unsafe { getpid() };
    if tid <= 1 || tid == own {
        return;
    }
    if read_task_starttime(pid, tid) != Some(starttime) {
        drop_dead_tid(tid);
        return;
    }
    let (cur_min, cur_max, pol) = match get_task_attr(pid, tid) {
        Ok(v) => v,
        Err(e) => {
            if e == ESRCH {
                drop_dead_tid(tid);
            }
            return;
        }
    };
    if is_rt_or_dl(pol) {
        return;
    }
    let prev_owned = st().adpf.touched.get(&tid).and_then(|r| r.owned_max);
    let want = want_max.min(1024).max(cur_min);

    if want >= 1024 {
        let Some(prev) = prev_owned else { return };
        if cur_max == prev {
            if apply_clamp_op(pid, tid, ClampOp::ResetMax).is_ok() {
                st().adpf.syscalls_ok += 1;
            } else {
                st().adpf.syscalls_err += 1;
            }
        }
        clear_owned_axis(tid, false);
        return;
    }

    // want < 1024：若外部已经压得更低（且不是我们之前设的更低值），绝不反向放宽，并清除陈旧 owned_max
    if cur_max < want {
        if prev_owned != Some(cur_max) {
            if prev_owned.is_some() {
                clear_owned_axis(tid, false);
            }
            return;
        }
    } else if cur_max == want {
        return;
    }
    match apply_clamp_op(pid, tid, ClampOp::SetMax(want)) {
        Ok(()) => {
            st().adpf.syscalls_ok += 1;
            record_owned_axis(pid, tid, starttime, None, Some(want));
        }
        Err(e) => {
            if e == ESRCH {
                drop_dead_tid(tid);
            } else {
                st().adpf.syscalls_err += 1;
            }
        }
    }
}

fn record_owned_axis(pid: i64, tid: i32, starttime: u64, min: Option<u32>, max: Option<u32>) {
    let entry = st().adpf.touched.entry(tid).or_insert(TouchedTask {
        pid,
        starttime,
        owned_min: None,
        owned_max: None,
    });
    let before = *entry;
    entry.pid = pid;
    entry.starttime = starttime;
    if let Some(v) = min {
        entry.owned_min = Some(v);
    }
    if let Some(v) = max {
        entry.owned_max = Some(v);
    }
    if *entry != before {
        st().adpf.journal_dirty = true;
    }
}

fn clear_owned_axis(tid: i32, is_min: bool) {
    let remove = if let Some(entry) = st().adpf.touched.get_mut(&tid) {
        if is_min {
            entry.owned_min = None;
        } else {
            entry.owned_max = None;
        }
        st().adpf.journal_dirty = true;
        entry.owned_min.is_none() && entry.owned_max.is_none()
    } else {
        false
    };
    if remove {
        st().adpf.touched.remove(&tid);
    }
}

fn drop_dead_tid(tid: i32) {
    if st().adpf.touched.remove(&tid).is_some() {
        st().adpf.journal_dirty = true;
    }
    st().adpf.stats.remove(&tid);
    st().adpf.fd_lru.invalidate_contains(&format!("/task/{}/", tid));
}

fn restore_one_tid(tid: i32, rec: TouchedTask) {
    if read_task_starttime(rec.pid, tid) != Some(rec.starttime) {
        return; // 已退出或 TID 已复用
    }
    let Ok((cur_min, cur_max, pol)) = get_task_attr(rec.pid, tid) else { return };
    if is_rt_or_dl(pol) {
        return;
    }
    if let Some(prev) = rec.owned_min {
        if cur_min == prev {
            let _ = apply_clamp_op(rec.pid, tid, ClampOp::ResetMin);
        } else if cur_min > prev {
            st().adpf.native_preserved += 1;
        }
    }
    if let Some(prev) = rec.owned_max {
        if cur_max == prev {
            let _ = apply_clamp_op(rec.pid, tid, ClampOp::ResetMax);
        }
    }
}

fn release_all_touched() {
    let items: Vec<(i32, TouchedTask)> = st().adpf.touched.drain().collect();
    if !items.is_empty() {
        st().adpf.journal_dirty = true;
    }
    for (tid, rec) in items {
        restore_one_tid(tid, rec);
    }
    persist_adpf_journal();
}

// ------------------------------------------------------------ 热裕量外环 ----
fn probe_thermal_zones() {
    if st().adpf.thermal_probed {
        return;
    }
    st().adpf.thermal_probed = true;
    let root = format!("{}/class/thermal", st().p.sys);
    let Ok(rd) = fs::read_dir(&root) else { return };
    let mut shells = Vec::new();
    let mut cpus = Vec::new();
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("thermal_zone"))
        .collect();
    names.sort_by_key(|n| n.trim_start_matches("thermal_zone").parse::<u32>().unwrap_or(999));
    for name in names {
        let dir = format!("{}/{}", root, name);
        let Some(ty) = rdline(&format!("{}/type", dir)) else { continue };
        let temp_p = format!("{}/temp", dir);
        if !exists(&temp_p) {
            continue;
        }
        let low = ty.to_ascii_lowercase();
        if matches!(low.as_str(), "shell_back" | "shell_front" | "shell_frame" | "skin" | "quiet-therm") {
            shells.push(temp_p);
        } else if (low.starts_with("cpu-0-") || low.starts_with("cpu-1-") || low.starts_with("cpu_"))
            && !low.contains("trip")
            && cpus.len() < 24
        {
            cpus.push(temp_p);
        }
    }
    st().adpf.shell_zones = shells;
    st().adpf.cpu_zones = cpus;
}

fn update_thermal_headroom(now: u64, gap_ms: u64) -> i32 {
    if st().c.adpf_thermal_headroom == 0 {
        st().adpf.headroom_pct = 100;
        return 100;
    }
    if st().adpf.thermal_last_ms != 0 && now.saturating_sub(st().adpf.thermal_last_ms) < gap_ms {
        return st().adpf.headroom_pct.clamp(0, 100);
    }
    st().adpf.thermal_last_ms = now;
    probe_thermal_zones();

    // 当 cvchg 开启 shell_back 壳温注入时跳过该节点，防止假壳温致盲 ADPF 热裕量外环
    let skip_shell_back = st().cv.shell_inject_on && !st().cv.shell_back_tz.is_empty();
    let shell_back_temp = if skip_shell_back {
        format!("{}/temp", st().cv.shell_back_tz)
    } else {
        String::new()
    };
    let mut max_skin = 0i64;
    for p in st().adpf.shell_zones.clone() {
        if skip_shell_back && p == shell_back_temp {
            continue;
        }
        let v = rdnum(&p);
        let mc = if (10..=120).contains(&v) { v * 1000 } else { v };
        if (15_000..=80_000).contains(&mc) && mc > max_skin {
            max_skin = mc;
        }
    }
    let mut max_cpu = 0i64;
    for p in st().adpf.cpu_zones.clone() {
        let v = rdnum(&p);
        let mc = if (10..=130).contains(&v) { v * 1000 } else { v };
        if (20_000..=115_000).contains(&mc) && mc > max_cpu {
            max_cpu = mc;
        }
    }
    st().adpf.skin_temp_mc = max_skin;
    st().adpf.cpu_temp_mc = max_cpu;

    let mut hr = 100i32;
    if max_skin > 0 {
        let s = if max_skin <= 38_000 {
            100
        } else if max_skin >= 46_000 {
            0
        } else {
            ((46_000 - max_skin) * 100 / 8_000) as i32
        };
        hr = hr.min(s);
    }
    if max_cpu > 0 {
        let c = if max_cpu <= 60_000 {
            100
        } else if max_cpu >= 82_000 {
            0
        } else {
            ((82_000 - max_cpu) * 100 / 22_000) as i32
        };
        hr = hr.min(c);
    }
    if max_skin == 0 && max_cpu == 0 {
        let bt = charge::battery_temp();
        if bt > 0 {
            let b = if bt <= 37 {
                100
            } else if bt >= 45 {
                0
            } else {
                ((45 - bt) * 100 / 8) as i32
            };
            hr = hr.min(b);
        }
    }
    st().adpf.headroom_pct = hr.clamp(0, 100);
    st().adpf.headroom_pct
}

// ------------------------------------------------------------ 线程角色识别 ----
fn is_exempt_comm(comm: &str) -> bool {
    const EXEMPT: [&str; 12] = [
        "Audio",
        "AAudio",
        "oboe",
        "FMOD",
        "Wwise",
        "AkSound",
        "MediaCodec",
        "ExoPlayer",
        "CodecLooper",
        "Binder",
        "RenderWorker",
        "CompositorTile",
    ];
    EXEMPT.iter().any(|k| comm.contains(k))
}

fn is_critical_comm(comm: &str) -> bool {
    if is_exempt_comm(comm) {
        return false;
    }
    const CRIT: [&str; 21] = [
        "RenderThread",
        "hwuiTask",
        "GPU completion",
        "UnityMain",
        "UnityGfx",
        "GameThread",
        "RHIThread",
        "RHISubmissionTh",
        "RHIInterruptThr",
        "ForegroundWorke",
        "TaskGraphHP",
        "VulkanThread",
        "GLThread",
        "Compositor",
        "Chrome_InProcGp",
        "CrRendererMain",
        "surfaceflinger",
        "RenderEngine",
        "UniRenderEngine",
        "ThreadedRender",
        "mali-cmar",
    ];
    CRIT.iter().any(|k| comm.contains(k))
}

/// 仅压缩纯后台/吞吐型非关键子线程；显式豁免音频、解码、渲染工作线程与 Binder 同步 IPC！
fn is_worker_comm(comm: &str) -> bool {
    if is_exempt_comm(comm) {
        return false;
    }
    const WORK: [&str; 20] = [
        "AsyncTask",
        "OkHttp",
        "HeapTaskDaemon",
        "ReferenceQueue",
        "Finalizer",
        "Jit thread",
        "ThreadPool",
        "Job.worker",
        "DefaultDispatch",
        "pool-",
        "RxCached",
        "BgThread",
        "IOThread",
        "Cronet",
        "BackgroundWorke",
        "AsyncLoading",
        "ShaderCompile",
        "PoolThread",
        "HTTPThread",
        "HttpManager",
    ];
    WORK.iter().any(|k| comm.contains(k))
}

fn verify_surfaceflinger_pid(pid: i64) -> bool {
    if pid <= 1 {
        return false;
    }
    if rdline(&format!("{}/{}/comm", st().p.proc_, pid)).as_deref() != Some("surfaceflinger") {
        return false;
    }
    // 真实 /proc 下核验 exe 路径或 system uid(1000)，防止普通应用 prctl(PR_SET_NAME) 冒充
    if is_real_proc() {
        if let Ok(exe) = fs::read_link(format!("/proc/{}/exe", pid)) {
            return exe.to_string_lossy() == "/system/bin/surfaceflinger";
        }
        return false;
    }
    true
}

fn find_sf_pid(now: u64) -> i64 {
    if st().c.adpf_sf_enable == 0 {
        st().adpf.sf_pid = 0;
        return 0;
    }
    let cur = st().adpf.sf_pid;
    if verify_surfaceflinger_pid(cur) {
        return cur;
    }
    if st().adpf.sf_checked_ms != 0 && now.saturating_sub(st().adpf.sf_checked_ms) < 30_000 {
        return 0;
    }
    st().adpf.sf_checked_ms = now;
    // 依次检查 display / top-app / foreground cgroup（覆盖 Android 15-17 各厂商摆放位置）
    for g in ["display", "top-app", "foreground"] {
        let p = format!("{}/{}/cgroup.procs", st().p.cpuset, g);
        let procs = read_all(&p).unwrap_or_default();
        for line in procs.lines() {
            let pid = parse_leading_num(line);
            if verify_surfaceflinger_pid(pid) {
                st().adpf.sf_pid = pid;
                return pid;
            }
        }
    }
    st().adpf.sf_pid = 0;
    0
}

fn scan_threads(fg_pid: i64, now: u64, force: bool, scan_gap_ms: u64) {
    let pid_changed = fg_pid != st().adpf.fg_pid;
    let sf_toggled = st().c.adpf_sf_enable == 0 && st().adpf.sf_pid > 0;
    if !force && !pid_changed && !sf_toggled && now.saturating_sub(st().adpf.scan_last_ms) < scan_gap_ms {
        return;
    }
    st().adpf.fg_pid = fg_pid;
    st().adpf.scan_last_ms = now;

    let mut crits: Vec<(i64, i32, u64)> = Vec::with_capacity(16);
    let mut workers: Vec<(i64, i32, u64)> = Vec::with_capacity(24);
    let own = unsafe { getpid() } as i64;

    if fg_pid > 1 && fg_pid != own {
        // 先显式收录前台主线程（tid == fg_pid），防止 >512 线程重度应用因目录无序遍历丢掉主线程
        let main_tid = fg_pid as i32;
        if let Some(st_t) = read_task_starttime(fg_pid, main_tid) {
            crits.push((fg_pid, main_tid, st_t));
        }
        let tdir = format!("{}/{}/task", st().p.proc_, fg_pid);
        if let Ok(rd) = fs::read_dir(&tdir) {
            for e in rd.flatten().take(512) {
                let Ok(tid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
                if tid == main_tid {
                    continue;
                }
                let comm = rdline(&format!("{}/{}/comm", tdir, tid)).unwrap_or_default();
                if is_critical_comm(&comm) {
                    if crits.len() < 12 {
                        if let Some(st_t) = read_task_starttime(fg_pid, tid) {
                            crits.push((fg_pid, tid, st_t));
                        }
                    }
                } else if is_worker_comm(&comm) && workers.len() < 24 {
                    if let Some(st_t) = read_task_starttime(fg_pid, tid) {
                        workers.push((fg_pid, tid, st_t));
                    }
                }
            }
        }
    }

    let sf_pid = find_sf_pid(now);
    if sf_pid > 1 && sf_pid != fg_pid {
        let tdir = format!("{}/{}/task", st().p.proc_, sf_pid);
        if let Ok(rd) = fs::read_dir(&tdir) {
            let mut added = 0usize;
            for e in rd.flatten().take(128) {
                if added >= 3 {
                    break;
                }
                let Ok(tid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
                let comm = rdline(&format!("{}/{}/comm", tdir, tid)).unwrap_or_default();
                if tid as i64 == sf_pid || comm == "RenderEngine" || comm == "UniRenderEngine" {
                    if let Some(st_t) = read_task_starttime(sf_pid, tid) {
                        crits.push((sf_pid, tid, st_t));
                        added += 1;
                    }
                }
            }
        }
    }

    // 差集精确还原：凡从托管集合掉出（切应用、重扫淘汰、adpf_sf_enable=0、线程退出）的 TID 立即还原并清缓存
    let mut new_set: HashSet<i32> = HashSet::with_capacity(crits.len() + workers.len());
    for &(_, t, _) in crits.iter().chain(workers.iter()) {
        new_set.insert(t);
    }
    let dropped_touched: Vec<i32> = st()
        .adpf
        .touched
        .keys()
        .copied()
        .filter(|t| !new_set.contains(t))
        .collect();
    for tid in dropped_touched {
        if let Some(rec) = st().adpf.touched.remove(&tid) {
            st().adpf.journal_dirty = true;
            restore_one_tid(tid, rec);
        }
    }
    st().adpf.stats.retain(|t, _| new_set.contains(t));
    st().adpf.fd_lru.retain_keys(|k| {
        k.rsplit_once("/task/")
            .and_then(|(_, tail)| tail.split('/').next())
            .and_then(|s| s.parse::<i32>().ok())
            .map(|t| new_set.contains(&t))
            .unwrap_or(false)
    });

    st().adpf.crit_tids = crits;
    st().adpf.worker_tids = workers;
    persist_adpf_journal();
}

// ------------------------------------------------------------ schedstat 采样 & PID ----
fn read_schedstat(pid: i64, tid: i32) -> Option<(u64, u64, u64)> {
    let p = format!("{}/{}/task/{}/schedstat", st().p.proc_, pid, tid);
    if !is_real_proc() && !exists(&p) {
        st().adpf.fd_lru.invalidate_contains(&format!("/task/{}/", tid));
        return None;
    }
    let line = st().adpf.fd_lru.read_line(&p, 256)?;
    let mut it = line.split_whitespace();
    let exec_ns = it.next()?.parse::<u64>().ok()?;
    let delay_ns = it.next()?.parse::<u64>().ok()?;
    let pcount = it.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    Some((exec_ns, delay_ns, pcount))
}

/// 采样关键线程 schedstat 增量，过滤 C-state 微唤醒假延迟，返回 (active, worst_actual_us, worst_delay_us, max_busy_pct)
fn sample_critical_pressure(now: u64, target_us: i64) -> (bool, i64, i64, i32) {
    let crits = st().adpf.crit_tids.clone();
    let mut any_active = false;
    let mut worst_actual_us = 0i64;
    let mut worst_delay_us = 0i64;
    let mut max_busy = 0i32;

    for (pid, tid, _) in crits {
        let Some((exec_ns, delay_ns, pcount)) = read_schedstat(pid, tid) else {
            st().adpf.stats.remove(&tid);
            continue;
        };
        let prev = st().adpf.stats.insert(tid, SchedStat { exec_ns, delay_ns, pcount, ts_ms: now });
        let Some(p) = prev else { continue };
        let dt_ms = now.saturating_sub(p.ts_ms);
        if !(20..=5000).contains(&dt_ms) {
            continue;
        }
        let d_exec = exec_ns.saturating_sub(p.exec_ns);
        let d_delay = delay_ns.saturating_sub(p.delay_ns);
        let d_cnt = pcount.saturating_sub(p.pcount);
        let dt_ns = dt_ms * 1_000_000;
        let busy_ratio = d_exec as f64 / dt_ns as f64;

        // 严格静态活跃过滤：同时要求累计运行 >=2ms 且窗口占用 >=2%，避免 1s 空闲窗口 2ms 微唤醒引发假卡顿
        if d_exec < 2_000_000 || busy_ratio < 0.02 {
            continue;
        }
        any_active = true;

        let total = d_exec.saturating_add(d_delay).max(1);
        let delay_ratio = d_delay as f64 / total as f64;
        let slice_delay_us = (d_delay / d_cnt.max(1)) / 1000;
        let busy_pct = (busy_ratio * 100.0).clamp(0.0, 100.0) as i32;
        if busy_pct > max_busy {
            max_busy = busy_pct;
        }
        let delay_us = (d_delay / 1000) as i64;
        if delay_us > worst_delay_us {
            worst_delay_us = delay_us;
        }

        // 仅当绝对排队延迟 >=1ms 且单次切片等待 >=400us 时才计入排队饥饿压力
        let p_wait = if d_delay >= 1_000_000 && slice_delay_us >= 400 { delay_ratio / 0.14 } else { 0.0 };
        let p_slice = if d_delay >= 1_000_000 && slice_delay_us >= 400 {
            slice_delay_us as f64 / 1400.0
        } else {
            0.0
        };
        let p_busy = busy_ratio / 0.72;
        let pressure = p_wait.max(p_slice).max(p_busy).clamp(0.25, 3.0);
        let actual_us = (target_us as f64 * pressure) as i64;
        if actual_us > worst_actual_us {
            worst_actual_us = actual_us;
        }
    }
    (any_active, worst_actual_us, worst_delay_us, max_busy)
}

/// 归一化速度式非对称 PID + Heuristic Boost（无双积分器振荡，跨 60~240Hz 增益一致）
fn pid_step(prof: &AdpfProfile, actual_us: i64, target_us: i64, active: bool, headroom_pct: i32, now: u64, sample_gap: u64) {
    st().adpf.records.push(actual_us, target_us, active);

    let low_act = st().adpf.records.is_low_activity();
    let smooth_ok = st().adpf.records.smooth_streak >= 6;
    let missed = st().adpf.records.missed_cycles;
    let max_dur = st().adpf.records.max_duration_us();
    let ratio = st().adpf.records.max_to_avg_ratio();
    let old_lvl = st().adpf.jank_level;

    // 关键修复：低活跃 / 连续 6 帧流畅 / missed==0 / max<=target 时直接回到 LIGHT，彻底杜绝 Moderate/Severe 长期滞留
    let new_lvl = if low_act || smooth_ok || missed == 0 || max_dur <= target_us {
        JankLevel::Light
    } else if missed < prof.hboost_mod_jank {
        if old_lvl == JankLevel::Light || ratio < 1.5 {
            JankLevel::Light
        } else {
            JankLevel::Moderate
        }
    } else if missed < prof.hboost_sev_jank {
        JankLevel::Moderate
    } else {
        JankLevel::Severe
    };
    st().adpf.jank_level = new_lvl;

    if !active {
        if st().adpf.pid_uclamp_min > prof.uclamp_min_low {
            let step = (st().adpf.pid_uclamp_min / 3).max(48);
            st().adpf.pid_uclamp_min = st().adpf.pid_uclamp_min.saturating_sub(step).max(prof.uclamp_min_low);
        }
        st().adpf.pid_prev_err = 0;
        let val = st().adpf.pid_uclamp_min;
        if val > 0 {
            vote_set(VoteSlot::CpuPid, val, UCLAMP_MAX_DEFAULT, now, 1200);
        } else {
            st().adpf.votes[VoteSlot::CpuPid as usize].active = false;
        }
        return;
    }

    // 归一化千分比误差（完全消除不同屏幕刷新率下的增益 4x~16x 漂移）
    let err_pm = (actual_us - target_us).saturating_mul(1000) / target_us.max(1000);
    let deriv_pm = err_pm - st().adpf.pid_prev_err;
    st().adpf.pid_prev_err = err_pm;

    let span = (prof.hboost_sev_jank - prof.hboost_mod_jank).max(1) as f64;
    let jank_factor = match new_lvl {
        JankLevel::Light => 0.0,
        JankLevel::Moderate => ((missed - prof.hboost_mod_jank).max(0) as f64 / span).clamp(0.0, 1.0),
        JankLevel::Severe => 1.0,
    };
    let pid_pu_eff = prof.pid_pu + jank_factor * (prof.hboost_sev_pu.min(prof.pid_pu) - prof.pid_pu);

    // 单层速度式非对称 PID：pid_uclamp_min 本身即带硬限幅抗饱和的积分状态，绝无双积分器振荡
    let p_step = (if err_pm > 0 { prof.pid_po } else { pid_pu_eff }) * (err_pm as f64 / 100.0);
    let d_step = (if deriv_pm > 0 { prof.pid_do } else { prof.pid_du }) * (deriv_pm as f64 / 100.0);
    let delta = (p_step + d_step) as i64;

    let hr_scale = (55 + 45 * headroom_pct.clamp(0, 100) / 100) as u32;
    let floor = prof.uclamp_min_low
        + ((prof.hboost_floor_max.saturating_sub(prof.uclamp_min_low)) as f64 * jank_factor) as u32;
    let raw_ceil = prof.uclamp_min_high
        + ((prof.hboost_ceil_max.saturating_sub(prof.uclamp_min_high)) as f64 * jank_factor) as u32;
    let ceil = (raw_ceil * hr_scale / 100).max(floor.max(128)).min(1024);

    let next_min = (st().adpf.pid_uclamp_min as i64 + delta).clamp(floor as i64, ceil as i64) as u32;
    st().adpf.pid_uclamp_min = next_min;

    if next_min > 0 {
        let ttl = (sample_gap.saturating_mul(4)).clamp(1500, 4000);
        vote_set(VoteSlot::CpuPid, next_min, UCLAMP_MAX_DEFAULT, now, ttl);
    } else {
        st().adpf.votes[VoteSlot::CpuPid as usize].active = false;
    }
}

// ------------------------------------------------------------ 多票仲裁与落盘 ----
fn vote_set(slot: VoteSlot, min: u32, max: u32, now: u64, duration_ms: u64) {
    let min_c = min.min(1024);
    let max_c = max.clamp(min_c, 1024);
    st().adpf.votes[slot as usize] = CpuVote {
        active: true,
        start_ms: now,
        duration_ms,
        uclamp_min: min_c,
        uclamp_max: max_c,
    };
}

fn aggregate_critical(now: u64) -> u32 {
    let mut mn = UCLAMP_MIN_DEFAULT;
    for s in [VoteSlot::CpuPid, VoteSlot::CpuLoadUp, VoteSlot::CpuLoadReset] {
        let v = st().adpf.votes[s as usize];
        if v.is_live(now) {
            mn = mn.max(v.uclamp_min);
        }
    }
    mn
}

fn aggregate_worker(now: u64) -> u32 {
    let v = st().adpf.votes[VoteSlot::PowerEfficiency as usize];
    if v.is_live(now) { v.uclamp_max.min(1024) } else { UCLAMP_MAX_DEFAULT }
}

fn apply_votes(now: u64, force_workers: bool) {
    let cmin = aggregate_critical(now);
    let wmax = aggregate_worker(now);
    st().adpf.eff_uclamp_min = cmin;
    st().adpf.eff_worker_max = wmax;

    let crits = st().adpf.crit_tids.clone();
    for (pid, tid, st_t) in crits {
        apply_critical_min(pid, tid, st_t, cmin);
    }
    // 消除 100ms 轮询/触控下对 24 个未变动 worker 线程的冗余 /proc + sched_getattr 开销：
    // 仅在强制刷新、wmax 变动、存在未纳管新 worker 或距上次刷新 >= 2s 时执行 worker 写入。
    let workers = st().adpf.worker_tids.clone();
    let has_unowned = workers
        .iter()
        .any(|&(_, tid, _)| st().adpf.touched.get(&tid).and_then(|r| r.owned_max) != Some(wmax));
    let need_workers = force_workers
        || wmax != st().adpf.worker_apply_wmax
        || has_unowned
        || st().adpf.worker_apply_ms == 0
        || now.saturating_sub(st().adpf.worker_apply_ms) >= 2000;
    if need_workers {
        for (pid, tid, st_t) in workers {
            apply_worker_max(pid, tid, st_t, wmax);
        }
        st().adpf.worker_apply_ms = now;
        st().adpf.worker_apply_wmax = wmax;
    }
    persist_adpf_journal();
}

// ------------------------------------------------------------ 外部事件与主入口 ----
fn is_enabled_for_scene() -> Option<(&'static str, AdpfProfile)> {
    if st().c.enable == 0 || st().c.adpf_enable == 0 || st().rt.sched_paused || !st().rt.screen {
        return None;
    }
    let cur = st().rt.cur.clone();
    if cur.is_empty() || cur == "off" || cur == "sched_off" || cur == "sleep" {
        return None;
    }
    let game_adpf = cur == "game" && st().c.game_mode == "adpf";
    let prof = profile_for(&cur, game_adpf)?;
    let tag = match cur.as_str() {
        "daily" => "daily",
        "battery" => "battery",
        "perf" => "perf",
        "camera" => "camera",
        "custom" => "custom",
        "game" => "game-adpf",
        _ => "off",
    };
    Some((tag, prof))
}

/// 仅当 ADPF 确有活跃 uclamp_min 抬升或活跃期严重掉帧时才协同放开全局频率护栏
pub fn needs_cap_lift() -> bool {
    st().adpf.active
        && st().rt.screen
        && (st().adpf.eff_uclamp_min > 0
            || (st().adpf.jank_level == JankLevel::Severe && !st().adpf.records.is_low_activity()))
}

pub fn on_touch(now_inst: Instant) {
    let Some((_, prof)) = is_enabled_for_scene() else { return };
    if prof.uclamp_min_load_up == 0 {
        return;
    }
    let now = now_ms(now_inst);
    let hr = update_thermal_headroom(now, 2000);
    let boost = (prof.uclamp_min_load_up * (65 + 35 * hr as u32 / 100) / 100).min(1024);
    vote_set(VoteSlot::CpuLoadUp, boost, UCLAMP_MAX_DEFAULT, now, 260);
    let pid = fg::top_pid();
    scan_threads(pid, now, false, 2000);
    apply_votes(now, false);
    let soon = now_inst + Duration::from_millis(prof.sample_fast_ms);
    st().adpf.next_due = Some(st().adpf.next_due.map(|d| d.min(soon)).unwrap_or(soon));
}

/// 必须在 apply_profile(&want) 之后调用，确保 st().rt.cur 已是新目标场景；
/// 尊重 launch_boost 开关；pid <= 1 时主动清理旧前台托管线程，绝不误刷旧应用。
pub fn on_app_switch(now_inst: Instant, pid: i64, allow_launch_boost: bool) {
    let Some((_, prof)) = is_enabled_for_scene() else { return };
    let now = now_ms(now_inst);
    st().adpf.records.reset();
    st().adpf.jank_level = JankLevel::Light;
    st().adpf.pid_prev_err = 0;
    st().adpf.pid_uclamp_min = prof.uclamp_min_low;
    st().adpf.votes[VoteSlot::CpuPid as usize].active = false;
    // 若同拍 apply_profile 刚扫过同一 PID（<50ms），避免重复遍历 /proc/<pid>/task
    let just_scanned_same = pid == st().adpf.fg_pid && st().adpf.scan_last_ms > 0 && now.saturating_sub(st().adpf.scan_last_ms) < 50;
    if !just_scanned_same {
        scan_threads(pid, now, true, 0);
    }
    if allow_launch_boost && prof.uclamp_min_load_reset > 0 && pid > 1 {
        let hr = update_thermal_headroom(now, 2000);
        let boost = (prof.uclamp_min_load_reset * (65 + 35 * hr as u32 / 100) / 100).min(1024);
        vote_set(VoteSlot::CpuLoadReset, boost, UCLAMP_MAX_DEFAULT, now, 600);
    } else {
        st().adpf.votes[VoteSlot::CpuLoadReset as usize].active = false;
    }
    let prev_lift = needs_cap_lift();
    apply_votes(now, !just_scanned_same);
    if needs_cap_lift() != prev_lift {
        crate::policy::update_caps(now_inst);
    }
    if st().adpf.votes[VoteSlot::CpuLoadReset as usize].is_live(now) {
        let soon = now_inst + Duration::from_millis(prof.sample_fast_ms);
        st().adpf.next_due = Some(st().adpf.next_due.map(|d| d.min(soon)).unwrap_or(soon));
    }
}

pub fn next_wake(now: Instant) -> Option<Instant> {
    if st().c.enable == 0 || st().c.adpf_enable == 0 || !st().adpf.active || !st().rt.screen {
        return None;
    }
    st().adpf.next_due.map(|d| d.max(now))
}

pub fn tick(now_inst: Instant) {
    let Some((tag, prof)) = is_enabled_for_scene() else {
        if st().adpf.active || !st().adpf.touched.is_empty() {
            restore_all();
        }
        st().adpf.mode_tag = "off".into();
        st().adpf.next_due = None;
        return;
    };

    let now = now_ms(now_inst);
    st().adpf.active = true;
    st().adpf.mode_tag = tag.into();

    let busy_mode = st().rt.interactive
        || st().adpf.eff_uclamp_min > 0
        || st().adpf.jank_level != JankLevel::Light
        || tag == "game-adpf";
    let scan_gap = if busy_mode { 2000 } else { 5000 };
    let thermal_gap = if busy_mode { 2000 } else { 5000 };

    let fg_pid = fg::top_pid();
    scan_threads(fg_pid, now, false, scan_gap);

    let hr = update_thermal_headroom(now, thermal_gap);
    let wmax = (prof.worker_uclamp_max * (65 + 35 * hr as u32 / 100) / 100).clamp(180, 1024);
    vote_set(VoteSlot::PowerEfficiency, 0, wmax, now, 6000);

    let sample_gap = if busy_mode { prof.sample_fast_ms } else { prof.sample_idle_ms };
    if st().adpf.sample_last_ms == 0 || now.saturating_sub(st().adpf.sample_last_ms) >= sample_gap {
        st().adpf.sample_last_ms = now;
        let target_us = target_duration_us();
        let (has_work, actual_us, delay_us, busy_pct) = sample_critical_pressure(now, target_us);
        st().adpf.last_delay_us = delay_us;
        st().adpf.last_busy_pct = busy_pct;
        pid_step(&prof, actual_us, target_us, has_work, hr, now, sample_gap);
    }

    for s in [VoteSlot::CpuLoadUp, VoteSlot::CpuLoadReset] {
        let v = &mut st().adpf.votes[s as usize];
        if v.active && !v.is_live(now) {
            v.active = false;
        }
    }

    let prev_lift = needs_cap_lift();
    apply_votes(now, false);
    if needs_cap_lift() != prev_lift {
        crate::policy::update_caps(now_inst);
    }

    // 低唤醒设计：亮屏空闲且无瞬态/PID 活跃票时，next_due = None（直接复用 1Hz housekeeping，零额外唤醒）
    let has_transient = st().adpf.votes[VoteSlot::CpuLoadUp as usize].is_live(now)
        || st().adpf.votes[VoteSlot::CpuLoadReset as usize].is_live(now);
    let need_fast = st().rt.interactive
        || has_transient
        || st().adpf.eff_uclamp_min > 0
        || st().adpf.jank_level != JankLevel::Light
        || tag == "game-adpf";
    if !need_fast {
        st().adpf.next_due = None;
        return;
    }

    let mut next_ms = if has_transient || st().rt.interactive || st().adpf.jank_level != JankLevel::Light || tag == "game-adpf" {
        prof.sample_fast_ms
    } else {
        prof.sample_idle_ms
    };
    for s in [VoteSlot::CpuPid, VoteSlot::CpuLoadUp, VoteSlot::CpuLoadReset] {
        let v = st().adpf.votes[s as usize];
        if v.is_live(now) {
            let left = v.deadline().saturating_sub(now);
            if left > 0 && left < next_ms {
                next_ms = left;
            }
        }
    }
    st().adpf.next_due = Some(now_inst + Duration::from_millis(next_ms.clamp(50, 1000)));
}

pub fn restore_all() {
    release_all_touched();
    let a = &mut st().adpf;
    a.active = false;
    a.mode_tag = "off".into();
    a.fg_pid = 0;
    a.sf_pid = 0;
    a.sf_checked_ms = 0;
    a.scan_last_ms = 0;
    a.sample_last_ms = 0;
    a.thermal_last_ms = 0;
    a.worker_apply_ms = 0;
    a.worker_apply_wmax = UCLAMP_MAX_DEFAULT;
    a.crit_tids.clear();
    a.worker_tids.clear();
    a.stats.clear();
    a.mock_uclamp.clear();
    a.fd_lru.close_all();
    a.votes = [CpuVote::default(); 4];
    a.pid_uclamp_min = 0;
    a.pid_prev_err = 0;
    a.eff_uclamp_min = 0;
    a.eff_worker_max = UCLAMP_MAX_DEFAULT;
    a.jank_level = JankLevel::Light;
    a.last_delay_us = 0;
    a.last_busy_pct = 0;
    a.records.reset();
    a.next_due = None;
}

// ------------------------------------------------------------ 状态与诊断输出 ----
pub fn status_lines() -> String {
    let s = &*st();
    let a = &s.adpf;
    let c = &s.c;
    format!(
        "cfg_adpf_enable={}\nadpf_active={}\nadpf_mode={}\nadpf_uclamp_min={}\nadpf_worker_max={}\nadpf_jank={}\nadpf_headroom={}\nadpf_crit_tids={}\nadpf_work_tids={}\nadpf_delay_us={}\nadpf_busy_pct={}\nadpf_syscalls={}\n",
        c.adpf_enable,
        a.active as i32,
        if a.mode_tag.is_empty() { "off" } else { a.mode_tag.as_str() },
        a.eff_uclamp_min,
        a.eff_worker_max,
        a.jank_level.as_str(),
        if a.headroom_pct == 0 && !a.active { 100 } else { a.headroom_pct },
        a.crit_tids.len(),
        a.worker_tids.len(),
        a.last_delay_us,
        a.last_busy_pct,
        a.syscalls_ok,
    )
}

pub fn doctor_lines() -> String {
    let target_us = target_duration_us();
    let schedstat = rdline(&format!("{}/sys/kernel/sched_schedstats", st().p.proc_)).unwrap_or_else(|| "-".into());
    let s = &*st();
    let a = &s.adpf;
    format!(
        "adpf enable={} active={} mode={} target_us={} schedstats={} headroom={}% skin={:.1}℃ cpu={:.1}℃\n  uclamp_min={} worker_max={} jank={} delay={}us busy={}% crit={} work={} touched={} syscalls={}/{} native_keep={} fd_lru={}/{}({})\n",
        s.c.adpf_enable,
        a.active as i32,
        if a.mode_tag.is_empty() { "off" } else { a.mode_tag.as_str() },
        target_us,
        schedstat,
        if a.headroom_pct == 0 && !a.active { 100 } else { a.headroom_pct },
        a.skin_temp_mc as f64 / 1000.0,
        a.cpu_temp_mc as f64 / 1000.0,
        a.eff_uclamp_min,
        a.eff_worker_max,
        a.jank_level.as_str(),
        a.last_delay_us,
        a.last_busy_pct,
        a.crit_tids.len(),
        a.worker_tids.len(),
        a.touched.len(),
        a.syscalls_ok,
        a.syscalls_err,
        a.native_preserved,
        a.fd_lru.hits,
        a.fd_lru.misses,
        a.fd_lru.len(),
    )
}
