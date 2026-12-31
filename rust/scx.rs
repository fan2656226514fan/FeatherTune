// ============================================================================
//  scx.rs —— FeatherTune v5.0 主调度控制器（Linux 6.12 sched_ext + 无损 WALT/EAS 回退）
//
//  职责：
//    1. 探测内核 /sys/kernel/sched_ext/state、/sys/kernel/btf/vmlinux 与静态加载器 bin/scx_feather；
//    2. 管理 scx_feather 子进程与 BPF struct_ops 生命周期：
//       - 挂载成功后按 Fail-Closed 还原日志将 cpufreq governor 切至 schedutil（驱动 scx_bpf_cpuperf_set），
//         卸载/退出/崩溃回放自动恢复原 governor（如 walt）；
//       - 自动扫描 /dev/cpuctl/* 目录 inode 并推送至 BPF cg_tier_map，O(1) 分类 Android cgroup；
//       - 实时下发场景、触控/启动窗口、前台/SurfaceFlinger TGID、热裕量与低电量配置；
//    3. 一加风驰（hmbird_II / CameraScene）零冲突让渡：
//       - game_mode=official 游戏与相机场景主动卸载 scx_feather 并恢复 walt，绝不与 oplusHmbirdBpfManager 抢锁；
//       - 检测到外部已激活 sched_ext 时自动让渡不争抢；
//       - game_mode=scx 时保持 scx_feather 挂载并切换低时延游戏档；
//    4. 无损回退：内核无 sched_ext / BTF / schedutil 或用户关闭 scx_enable=0 时，
//       平滑回退至调优后的 WALT/EAS + 触控/启动上限护栏 + cgroup uclamp + 核心分配，
//       同时保留壳温/CPU 热裕量外环（自动跳过 emul_temp>0 的壳温区以与独立 OP15Charge 共存）。
// ============================================================================
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::time::{Duration, Instant};

use crate::battery;
use crate::fg;
use crate::journal;
use crate::state::st;
use crate::topo;
use crate::util::*;

#[derive(Default)]
pub struct ScxStats {
    pub local: u64,
    pub global: u64,
    pub crit: u64,
    pub perf: u64,
    pub prime: u64,
    pub bg: u64,
    pub preempt: u64,
    pub starve: u64,
    pub cpuperf: u64,
    pub preempt_skip: u64,
    pub bg_rotate: u64,
    pub tctx_fallback: u64,
}

pub struct ScxState {
    pub kernel_ok: bool,
    pub btf_ok: bool,
    pub bin_ok: bool,
    pub schedutil_ok: bool,
    pub probed: bool,

    pub attached: bool,
    pub engine: String, // "scx_feather" | "yield_hmbird" | "yield_camera" | "yield_external" | "fallback_walt" | "off"
    pub reason: String,

    pub child_pid: i32,
    pub child_in: Option<fs::File>,
    pub child_out: Option<BufReader<fs::File>>,
    pub cg_pushed: bool,
    pub last_cfg_line: String,
    pub fail_count: u32,
    pub retry_after: Option<Instant>,

    // 热裕量传感（同时服务 SCX 与 WALT 回退）
    pub thermal_probed: bool,
    pub shell_zones: Vec<String>,
    pub cpu_zones: Vec<String>,
    pub thermal_last: Option<Instant>,
    pub skin_temp_mc: i64,
    pub cpu_temp_mc: i64,
    pub headroom_pct: i32,

    // SurfaceFlinger TGID 缓存
    pub sf_tgid: u32,
    pub sf_checked: Option<Instant>,

    // 实时 BPF 统计
    pub stats: ScxStats,
    pub stats_last: Option<Instant>,
    pub gov_switched: bool,
}

impl ScxState {
    pub fn fresh() -> Self {
        Self {
            kernel_ok: false,
            btf_ok: false,
            bin_ok: false,
            schedutil_ok: false,
            probed: false,
            attached: false,
            engine: "off".into(),
            reason: String::new(),
            child_pid: -1,
            child_in: None,
            child_out: None,
            cg_pushed: false,
            last_cfg_line: String::new(),
            fail_count: 0,
            retry_after: None,
            thermal_probed: false,
            shell_zones: Vec::new(),
            cpu_zones: Vec::new(),
            thermal_last: None,
            skin_temp_mc: 0,
            cpu_temp_mc: 0,
            headroom_pct: 100,
            sf_tgid: 0,
            sf_checked: None,
            stats: ScxStats::default(),
            stats_last: None,
            gov_switched: false,
        }
    }
}

