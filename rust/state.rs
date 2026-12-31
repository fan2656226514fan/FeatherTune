// ============================================================================
//  state.rs —— 全局状态（v6.0 零硬限频三支柱 + Scene 风格核心分配）
//
//  守护进程是单线程事件循环，所有入口（tick、socket、inotify、输入事件）
//  都在同一线程串行执行，因此用一个全局 State + st() 访问，不加锁。
//  不变量：任何代码都不能跨线程调用 st()。
// ============================================================================
#![allow(static_mut_refs)]

use std::fs::File;
use std::time::Instant;

pub const APP_VER: &str = "v6.0.2";
pub const APP_VC: i32 = 60002;
pub const MAX_POL: usize = 8;
pub const MAX_APPS: usize = 256;
pub const MAX_LABELS: usize = 1024;
pub const MAX_GAMES: usize = 2048;

// ------------------------------------------------------------------- 路径 ----
#[derive(Default, Clone)]
pub struct Paths {
    pub data: String,
    pub moddir: String,
    pub cpu: String,
    pub cpuset: String,
    pub cpuctl: String,
    pub cset_node: String,
    pub sys: String,
    pub proc_: String,
    pub dev: String,
    pub hm: String,
    pub conf: String,
    pub games: String,
    pub corealloc: String,
    pub apps: String,
    pub labels: String,
    pub state: String,
    pub log: String,
    pub pid: String,
    pub sock: String,
    pub journal: String,
    pub bright: String,
}

fn env_or(k: &str, def: &str) -> String {
    match std::env::var(k) {
        Ok(v) if !v.is_empty() => v,
        _ => def.to_string(),
    }
}

pub fn path_init() -> Paths {
    let mut p = Paths::default();
    p.data = env_or("FEATHER_DATA", "/data/adb/feather");
    p.moddir = env_or("FEATHER_MODDIR", "/data/adb/modules/feather_tune");
    p.cpu = env_or("FEATHER_CPU_ROOT", "/sys/devices/system/cpu");
    p.cpuset = match std::env::var("FEATHER_CGROUP_ROOT") {
        Ok(v) if !v.is_empty() => v,
        _ if std::path::Path::new("/dev/cpuset/top-app").exists() => "/dev/cpuset".into(),
        _ => "/sys/fs/cgroup".into(),
    };
    p.cpuctl = match std::env::var("FEATHER_CPUCTL_ROOT") {
        Ok(v) if !v.is_empty() => v,
        _ if std::path::Path::new("/dev/cpuctl/top-app").exists() => "/dev/cpuctl".into(),
        _ => p.cpuset.clone(),
    };
    p.cset_node = if std::path::Path::new(&format!("{}/background/cpus", p.cpuset)).exists() {
        "cpus".into()
    } else {
        "cpuset.cpus".into()
    };
    p.sys = env_or("FEATHER_SYS_ROOT", "/sys");
    p.proc_ = env_or("FEATHER_PROC_ROOT", "/proc");
    p.dev = env_or("FEATHER_DEV_ROOT", "/dev");
    p.hm = env_or("FEATHER_HMBIRD_SYS", "/proc/sys/hmbird_II");
    p.conf = format!("{}/config.ini", p.data);
    p.games = format!("{}/games.conf", p.data);
    p.corealloc = format!("{}/corealloc.conf", p.data);
    p.apps = format!("{}/apps.conf", p.data);
    p.labels = format!("{}/labels.conf", p.data);
    p.state = format!("{}/state", p.data);
    p.log = format!("{}/feather.md", p.data);
    p.pid = format!("{}/featherd-daemon.pid", p.data);
    p.sock = format!("{}/control.sock", p.data);
    p.journal = format!("{}/.restore.journal", p.data);
    p
}

// ------------------------------------------------------------------- 配置 ----
#[derive(Clone)]
pub struct Cfg {
    pub enable: i32,
    pub mode: String,
    pub intensity: i32,
    pub auto_game: i32,
    pub screen_off_saver: i32,
    pub touch_aware: i32,
    pub touch_hold_ms: i32,
    pub launch_boost: i32,
    pub boost_ms: i32,
    pub game_mode: String, // "official" | "scx"
    pub log_level: i32,
    pub daemon_pin: i32,
    // 动态负载调度中枢（零硬限频）
    pub hub_dynamic: i32,
    pub hub_starve_guard: i32,
    // sched_ext (scx_feather) 主调度闭环 + 无损 WALT/EAS 回退 + 热裕量护栏
    pub scx_enable: i32,
    pub scx_compaction: i32,
    pub scx_prime_bias: i32,
    pub scx_preempt: i32,
    pub scx_thermal_guard: i32,
    // Scene 风格 CPU 核心分配（全局 4 分组 + 单应用整进程 cpuset，零线程规则）
    pub core_alloc: i32,
    pub core_alloc_game_yield: i32,
}

impl Default for Cfg {
    fn default() -> Self {
        Cfg {
            enable: 1,
            mode: "auto".into(),
            intensity: 50,
            auto_game: 1,
            screen_off_saver: 1,
            touch_aware: 1,
            touch_hold_ms: 1500,
            launch_boost: 1,
            boost_ms: 3000,
            game_mode: "official".into(),
            log_level: 1,
            daemon_pin: 1,
            hub_dynamic: 1,
            hub_starve_guard: 1,
            scx_enable: 1,
            scx_compaction: 1,
            scx_prime_bias: 50,
            scx_preempt: 1,
            scx_thermal_guard: 1,
            core_alloc: 0,
            core_alloc_game_yield: 1,
        }
    }
}

