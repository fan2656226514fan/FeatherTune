// ============================================================================
//  cmd.rs —— 命令分发 / 实时状态 / 诊断 / state 落盘
//
//  守护进程在线时，命令都在守护进程内执行（socket / HTTP），status 由内存实时
//  生成；守护进程不在时 CLI 只做只读查询，修改类命令只写配置、不碰硬件
//  （避免短命进程改了节点却没有人负责还原）。
// ============================================================================
use std::fs;
use std::time::Instant;

use crate::cfg::*;
use crate::charge::*;
use crate::state::{st, APP_VC, APP_VER};
use crate::topo::*;
use crate::util::*;
use crate::{freq, hmbird, icon, journal, policy, tune};

fn b(v: bool) -> i32 {
    v as i32
}

fn pol_max(idx: isize) -> i64 {
    pol(idx).map(|p| p.max).unwrap_or(0)
}

/// 核心状态（WebUI 依赖这些键名；先收集外部派生读数再只读借用 st()，彻底消除重叠 &mut 别名 UB）
pub fn core_status_with_ps(ps_opt: Option<&PowerState>) -> String {
    let (ip, ipr, pol_n) = (st().idx_perf, st().idx_prime, st().pol.len());
    let ps = match ps_opt {
        Some(p) => p.clone(),
        None => read_power_state(),
    };
    let cap_p = freq::cap_khz(ip);
    let cap_pr = freq::cap_khz(ipr);
    let max_p = pol_max(ip);
    let max_pr = pol_max(ipr);
    let gov_p = gov_of(ip);
    let gov_pr = if ipr == ip { gov_p.clone() } else { gov_of(ipr) };
    let hm_live = if pol_n <= 2 {
        gov_p.contains("hmbird") || gov_p.contains("scx") || gov_pr.contains("hmbird") || gov_pr.contains("scx")
    } else {
        hmbird::live()
    };
    let uclamp_act = tune::uclamp_touched();
    let cells = battery_cells();
    let (cl_act, cl_rows) = crate::chglog::active_status();
    let adpf_s = crate::adpf::status_lines();
    let ca_s = crate::corealloc::status_lines();
    let props_s = crate::props::status_lines();
    let oplus_s = tune::oplus_status_lines();
    let cvchg_s = crate::cvchg::status_lines();

    let s = &*st();
    let profile = if s.daemon {
        if s.rt.cur.is_empty() {
            "starting".to_string()
        } else {
            s.rt.cur.clone()
        }
    } else {
        "stopped".to_string()
    };
    let c = &s.c;
    let mut o = String::with_capacity(2048);
    let mut kv = |k: &str, v: String| {
        o.push_str(k);
        o.push('=');
        o.push_str(&v);
        o.push('\n');
    };
    kv("mode", c.mode.clone());
    kv("profile", profile.clone());
    kv("reason", s.rt.reason.clone());
    kv("screen", b(s.rt.screen).to_string());
    kv("fg", s.rt.last_fg.clone());
    kv("game", b(profile == "game").to_string());
    kv("interactive", b(s.rt.interactive || s.rt.burst_until.map(|t| Instant::now() < t).unwrap_or(false)).to_string());
    kv("battery", s.rt.last_batt.to_string());
    kv("temp", s.rt.last_temp.to_string());
    kv("cap_perf", cap_p.to_string());
    kv("cap_prime", cap_pr.to_string());
    kv("cap_perf_pct", s.rt.cap_pct.0.to_string());
    kv("cap_prime_pct", s.rt.cap_pct.1.to_string());
    kv("max_perf", max_p.to_string());
    kv("max_prime", max_pr.to_string());
    kv("gov_perf", gov_p);
    kv("gov_prime", gov_pr);
    kv("hmbird", b(s.hm.present).to_string());
    kv("hmbird_live", b(hm_live).to_string());
    kv("hmbird_tuned", b(s.hm.tuned).to_string());
    kv("threads", s.hm.threads_pinned.to_string());
    kv("uclamp_active", b(uclamp_act).to_string());
    kv("boost_killed", s.boost.killed.to_string());
    kv("boost_probed", s.boost.probed.to_string());
    kv("boost_mode", s.boost.mode.to_string());
    kv("touch_dev", b(s.input.touch_ok).to_string());
    kv("key_dev", b(s.input.key_ok).to_string());
    kv("inotify", b(s.ev.ok).to_string());
    kv("uevent", b(s.uev.ok).to_string());
    kv("fg_source", s.fg.source.to_string());
    kv("journal", s.journal.len().to_string());
    kv("chg_mv", ps.vbat_mv.to_string());
    kv("chg_ma", ps.ibat_ma.to_string());
    kv("chg_w", ps.chg_w10.to_string());
    kv("chg_in_w", ps.in_w10.to_string());
    kv("chg_dischg_w", ps.dischg_w10.to_string());
    kv("chg_net_dischg", b(ps.net_dischg).to_string());
    kv("chg_proto", ps.proto);
    kv("chg_peak", s.chg.peak_w10.to_string());
    kv("chg_peak_on", s.chg.peak_on_w10.to_string());
    kv("chg_peak_off", s.chg.peak_off_w10.to_string());
    kv("plugged", b(ps.plugged).to_string());
    kv("charging", b(ps.charging).to_string());
    kv("cells", cells.to_string());
    kv("chg_status", ps.status);
    kv("chg_gear", s.chg.gear.to_string());
    kv("chg_node", if s.chg.cur.valid { chg_kind_name(s.chg.cur.kind).to_string() } else { "none".into() });
    kv("chg_suspend", b(s.chg.suspended).to_string());
    kv("chg_last_pct", s.chg.last_pct.to_string());
    kv("chglog_active", cl_act);
    kv("chglog_rows", cl_rows.to_string());
    kv("intensity", c.intensity.to_string());
    kv("cfg_enable", c.enable.to_string());
    kv("cfg_mode", c.mode.clone());
    kv("cfg_intensity", c.intensity.to_string());
    kv("cfg_auto_game", c.auto_game.to_string());
    kv("cfg_thread_opt", c.thread_opt.to_string());
    kv("cfg_screen_off", c.screen_off_saver.to_string());
    kv("cfg_touch_aware", c.touch_aware.to_string());
    kv("cfg_kill_boost", c.kill_boost.to_string());
    kv("cfg_io", c.io_tune.to_string());
    kv("cfg_launch_boost", c.launch_boost.to_string());
    kv("cfg_charge_ctrl", c.charge_ctrl.to_string());
    kv("cfg_game_mode", c.game_mode.clone());
    kv("cfg_log_level", c.log_level.to_string());
    kv("version", APP_VER.to_string());
    o.push_str(&adpf_s);
    o.push_str(&ca_s);
    o.push_str(&props_s);
    o.push_str(&oplus_s);
    o.push_str(&cvchg_s);
    o
}

