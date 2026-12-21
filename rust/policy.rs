// ============================================================================
//  policy.rs —— 场景判定与档位应用
//
//  场景：daily / battery / sleep / game / perf / camera / custom(apps.conf)
//  每个场景给出「空闲上限」「交互上限」「cgroup uclamp.max」。交互（触控、
//  应用切换后的启动窗口）期间使用交互上限，空闲时收紧，只裁掉频率表顶端
//  能效最差的一段。游戏默认 official：清掉模块的一切改动，交给风驰。
// ============================================================================
use std::time::{Duration, Instant};

use crate::cfg::*;
use crate::state::st;
use crate::util::*;
use crate::{charge, fg, freq, hmbird, tune};

pub struct Spec {
    pub idle: (i32, i32),
    pub touch: (i32, i32),
    /// (background, system-background, foreground, top-app)；None = 交还系统
    pub uc: Option<(i32, i32, i32, i32)>,
}

fn shift(v: i32) -> i32 {
    // intensity 50 为基准，0..100 对应 +20..-20 个百分点
    let iv = st().c.intensity.clamp(0, 100);
    (v + (50 - iv) * 2 / 5).clamp(15, 100)
}

pub fn spec(name: &str) -> Spec {
    match name {
        "daily" => Spec { idle: (shift(72), shift(62)), touch: (100, 100), uc: Some((30, 40, 55, 100)) },
        "battery" => Spec { idle: (shift(50), shift(45)), touch: (75, 65), uc: Some((25, 35, 40, 60)) },
        "sleep" => Spec { idle: (shift(60), shift(50)), touch: (100, 100), uc: Some((20, 30, 30, 100)) },
        "perf" => Spec { idle: (100, 100), touch: (100, 100), uc: Some((40, 50, 70, 100)) },
        "camera" => Spec { idle: (100, 100), touch: (100, 100), uc: Some((30, 40, 55, 100)) },
        "custom" => {
            let a = app_caps();
            Spec { idle: a, touch: a, uc: Some((30, 40, 55, 100)) }
        }
        _ => Spec { idle: (100, 100), touch: (100, 100), uc: None }, // game / off
    }
}

fn app_caps() -> (i32, i32) {
    let i = st().rt.app_idx;
    if i >= 0 && (i as usize) < st().apps.len() {
        let a = &st().apps[i as usize];
        (a.perf, a.prime)
    } else {
        (100, 100)
    }
}

fn current_app_sig() -> Option<(String, String, i32, i32, i32, i32)> {
    let i = st().rt.app_idx;
    if i >= 0 {
        st().apps
            .get(i as usize)
            .map(|a| (a.pkg.clone(), a.mode.clone(), a.perf, a.prime, a.floor, a.threads))
    } else {
        None
    }
}

pub fn screen_on() -> bool {
    let b = st().p.bright.clone();
    if b.is_empty() {
        return true;
    }
    let v = rdnum(&b);
    v != 0 // 读失败(-1)按亮屏处理，宁可不省电也不卡
}

pub fn detect_bright() {
    let sys = st().p.sys.clone();
    for c in [
        "/class/backlight/panel0-backlight/brightness",
        "/class/backlight/panel1-backlight/brightness",
        "/class/leds/lcd-backlight/brightness",
    ] {
        let p = format!("{}{}", sys, c);
        if readable(&p) {
            st().p.bright = p;
            return;
        }
    }
}

/// 即时判定（不含迟滞）：返回 (场景, 前台包名)
pub fn decide(screen: bool) -> (String, String) {
    if !screen {
        let saver = st().c.screen_off_saver != 0;
        st().rt.app_idx = -1;
        return (if saver { "sleep" } else { "daily" }.into(), String::new());
    }
    let allow_dumpsys = st().rt.cur != "game";
    let fg = fg::foreground(allow_dumpsys);
    let ai = app_find(&fg);
    st().rt.app_idx = ai;
    if ai >= 0 {
        return (st().apps[ai as usize].mode.clone(), fg);
    }
    if st().c.mode != "auto" {
        return (st().c.mode.clone(), fg);
    }
    if st().c.auto_game != 0 && is_game(&fg) {
        return ("game".into(), fg);
    }
    if fg::is_camera_pkg(&fg) {
        return ("camera".into(), fg);
    }
    let b = st().rt.last_batt;
    let s = st().rt.last_status.clone();
    if b > 0 && b <= 20 && s != "Charging" && s != "Full" {
        return ("battery".into(), fg);
    }
    ("daily".into(), fg)
}

