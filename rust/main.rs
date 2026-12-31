// ============================================================================
//  FeatherTune · 羽量调校 v5.0 —— sched_ext 主调度事件驱动双线程守护进程
//
//  Target : Snapdragon SM8850（OnePlus 15 等），运行时探测拓扑，不写死机型
//  Host   : Android 15~17 arm64 · KernelSU / Magisk / APatch · 静态 ELF
//
//  结构：
//    * 主控制线程（featherd-daemon）：poll 等待 wake_pipe / inotify / evdev，
//      零阻塞驱动 Linux 6.12 sched_ext（scx_feather）+ schedutil、三层核心分配
//      与非 SCX 环境的 WALT/EAS 无损回退；
//    * 服务线程（feather-srv）：独立承载 0600 本地 UNIX socket（零 TCP 网络端口）、
//      Markdown 日志读取与耗时子命令（pm list），与主线程通过有界通道通信。
// ============================================================================
#![allow(static_mut_refs)]

mod battery;
mod cfg;
mod cmd;
mod corealloc;
mod events;
mod fg;
mod freq;
mod hmbird;
mod icon;
mod input;
mod journal;
mod net;
mod policy;
mod props;
mod scx;
mod state;
mod topo;
mod tune;
mod util;

use std::fs;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use state::st;
use util::*;

static STOP: AtomicBool = AtomicBool::new(false);
static SIG_WAKE_WR: AtomicI32 = AtomicI32::new(-1);

fn wake_main_loop() {
    let fd = SIG_WAKE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = [1u8];
        unsafe {
            let _ = write(fd, b.as_ptr() as *const std::ffi::c_void, 1);
        }
    }
}

pub(crate) fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
    wake_main_loop();
}

extern "C" fn on_sig(_s: i32) {
    STOP.store(true, Ordering::SeqCst);
    wake_main_loop();
}

const TOOL_PATH: &str = "/system/bin:/system/xbin:/vendor/bin:/odm/bin:/data/adb/ksu/bin:/data/adb/ap/bin:/data/adb/magisk";

/// 守护进程与 CLI 共用的初始化（只读探测）
fn init_common() {
    cfg::cfg_load();
    topo::detect_topology();
    topo::detect_refresh();
    policy::detect_bright();
    hmbird::detect();
    cfg::games_load();
    cfg::rules_load();
    corealloc::load_rules();
    cfg::apps_load();
    cfg::labels_load();
}

fn stop_marked() -> bool {
    let m = st().p.moddir.clone();
    [format!("{}/disable", m), format!("{}/remove", m), format!("{}/stop", st().p.data)].iter().any(|p| exists(p))
}

fn refresh_battery() {
    let b = battery::battery_cap();
    if b > 0 {
        st().rt.last_batt = b;
    }
    st().rt.last_temp = battery::battery_temp();
    st().rt.last_status = battery::battery_status();
}

fn reload_cfg() -> bool {
    let c = cfg::cfg_load();
    let g = cfg::games_load();
    let r = cfg::rules_load();
    let ca = corealloc::load_rules();
    let a = cfg::apps_load();
    cfg::labels_load();
    c || g || r || ca || a
}