pub fn core_status() -> String {
    core_status_with_ps(None)
}

fn volatile(line: &str) -> bool {
    [
        "chg_mv=",
        "chg_ma=",
        "chg_w=",
        "chg_in_w=",
        "chg_dischg_w=",
        "temp=",
        "uptime=",
        "updated=",
        "interactive=",
        "adpf_uclamp_min=",
        "adpf_worker_max=",
        "adpf_jank=",
        "adpf_headroom=",
        "adpf_crit_tids=",
        "adpf_work_tids=",
        "adpf_delay_us=",
        "adpf_busy_pct=",
        "adpf_syscalls=",
        "core_alloc_leased=",
        "core_alloc_parked=",
        "oplus_bouncing_node=",
        "oplus_gameopt_node=",
        "oplus_skipaff_node=",
        "cvchg_target_ma=",
        "cvchg_ceiling_ma=",
        "cvchg_th_pred=",
        "cvchg_vbat_diff_mv=",
        "cvchg_peak_active=",
        "chglog_rows=",
    ]
    .iter()
    .any(|k| line.starts_with(k))
}

/// 只有内容（去掉易变字段）变化，或距上次写入超过 60 秒时才落盘；支持复用本拍 PowerState
pub fn state_write_with_ps(force: bool, ps_opt: Option<&PowerState>) {
    let mut s = core_status_with_ps(ps_opt);
    let sig = s.lines().filter(|l| !volatile(l)).fold(0xcbf29ce484222325u64, |h, l| {
        l.bytes().fold(h, |h, c| (h ^ c as u64).wrapping_mul(0x100000001b3))
    });
    let now = Instant::now();
    let stale = st().rt.state_written.map(|t| now.duration_since(t).as_secs() >= 60).unwrap_or(true);
    if !force && sig == st().rt.state_sig && !stale {
        return;
    }
    s.push_str(&format!("uptime={}\nupdated={}\n", now_s() - st().rt.start_ts, now_s()));
    if write_atomic(&st().p.state.clone(), s.as_bytes(), false) {
        st().rt.state_sig = sig;
        st().rt.state_written = Some(now);
    }
}

