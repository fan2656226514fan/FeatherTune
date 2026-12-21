// ============================================================================
//  state.rs —— 全局状态
//
//  守护进程是单线程事件循环，所有入口（tick、socket、HTTP、inotify、输入事件）
//  都在同一线程串行执行，因此用一个全局 State + st() 访问，不加锁。
//  不变量：任何代码都不能跨线程调用 st()。
// ============================================================================
#![allow(static_mut_refs)]

use std::fs::File;
use std::time::Instant;

pub const APP_VER: &str = "v3.3.2";
pub const APP_VC: i32 = 30302;
pub const MAX_POL: usize = 8;
pub const MAX_RULES: usize = 64;
pub const MAX_SEEN: usize = 4096;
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
    pub rules: String,
    pub corealloc: String,
    pub apps: String,
    pub labels: String,
    pub icons: String,
    pub state: String,
    pub log: String,
    pub pid: String,
    pub sock: String,
    pub web: String,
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
    // cpuset：Android 多在 /dev/cpuset（v1，节点 cpus）；cpu 控制器（uclamp）在 /dev/cpuctl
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
    p.rules = format!("{}/rules.conf", p.data);
    p.corealloc = format!("{}/corealloc.conf", p.data);
    p.apps = format!("{}/apps.conf", p.data);
    p.labels = format!("{}/labels.conf", p.data);
    p.icons = format!("{}/icons", p.data);
    p.state = format!("{}/state", p.data);
    p.log = format!("{}/feather.log", p.data);
    p.pid = format!("{}/featherd-daemon.pid", p.data);
    p.sock = format!("{}/control.sock", p.data);
    p.journal = format!("{}/.restore.journal", p.data);
    p.web = env_or("FEATHER_WEBROOT", &format!("{}/webroot", p.moddir));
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
    pub kill_boost: i32,
    pub thread_opt: i32,
    pub game_mode: String,
    pub game_min_pct: i32,
    pub hmbird_tune: i32,
    pub hm_coeff: String,
    pub hm_high: String,
    pub hm_heavy: String,
    pub hmbird_frame: i32,
    pub io_tune: i32,
    pub log_level: i32,
    pub daemon_pin: i32,
    pub charge_ctrl: i32,
    pub charge_knee_soc: i32,
    pub charge_temp_wall: i32,
    pub charge_resume_temp: i32,
    pub chg_curve: String,
    pub battery_cells: i32,
    // 多协议恒压充电加速与速度型 PI 温控闭环（默认关闭，仅 UFCS/PPS 接管，SVOOC 交还原厂）
    pub cvchg_enable: i32,
    pub cvchg_thermal_target: i32,
    pub cvchg_max_temp: i32,
    pub cvchg_resume_temp: i32,
    pub cvchg_setpoint: i32,
    pub cvchg_pps_setpoint: i32,
    pub cvchg_cap_max: i32,
    pub cvchg_pps_cap_max: i32,
    pub cvchg_derate_floor: i32,
    pub cvchg_kmod_enable: i32,
    pub cvchg_ladder_hook: i32,
    pub cvchg_full_hook: i32,
    pub cvchg_warm_hook: i32,
    pub cvchg_pdo_hook: i32,
    pub cvchg_timer_reset: i32,
    pub cvchg_peak_boost: i32,
    pub cvchg_ufcs_enable: i32,
    pub cvchg_vooc_enable: i32,
    pub cvchg_pps_enable: i32,
    pub cvchg_bypass_buck: i32,
    pub cvchg_shell_inject: i32,
    pub cvchg_shell_val: i32,
    // Google ADPF 范式主调度闭环（per-task sched_setattr uclamp + 非对称 PID + 热裕量）
    pub adpf_enable: i32,
    pub adpf_target_fps: i32,
    pub adpf_uclamp_min_max: i32,
    pub adpf_worker_max: i32,
    pub adpf_boost_load_up: i32,
    pub adpf_boost_launch: i32,
    pub adpf_sf_enable: i32,
    pub adpf_thermal_headroom: i32,
    // 纯内存一次性渲染/原生 ADPF 属性开关（默认全部关闭，不写 persist.*，还原与卸载自动清零）
    pub prop_sf_adpf: i32,
    pub prop_hwui_hint: i32,
    pub prop_adreno_no_aff: i32,
    // 核心分配双引擎（默认关闭；隔离 cpuset + sched_setaffinity 双写 + 双基线租约还原；风驰 official 默认让渡）
    pub core_alloc: i32,
    pub core_alloc_cpuset: i32,
    pub core_alloc_game_yield: i32,
    pub core_alloc_skip_self: i32,
    // OPLUS 内核按场景可选协同（默认全部关闭，写入前 fail-closed 记入 .restore.journal，退出/停用/崩溃自动还原）
    pub bouncing_guard: i32,
    pub game_opt_unlimit: i32,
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
            kill_boost: 0,
            thread_opt: 1,
            game_mode: "official".into(),
            game_min_pct: 42,
            hmbird_tune: 0,
            hm_coeff: "1152,1024".into(),
            hm_high: "56,60".into(),
            hm_heavy: "0,360,128".into(),
            hmbird_frame: 0,
            io_tune: 0,
            log_level: 1,
            daemon_pin: 1,
            charge_ctrl: 0,
            charge_knee_soc: 67,
            charge_temp_wall: 50,
            charge_resume_temp: 45,
            chg_curve: "36:100,38:88,40:78,42:66,44:55,50:50".into(),
            battery_cells: 0,
            cvchg_enable: 0,
            cvchg_thermal_target: 450,
            cvchg_max_temp: 500,
            cvchg_resume_temp: 480,
            cvchg_setpoint: 0,
            cvchg_pps_setpoint: 0,
            cvchg_cap_max: 0,
            cvchg_pps_cap_max: 5000,
            cvchg_derate_floor: 910,
            cvchg_kmod_enable: 1,
            cvchg_ladder_hook: 1,
            cvchg_full_hook: 0,
            cvchg_warm_hook: 1,
            cvchg_pdo_hook: 1,
            cvchg_timer_reset: 1,
            cvchg_peak_boost: 0,
            cvchg_ufcs_enable: 1,
            cvchg_vooc_enable: 1,
            cvchg_pps_enable: 1,
            cvchg_bypass_buck: 0,
            cvchg_shell_inject: 0,
            cvchg_shell_val: 360,
            adpf_enable: 1,
            adpf_target_fps: 0,
            adpf_uclamp_min_max: 640,
            adpf_worker_max: 512,
            adpf_boost_load_up: 320,
            adpf_boost_launch: 512,
            adpf_sf_enable: 1,
            adpf_thermal_headroom: 1,
            prop_sf_adpf: 0,
            prop_hwui_hint: 0,
            prop_adreno_no_aff: 0,
            core_alloc: 0,
            core_alloc_cpuset: 1,
            core_alloc_game_yield: 1,
            core_alloc_skip_self: 0,
            bouncing_guard: 0,
            game_opt_unlimit: 0,
        }
    }
}