fn scx_bin_path() -> String {
    if let Ok(v) = std::env::var("FEATHER_SCX_BIN") {
        if !v.is_empty() {
            return v;
        }
    }
    format!("{}/bin/scx_feather", st().p.moddir)
}

fn scx_state_path() -> String {
    format!("{}/kernel/sched_ext/state", st().p.sys)
}

fn btf_vmlinux_path() -> String {
    format!("{}/kernel/btf/vmlinux", st().p.sys)
}

fn read_kernel_scx_state() -> String {
    rdline(&scx_state_path()).unwrap_or_default()
}

pub fn probe() {
    if st().scx.probed {
        return;
    }
    st().scx.probed = true;
    st().scx.kernel_ok = exists(&scx_state_path());
    st().scx.btf_ok = exists(&btf_vmlinux_path());
    let bin = scx_bin_path();
    st().scx.bin_ok = exists(&bin);
    st().scx.schedutil_ok = !st().pol.is_empty()
        && st().pol.iter().all(|p| {
            rdline(&format!("{}/scaling_available_governors", p.path))
                .map(|g| g.split_whitespace().any(|tok| tok == "schedutil"))
                .unwrap_or(false)
        });
}

// ------------------------------------------------------------ 热裕量外环 ----
fn probe_thermal_zones() {
    if st().scx.thermal_probed {
        return;
    }
    st().scx.thermal_probed = true;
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
    st().scx.shell_zones = shells;
    st().scx.cpu_zones = cpus;
}

pub fn update_thermal_headroom(now: Instant, force: bool) -> i32 {
    if st().c.scx_thermal_guard == 0 {
        st().scx.headroom_pct = 100;
        return 100;
    }
    let gap = Duration::from_secs(if st().rt.cur == "game" || st().rt.interactive { 2 } else { 5 });
    if !force && st().scx.thermal_last.map(|t| now.duration_since(t) < gap).unwrap_or(false) {
        return st().scx.headroom_pct.clamp(0, 100);
    }
    st().scx.thermal_last = Some(now);
    probe_thermal_zones();

    // 若壳温区存在外部 emul_temp > 0 注入（如独立 OP15Charge 模块），跳过该区防止致盲热裕量
    let mut max_skin = 0i64;
    for p in st().scx.shell_zones.clone() {
        if let Some(dir) = p.strip_suffix("/temp") {
            if rdnum(&format!("{}/emul_temp", dir)) > 0 {
                continue;
            }
        }
        let v = rdnum(&p);
        let mc = if (10..=120).contains(&v) { v * 1000 } else { v };
        if (15_000..=80_000).contains(&mc) && mc > max_skin {
            max_skin = mc;
        }
    }
    let mut max_cpu = 0i64;
    for p in st().scx.cpu_zones.clone() {
        let v = rdnum(&p);
        let mc = if (10..=130).contains(&v) { v * 1000 } else { v };
        if (20_000..=115_000).contains(&mc) && mc > max_cpu {
            max_cpu = mc;
        }
    }
    st().scx.skin_temp_mc = max_skin;
    st().scx.cpu_temp_mc = max_cpu;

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
        let c = if max_cpu <= 62_000 {
            100
        } else if max_cpu >= 84_000 {
            0
        } else {
            ((84_000 - max_cpu) * 100 / 22_000) as i32
        };
        hr = hr.min(c);
    }
    if max_skin == 0 && max_cpu == 0 {
        let bt = battery::battery_temp();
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
    st().scx.headroom_pct = hr.clamp(0, 100);
    st().scx.headroom_pct
}

/// 供 WALT 回退路径使用：当热裕量偏低时给出额外频率收紧系数（0..100）
pub fn thermal_cap_scale() -> i32 {
    if st().c.scx_thermal_guard == 0 {
        return 100;
    }
    let hr = st().scx.headroom_pct;
    if hr >= 40 {
        100
    } else {
        // hr=40 -> 100%, hr=0 -> 76%（平滑收紧，绝不断崖）
        (76 + hr * 24 / 40).clamp(70, 100)
    }
}