pub fn state_write(force: bool) {
    state_write_with_ps(force, None);
}

pub fn write_stopped_state(profile: &str) {
    let mut s = core_status();
    s = s
        .lines()
        .map(|l| if l.starts_with("profile=") { format!("profile={}", profile) } else { l.to_string() })
        .collect::<Vec<_>>()
        .join("\n");
    s.push_str(&format!("\nupdated={}\n", now_s()));
    write_atomic(&st().p.state.clone(), s.as_bytes(), false);
}

fn cmd_status() -> String {
    let mut out = if st().daemon {
        core_status()
    } else {
        // 守护进程不在：沿用最后一次落盘的运行信息，硬件状态现读
        let mut t = fs::read_to_string(&st().p.state).unwrap_or_else(|_| "profile=stopped\n".into());
        t = t
            .lines()
            .filter(|l| {
                !l.starts_with("runner=")
                    && !l.starts_with("pid=")
                    && !l.starts_with("cfg_enable=")
                    && !l.starts_with("cfg_mode=")
                    && !l.starts_with("cfg_game_mode=")
            })
            .map(|l| if l.starts_with("profile=") && l != "profile=off" { "profile=stopped".to_string() } else { l.to_string() })
            .collect::<Vec<_>>()
            .join("\n");
        t.push('\n');
        t
    };
    let pid = rdnum(&st().p.pid);
    let running = st().daemon || crate::daemon_pid_matches(pid);
    out.push_str(&format!("runner={}\npid={}\n", if running { "running" } else { "stopped" }, if running { pid.max(0) } else { 0 }));
    if let Some(k) = rdline("/proc/sys/kernel/osrelease") {
        out.push_str(&format!("kernel={}\n", k));
    }
    let (ip, ipr) = (st().idx_perf, st().idx_prime);
    out.push_str(&format!("perf_policy={}:{}\n", pol(ip).map(|p| p.name.clone()).unwrap_or("-".into()), pol_max(ip)));
    out.push_str(&format!("prime_policy={}:{}\n", pol(ipr).map(|p| p.name.clone()).unwrap_or("-".into()), pol_max(ipr)));
    for i in 0..st().pol.len() {
        let n = st().pol[i].name.clone();
        out.push_str(&format!("gov_{}={}\nmax_{}={}\n", n, gov_of(i as isize), n, cur_max(i as isize)));
    }
    let scx = hmbird::scx_ops();
    let s = &*st();
    out.push_str(&format!(
        "market={}\nmodel={}\ndevice={}\nplatform={}\nandroid={}\ngames={}\nscx_ops={}\n",
        s.market,
        s.model,
        s.device,
        s.platform,
        s.android,
        s.games.len(),
        scx
    ));
    if !s.daemon {
        out.push_str(&format!("cfg_enable={}\ncfg_mode={}\ncfg_game_mode={}\n", s.c.enable, s.c.mode, s.c.game_mode));
    }
    out
}