// ----------------------------------------------------------------- daemon ----
fn run_daemon() -> i32 {
    // 仅真正的守护进程改名为 featherd-daemon，避免 feather _lock / CLI 进程误触发 daemon_pid_matches
    unsafe {
        let name = cstr("featherd-daemon");
        prctl(PR_SET_NAME, name.as_ptr() as u64, 0, 0, 0);
    }
    mkdir_p(&st().p.data.clone());
    let lockp = format!("{}/.daemon.lock", st().p.data);
    // 句柄必须活到函数结束：File drop 时锁就释放了；打开失败 fail-closed 退出
    let lock_file = match fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lockp) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("featherd-daemon: cannot open lock {}: {}", lockp, e);
            return 1;
        }
    };
    if unsafe { flock(lock_file.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
        eprintln!("featherd-daemon: already running");
        return 3; // service.sh 约定：3 = 已有实例，不再重启
    }
    st().daemon = true;
    unsafe {
        signal(SIGPIPE, SIG_IGN);
        signal(SIGHUP, SIG_IGN);
        signal(SIGTERM, on_sig as extern "C" fn(i32) as usize);
        signal(SIGINT, on_sig as extern "C" fn(i32) as usize);
        prctl(PR_SET_PDEATHSIG, 0, 0, 0, 0);
        // 50ms timer slack：允许内核把我们的定时唤醒与其它唤醒合并（Android 对后台任务也这么做）
        prctl(PR_SET_TIMERSLACK, 50_000_000, 0, 0, 0);
    }
    escape_app_cgroups();
    let _ = fs::write("/proc/self/oom_score_adj", b"-1000");
    let inherited = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", if inherited.is_empty() { TOOL_PATH.to_string() } else { format!("{}:{}", inherited, TOOL_PATH) });

    init_common();
    init_tz();
    cfg::read_buildprops();
    // 清理旧版本遗留的回环 HTTP 令牌（已彻底移除网络端口控制通道）
    let _ = fs::remove_file(format!("{}/webui.token", st().p.data));
    // 写入新一轮 Markdown 会话横幅，再接管/回放还原日志
    let dev_label = if !st().market.is_empty() {
        format!("{} ({})", st().market, st().model)
    } else if !st().model.is_empty() {
        st().model.clone()
    } else {
        "Android arm64".to_string()
    };
    log_session_start(&format!(
        "**设备**：`{}` · **拓扑**：`{}` 簇（性能 `{}` / 超大 `{}`）· **风驰**：`{}` · **原厂调速器**：`{}` · **控制面**：`UNIX Socket (0600)`",
        dev_label,
        st().pol.len(),
        topo::pol(st().idx_perf).map(|p| p.name.clone()).unwrap_or("-".into()),
        topo::pol(st().idx_prime).map(|p| p.name.clone()).unwrap_or("-".into()),
        if st().hm.present { "已检测" } else { "未检测" },
        topo::gov_of(st().idx_prime)
    ));
    // 接管同次开机 post-fs-data.sh 可能写入的属性日志，再回放其它遗留日志
    props::adopt_boot_journal();
    journal::replay_leftover();
    if stop_marked() || STOP.load(Ordering::SeqCst) {
        props::restore_all();
        logmsg("daemon: 启动时已存在停止标记，不触碰硬件节点直接退出");
        cmd::write_stopped_state("stopped");
        drop(lock_file);
        return 0;
    }
    if st().c.daemon_pin != 0 {
        let m = topo::daemon_mask();
        if !set_affinity(0, m) {
            logv("daemon: 自身亲和性设置失败（继续运行）");
        }
    }
    logmsg(&format!(
        "daemon: 就绪 {} pid={} policies={} perf={} prime={} hmbird={} gov={}",
        state::APP_VER,
        unsafe { getpid() },
        st().pol.len(),
        topo::pol(st().idx_perf).map(|p| p.name.clone()).unwrap_or("-".into()),
        topo::pol(st().idx_prime).map(|p| p.name.clone()).unwrap_or("-".into()),
        st().hm.present as i32,
        topo::gov_of(st().idx_prime)
    ));

    events::init();
    input::scan();

    let mut wake_fds = [-1 as CInt; 2];
    if unsafe { pipe2(wake_fds.as_mut_ptr(), O_CLOEXEC | O_NONBLOCK) } != 0 {
        logmsg("daemon: 无法创建唤醒管道，退出");
        drop(lock_file);
        return 1;
    }
    let (wake_rd, wake_wr) = (wake_fds[0], wake_fds[1]);
    SIG_WAKE_WR.store(wake_wr, Ordering::SeqCst);

    let (req_tx, req_rx) = mpsc::sync_channel::<net::SrvReq>(32);
    let srv = net::start_server(req_tx, wake_wr);

    let _ = fs::write(st().p.pid.clone(), format!("{}\n", unsafe { getpid() }));
    st().rt.start_ts = now_s();
    refresh_battery();
    let start_now = Instant::now();
    let mut hyst_due = policy::evaluate(start_now, true);
    props::sync(false);
    scx::sync(start_now, true);
    corealloc::tick(start_now);
    cmd::state_write(true);

    let mut tick: u64 = 0;
    let mut next_tick = Instant::now() + Duration::from_secs(1);
    let mut fg_due: Option<Instant> = None;

    while !STOP.load(Ordering::SeqCst) {
        let now = Instant::now();
        let timer_due = policy::timers(now);
        // ---- 计算本轮最多睡多久 ----
        let mut wake = next_tick;
        for d in [hyst_due, fg_due, timer_due, corealloc::next_wake(now), input::next_unmute(now), st().rt.screen_recheck.iter().min().copied()].into_iter().flatten() {
            wake = wake.min(d);
        }
        let dur = wake.saturating_duration_since(now);
        let timeout = if dur.is_zero() { 0 } else { dur.as_millis().clamp(1, 60_000) as i32 };

        let mut fds: Vec<PollFd> = Vec::with_capacity(8);
        let mut kinds: Vec<(u8, usize)> = Vec::with_capacity(8);
        fds.push(PollFd { fd: wake_rd, events: POLLIN, revents: 0 });
        kinds.push((0, 0));
        if events::fd() >= 0 {
            fds.push(PollFd { fd: events::fd(), events: POLLIN, revents: 0 });
            kinds.push((2, 0));
        }
        for (fd, idx) in input::poll_set(now) {
            fds.push(PollFd { fd, events: POLLIN, revents: 0 });
            kinds.push((3, idx));
        }
        let n = unsafe { poll(fds.as_mut_ptr(), fds.len() as u64, timeout.max(0)) };
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        let mut input_ready: Vec<usize> = Vec::new();
        let mut quit = false;
        if n > 0 {
            for (f, (kind, idx)) in fds.iter().zip(kinds.iter()) {
                if f.revents == 0 {
                    continue;
                }
                let err_ev = (f.revents & (POLLERR | POLLHUP | POLLNVAL)) != 0;
                match kind {
                    0 => {
                        let mut drain_buf = [0u8; 64];
                        loop {
                            let r = unsafe { read(wake_rd, drain_buf.as_mut_ptr() as *mut std::ffi::c_void, drain_buf.len()) };
                            if r <= 0 {
                                break;
                            }
                        }
                        while let Ok(req) = req_rx.try_recv() {
                            let out = cmd::run_cmd_with_pkgs(&req.cmd, req.pm_pkgs.as_deref());
                            let _ = req.reply.send(out);
                            if STOP.load(Ordering::SeqCst) {
                                quit = true;
                                break;
                            }
                        }
                    }
                    2 => {
                        if err_ev {
                            logmsg("events: inotify fd 异常，关闭并回退周期轮询");
                            events::close_and_reset();
                            continue;
                        }
                        let fl = events::drain();
                        if fl.stop && stop_marked() {
                            logmsg("daemon: 检测到停止标记，还原并退出");
                            quit = true;
                            break;
                        }
                        if fl.cfg && reload_cfg() {
                            props::sync(false);
                            hyst_due = policy::evaluate(now, false);
                        }
                        if fl.fg || fl.screen {
                            fg_due = Some(fg_due.unwrap_or(now + Duration::from_millis(60)));
                        }
                    }
                    _ => input_ready.push(*idx),
                }
            }
        }
        if quit || STOP.load(Ordering::SeqCst) {
            break;
        }
        // 输入设备：倒序处理，失效设备被移除时不影响前面的下标
        input_ready.sort_unstable();
        for idx in input_ready.into_iter().rev() {
            let hit = input::handle(idx, now);
            if hit.touch {
                if st().rt.screen {
                    policy::on_touch(now, hit.down);
                } else {
                    policy::on_power_key(now);
                }
            }
            if hit.power {
                policy::on_power_key(now);
            }
        }
        // ---- 到期事件 ----
        let mut eval = st().rt.cfg_changed;
        let before = st().rt.screen_recheck.len();
        st().rt.screen_recheck.retain(|t| *t > now);
        if st().rt.screen_recheck.len() != before {
            eval = true;
        }
        if fg_due.map(|t| now >= t).unwrap_or(false) {
            fg_due = None;
            eval = true;
        }
        if hyst_due.map(|t| now >= t).unwrap_or(false) {
            hyst_due = None;
            eval = true;
        }
        if corealloc::next_wake(now).map(|t| now >= t).unwrap_or(false) {
            corealloc::tick(now);
        }
        if now >= next_tick {
            tick += 1;
            let interval = Duration::from_secs(if st().rt.screen { 1 } else { 2 });
            next_tick = if next_tick + interval > now { next_tick + interval } else { now + interval };
            if stop_marked() {
                logmsg("daemon: 检测到停止标记，还原并退出");
                break;
            }
            if reload_cfg() {
                props::sync(false);
            }
            if tick % 10 == 1 {
                refresh_battery();
            }
            eval = true;
            housekeeping(tick, now);
        }
        if eval {
            hyst_due = policy::evaluate(now, false);
            cmd::state_write(false);
        }
    }

    SIG_WAKE_WR.store(-1, Ordering::SeqCst);
    srv.shutdown();
    unsafe {
        close(wake_rd);
        close(wake_wr);
    }
    policy::restore_all();
    cmd::write_stopped_state("stopped");
    let _ = fs::remove_file(&st().p.sock);
    if crate::util::rdnum(&st().p.pid) == unsafe { getpid() } as i64 {
        let _ = fs::remove_file(&st().p.pid);
    }
    logmsg("daemon: 已还原全部参数并正常退出");
    drop(lock_file);
    0
}