fn find_sf_tgid(now: Instant) -> u32 {
    if st().scx.sf_tgid > 0
        && st().scx.sf_checked.map(|t| now.duration_since(t) < Duration::from_secs(30)).unwrap_or(false)
        && pid_alive(st().scx.sf_tgid as i64)
    {
        return st().scx.sf_tgid;
    }
    st().scx.sf_checked = Some(now);
    let proc_root = st().p.proc_.clone();
    let mut found = 0u32;
    if let Ok(rd) = fs::read_dir(&proc_root) {
        for e in rd.flatten() {
            let name = e.file_name();
            let s = name.to_string_lossy();
            let Ok(pid) = s.parse::<u32>() else { continue };
            let Some(comm) = rdline(&format!("{}/{}/comm", proc_root, pid)) else { continue };
            if comm == "surfaceflinger" {
                found = pid;
                break;
            }
        }
    }
    st().scx.sf_tgid = found;
    found
}

// ------------------------------------------------------------ 调速器协同 ----
fn is_scx_gov_node(p: &str) -> bool {
    p.ends_with("/scaling_governor") || p.ends_with("/schedutil/rate_limit_us")
}

/// 切换至 schedutil（使 scx_bpf_cpuperf_set 闭环调频生效），所有原值 fail-closed 记入 .restore.journal
fn switch_to_schedutil() -> bool {
    if st().scx.gov_switched {
        return true;
    }
    let pols = st().pol.clone();
    if pols.is_empty() {
        return false;
    }
    for p in &pols {
        let gp = format!("{}/scaling_governor", p.path);
        let Some(cur) = rdline(&gp) else { return false };
        if cur != "schedutil" {
            if !journal::record(&gp, &cur) {
                restore_governor();
                return false;
            }
            if !wrp(&gp, "schedutil") {
                restore_governor();
                return false;
            }
        }
        let rl = format!("{}/schedutil/rate_limit_us", p.path);
        if exists(&rl) && writable(&rl) {
            if let Some(orig_rl) = rdline(&rl) {
                if orig_rl != "2000" && journal::record(&rl, &orig_rl) {
                    let _ = wrp(&rl, "2000");
                }
            }
        }
    }
    st().scx.gov_switched = true;
    true
}

fn restore_governor() {
    let n = journal::restore_where(is_scx_gov_node);
    if n > 0 {
        logv(&format!("scx: 已还原 {} 个调速器节点", n));
    }
    st().scx.gov_switched = false;
}