fn cmd_doctor() -> String {
    let mut o = format!("== FeatherTune doctor {} ==\n", APP_VER);
    o.push_str(&format!("kernel={}\n", rdline("/proc/sys/kernel/osrelease").unwrap_or("?".into())));
    o.push_str(&format!(
        "daemon={} inotify={} uevent={} uevent_events={} touch_dev={} key_dev={} input_events={}\n",
        b(st().daemon), b(st().ev.ok), b(st().uev.ok), st().uev.events, b(st().input.touch_ok), b(st().input.key_ok), st().input.events
    ));
    o.push_str(&masks_lines());
    for i in 0..st().pol.len() {
        let p = st().pol[i].clone();
        o.push_str(&format!(
            "{}: gov={} cur={} max_eff={} min_eff={} req_max={} req_min={}\n",
            p.name,
            gov_of(i as isize),
            cur_freq(i as isize),
            cur_max(i as isize),
            cur_min(i as isize),
            st().req_max.get(i).copied().unwrap_or(0),
            st().req_min.get(i).copied().unwrap_or(0)
        ));
    }
    let walt = format!("{}/sys/walt", st().p.proc_);
    let w = |n: &str| rdline(&format!("{}/{}", walt, n)).unwrap_or("-".into());
    o.push_str(&format!("walt={} upmigrate={} downmigrate={} input_boost_ms={} sched_boost_on_input={}\n", b(is_dir(&walt)), w("sched_upmigrate"), w("sched_downmigrate"), w("input_boost_ms"), w("sched_boost_on_input")));
    o.push_str(&format!("hmbird present={} live={} tuned={} scx_ops={}\n", b(st().hm.present), b(hmbird::live()), b(st().hm.tuned), hmbird::scx_ops()));
    for k in ["coefficient", "perf_high_ratio", "cpus_reserved", "frame_per_sec", "heavy_boost"] {
        if let Some(v) = rdline(&format!("{}/{}", st().p.hm, k)) {
            o.push_str(&format!("  {}={}\n", k, v));
        }
    }
    for g in tune::GROUPS {
        let p = format!("{}/{}/cpu.uclamp.max", st().p.cpuctl, g);
        let cs = format!("{}/{}/{}", st().p.cpuset, g, st().p.cset_node);
        o.push_str(&format!("{} uclamp_max={} cpuset={} writable={}\n", g, rdline(&p).unwrap_or("n/a".into()), rdline(&cs).unwrap_or("n/a".into()), b(writable(&p))));
    }
    o.push_str(&format!("cpuset_root={} cpuctl_root={} uclamp_ok={}\n", st().p.cpuset, st().p.cpuctl, b(st().uclamp_ok)));
    o.push_str(&format!("brightness={} ({})\n", if st().p.bright.is_empty() { "n/a".into() } else { rdline(&st().p.bright.clone()).unwrap_or("?".into()) }, st().p.bright));
    // 前台识别
    let fgp = crate::fg::foreground(false);
    o.push_str(&format!("fg={} source={} (1=cgroup+adj 2=cgroup 3=dumpsys) ime={}\n", if fgp.is_empty() { "-" } else { fgp.as_str() }, st().fg.source, st().fg.ime));
    for (pid, pkg, adj) in st().fg.cands.clone() {
        o.push_str(&format!("  cand pid={} adj={} {}{}\n", pid, adj, pkg, if is_game(&pkg) { " [game]" } else { "" }));
    }
    o.push_str("boost nodes:\n");
    for p in tune::boost_targets() {
        if exists(&p) {
            o.push_str(&format!("  {} = {} ({})\n", p, rdline(&p).unwrap_or("?".into()), if writable(&p) { "rw" } else { "ro" }));
        }
    }
    o.push_str(&format!("journal entries={}\n", st().journal.len()));
    for e in st().journal.iter().take(20) {
        o.push_str(&format!("  {} <= {}\n", e.path, e.orig));
    }
    o.push_str(&format!("rules={} games={} apps={}\n", st().rules.len(), st().games.len(), st().apps.len()));
    for (i, r) in st().rules.iter().take(12).enumerate() {
        o.push_str(&format!("  rule{}: {} | {} | {}\n", i, r.pkg, r.pat, r.target));
    }
    if st().hm.present {
        let me = unsafe { getpid() } as i64;
        for (n, v) in [("prefer_cluster", "0x1"), ("prefer_cpu", "0x1"), ("prefer_preempt", "1")] {
            o.push_str(&format!("selftest {}={}\n", n, if hmbird::selftest(n, v, me) { "ok" } else { "FAIL" }));
        }
    }
    o.push_str(&format!("battery={}% {} temp={} cells={}\n", battery_cap(), battery_status(), battery_temp(), battery_cells()));
    charge_init();
    o.push_str(&format!("charge ctrl={} node={} kind={} suspend_node={}\n", st().c.charge_ctrl, if st().chg.cur.valid { st().chg.cur.path.clone() } else { "-".into() }, chg_kind_name(st().chg.cur.kind), if st().chg.suspend.valid { st().chg.suspend.path.clone() } else { "-".into() }));
    o.push_str(&crate::adpf::doctor_lines());
    o.push_str(&crate::corealloc::doctor_lines());
    o.push_str(&crate::props::doctor_lines());
    o.push_str(&tune::oplus_doctor_lines());
    o.push_str(&crate::cvchg::doctor_lines());
    let pid = rdnum(&st().p.pid);
    o.push_str(&format!("daemon pid={} alive={}\n", pid.max(0), b(pid_alive(pid))));
    o
}