fn housekeeping(tick: u64, now: Instant) {
    scx::sync(now, false);
    if corealloc::next_wake(now).map(|t| now >= t).unwrap_or(true) {
        corealloc::tick(now);
    }
    if tick % 10 == 0 && st().req_max.iter().any(|&v| v > 0) {
        freq::drift_check();
    }
    if tick % 60 == 0 {
        mkdir_p(&st().p.data.clone());
        input::rescan_if_needed();
    }
}

// -------------------------------------------------------------------- CLI ----
fn sock_client(cmd: &str) -> Option<String> {
    let mut s = UnixStream::connect(&st().p.sock).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    s.write_all(format!("{}\n", cmd).as_bytes()).ok()?;
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    (!out.is_empty()).then_some(out)
}

/// pid 文件里的进程确实是本二进制启动的守护进程（防 PID 复用误杀）
pub(crate) fn daemon_pid_matches(pid: i64) -> bool {
    if pid <= 0 || !pid_alive(pid) {
        return false;
    }
    let proc = format!("/proc/{}", pid);
    if fs::read_to_string(format!("{}/comm", proc)).map(|c| c.trim() != "featherd-daemon").unwrap_or(true) {
        return false;
    }
    let own = match std::env::current_exe().and_then(fs::canonicalize) {
        Ok(p) => p,
        Err(_) => return false,
    };
    fs::read_link(format!("{}/exe", proc)).map(|p| p == own).unwrap_or(false)
}