// ------------------------------------------------------------ 加载器进程 ----
fn stop_child() {
    if let Some(mut f) = st().scx.child_in.take() {
        let _ = f.write_all(b"quit\n");
        let _ = f.flush();
    }
    st().scx.child_out = None;
    let pid = st().scx.child_pid;
    if pid > 0 {
        let mut st_code: CInt = 0;
        let mut exited = false;
        for _ in 0..20 {
            let w = unsafe { waitpid(pid, &mut st_code, 1 /* WNOHANG */) };
            if w == pid || w < 0 {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !exited {
            unsafe { kill(pid, SIGTERM) };
            for _ in 0..20 {
                let w = unsafe { waitpid(pid, &mut st_code, 1) };
                if w == pid || w < 0 {
                    exited = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        if !exited {
            unsafe { kill(pid, SIGKILL) };
            let _ = unsafe { waitpid(pid, &mut st_code, 0) };
        }
    }
    st().scx.child_pid = -1;
    st().scx.attached = false;
    st().scx.cg_pushed = false;
    st().scx.last_cfg_line.clear();
}

fn send_line(cmd: &str, timeout_ms: i32) -> Option<String> {
    {
        let f = st().scx.child_in.as_mut()?;
        if f.write_all(format!("{}\n", cmd).as_bytes()).is_err() || f.flush().is_err() {
            return None;
        }
    }
    let out = st().scx.child_out.as_mut()?;
    let fd = out.get_ref().as_raw_fd();
    let mut pfd = PollFd { fd, events: POLLIN, revents: 0 };
    let n = unsafe { poll(&mut pfd, 1, timeout_ms.max(50)) };
    if n <= 0 || (pfd.revents & POLLIN) == 0 {
        return None;
    }
    let mut line = String::new();
    match out.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

fn ensure_child() -> bool {
    if st().scx.child_pid > 0 && st().scx.child_in.is_some() && st().scx.child_out.is_some() {
        let mut sc: CInt = 0;
        let w = unsafe { waitpid(st().scx.child_pid, &mut sc, 1) };
        if w == 0 {
            return true;
        }
        stop_child();
    }
    let bin = scx_bin_path();
    let Ok(cbin) = std::ffi::CString::new(bin.as_str()) else { return false };

    let mut to_child = [-1 as CInt; 2];
    let mut from_child = [-1 as CInt; 2];
    if unsafe { pipe2(to_child.as_mut_ptr(), O_CLOEXEC) } != 0 {
        return false;
    }
    if unsafe { pipe2(from_child.as_mut_ptr(), O_CLOEXEC) } != 0 {
        unsafe {
            close(to_child[0]);
            close(to_child[1]);
        }
        return false;
    }

    let pid = unsafe { fork() };
    if pid < 0 {
        unsafe {
            close(to_child[0]);
            close(to_child[1]);
            close(from_child[0]);
            close(from_child[1]);
        }
        return false;
    }
    if pid == 0 {
        unsafe {
            child_reset_oom_adj();
            dup2(to_child[0], 0);
            dup2(from_child[1], 1);
            if let Ok(dn) = fs::OpenOptions::new().write(true).open("/dev/null") {
                dup2(dn.as_raw_fd(), 2);
                std::mem::forget(dn);
            }
            close(to_child[0]);
            close(to_child[1]);
            close(from_child[0]);
            close(from_child[1]);
            let argv = [cbin.as_ptr(), std::ptr::null()];
            execv(cbin.as_ptr(), argv.as_ptr());
            _exit(127);
        }
    }
    unsafe {
        close(to_child[0]);
        close(from_child[1]);
    }
    let f_in = unsafe { fs::File::from_raw_fd(to_child[1]) };
    let f_out = unsafe { fs::File::from_raw_fd(from_child[0]) };
    st().scx.child_pid = pid;
    st().scx.child_in = Some(f_in);
    st().scx.child_out = Some(BufReader::new(f_out));

    // 等待加载器完成 CO-RE BTF 加载并回复 ok=ready
    let ready = {
        let out = st().scx.child_out.as_mut().unwrap();
        let fd = out.get_ref().as_raw_fd();
        let mut pfd = PollFd { fd, events: POLLIN, revents: 0 };
        let n = unsafe { poll(&mut pfd, 1, 5000) };
        if n > 0 && (pfd.revents & POLLIN) != 0 {
            let mut l = String::new();
            out.read_line(&mut l).ok().map(|_| l.trim().to_string())
        } else {
            None
        }
    };
    if ready.as_deref() == Some("ok=ready") {
        st().scx.cg_pushed = false;
        st().scx.last_cfg_line.clear();
        true
    } else {
        st().scx.reason = ready.unwrap_or_else(|| "loader_timeout".into());
        logmsg(&format!("scx: 加载器初始化失败 ({})，回退 WALT/EAS 调度", st().scx.reason));
        stop_child();
        false
    }
}

fn push_cgroup_tiers() {
    if st().scx.cg_pushed {
        return;
    }
    let root = st().p.cpuctl.clone();
    let entries: &[(&str, u32)] = &[
        ("display", 0),
        ("touch", 0),
        ("rt", 0),
        ("systemui", 0),
        ("sstop", 0),
        ("top-app", 1),
        ("foreground", 1),
        ("foreground_window", 1),
        ("ssfg", 1),
        ("normal-foreground", 1),
        ("service-foreground", 1),
        ("camera", 1),
        ("camera-daemon", 1),
        ("multimedia", 1),
        ("nnapi-hal", 1),
        ("system", 1),
        ("background", 2),
        ("bg", 2),
        ("h-background", 2),
        ("l-background", 2),
        ("system-background", 2),
        ("restricted", 2),
        ("restricted-background", 2),
        ("restricted-foreground", 2),
        ("camera-background", 2),
        ("dex2oat", 2),
        ("log", 2),
        ("killing", 2),
        ("mem", 2),
    ];
    for (name, tier) in entries {
        let p = format!("{}/{}", root, name);
        if let Ok(md) = fs::metadata(&p) {
            let ino = md.ino();
            if ino > 0 {
                let _ = send_line(&format!("cg {} {}", ino, tier), 500);
            }
        }
    }
    st().scx.cg_pushed = true;
}

fn topology_masks() -> (u64, u64, u64, u64, u32) {
    let mut all = 0u64;
    let mut nr = 0u32;
    for p in &st().pol {
        for &c in &p.cpus {
            if c < 64 {
                all |= 1u64 << c;
                nr = nr.max(c + 1);
            }
        }
    }
    let ip = st().idx_perf;
    let ipr = st().idx_prime;
    let prime_mask = if ipr >= 0 && ipr != ip {
        topo::pol(ipr).map(|p| mask_of_cpus(&p.cpus)).unwrap_or(0)
    } else {
        0
    };
    let perf_mask = all & !prime_mask;
    let perf_mask = if perf_mask == 0 { all } else { perf_mask };
    // bg_mask：从非超大核中优先取低号 4 核（如 SM8850 取 CPU0..3），避免后台横扫整簇
    let mut bg_mask = 0u64;
    let mut cnt = 0u32;
    let target_bg = if perf_mask.count_ones() >= 6 { 4 } else { perf_mask.count_ones().max(1) };
    for c in 0..nr.min(64) {
        if (perf_mask & (1u64 << c)) != 0 {
            bg_mask |= 1u64 << c;
            cnt += 1;
            if cnt >= target_bg {
                break;
            }
        }
    }
    (perf_mask, prime_mask, bg_mask, all, nr.max(1))
}

fn build_cfg_line(now: Instant) -> String {
    let (perf_mask, prime_mask, bg_mask, all_mask, nr_cpus) = topology_masks();
    let cur = st().rt.cur.clone();
    let iv = st().c.intensity.clamp(0, 100);
    let hr = update_thermal_headroom(now, false);
    let batt = st().rt.last_batt;
    let bstat = st().rt.last_status.clone();
    let low_batt = (batt > 0 && batt <= 20 && bstat != "Charging" && bstat != "Full") as u32;
    let launching = st().rt.burst_until.map(|t| now < t).unwrap_or(false);
    let interactive = st().rt.interactive || launching;
    let fg_tgid = fg::top_pid().max(0) as u32;
    let sf_tgid = find_sf_tgid(now);

    let mode_id: u32 = match cur.as_str() {
        "battery" => 1,
        "sleep" => 2,
        "game" => 3,
        "perf" => 4,
        "custom" => 5,
        _ => 0,
    };

    // 时间片策略：游戏/交互 1.5ms 短片抢响应，日常 2.0ms，后台 4.0ms 批处理但可随时被 CRIT 抢占
    let slice_crit_ns: u32 = if mode_id == 3 || interactive { 1_500_000 } else { 2_000_000 };
    let slice_fg_ns: u32 = if mode_id == 3 { 2_500_000 } else { 3_000_000 };
    let slice_bg_ns: u32 = 4_000_000;

    // 随 intensity 偏移（50 基准，±16%）
    let shift_cap = |base_pct: i32| -> u32 {
        let p = (base_pct + (50 - iv) * 8 / 25).clamp(25, 100);
        (p as u32 * 1024) / 100
    };

    let (mut perf_cap, mut prime_cap, mut bg_cap, touch_floor, launch_floor, util_margin_pct) = match mode_id {
        // battery：精准锚定 SM8850 低频极省电甜点（policy0 ~2.11GHz@0.16W / policy6 ~1.86GHz@0.40W）
        1 => (shift_cap(58), shift_cap(40), 220u32, 340u32, 620u32, 110u32),
        2 => (shift_cap(54), 0u32, 200u32, 0u32, 0u32, 106u32),               // sleep：彻底封停超大核
        3 => (1024u32, 1024u32, 300u32, 560u32, 880u32, 125u32),              // game (scx)
        4 => (1024u32, 1024u32, 380u32, 560u32, 880u32, 125u32),              // perf
        5 => {
            // custom：遵循单应用百分比上限
            let (ap, apr) = if st().rt.app_idx >= 0 {
                st().apps.get(st().rt.app_idx as usize).map(|a| (a.perf, a.prime)).unwrap_or((100, 100))
            } else {
                (100, 100)
            };
            ((ap as u32 * 1024) / 100, (apr as u32 * 1024) / 100, 300u32, 440u32, 760u32, 118u32)
        }
        _ => {
            // daily（SM8850 实测甜点对齐）：
            //   - 冷启动窗口 (launching)：双簇 100% 全放开 + launch_floor=860 极速首帧；
            //   - 日常触控交互 (interactive && !launching)：性能簇全放开 (3.63GHz@1.32W)，超大核封顶
            //     79% (~3.65GHz@1.65W) 切掉 3.97–4.61GHz (2.79–5.37W) 指数能耗悬崖，省电 69% 且零掉帧；
            //   - 离手空闲：精准对齐 policy0 2.50GHz (69%, V_rel=1.23) / policy6 2.30GHz (50%, V_rel=1.10) 甜点。
            if launching {
                (1024u32, 1024u32, 260u32, 440u32, 860u32, 120u32)
            } else if interactive {
                (1024u32, 810u32, 240u32, 420u32, 860u32, 118u32)
            } else {
                (shift_cap(69), shift_cap(50), 230u32, 400u32, 820u32, 114u32)
            }
        }
    };

    // 超大核晋升阈值（面向 SM8850 全大核 2+6 标定：policy0 同 IPC 且能效高 2.39x，
    // 受 scx_prime_bias 0..100 调节：0=840 最省电，50=680 均衡，100=520 激进；游戏/满速期下调 140）
    let bias = st().c.scx_prime_bias.clamp(0, 100);
    let mut prime_thresh = (840 - bias * 320 / 100).clamp(320, 920) as u32;
    if mode_id == 3 || mode_id == 4 {
        prime_thresh = prime_thresh.saturating_sub(140).max(280);
    } else if mode_id == 1 || low_batt != 0 {
        prime_thresh = (prime_thresh + 140).min(940);
    }

    // 热裕量闭环：优先收紧高功耗超大核并抬高晋升门槛，最后平滑收敛性能簇
    if st().c.scx_thermal_guard != 0 && hr < 100 {
        let deficit = (100 - hr) as u32; // 0..100
        if prime_cap > 0 {
            let p_scale = 100u32.saturating_sub(deficit * 45 / 100).max(50);
            prime_cap = (prime_cap * p_scale) / 100;
        }
        prime_thresh = (prime_thresh + deficit * 240 / 100).min(960);
        if hr < 40 {
            let c_scale = (78 + (hr as u32) * 22 / 40).clamp(72, 100);
            perf_cap = (perf_cap * c_scale) / 100;
        }
        bg_cap = bg_cap.min(240 + (hr as u32));
    }

    let compact = st().c.scx_compaction.clamp(0, 1) as u32;
    let preempt = st().c.scx_preempt.clamp(0, 1) as u32;
    let perf_cpu_cap = topo::pol(st().idx_perf)
        .map(|p| p.capacity)
        .filter(|&c| (256..=1024).contains(&c))
        .unwrap_or(1024) as u32;

    format!(
        "cfg {:x} {:x} {:x} {:x} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
        perf_mask, prime_mask, bg_mask, all_mask,
        nr_cpus, mode_id, interactive as u32, launching as u32,
        fg_tgid, sf_tgid,
        slice_crit_ns, slice_fg_ns, slice_bg_ns,
        perf_cap, prime_cap, bg_cap,
        touch_floor, launch_floor, util_margin_pct,
        prime_thresh, compact, hr.clamp(0, 100) as u32, preempt, low_batt,
        perf_cpu_cap
    )
}

fn push_cfg_if_changed(now: Instant) {
    let line = build_cfg_line(now);
    if line == st().scx.last_cfg_line {
        return;
    }
    if send_line(&line, 500).as_deref() == Some("ok=cfg") {
        st().scx.last_cfg_line = line;
    }
}

fn refresh_stats(now: Instant, force: bool) {
    if !st().scx.attached {
        return;
    }
    if !force && st().scx.stats_last.map(|t| now.duration_since(t) < Duration::from_secs(2)).unwrap_or(false) {
        return;
    }
    st().scx.stats_last = Some(now);
    let Some(resp) = send_line("stats", 400) else {
        // 加载器意外断开：清理并退回 WALT，下一拍再探测
        logmsg("scx: 加载器通信中断，回退 WALT/EAS");
        detach_and_restore("loader_lost", "fallback_walt");
        return;
    };
    if !resp.starts_with("ok=stats") {
        return;
    }
    let mut attached_live = true;
    for tok in resp.split_whitespace().skip(1) {
        let Some((k, v)) = tok.split_once('=') else { continue };
        let n = v.parse::<u64>().unwrap_or(0);
        match k {
            "attached" => attached_live = n != 0,
            "local" => st().scx.stats.local = n,
            "global" => st().scx.stats.global = n,
            "crit" => st().scx.stats.crit = n,
            "perf" => st().scx.stats.perf = n,
            "prime" => st().scx.stats.prime = n,
            "bg" => st().scx.stats.bg = n,
            "preempt" => st().scx.stats.preempt = n,
            "starve" => st().scx.stats.starve = n,
            "cpuperf" => st().scx.stats.cpuperf = n,
            "pskip" => st().scx.stats.preempt_skip = n,
            "bgrot" => st().scx.stats.bg_rotate = n,
            "tctxfb" => st().scx.stats.tctx_fallback = n,
            _ => {}
        }
    }
    if !attached_live {
        logmsg("scx: 检测到内核看门狗或外部事件已卸载 feather_scx，恢复原厂调速器并暂退回退模式");
        st().scx.attached = false;
        restore_governor();
        st().scx.fail_count += 1;
        st().scx.retry_after = Some(now + Duration::from_secs(30));
        st().scx.engine = "fallback_walt".into();
        st().scx.reason = "watchdog_exit".into();
    }
}

fn detach_and_restore(reason: &str, engine: &str) {
    if st().scx.attached {
        let _ = send_line("detach", 800);
        st().scx.attached = false;
    }
    restore_governor();
    st().scx.engine = engine.into();
    st().scx.reason = reason.into();
}

/// 当前场景是否应当激活 scx_feather；返回 Err((engine, reason)) 表示应让渡或回退
fn want_scx_for_scene() -> Result<(), (&'static str, &'static str)> {
    if st().c.enable == 0 {
        return Err(("off", "disabled"));
    }
    if st().c.scx_enable == 0 {
        return Err(("fallback_walt", "cfg_off"));
    }
    let cur = st().rt.cur.clone();
    if cur.is_empty() || cur == "off" {
        return Err(("off", "off"));
    }
    if cur == "camera" {
        return Err(("yield_camera", "camera_hmbird"));
    }
    if cur == "game" && st().c.game_mode != "scx" {
        return Err(("yield_hmbird", "game_official"));
    }
    probe();
    if !st().scx.kernel_ok {
        return Err(("fallback_walt", "no_sched_ext"));
    }
    if !st().scx.btf_ok {
        return Err(("fallback_walt", "no_btf"));
    }
    if !st().scx.bin_ok {
        return Err(("fallback_walt", "no_loader"));
    }
    if !st().scx.schedutil_ok {
        return Err(("fallback_walt", "no_schedutil"));
    }
    Ok(())
}

/// 主同步入口：按当前场景/交互/热裕量决定挂载、热更新、让渡或回退
pub fn sync(now: Instant, force_thermal: bool) {
    update_thermal_headroom(now, force_thermal);

    match want_scx_for_scene() {
        Err((eng, why)) => {
            if st().scx.attached || st().scx.gov_switched {
                detach_and_restore(why, eng);
                logv(&format!("scx: 已释放切换至 {} ({})", eng, why));
            } else {
                st().scx.engine = eng.into();
                st().scx.reason = why.into();
            }
            if eng == "off" || (eng == "fallback_walt" && why == "cfg_off") {
                stop_child();
            }
        }
        Ok(()) => {
            if !st().scx.attached {
                if let Some(ra) = st().scx.retry_after {
                    if now < ra {
                        st().scx.engine = "fallback_walt".into();
                        return;
                    }
                }
                // 避免与外部已挂载的 sched_ext（如 oplus multimedia_ops / hmbird_II_ops）冲突
                if read_kernel_scx_state() == "enabled" {
                    st().scx.engine = "yield_external".into();
                    st().scx.reason = "external_scx_active".into();
                    return;
                }
                if !ensure_child() {
                    st().scx.fail_count += 1;
                    st().scx.retry_after = Some(now + Duration::from_secs(30));
                    st().scx.engine = "fallback_walt".into();
                    return;
                }
                push_cgroup_tiers();
                push_cfg_if_changed(now);
                match send_line("attach", 3000).as_deref() {
                    Some("ok=attached") => {
                        if !switch_to_schedutil() {
                            let _ = send_line("detach", 800);
                            st().scx.engine = "fallback_walt".into();
                            st().scx.reason = "gov_switch_failed".into();
                            st().scx.retry_after = Some(now + Duration::from_secs(30));
                            logmsg("scx: 切入 schedutil 调速器失败，已自动卸载 sched_ext 回退 WALT");
                            return;
                        }
                        st().scx.attached = true;
                        st().scx.fail_count = 0;
                        st().scx.retry_after = None;
                        st().scx.engine = "scx_feather".into();
                        st().scx.reason = "active".into();
                        logmsg("scx: feather_scx 已挂载并协同 schedutil 生效");
                    }
                    Some("err=busy") => {
                        st().scx.engine = "yield_external".into();
                        st().scx.reason = "external_busy".into();
                    }
                    other => {
                        st().scx.fail_count += 1;
                        st().scx.retry_after = Some(now + Duration::from_secs(30));
                        st().scx.engine = "fallback_walt".into();
                        st().scx.reason = other.unwrap_or("attach_timeout").to_string();
                        logmsg(&format!("scx: 挂载失败 ({})，回退 WALT/EAS", st().scx.reason));
                    }
                }
            } else {
                push_cfg_if_changed(now);
                refresh_stats(now, false);
            }
        }
    }
}

pub fn on_fast_event(now: Instant) {
    if st().scx.attached {
        push_cfg_if_changed(now);
    }
}

pub fn is_attached() -> bool {
    st().scx.attached
}

pub fn shutdown() {
    detach_and_restore("shutdown", "off");
    stop_child();
}

pub fn status_lines() -> String {
    let s = &*st();
    let c = &s.c;
    let x = &s.scx;
    format!(
        "cfg_scx_enable={}\ncfg_scx_compaction={}\ncfg_scx_prime_bias={}\ncfg_scx_preempt={}\ncfg_scx_thermal_guard={}\nscx_active={}\nscx_engine={}\nscx_reason={}\nscx_kernel={}\nscx_btf={}\nscx_loader={}\nscx_headroom={}\nscx_skin_mc={}\nscx_cpu_mc={}\nscx_local={}\nscx_global={}\nscx_crit={}\nscx_prime={}\nscx_bg={}\nscx_preempt={}\nscx_starve={}\nscx_cpuperf={}\n",
        c.scx_enable,
        c.scx_compaction,
        c.scx_prime_bias,
        c.scx_preempt,
        c.scx_thermal_guard,
        x.attached as i32,
        x.engine,
        x.reason,
        x.kernel_ok as i32,
        x.btf_ok as i32,
        x.bin_ok as i32,
        x.headroom_pct,
        x.skin_temp_mc,
        x.cpu_temp_mc,
        x.stats.local,
        x.stats.global,
        x.stats.crit,
        x.stats.prime,
        x.stats.bg,
        x.stats.preempt,
        x.stats.starve,
        x.stats.cpuperf,
    )
}

pub fn doctor_lines() -> String {
    probe();
    let now = Instant::now();
    update_thermal_headroom(now, true);
    refresh_stats(now, true);
    let (perf_mask, prime_mask, bg_mask, all_mask, nr_cpus) = topology_masks();
    let kstate = read_kernel_scx_state();
    let s = &*st();
    let x = &s.scx;
    format!(
        "scx enable={} engine={} attached={} reason={} kernel_state={} btf={} loader={} schedutil={}\n  topo cpus={} perf=0x{:x} prime=0x{:x} bg=0x{:x} all=0x{:x}\n  tuning compaction={} prime_bias={} preempt={} thermal_guard={} headroom={}% skin={}mC cpu={}mC\n  stats local={} global={} crit={} perf={} prime={} bg={} preempt={} pskip={} bgrot={} starve={} cpuperf={} tctxfb={}\n",
        s.c.scx_enable,
        x.engine,
        x.attached as i32,
        if x.reason.is_empty() { "-" } else { x.reason.as_str() },
        if kstate.is_empty() { "unsupported" } else { kstate.as_str() },
        x.btf_ok as i32,
        x.bin_ok as i32,
        x.schedutil_ok as i32,
        nr_cpus,
        perf_mask,
        prime_mask,
        bg_mask,
        all_mask,
        s.c.scx_compaction,
        s.c.scx_prime_bias,
        s.c.scx_preempt,
        s.c.scx_thermal_guard,
        x.headroom_pct,
        x.skin_temp_mc,
        x.cpu_temp_mc,
        x.stats.local,
        x.stats.global,
        x.stats.crit,
        x.stats.perf,
        x.stats.prime,
        x.stats.bg,
        x.stats.preempt,
        x.stats.preempt_skip,
        x.stats.bg_rotate,
        x.stats.starve,
        x.stats.cpuperf,
        x.stats.tctx_fallback,
    )
}