fn cmd_log(n: i32) -> String {
    let text = fs::read_to_string(&st().p.log).unwrap_or_default();
    if text.is_empty() {
        return "(空)\n".into();
    }
    let lines: Vec<&str> = text.lines().collect();
    let skip = lines.len().saturating_sub(n.clamp(1, 500) as usize);
    let mut out = lines[skip..].join("\n");
    out.push('\n');
    out
}

fn rewrite_lines<F: Fn(&str) -> bool>(path: &str, drop: F, append: Option<String>) -> bool {
    let old = fs::read_to_string(path).unwrap_or_default();
    let mut out = String::new();
    for line in old.lines() {
        if !drop(line) {
            out.push_str(line);
            out.push('\n');
        }
    }
    if let Some(a) = append {
        out.push_str(&a);
        out.push('\n');
    }
    write_atomic(path, out.as_bytes(), true)
}

fn cmd_pkg(args: &[&str]) -> String {
    let a1 = args.get(1).copied().unwrap_or("list");
    if a1 == "list" {
        return st().games.iter().map(|g| format!("{}\n", g)).collect();
    }
    let Some(pkg) = args.get(2).copied() else { return "err=usage\n".into() };
    if !pkg_ok(pkg) {
        return "err=bad_pkg\n".into();
    }
    let p = st().p.games.clone();
    let ok = match a1 {
        "add" => is_game(pkg) || rewrite_lines(&p, |_| false, Some(pkg.to_string())),
        "del" => rewrite_lines(&p, |l| l.split('#').next().unwrap_or("").trim() == pkg, None),
        _ => return "err=usage\n".into(),
    };
    st().games_mtime = Some((-1, -1));
    games_load();
    if !ok {
        return "err=write\n".into();
    }
    if st().daemon {
        apply_now();
    }
    format!("ok={}:{}\n", if a1 == "add" { "added" } else { "removed" }, pkg)
}