/// 迟滞：进游戏/亮屏要快，出游戏/熄屏要稳
fn hysteresis_ms(cur: &str, want: &str) -> u64 {
    let instant = cur.is_empty() || cur == "off" || cur == "sched_off" || st().c.mode != "auto" || want == "game" || cur == "sleep";
    if instant {
        0
    } else if cur == "game" || want == "sleep" {
        3000
    } else {
        1000
    }
}

fn game_mode() -> String {
    st().c.game_mode.clone()
}

/// 应用一个场景的全部非频率部分，再按交互状态应用上限
pub fn apply_profile(name: &str) {
    let sp = spec(name);
    match sp.uc {
        Some((bg, sbg, fgp, top)) => {
            tune::set_uclamp("background", bg);
            tune::set_uclamp("system-background", sbg);
            tune::set_uclamp("foreground", fgp);
            tune::set_uclamp("top-app", top);
        }
        None => tune::uclamp_restore(),
    }
    let game = name == "game";
    let gm = game_mode();
    if st().c.kill_boost != 0 && !(game && (gm == "official" || gm == "adpf")) {
        if !tune::boost_attempted() {
            tune::boost_off();
        }
    } else if tune::boost_touched() || tune::boost_attempted() {
        tune::boost_restore();
    }
    let perf = st().idx_perf;
    if game && gm == "aggressive" {
        hmbird::apply_aggressive();
        freq::set_floor(perf, st().c.game_min_pct);
    } else {
        if game && gm == "light" {
            hmbird::apply_light();
        } else {
            hmbird::restore();
        }
        let floor = if name == "custom" && st().rt.app_idx >= 0 {
            st().apps.get(st().rt.app_idx as usize).map(|a| a.floor).unwrap_or(0)
        } else {
            0
        };
        if floor > 0 {
            freq::set_floor(perf, floor);
        } else {
            freq::release_floor(perf);
        }
    }
    tune::io_tune(st().c.io_tune != 0 && name != "off");
    tune::sync_bouncing_guard(name, &gm);
    tune::sync_game_opt_unlimit(name, &gm);
    st().rt.cur = name.to_string();
    st().rt.app_sig = current_app_sig();
    // ADPF 主调度协同：off / sleep / 非 adpf 游戏档立即释放全部 per-task 投票，避免与风驰冲突
    if name == "off" || name == "sleep" || (game && gm != "adpf") || st().c.adpf_enable == 0 {
        crate::adpf::restore_all();
    } else {
        crate::adpf::tick(Instant::now());
    }
    // 核心分配双引擎协同：off / sleep / 关闭态立即释放全部租约并归还 cpuset
    if name == "off" || name == "sleep" || st().c.core_alloc == 0 {
        crate::corealloc::restore_all();
    } else {
        crate::corealloc::tick(Instant::now());
    }
    // 强制重算上限（自定义应用之间切换或规则修改时百分比可能不同）
    st().rt.cap_pct = (-1, -1);
    update_caps(Instant::now());
}

/// 根据场景 + 交互状态计算并写入上限（只在值变化时写）
pub fn update_caps(now: Instant) {
    let name = st().rt.cur.clone();
    if name.is_empty() || name == "off" || name == "sched_off" || st().rt.sched_paused {
        return;
    }
    let sp = spec(&name);
    let boosting = st().rt.burst_until.map(|t| now < t).unwrap_or(false);
    let lift = (boosting || st().rt.interactive || crate::adpf::needs_cap_lift()) && name != "custom";
    let (pp, pr) = if lift { (sp.idle.0.max(sp.touch.0), sp.idle.1.max(sp.touch.1)) } else { sp.idle };
    if st().rt.cap_pct == (pp, pr) && st().req_max.iter().any(|&v| v > 0) == (pp < 100 || pr < 100) {
        return;
    }
    freq::set_cap(st().idx_perf, pp);
    if st().idx_prime != st().idx_perf {
        freq::set_cap(st().idx_prime, pr);
    }
    st().rt.cap_pct = (pp, pr);
    logv(&format!("caps: {} perf={}% prime={}%{}", name, pp, pr, if lift { "（交互放开）" } else { "" }));
}