fn cli_daemonize() -> i32 {
    let pid = rdnum(&st().p.pid);
    if daemon_pid_matches(pid) {
        println!("already running ({})", pid);
        return 0;
    }
    // 预先准备 execv 参数，让子进程 /proc/<pid>/cmdline 呈现 "feather run"，与 service.sh 一致
    let exe_c = std::env::current_exe()
        .ok()
        .and_then(|p| std::ffi::CString::new(p.to_string_lossy().as_bytes()).ok());
    let run_c = std::ffi::CString::new("run").ok();
    let p = unsafe { fork() };
    if p < 0 {
        return 1;
    }
    if p > 0 {
        let mut st_code: CInt = 0;
        let _ = unsafe { waitpid(p, &mut st_code, 0) };
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            let np = rdnum(&st().p.pid);
            if np > 0 && np != pid && pid_alive(np) {
                println!("started ({})", np);
                return 0;
            }
        }
        println!("start failed");
        return 1;
    }
    unsafe {
        setsid();
        signal(SIGHUP, SIG_IGN);
        prctl(PR_SET_PDEATHSIG, 0, 0, 0, 0);
        // 二次 fork 过继给 PID 1 init，彻底脱离调用方会话与管理器 cgroup
        let p2 = fork();
        if p2 < 0 {
            _exit(1);
        }
        if p2 > 0 {
            _exit(0);
        }
        let _ = chdir(cstr("/").as_ptr());
        if let Ok(f) = fs::OpenOptions::new().read(true).write(true).open("/dev/null") {
            let fd = f.as_raw_fd();
            if fd != 0 {
                dup2(fd, 0);
            }
            if fd != 1 {
                dup2(fd, 1);
            }
            if fd != 2 {
                dup2(fd, 2);
            }
            if fd <= 2 {
                // 避免 drop(f) 反手关闭 stdin/stdout/stderr
                std::mem::forget(f);
            }
        }
        close_fds_from(3);
        escape_app_cgroups();
        let _ = fs::write("/proc/self/oom_score_adj", b"-1000");
        if let (Some(e), Some(r)) = (exe_c.as_ref(), run_c.as_ref()) {
            let argv = [e.as_ptr(), r.as_ptr(), std::ptr::null()];
            execv(e.as_ptr(), argv.as_ptr());
        }
        // 无 binfmt_misc 的 qemu-user 等环境 execv 可能返回 ENOEXEC，回落到直接运行
        _exit(run_daemon());
    }
}