fn cmd_apps(args: &[&str], pre_pkgs: Option<&[String]>) -> String {
    let a1 = args.get(1).copied().unwrap_or("");
    let papps = st().p.apps.clone();
    if a1 == "set" || a1 == "del" {
        let Some(pkg) = args.get(2).copied() else { return "err=usage\n".into() };
        if !pkg_ok(pkg) {
            return "err=bad_pkg\n".into();
        }
        let first_is = |l: &str| l.split_whitespace().next() == Some(pkg);
        if a1 == "del" {
            if !rewrite_lines(&papps, first_is, None) {
                return "err=write\n".into();
            }
            st().apps_mtime = Some((-1, -1));
            apps_load();
            if st().daemon {
                apply_now();
            }
            return format!("ok=deleted:{}\n", pkg);
        }
        let mode = args.get(3).copied().unwrap_or("custom");
        if !APP_MODES.contains(&mode) {
            return "err=bad_mode\n".into();
        }
        let num = |i: usize, d: i32| args.get(i).map(|s| atoi_safe(s, d)).unwrap_or(d);
        let (pp, pr, fl, th) = (num(4, 100).clamp(20, 100), num(5, 100).clamp(20, 100), num(6, 0).clamp(0, 95), num(7, 1).clamp(0, 1));
        let line = format!("{} {} {} {} {} {}", pkg, mode, pp, pr, fl, th);
        if !rewrite_lines(&papps, first_is, if mode == "follow" { None } else { Some(line) }) {
            return "err=write\n".into();
        }
        st().apps_mtime = Some((-1, -1));
        apps_load();
        if st().daemon {
            apply_now();
        }
        return format!("ok=app:{} mode={} perf={} prime={} floor={} thr={}\n", pkg, mode, pp, pr, fl, th);
    }
    // apps [list]：优先使用服务线程预取的 pm 包名表（避免主线程阻塞 10s），离线 CLI 回退同步执行
    let mut out = String::new();
    let fallback_pkgs: Vec<String>;
    let pkg_slice: &[String] = match pre_pkgs {
        Some(v) => v,
        None => {
            let mut v = Vec::new();
            if let Some((t, 0)) = run_argv(&["pm", "list", "packages", "-3"], 10000, 1024 * 1024) {
                for ln in t.lines() {
                    let p = ln.trim().strip_prefix("package:").unwrap_or(ln.trim());
                    if pkg_ok(p) {
                        v.push(p.to_string());
                    }
                }
            }
            fallback_pkgs = v;
            &fallback_pkgs
        }
    };
    for p in pkg_slice {
        if out.len() > 120_000 {
            break;
        }
        let ar = app_find(p);
        let mode = if ar >= 0 { st().apps[ar as usize].mode.clone() } else { "-".into() };
        out.push_str(&format!("{}|{}|{}|{}\n", p, mode, b(is_game(p)), label_of(p).unwrap_or_default()));
    }
    if out.is_empty() {
        for a in st().apps.clone() {
            out.push_str(&format!("{}|{}|{}|{}\n", a.pkg, a.mode, b(is_game(&a.pkg)), label_of(&a.pkg).unwrap_or_default()));
        }
        for g in st().games.clone() {
            if app_find(&g) < 0 {
                out.push_str(&format!("{}|follow|1|{}\n", g, label_of(&g).unwrap_or_default()));
            }
        }
    }
    out
}

fn cmd_charge() -> String {
    charge_init();
    let (mv, ma) = chg_read_power();
    let cur_path = st().chg.cur.path.clone();
    let cur_valid = st().chg.cur.valid;
    let orig = if cur_valid {
        journal::orig_of(&cur_path).or_else(|| rdline(&cur_path)).unwrap_or_default()
    } else {
        String::new()
    };
    let cap = battery_cap();
    let temp = battery_temp();
    let status = battery_status();
    let pw10 = power_w10(mv, ma);
    let cells = battery_cells();
    let adap10 = adapter_power_w10();
    let s = &*st();
    let c = &s.chg;
    let mut o = format!(
        "enabled={} active={} suspended={} gear={} last_pct={}\nnode={} kind={} orig={}\nsuspend_node={}\nsoc={} temp={} status={} knee={} wall={} resume={} curve={}\npower={:.1}W cells={} vbat={}mV ibat={:+}mA adapter={:.1}W peak={:.1}W on={:.1}W off={:.1}W\n",
        s.c.charge_ctrl,
        b(c.active),
        b(c.suspended),
        c.gear,
        c.last_pct,
        if c.cur.valid { c.cur.path.as_str() } else { "-" },
        chg_kind_name(c.cur.kind),
        orig,
        if c.suspend.valid { c.suspend.path.as_str() } else { "-" },
        cap,
        temp,
        status,
        s.c.charge_knee_soc,
        s.c.charge_temp_wall,
        s.c.charge_resume_temp,
        s.c.chg_curve,
        pw10 as f64 / 10.0,
        cells,
        voltage_mv(mv),
        current_ma(ma),
        adap10 as f64 / 10.0,
        c.peak_w10 as f64 / 10.0,
        c.peak_on_w10 as f64 / 10.0,
        c.peak_off_w10 as f64 / 10.0
    );
    o.push_str(&crate::cvchg::doctor_lines());
    o
}