// ------------------------------------------------------------------- 拓扑 ----
#[derive(Clone, Default)]
pub struct Policy {
    pub path: String,
    pub name: String,
    pub max: i64, // cpuinfo_max_freq
    pub min: i64, // cpuinfo_min_freq
    pub freq: Vec<i64>,
    pub cpus: Vec<u32>,
    pub capacity: i64,
}

// ----------------------------------------------------------------- 文件表 ----
#[derive(Clone)]
pub struct Rule {
    pub pkg: String,
    pub pat: String,
    pub target: String,
    pub re: crate::util::Regex,
}

#[derive(Clone)]
pub struct AppRule {
    pub pkg: String,
    pub mode: String,
    pub perf: i32,
    pub prime: i32,
    pub floor: i32,
    pub threads: i32,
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
    pub cap_pct: (i32, i32),
    pub reason: String,
    pub sched_paused: bool,
    pub cfg_changed: bool,
    pub state_sig: u64,
    pub state_written: Option<Instant>,
    pub app_idx: isize,
    pub app_sig: Option<(String, String, i32, i32, i32, i32)>,
}

#[derive(Default)]
pub struct FgState {
    pub cands: Vec<(i64, String, i32)>, // pid, 包名, oom_score_adj
    pub sig: u64,
    pub cache: String,
    pub source: i32, // 1=cgroup+adj 2=cgroup 启发式 3=dumpsys
    pub fail_n: u32,
    pub last_dumpsys: Option<Instant>,
    pub ime: String,
    pub ime_loaded: bool,
    pub refreshed: Option<Instant>,
}