/// 仅还原调度相关改动（CPU 上限/地板、ADPF 线程 uclamp、cgroup、boost、hmbird、I/O），
/// 不中断当前正在进行的充电闭环或过压/高温充电保护；并保持调度暂停直至用户恢复启用或切换场景。
pub fn restore_sched_only() {
    crate::adpf::restore_all();
    crate::corealloc::restore_all();
    crate::props::restore_all();
    tune::uclamp_restore();
    tune::boost_restore();
    hmbird::restore();
    freq::release_all();
    tune::io_tune(false);
    tune::oplus_synergy_restore_all();
    st().rt.sched_paused = true;
    st().rt.cur = "sched_off".into();
    st().rt.reason = "restore-sched".into();
    st().rt.interactive = false;
    st().rt.touch_down = false;
    st().rt.burst_until = None;
    st().rt.cap_pct = (100, 100);
    logmsg("restore-sched: 已还原全部调度与频率修改并暂停调度（保留当前充电会话）");
}

/// 完整还原（停用、退出、restore 命令）
pub fn restore_all() {
    st().rt.sched_paused = false;
    crate::adpf::restore_all();
    crate::corealloc::restore_all();
    crate::props::restore_all();
    tune::uclamp_restore();
    tune::boost_restore();
    hmbird::restore();
    freq::release_all();
    tune::io_tune(false);
    tune::oplus_synergy_restore_all();
    crate::cvchg::cvchg_restore_all();
    charge::charge_restore();
    let left = if crate::cvchg::is_failsafe_guard_active() {
        crate::journal::restore_where(|p| !p.contains("/CHG_DISABLE/"))
    } else {
        crate::journal::restore_all()
    };
    if left > 0 {
        logv(&format!("restore: 额外还原 {} 项", left));
    }
    st().rt.cap_pct = (100, 100);
    logmsg("restore: 已还原模块的全部修改");
}

// ------------------------------------------------------------ 事件处理 ----
pub fn on_touch(now: Instant, down: Option<bool>) {
    if st().c.enable == 0 || st().c.touch_aware == 0 || st().rt.sched_paused {
        return;
    }
    st().rt.touch_last = Some(now);
    if let Some(d) = down {
        st().rt.touch_down = d;
    }
    if !st().rt.interactive && down != Some(false) {
        st().rt.interactive = true;
        update_caps(now);
    }
    if down != Some(false) {
        crate::adpf::on_touch(now);
    }
}

pub fn on_power_key(now: Instant) {
    // 电源键切换亮灭屏：在随后几百毫秒内加密复查屏幕状态
    for ms in [80u64, 300, 800, 2000] {
        st().rt.screen_recheck.push(now + Duration::from_millis(ms));
    }
}

/// 交互窗口到期检查；返回下一次需要醒来的时间
pub fn interactive_deadline(now: Instant) -> Option<Instant> {
    if !st().rt.interactive {
        return None;
    }
    let hold = Duration::from_millis(st().c.touch_hold_ms.max(300) as u64);
    let last = st().rt.touch_last.unwrap_or(now);
    // 漏掉抬手事件时的保险：10 秒没有任何触摸事件就视为已抬手
    if st().rt.touch_down && now.duration_since(last) < Duration::from_secs(10) {
        return Some(last + Duration::from_secs(10));
    }
    let end = last + hold;
    if now >= end {
        st().rt.interactive = false;
        st().rt.touch_down = false;
        update_caps(now);
        None
    } else {
        Some(end)
    }
}

pub fn burst_deadline(now: Instant) -> Option<Instant> {
    match st().rt.burst_until {
        Some(t) if now >= t => {
            st().rt.burst_until = None;
            update_caps(now);
            None
        }
        other => other,
    }
}