fn cmd_power() -> String {
    let (mv, ma) = chg_read_power();
    let w10 = power_w10(mv, ma);
    let mut out = format!(
        "soc={} temp={} status={} cells={}\nbattery: vbat={}mV ibat={:+}mA → {}.{}W\n",
        battery_cap(),
        battery_temp(),
        battery_status(),
        battery_cells(),
        voltage_mv(mv),
        current_ma(ma),
        w10 / 10,
        w10 % 10
    );
    let dir = format!("{}/class/power_supply", st().p.sys);
    let mut names: Vec<String> = fs::read_dir(&dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
    names.sort();
    for n in names.iter().take(12) {
        let mut line = String::new();
        for a in ["online", "status", "type", "voltage_now", "voltage_max", "current_now", "current_max", "capacity", "temp"] {
            if let Some(v) = rdline(&format!("{}/{}/{}", dir, n, a)) {
                line.push_str(&format!("{}={} ", a, v));
            }
        }
        if !line.is_empty() {
            out.push_str(&format!("{}: {}\n", n, line.trim_end()));
        }
    }
    out
}

fn cmd_boost() -> String {
    let mut out = String::new();
    let walt = format!("{}/sys/walt", st().p.proc_);
    if let Ok(rd) = fs::read_dir(&walt) {
        let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.contains("boost")).collect();
        names.sort();
        out.push_str(&format!("walt_boost_nodes={}\n", names.join(",")));
    }
    out.push_str(&format!("kill_boost={} killed={} probed={} mode={}\n", st().c.kill_boost, st().boost.killed, st().boost.probed, st().boost.mode));
    for p in tune::boost_targets() {
        if exists(&p) {
            out.push_str(&format!("{}\n  val={} writable={}\n", p, rdline(&p).unwrap_or("-".into()), b(writable(&p))));
        }
    }
    out
}

/// 守护进程内：立即按当前配置重新求值并应用（跳过迟滞）
fn apply_now() -> String {
    if !st().daemon {
        return "ok=saved daemon=down\n".into();
    }
    st().rt.cfg_changed = true;
    crate::cvchg::on_config_changed();
    let now = Instant::now();
    policy::evaluate(now, true);
    crate::props::sync(false);
    crate::adpf::tick(now);
    crate::corealloc::tick(now);
    crate::cvchg::cvchg_tick(now);
    state_write(true);
    format!("applied={} perf={} prime={}\n", st().rt.cur, freq::cap_khz(st().idx_perf), freq::cap_khz(st().idx_prime))
}

pub fn run_cmd(line: &str) -> String {
    run_cmd_with_pkgs(line, None)
}