// ------------------------------------------------------------------- 拓扑 ----
#[derive(Clone, Default)]
pub struct Policy {
    pub path: String,
    pub name: String,
    pub max: i64,
    pub min: i64,
    pub freq: Vec<i64>,
    pub cpus: Vec<u32>,
    pub capacity: i64,
}

// ----------------------------------------------------------------- 文件表 ----
#[derive(Clone)]
pub struct AppRule {
    pub pkg: String,
    pub mode: String,
    pub perf: i32,
    pub prime: i32,
}

#[derive(Clone)]
pub struct Label {
    pub pkg: String,
    pub name: String,
}

#[derive(Clone)]
pub struct JournalEntry {
    pub path: String,
    pub orig: String,
}

// --------------------------------------------------------------- 运行时 ----
#[derive(Default)]
pub struct Runtime {
    pub cur: String,
    pub cand: String,
    pub cand_since: Option<Instant>,
    pub last_fg: String,
    pub burst_until: Option<Instant>,
    pub touch_down: bool,
    pub touch_last: Option<Instant>,
    pub interactive: bool,
    pub screen: bool,
    pub screen_since: Option<Instant>,
    pub screen_recheck: Vec<Instant>,
    pub start_ts: i64,
    pub last_batt: i64,
    pub last_temp: i64,
    pub last_status: String,
    pub reason: String,
    pub cfg_changed: bool,
    pub state_sig: u64,
    pub state_written: Option<Instant>,
    pub app_idx: isize,
    pub app_sig: Option<(String, String, i32, i32)>,
}

#[derive(Default)]
pub struct FgState {
    pub cands: Vec<(i64, String, i32)>,
    pub sig: u64,
    pub cache: String,
    pub source: i32,
    pub fail_n: u32,
    pub last_dumpsys: Option<Instant>,
    pub ime: String,
    pub ime_loaded: bool,
    pub refreshed: Option<Instant>,
}

#[derive(Default)]
pub struct HmState {
    pub present: bool,
}

pub struct InputDev {
    pub file: File,
    pub path: String,
    pub name: String,
    pub touch: bool,
    pub power: bool,
    pub muted_until: Option<Instant>,
}

#[derive(Default)]
pub struct InputState {
    pub devs: Vec<InputDev>,
    pub scanned: bool,
    pub touch_ok: bool,
    pub key_ok: bool,
    pub events: u64,
}

#[derive(Default)]
pub struct EventState {
    pub ino_fd: i32,
    pub wd_topapp: i32,
    pub wd_data: i32,
    pub wd_mod: i32,
    pub wd_bright: i32,
    pub ok: bool,
}

// ------------------------------------------------------------------- 状态 ----
pub struct State {
    pub p: Paths,
    pub c: Cfg,
    pub trace: Option<String>,
    pub tz_off: i64,
    pub log_writes: u64,
    pub daemon: bool,

    pub pol: Vec<Policy>,
    pub idx_perf: isize,
    pub idx_prime: isize,
    pub idx_low: isize,
    pub uclamp_ok: bool,

    pub refresh: i64,
    pub model: String,
    pub market: String,
    pub device: String,
    pub platform: String,
    pub android: String,

    pub journal: Vec<JournalEntry>,
    pub rt: Runtime,
    pub fg: FgState,
    pub hm: HmState,
    pub input: InputState,
    pub ev: EventState,
    pub hub: crate::hub::HubState,
    pub scx: crate::scx::ScxState,
    pub ca: crate::corealloc::CoreAllocState,

    pub apps: Vec<AppRule>,
    pub labels: Vec<Label>,
    pub games: Vec<String>,
    pub apps_mtime: Option<(i64, i64)>,
    pub labels_mtime: Option<(i64, i64)>,
    pub games_mtime: Option<(i64, i64)>,
    pub conf_mtime: Option<(i64, i64)>,
}

impl State {
    fn fresh() -> State {
        State {
            p: Paths::default(),
            c: Cfg::default(),
            trace: None,
            tz_off: 0,
            log_writes: 0,
            daemon: false,
            pol: Vec::new(),
            idx_perf: -1,
            idx_prime: -1,
            idx_low: -1,
            uclamp_ok: true,
            refresh: 0,
            model: String::new(),
            market: String::new(),
            device: String::new(),
            platform: String::new(),
            android: String::new(),
            journal: Vec::new(),
            rt: Runtime { last_batt: -1, last_temp: -1, app_idx: -1, screen: true, ..Default::default() },
            fg: FgState::default(),
            hm: HmState::default(),
            input: InputState::default(),
            ev: EventState { ino_fd: -1, wd_topapp: -1, wd_data: -1, wd_mod: -1, wd_bright: -1, ..Default::default() },
            hub: crate::hub::HubState::fresh(),
            scx: crate::scx::ScxState::fresh(),
            ca: crate::corealloc::CoreAllocState::default(),
            apps: Vec::new(),
            labels: Vec::new(),
            games: Vec::new(),
            apps_mtime: None,
            labels_mtime: None,
            games_mtime: None,
            conf_mtime: None,
        }
    }
}

static mut ST: Option<State> = None;

#[cfg(test)]
pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 全局状态（单线程使用）
pub fn st() -> &'static mut State {
    unsafe {
        if ST.is_none() {
            ST = Some(State::fresh());
        }
        ST.as_mut().unwrap()
    }
}

pub fn state_init() {
    unsafe {
        ST = Some(State::fresh());
    }
    st().p = path_init();
    st().trace = std::env::var("FEATHER_WR_TRACE").ok().filter(|v| !v.is_empty());
}
