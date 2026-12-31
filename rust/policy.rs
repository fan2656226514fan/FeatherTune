// ============================================================================
//  policy.rs —— 场景判定、事件响应与非限频协同（v6.0 零硬限频 + 极简架构）
//
//  职责：
//    * 识别亮熄屏、前台应用、游戏/相机、低电量与触控/启动瞬态窗口；
//    * 仅维护温和的 cgroup uclamp.max（严禁写入 scaling_max_freq / scaling_min_freq）；
//    * 实时驱动三核心子系统：中枢 hub.rs -> sched_ext (scx_feather) -> Scene 风格核心分配。
// ============================================================================
use std::time::{Duration, Instant};

use crate::cfg::*;
use crate::state::st;
use crate::util::*;
use crate::{fg, hub, tune};

pub struct Spec {
    /// (background, system-background, foreground, top-app)；None = 交还系统
    pub uc: Option<(i32, i32, i32, i32)>,
}

pub fn spec(name: &str) -> Spec {
    match name {
        "daily" => Spec { uc: Some((30, 40, 60, 100)) },
        "battery" => Spec { uc: Some((20, 30, 45, 85)) },
        "sleep" => Spec { uc: Some((18, 25, 35, 100)) },
        "perf" => Spec { uc: Some((40, 50, 75, 100)) },
        "camera" => Spec { uc: Some((30, 40, 60, 100)) },
        "custom" => Spec { uc: Some((30, 40, 60, 100)) },
        _ => Spec { uc: None }, // game / off
    }
}

fn current_app_sig() -> Option<(String, String, i32, i32)> {
    let i = st().rt.app_idx;
    if i >= 0 {
        st().apps
            .get(i as usize)
            .map(|a| (a.pkg.clone(), a.mode.clone(), a.perf, a.prime))
    } else {
        None
    }
}

pub fn screen_on() -> bool {
    let b = st().p.bright.clone();
    if b.is_empty() {
        return true;
    }
    rdnum(&b) != 0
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

fn hysteresis_ms(cur: &str, want: &str) -> u64 {
    let instant = cur.is_empty() || cur == "off" || st().c.mode != "auto" || want == "game" || cur == "sleep";
    if instant {
        0
    } else if cur == "game" || want == "sleep" {
        3000
    } else {
        1000
    }
}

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
    st().rt.cur = name.to_string();
    st().rt.app_sig = current_app_sig();
    let now = Instant::now();
    // 1. 中枢重新计算动态软甜点决策（零硬限频）
    let hr = crate::scx::update_thermal_headroom(now, false);
    hub::evaluate(now, hr);
    // 2. sched_ext 主调度同步（game official / camera 自动让渡风驰）
    crate::scx::sync(now, false);
    // 3. Scene 风格 CPU 核心分配协同
    if name == "off" || name == "sleep" || st().c.core_alloc == 0 {
        crate::corealloc::restore_all();
    } else {
        crate::corealloc::tick(now);
    }
}

pub fn restore_all() {
    crate::scx::shutdown();
    crate::corealloc::restore_all();
    tune::uclamp_restore();
    let left = crate::journal::restore_all();
    if left > 0 {
        logv(&format!("restore: 额外还原 {} 项", left));
    }
    hub::reset_on_stop();
    st().rt.interactive = false;
    st().rt.touch_down = false;
    st().rt.burst_until = None;
    logmsg("restore: 已还原模块的全部修改");
}

pub fn on_touch(now: Instant, down: Option<bool>) {
    if st().c.enable == 0 || st().c.touch_aware == 0 {
        return;
    }
    st().rt.touch_last = Some(now);
    if let Some(d) = down {
        st().rt.touch_down = d;
    }
    if !st().rt.interactive && down != Some(false) {
        st().rt.interactive = true;
        let hr = crate::scx::update_thermal_headroom(now, false);
        hub::evaluate(now, hr);
        crate::scx::on_fast_event(now);
    }
}

pub fn on_power_key(now: Instant) {
    for ms in [80u64, 300, 800, 2000] {
        st().rt.screen_recheck.push(now + Duration::from_millis(ms));
    }
}

pub fn interactive_deadline(now: Instant) -> Option<Instant> {
    if !st().rt.interactive {
        return None;
    }
    let hold = Duration::from_millis(st().c.touch_hold_ms.max(300) as u64);
    let last = st().rt.touch_last.unwrap_or(now);
    if st().rt.touch_down && now.duration_since(last) < Duration::from_secs(10) {
        return Some(last + Duration::from_secs(10));
    }
    let end = last + hold;
    if now >= end {
        st().rt.interactive = false;
        st().rt.touch_down = false;
        let hr = crate::scx::update_thermal_headroom(now, false);
        hub::evaluate(now, hr);
        crate::scx::on_fast_event(now);
        None
    } else {
        Some(end)
    }
}

pub fn burst_deadline(now: Instant) -> Option<Instant> {
    match st().rt.burst_until {
        Some(t) if now >= t => {
            st().rt.burst_until = None;
            let hr = crate::scx::update_thermal_headroom(now, false);
            hub::evaluate(now, hr);
            crate::scx::on_fast_event(now);
            None
        }
        other => other,
    }
}

pub fn timers(now: Instant) -> Option<Instant> {
    let a = interactive_deadline(now);
    let b = burst_deadline(now);
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

pub fn evaluate(now: Instant, force: bool) -> Option<Instant> {
    if st().c.enable == 0 {
        if st().rt.cur != "off" {
            restore_all();
            st().rt.cur = "off".into();
        }
        return None;
    }
    let scr = screen_on();
    if scr != st().rt.screen {
        st().rt.screen = scr;
        st().rt.screen_since = Some(now);
        if !scr {
            st().rt.last_fg.clear();
            st().rt.interactive = false;
            st().rt.touch_down = false;
            st().rt.burst_until = None;
            crate::corealloc::restore_all();
            let hr = crate::scx::update_thermal_headroom(now, false);
            hub::evaluate(now, hr);
            crate::scx::on_fast_event(now);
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
            let hr = crate::scx::update_thermal_headroom(now, false);
            hub::evaluate(now, hr);
            crate::scx::on_fast_event(now);
        }
    }
    let cur = st().rt.cur.clone();
    if want != st().rt.cand {
        st().rt.cand = want.clone();
        st().rt.cand_since = Some(now);
    }
    let mut next = None;
    if want != cur {
        let need = Duration::from_millis(if force { 0 } else { hysteresis_ms(&cur, &want) });
        let since = st().rt.cand_since.unwrap_or(now);
        if now.duration_since(since) >= need {
            apply_profile(&want);
            st().rt.reason = format!("{} -> {}", if cur.is_empty() { "-" } else { cur.as_str() }, want);
            logmsg(&format!(
                "switch: {} (fg={}, tier={}, soft={}kHz/{}kHz)",
                st().rt.reason,
                if fgp.is_empty() { "-" } else { fgp.as_str() },
                st().hub.decision.tier.name(),
                hub::soft_target_khz(st().idx_perf),
                hub::soft_target_khz(st().idx_prime)
            ));
        } else {
            next = Some(since + need);
        }
    } else if st().rt.cfg_changed || force || (cur == "custom" && current_app_sig() != st().rt.app_sig) {
        apply_profile(&cur);
    }
    if app_switched {
        let tpid = fg::top_pid();
        crate::scx::on_fast_event(now);
        crate::corealloc::on_app_switch(now, tpid, &fgp);
        crate::corealloc::tick(now);
    }
    st().rt.cfg_changed = false;
    next
}