/// 处理交互窗口与启动窗口的到期，返回下一个需要醒来的时间
pub fn timers(now: Instant) -> Option<Instant> {
    let a = interactive_deadline(now);
    let b = burst_deadline(now);
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

/// 场景求值。force=true 时跳过迟滞（命令触发）。返回下次需要重新求值的时间（迟滞到期）
pub fn evaluate(now: Instant, force: bool) -> Option<Instant> {
    if st().c.enable == 0 {
        if st().rt.cur != "off" {
            restore_all();
            st().rt.cur = "off".into();
        }
        return None;
    }
    if st().rt.sched_paused {
        if st().rt.cur != "sched_off" {
            restore_sched_only();
        }
        return None;
    }
    let scr = screen_on();
    if scr != st().rt.screen {
        st().rt.screen = scr;
        st().rt.screen_since = Some(now);
        if !scr {
            st().rt.last_fg.clear(); // 亮屏回到同一应用也算一次切换 → 解锁动画有启动窗口
            st().rt.interactive = false;
            st().rt.touch_down = false;
            st().rt.burst_until = None;
            crate::adpf::restore_all();
            crate::corealloc::restore_all();
            tune::oplus_synergy_restore_all();
            update_caps(now);
        } else {
            st().rt.cfg_changed = true;
        }
    }
    let (want, fgp) = decide(scr);
    let mut app_switched = false;
    if scr && !fgp.is_empty() && fgp != st().rt.last_fg {
        logv(&format!("app: {} -> {}", if st().rt.last_fg.is_empty() { "-" } else { st().rt.last_fg.as_str() }, fgp));
        st().rt.last_fg = fgp.clone();
        app_switched = true;
        if st().c.launch_boost != 0 {
            st().rt.burst_until = Some(now + Duration::from_millis(st().c.boost_ms as u64));
            update_caps(now);
        }
    }
    let cur = st().rt.cur.clone();
    if want != st().rt.cand {
        st().rt.cand = want.clone();
        st().rt.cand_since = Some(now);
    }
    let mut next = None;
    let mut applied_profile = false;
    if want != cur {
        let need = Duration::from_millis(if force { 0 } else { hysteresis_ms(&cur, &want) });
        let since = st().rt.cand_since.unwrap_or(now);
        if now.duration_since(since) >= need {
            apply_profile(&want);
            applied_profile = true;
            st().rt.reason = format!("{} -> {}", if cur.is_empty() { "-" } else { cur.as_str() }, want);
            logmsg(&format!(
                "switch: {} (fg={}, perf={} prime={})",
                st().rt.reason,
                if fgp.is_empty() { "-" } else { fgp.as_str() },
                freq::cap_khz(st().idx_perf),
                freq::cap_khz(st().idx_prime)
            ));
        } else {
            next = Some(since + need);
        }
    } else if st().rt.cfg_changed || force || (cur == "custom" && current_app_sig() != st().rt.app_sig) {
        // 配置变化，或自定义应用切换/规则被编辑：场景名没变但参数变了
        apply_profile(&cur);
        applied_profile = true;
    }
    if app_switched {
        // 在 apply_profile 完成后触发 ADPF 首帧票与核心分配切入（含 0s/1.5s/5s 晚改名增量补扫）
        let tpid = fg::top_pid();
        crate::adpf::on_app_switch(now, tpid, st().c.launch_boost != 0);
        crate::corealloc::on_app_switch(now, tpid, &fgp);
        crate::corealloc::tick(now);
    } else if applied_profile {
        // apply_profile 内部已调用 adpf::tick 与 corealloc::tick
    }
    st().rt.cfg_changed = false;
    // 遵循单应用白名单 AppRule.threads 覆盖，并在 custom 或 game(aggressive) 场景生效
    let app_threads = if st().rt.app_idx >= 0 {
        st().apps.get(st().rt.app_idx as usize).map(|r| r.threads)
    } else {
        None
    };
    let app_threads_allow = app_threads.map(|t| t != 0).unwrap_or(true);
    let want_threads = app_threads_allow
        && st().c.thread_opt != 0
        && ((st().rt.cur == "game" && st().c.game_mode == "aggressive")
            || (st().rt.cur == "custom" && app_threads.map(|t| t > 0).unwrap_or(false)));
    if want_threads {
        let pkg = st().rt.last_fg.clone();
        let pid = hmbird::find_pid(&pkg);
        if pid > 0 {
            hmbird::apply_threads(pid, &pkg);
        }
    }
    next
}