#[derive(Default)]
pub struct HmState {
    pub present: bool,
    pub tuned: bool,
    pub seen: Vec<i64>,
    pub seen_pid: i64,
    pub threads_pinned: i64,
    pub prop_tids: Vec<(String, i64, u64)>, // (节点, tid, starttime)：退出游戏时先验 starttime 再清除
    pub aff_tids: Vec<(i64, u64)>,          // (tid, starttime)
}

#[derive(Default)]
pub struct BoostState {
    pub killed: i32,
    pub probed: i32,
    pub mode: i32,
    pub attempted: bool,
    pub targets: Option<Vec<String>>,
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

#[derive(Clone, Default)]
pub struct ChgNode {
    pub path: String,
    pub valid: bool,
    pub kind: i32, // 0=µA 1=mA 2=charger v2 current_now（息屏 HIDL 限流）
}

#[derive(Default)]
pub struct ChargeState {
    pub cur: ChgNode,
    pub suspend: ChgNode,
    pub ready: bool,
    pub active: bool,
    pub suspended: bool,
    pub last_pct: i32,
    pub gear: i32,
    pub orig_cur: i64,
    pub base_ma: i64,
    pub v2_written: i64,
    pub peak_w10: i64,
    pub peak_on_w10: i64,
    pub peak_off_w10: i64,
    pub cells: i32,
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
    pub req_max: [i64; MAX_POL],
    pub req_min: [i64; MAX_POL],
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
    pub boost: BoostState,
    pub input: InputState,
    pub ev: EventState,
    pub uev: crate::uevent::UeventState,
    pub chg: ChargeState,
    pub chglog: crate::chglog::ChgLogState,
    pub cv: crate::cvchg::CvChgState,
    pub adpf: crate::adpf::AdpfState,
    pub ca: crate::corealloc::CoreAllocState,
    pub props: crate::props::PropState,

    pub apps: Vec<AppRule>,
    pub labels: Vec<Label>,
    pub games: Vec<String>,
    pub rules: Vec<Rule>,
    pub apps_mtime: Option<(i64, i64)>,
    pub labels_mtime: Option<(i64, i64)>,
    pub games_mtime: Option<(i64, i64)>,
    pub rules_mtime: Option<(i64, i64)>,
    pub conf_mtime: Option<(i64, i64)>,

    pub http_port: i32,
    pub http_errno: i32,
    pub web_token: Option<String>,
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
            req_max: [0; MAX_POL],
            req_min: [0; MAX_POL],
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
            hm: HmState { seen_pid: -1, ..Default::default() },
            boost: BoostState::default(),
            input: InputState::default(),
            ev: EventState { ino_fd: -1, wd_topapp: -1, wd_data: -1, wd_mod: -1, wd_bright: -1, ..Default::default() },
            uev: crate::uevent::UeventState::fresh(),
            chg: ChargeState { last_pct: -1, ..Default::default() },
            chglog: crate::chglog::ChgLogState::default(),
            cv: crate::cvchg::CvChgState { last_written_ma: -1, gauge_last_ibat: -1, ..Default::default() },
            adpf: crate::adpf::AdpfState::fresh(),
            ca: crate::corealloc::CoreAllocState::default(),
            props: crate::props::PropState::default(),
            apps: Vec::new(),
            labels: Vec::new(),
            games: Vec::new(),
            rules: Vec::new(),
            apps_mtime: None,
            labels_mtime: None,
            games_mtime: None,
            rules_mtime: None,
            conf_mtime: None,
            http_port: 7891,
            http_errno: 0,
            web_token: None,
        }
    }
}

static mut ST: Option<State> = None;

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
    if let Ok(hp) = std::env::var("FEATHER_HTTP_PORT") {
        if let Ok(v) = hp.parse::<i32>() {
            if v > 0 && v < 65536 {
                st().http_port = v;
            }
        }
    }
}