/// 独立脱壳启动器（供 service.sh 启动监督器）：双 fork + setsid + 忽略 SIGHUP + 清 PDEATHSIG
/// + 关 FD>=3 + 迁移全部 5 层 cgroup 根目录，确保清除 KernelSU Manager 后台不误杀守护进程。
fn do_detach(args: &[String]) -> i32 {
    if args.is_empty() {
        return 2;
    }
    let cargs: Vec<std::ffi::CString> = match args.iter().map(|s| std::ffi::CString::new(s.as_str()).ok()).collect() {
        Some(v) => v,
        None => return 2,
    };
    let mut ptrs: Vec<*const std::ffi::c_char> = cargs.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());

    let p1 = unsafe { fork() };
    if p1 < 0 {
        return 1;
    }
    if p1 > 0 {
        let mut st_code: CInt = 0;
        let _ = unsafe { waitpid(p1, &mut st_code, 0) };
        return 0;
    }
    unsafe {
        setsid();
        signal(SIGHUP, SIG_IGN);
        prctl(PR_SET_PDEATHSIG, 0, 0, 0, 0);
        let p2 = fork();
        if p2 < 0 {
            _exit(1);
        }
        if p2 > 0 {
            _exit(0);
        }
        let _ = chdir(cstr("/").as_ptr());
        if let Ok(f) = fs::OpenOptions::new().read(true).write(true).open("/dev/null") {
            let fd = f.as_raw_fd();
            if fd != 0 {
                dup2(fd, 0);
            }
            if fd != 1 {
                dup2(fd, 1);
            }
            if fd != 2 {
                dup2(fd, 2);
            }
            if fd <= 2 {
                std::mem::forget(f);
            }
        }
        close_fds_from(3);
        escape_app_cgroups();
        let _ = fs::write("/proc/self/oom_score_adj", b"-1000");
        execvp(ptrs[0], ptrs.as_ptr());
        _exit(127);
    }
}