pub fn run_cmd_with_pkgs(line: &str, pre_pkgs: Option<&[String]>) -> String {
    let args: Vec<&str> = line.split_whitespace().collect();
    let Some(&cmd) = args.first() else { return "err=empty\n".into() };
    cfg_load();
    games_load();
    rules_load();
    crate::corealloc::load_rules();
    apps_load();
    labels_load();
    match cmd {
        "status" => cmd_status(),
        "doctor" | "probe" => cmd_doctor(),
        "rules" => fs::read_to_string(&st().p.rules).unwrap_or_default(),
        "apply" => {
            st().rt.sched_paused = false;
            apply_now()
        }
        "mode" => match args.get(1) {
            Some(m) => match cfg_set("mode", m) {
                Ok(()) => {
                    st().rt.sched_paused = false;
                    apply_now()
                }
                Err(e) => format!("err={}\n", if e == "bad_value" { "bad_mode" } else { e }),
            },
            None => "err=usage\n".into(),
        },
        "set" => match (args.get(1), args.get(2)) {
            (Some(k), Some(v)) => match cfg_set(k, v) {
                Ok(()) => {
                    if matches!((*k, *v), ("enable", "1") | ("mode", _) | ("adpf_enable", "1") | ("core_alloc", "1")) {
                        st().rt.sched_paused = false;
                    }
                    apply_now()
                }
                Err(e) => format!("err={}\n", e),
            },
            _ => "err=usage\n".into(),
        },
        "restore-sched" => {
            if st().daemon {
                policy::restore_sched_only();
                state_write(true);
                "ok=restored_sched\n".into()
            } else {
                "err=daemon_down\n".into()
            }
        }
        "restore" => {
            if cfg_set("enable", "0").is_err() {
                return "err=write\n".into();
            }
            if st().daemon {
                policy::restore_all();
                st().rt.cur = "off".into();
                state_write(true);
            } else {
                journal::replay_leftover();
            }
            "ok=restored\n".into()
        }
        "stop" => {
            if st().daemon {
                crate::request_stop();
                "ok=stopping\n".into()
            } else {
                "err=daemon_down\n".into()
            }
        }
        "log" => cmd_log(args.get(1).map(|s| atoi_safe(s, 60)).unwrap_or(60)),
        "games" | "pkg" => cmd_pkg(&args),
        "apps" | "app" => cmd_apps(&args, pre_pkgs),
        "apprule" => match args.get(1) {
            Some(p) => {
                if !pkg_ok(p) {
                    "err=bad_pkg\n".into()
                } else if let Some(a) = st().apps.iter().find(|a| a.pkg == *p) {
                    format!(
                        "found=1\npkg={}\nmode={}\nperf={}\nprime={}\nfloor={}\nthreads={}\n",
                        a.pkg, a.mode, a.perf, a.prime, a.floor, a.threads
                    )
                } else {
                    "found=0\n".into()
                }
            }
            None => st().apps.iter().map(|a| format!("{}|{}|{}|{}|{}|{}\n", a.pkg, a.mode, a.perf, a.prime, a.floor, a.threads)).collect(),
        },
        "labels" => st().labels.iter().map(|l| format!("{}={}\n", l.pkg, l.name)).collect(),
        "icon" => match args.get(1) {
            Some(p) => match icon::icon_get(p, matches!(args.get(2), Some(&"force") | Some(&"1") | Some(&"-f"))) {
                Some(path) => format!("ok={}\n", path),
                None => "err=no_icon\n".into(),
            },
            None => "err=missing_pkg\n".into(),
        },
        "adpf" => crate::adpf::doctor_lines(),
        "corealloc" => match args.get(1).copied().unwrap_or("status") {
            "status" | "doctor" => crate::corealloc::doctor_lines(),
            "rules" => crate::corealloc::cmd_rules_raw(),
            "presets" => crate::corealloc::cmd_presets_list(),
            "preset" => match (args.get(2).copied(), args.get(3).copied()) {
                (Some(p), Some(id)) => {
                    let r = crate::corealloc::cmd_apply_preset(p, id);
                    if st().daemon && r.starts_with("ok=") {
                        apply_now();
                    }
                    r
                }
                _ => "err=usage\n".into(),
            },
            "app" => match args.get(2).copied() {
                Some(p) => crate::corealloc::cmd_app_info(p),
                None => "err=usage\n".into(),
            },
            "set" => match (args.get(2).copied(), args.get(3).copied()) {
                (Some(p), Some(s)) => {
                    let r = crate::corealloc::cmd_set_pkg(p, s);
                    if st().daemon && r.starts_with("ok=") {
                        apply_now();
                    }
                    r
                }
                _ => "err=usage\n".into(),
            },
            "add" => match args.get(2).copied() {
                Some(rule) => {
                    let r = crate::corealloc::cmd_add_rule(rule);
                    if st().daemon && r.starts_with("ok=") {
                        apply_now();
                    }
                    r
                }
                None => "err=usage\n".into(),
            },
            "del" => match args.get(2).copied() {
                Some(rule) => {
                    let r = crate::corealloc::cmd_del_rule(rule);
                    if st().daemon && r.starts_with("ok=") {
                        apply_now();
                    }
                    r
                }
                None => "err=usage\n".into(),
            },
            _ => "err=usage\n".into(),
        },
        "charge" => cmd_charge(),
        "chglog" => match args.get(1).copied().unwrap_or("list") {
            "list" => crate::chglog::cmd_list(),
            "read" => crate::chglog::cmd_read(args.get(2).copied().unwrap_or("latest")),
            "del" | "delete" => match args.get(2).copied() {
                Some(f) => crate::chglog::cmd_delete(f),
                None => "err=bad_file\n".into(),
            },
            _ => "err=usage\n".into(),
        },
        "power" => cmd_power(),
        "boost" => cmd_boost(),
        "masks" => masks_lines(),
        "journal" => {
            if !st().daemon {
                return fs::read_to_string(&st().p.journal).unwrap_or_else(|_| "entries=0\n".into());
            }
            let mut o = format!("entries={}\n", st().journal.len());
            for e in st().journal.iter() {
                o.push_str(&format!("{} <= {}\n", e.path, e.orig));
            }
            o
        }
        "version" => format!("{} ({})\n", APP_VER, APP_VC),
        _ => "err=unknown_cmd\n".into(),
    }
}