fn wait_exit(pid: i64) {
    for _ in 0..50 {
        if !daemon_pid_matches(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn do_stop() {
    let pid = rdnum(&st().p.pid);
    let accepted = sock_client("stop").map(|o| o.starts_with("ok=stopping")).unwrap_or(false);
    if accepted {
        wait_exit(pid);
    } else if daemon_pid_matches(pid) {
        unsafe { kill(pid as CInt, SIGTERM) };
        wait_exit(pid);
    }
}

fn do_reset() -> i32 {
    let moddir = st().p.moddir.clone();
    let mut ok_all = true;
    for f in ["config.ini", "games.conf", "rules.conf", "corealloc.conf", "apps.conf"] {
        if let Ok(b) = fs::read(format!("{}/etc/{}", moddir, f)) {
            if !write_atomic(&format!("{}/{}", st().p.data, f), &b, true) {
                ok_all = false;
            }
        }
    }
    if ok_all {
        println!("ok=reset");
        0
    } else {
        println!("err=write");
        1
    }
}

/// 跨 shell 便携文件锁执行器：替代 `exec 8>file; flock -x 8`，避免 Android mksh 对高号 fd 默认加
/// FD_CLOEXEC 导致 toybox flock 报 Bad file descriptor，且子进程经 O_CLOEXEC 绝不继承锁句柄。
fn do_lock(args: &[String]) -> i32 {
    let (nonblock, rest) = match args.first().map(|s| s.as_str()) {
        Some("-n") => (true, &args[1..]),
        _ => (false, args),
    };
    if rest.len() < 2 {
        return 2;
    }
    let lock_path = &rest[0];
    let f = match fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(lock_path) {
        Ok(f) => f,
        Err(_) => return 1,
    };
    let op = if nonblock { LOCK_EX | LOCK_NB } else { LOCK_EX };
    if unsafe { flock(f.as_raw_fd(), op) } != 0 {
        return if nonblock { 75 } else { 1 };
    }
    let cargs: Vec<std::ffi::CString> = match rest[1..].iter().map(|s| std::ffi::CString::new(s.as_str()).ok()).collect() {
        Some(v) => v,
        None => return 2,
    };
    let mut ptrs: Vec<*const std::ffi::c_char> = cargs.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let pid = unsafe { fork() };
    if pid < 0 {
        return 1;
    }
    if pid == 0 {
        unsafe {
            execvp(ptrs[0], ptrs.as_ptr());
            _exit(127);
        }
    }
    let mut status: CInt = 0;
    loop {
        let w = unsafe { waitpid(pid, &mut status, 0) };
        if w == pid {
            break;
        }
        if w < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(4) {
                continue;
            }
            break;
        }
    }
    drop(f);
    if (status & 0x7f) != 0 {
        128 + (status & 0x7f)
    } else {
        (status >> 8) & 0xff
    }
}

/// 进程身份核验：替代 `tr '\000' ' ' < /proc/$pid/cmdline`，彻底规避 Android toybox tr
/// 在目标进程刚退出（read 返回 -1/ESRCH）时 100% CPU 死循环卡死安装器或 stop_all 的缺陷。
fn do_pid_is(args: &[String]) -> i32 {
    if args.len() < 2 {
        return 1;
    }
    let pid = atoi_safe(&args[0], 0) as i64;
    if pid <= 1 || !pid_alive(pid) {
        return 1;
    }
    let role = args[1].as_str();
    let moddir = args.get(2).map(|s| s.as_str()).unwrap_or("");
    let cmd = fs::read(format!("/proc/{}/cmdline", pid))
        .map(|mut b| {
            for x in &mut b {
                if *x == 0 {
                    *x = b' ';
                }
            }
            String::from_utf8_lossy(&b).into_owned()
        })
        .unwrap_or_default();
    match role {
        "supervisor" => {
            let own = !moddir.is_empty() && cmd.contains(&format!("{}/service.sh --supervise", moddir));
            if own || cmd.contains("/feather_tune/service.sh --supervise") {
                0
            } else {
                1
            }
        }
        "daemon" => {
            // 明确排除监督器常驻的 `feather _lock` 进程，杜绝 PID 复用误杀
            if cmd.contains(" _lock ") || cmd.ends_with(" _lock") {
                return 1;
            }
            let own = !moddir.is_empty() && cmd.contains(&format!("{}/bin/feather run", moddir));
            if own || cmd.contains("/feather_tune/bin/feather run") {
                return 0;
            }
            let comm = fs::read_to_string(format!("/proc/{}/comm", pid)).unwrap_or_default();
            if comm.trim() != "featherd-daemon" {
                return 1;
            }
            let exe = fs::read_link(format!("/proc/{}/exe", pid))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let own_exe = !moddir.is_empty()
                && (exe == format!("{}/bin/feather", moddir) || exe == format!("{}/bin/feather (deleted)", moddir));
            if own_exe
                || exe.ends_with("/feather_tune/bin/feather")
                || exe.ends_with("/feather_tune/bin/feather (deleted)")
            {
                0
            } else {
                1
            }
        }
        _ => 1,
    }
}

fn cli_main() -> i32 {
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() < 2 {
        println!("usage: feather <run|start|stop|restart|status|doctor|scx|corealloc|mode|set|apply|restore|journal-restore|reset|pkg|apps|app|log|boost|masks|journal|version>");
        return 2;
    }
    match argv[1].as_str() {
        "_lock" => return do_lock(&argv[2..]),
        "_detach" => return do_detach(&argv[2..]),
        "_pid-is" => return do_pid_is(&argv[2..]),
        "boot-props" => return props::boot_props_cli(),
        "run" => return run_daemon(),
        "start" => {
            cfg::cfg_load();
            if st().c.enable == 0 {
                let _ = cfg::cfg_set("enable", "1");
            }
            return cli_daemonize();
        }
        "stop" => {
            do_stop();
            println!("stopped");
            return 0;
        }
        "restart" => {
            do_stop();
            cfg::cfg_load();
            if st().c.enable == 0 {
                let _ = cfg::cfg_set("enable", "1");
            }
            return cli_daemonize();
        }
        "reset" => return do_reset(),
        "journal-restore" => {
            // 卸载脚本使用：同时校验 PID 与 .daemon.lock 排他锁，防止守护进程仍在运行时并发回放
            let lockp = format!("{}/.daemon.lock", st().p.data);
            let lock_busy = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lockp)
                .map(|f| unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) != 0 })
                .unwrap_or(false);
            if lock_busy || daemon_pid_matches(rdnum(&st().p.pid)) {
                println!("err=daemon_running");
                return 1;
            }
            println!("restored={}", journal::replay_leftover());
            return 0;
        }
        "version" => {
            println!("{} ({})", state::APP_VER, state::APP_VC);
            return 0;
        }
        _ => {}
    }
    let line = argv[1..].join(" ");
    if let Some(out) = sock_client(&line) {
        print!("{}", out);
        return if out.starts_with("err=") { 1 } else { 0 };
    }
    // 守护进程不在：本地只读计算，修改类命令只写配置
    init_common();
    cfg::read_buildprops();
    if argv[1] == "restore" {
        let out = cmd::run_cmd("restore");
        print!("{}", out);
        return 0;
    }
    let out = cmd::run_cmd(&line);
    print!("{}", out);
    if out.starts_with("err=") {
        1
    } else {
        0
    }
}

fn main() {
    state::state_init();
    std::process::exit(cli_main());
}
