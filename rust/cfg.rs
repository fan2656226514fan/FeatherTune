// ============================================================================
//  cfg.rs —— config.ini / apps.conf / labels.conf / games.conf / rules.conf
//            解析、校验与写回（mtime 变化才重新解析）
// ============================================================================
use std::fs;

use crate::state::{st, AppRule, Cfg, Label, Rule, MAX_APPS, MAX_GAMES, MAX_LABELS, MAX_RULES};
use crate::util::*;

/// 可写配置键与取值校验。WebUI / HTTP / CLI 的 `set` 只能改这里列出的键。
enum Kind {
    Bool,
    Int(i64, i64),
    Enum(&'static [&'static str]),
    Csv(usize, i64, i64), // 逗号分隔的 n 个整数
    Curve,
}

const KEYS: &[(&str, Kind)] = &[
    ("enable", Kind::Bool),
    ("mode", Kind::Enum(&["auto", "daily", "battery", "game", "perf", "sleep"])),
    ("intensity", Kind::Int(0, 100)),
    ("auto_game", Kind::Bool),
    ("screen_off_saver", Kind::Bool),
    ("touch_aware", Kind::Bool),
    ("touch_hold_ms", Kind::Int(300, 10000)),
    ("launch_boost", Kind::Bool),
    ("boost_ms", Kind::Int(500, 10000)),
    ("kill_boost", Kind::Bool),
    ("thread_opt", Kind::Bool),
    ("game_mode", Kind::Enum(&["official", "adpf", "light", "aggressive"])),
    ("game_min_pct", Kind::Int(0, 90)),
    ("hmbird_tune", Kind::Bool),
    ("hmbird_coeff", Kind::Csv(2, 8, 4096)),
    ("hmbird_high_ratio", Kind::Csv(2, 1, 100)),
    ("hmbird_heavy", Kind::Csv(3, 0, 4096)),
    ("hmbird_frame_per_sec", Kind::Int(-1, 240)),
    ("io_tune", Kind::Bool),
    ("log_level", Kind::Int(0, 2)),
    ("daemon_pin", Kind::Bool),
    ("charge_ctrl", Kind::Bool),
    ("charge_knee_soc", Kind::Int(0, 100)),
    ("charge_temp_wall", Kind::Int(35, 55)),
    ("charge_resume_temp", Kind::Int(30, 50)),
    ("charge_curve", Kind::Curve),
    ("battery_cells", Kind::Int(0, 4)),
    ("cvchg_enable", Kind::Bool),
    ("cvchg_thermal_target", Kind::Int(350, 490)),
    ("cvchg_max_temp", Kind::Int(400, 500)),
    ("cvchg_resume_temp", Kind::Int(350, 490)),
    ("cvchg_setpoint", Kind::Int(0, 4580)),
    ("cvchg_pps_setpoint", Kind::Int(0, 4580)),
    ("cvchg_cap_max", Kind::Int(0, 13700)),
    ("cvchg_pps_cap_max", Kind::Int(500, 5000)),
    ("cvchg_derate_floor", Kind::Int(300, 2000)),
    ("cvchg_kmod_enable", Kind::Bool),
    ("cvchg_ladder_hook", Kind::Bool),
    ("cvchg_full_hook", Kind::Bool),
    ("cvchg_warm_hook", Kind::Bool),
    ("cvchg_pdo_hook", Kind::Bool),
    ("cvchg_timer_reset", Kind::Bool),
    ("cvchg_peak_boost", Kind::Bool),
    ("cvchg_ufcs_enable", Kind::Bool),
    ("cvchg_vooc_enable", Kind::Bool),
    ("cvchg_pps_enable", Kind::Bool),
    ("cvchg_bypass_buck", Kind::Bool),
    ("cvchg_shell_inject", Kind::Bool),
    ("cvchg_shell_val", Kind::Int(350, 450)),
    ("adpf_enable", Kind::Bool),
    ("adpf_target_fps", Kind::Int(0, 240)),
    ("adpf_uclamp_min_max", Kind::Int(128, 1024)),
    ("adpf_worker_max", Kind::Int(180, 1024)),
    ("adpf_boost_load_up", Kind::Int(0, 1024)),
    ("adpf_boost_launch", Kind::Int(0, 1024)),
    ("adpf_sf_enable", Kind::Bool),
    ("adpf_thermal_headroom", Kind::Bool),
    ("prop_sf_adpf", Kind::Bool),
    ("prop_hwui_hint", Kind::Bool),
    ("prop_adreno_no_aff", Kind::Bool),
    ("core_alloc", Kind::Bool),
    ("core_alloc_cpuset", Kind::Bool),
    ("core_alloc_game_yield", Kind::Bool),
    ("core_alloc_skip_self", Kind::Bool),
    ("bouncing_guard", Kind::Bool),
    ("game_opt_unlimit", Kind::Bool),
];

fn int_ok(v: &str, lo: i64, hi: i64) -> bool {
    match v.parse::<i64>() {
        Ok(n) => n >= lo && n <= hi,
        Err(_) => false,
    }
}

/// 校验 key=value；返回 Err(原因)
pub fn validate(key: &str, val: &str) -> Result<(), &'static str> {
    let kind = KEYS.iter().find(|(k, _)| *k == key).map(|(_, k)| k).ok_or("unknown_key")?;
    if val.is_empty() || val.len() > 128 || val.contains(['\n', '\r', '#', '=']) {
        return Err("bad_value");
    }
    let ok = match kind {
        Kind::Bool => val == "0" || val == "1",
        Kind::Int(lo, hi) => {
            if key == "adpf_target_fps" {
                int_ok(val, 0, 0) || int_ok(val, 30, 240)
            } else if key == "cvchg_setpoint" {
                int_ok(val, 0, 0) || int_ok(val, 4300, 4580)
            } else if key == "cvchg_pps_setpoint" {
                int_ok(val, 0, 0) || int_ok(val, 4200, 4580)
            } else if key == "cvchg_cap_max" {
                int_ok(val, 0, 0) || int_ok(val, 500, 13700)
            } else {
                int_ok(val, *lo, *hi)
            }
        }
        Kind::Enum(list) => list.contains(&val),
        Kind::Csv(n, lo, hi) => {
            let parts: Vec<&str> = val.split(',').collect();
            parts.len() == *n && parts.iter().all(|p| int_ok(p.trim(), *lo, *hi))
        }
        Kind::Curve => {
            let mut prev = i64::MIN;
            let mut count = 0usize;
            val.split(',').all(|t| match t.split_once(':') {
                Some((a, b)) => {
                    if let (Ok(ta), Ok(pb)) = (a.trim().parse::<i64>(), b.trim().parse::<i64>()) {
                        let valid = (0..=90).contains(&ta) && (20..=100).contains(&pb) && ta > prev;
                        prev = ta;
                        count += 1;
                        valid
                    } else {
                        false
                    }
                }
                None => false,
            }) && count > 0
        }
    };
    if ok {
        Ok(())
    } else {
        Err("bad_value")
    }
}

fn clamp_cfg(c: &mut Cfg) {
    c.intensity = c.intensity.clamp(0, 100);
    c.touch_hold_ms = c.touch_hold_ms.clamp(300, 10000);
    c.boost_ms = c.boost_ms.clamp(500, 10000);
    c.game_min_pct = c.game_min_pct.clamp(0, 90);
    c.log_level = c.log_level.clamp(0, 2);
    c.hmbird_frame = c.hmbird_frame.clamp(-1, 240);
    c.charge_knee_soc = c.charge_knee_soc.clamp(0, 100);
    c.charge_temp_wall = c.charge_temp_wall.clamp(35, 55);
    c.charge_resume_temp = c.charge_resume_temp.clamp(30, (c.charge_temp_wall - 1).clamp(30, 50));
    c.battery_cells = c.battery_cells.clamp(0, 4);
    c.cvchg_enable = if c.cvchg_enable != 0 { 1 } else { 0 };
    c.cvchg_thermal_target = c.cvchg_thermal_target.clamp(350, 490);
    c.cvchg_max_temp = c.cvchg_max_temp.clamp(400, 500);
    c.cvchg_resume_temp = c.cvchg_resume_temp.clamp(350, (c.cvchg_max_temp - 10).max(350));
    if c.cvchg_setpoint != 0 {
        c.cvchg_setpoint = c.cvchg_setpoint.clamp(4300, 4580);
    }
    if c.cvchg_pps_setpoint != 0 {
        c.cvchg_pps_setpoint = c.cvchg_pps_setpoint.clamp(4200, 4580);
    }
    if c.cvchg_cap_max != 0 {
        c.cvchg_cap_max = c.cvchg_cap_max.clamp(500, 13700);
    }
    c.cvchg_pps_cap_max = c.cvchg_pps_cap_max.clamp(500, 5000);
    c.cvchg_derate_floor = c.cvchg_derate_floor.clamp(300, 2000);
    c.cvchg_kmod_enable = if c.cvchg_kmod_enable != 0 { 1 } else { 0 };
    c.cvchg_ladder_hook = if c.cvchg_ladder_hook != 0 { 1 } else { 0 };
    c.cvchg_full_hook = if c.cvchg_full_hook != 0 { 1 } else { 0 };
    c.cvchg_warm_hook = if c.cvchg_warm_hook != 0 { 1 } else { 0 };
    c.cvchg_pdo_hook = if c.cvchg_pdo_hook != 0 { 1 } else { 0 };
    c.cvchg_timer_reset = if c.cvchg_timer_reset != 0 { 1 } else { 0 };
    c.cvchg_peak_boost = if c.cvchg_peak_boost != 0 { 1 } else { 0 };
    c.cvchg_ufcs_enable = if c.cvchg_ufcs_enable != 0 { 1 } else { 0 };
    c.cvchg_vooc_enable = if c.cvchg_vooc_enable != 0 { 1 } else { 0 };
    c.cvchg_pps_enable = if c.cvchg_pps_enable != 0 { 1 } else { 0 };
    if c.cvchg_ufcs_enable == 0 && c.cvchg_vooc_enable == 0 && c.cvchg_pps_enable == 0 {
        c.cvchg_pps_enable = 1;
    }
    c.cvchg_bypass_buck = if c.cvchg_bypass_buck != 0 { 1 } else { 0 };
    c.cvchg_shell_inject = if c.cvchg_shell_inject != 0 { 1 } else { 0 };
    c.cvchg_shell_val = c.cvchg_shell_val.clamp(350, 450);
    c.adpf_enable = if c.adpf_enable != 0 { 1 } else { 0 };
    c.adpf_target_fps = if c.adpf_target_fps <= 0 { 0 } else { c.adpf_target_fps.clamp(30, 240) };
    c.adpf_uclamp_min_max = c.adpf_uclamp_min_max.clamp(128, 1024);
    c.adpf_worker_max = c.adpf_worker_max.clamp(180, 1024);
    c.adpf_boost_load_up = c.adpf_boost_load_up.clamp(0, 1024);
    c.adpf_boost_launch = c.adpf_boost_launch.clamp(0, 1024);
    c.adpf_sf_enable = if c.adpf_sf_enable != 0 { 1 } else { 0 };
    c.adpf_thermal_headroom = if c.adpf_thermal_headroom != 0 { 1 } else { 0 };
    c.prop_sf_adpf = if c.prop_sf_adpf != 0 { 1 } else { 0 };
    c.prop_hwui_hint = if c.prop_hwui_hint != 0 { 1 } else { 0 };
    c.prop_adreno_no_aff = if c.prop_adreno_no_aff != 0 { 1 } else { 0 };
    c.core_alloc = if c.core_alloc != 0 { 1 } else { 0 };
    c.core_alloc_cpuset = if c.core_alloc_cpuset != 0 { 1 } else { 0 };
    c.core_alloc_game_yield = if c.core_alloc_game_yield != 0 { 1 } else { 0 };
    c.core_alloc_skip_self = if c.core_alloc_skip_self != 0 { 1 } else { 0 };
    c.bouncing_guard = if c.bouncing_guard != 0 { 1 } else { 0 };
    c.game_opt_unlimit = if c.game_opt_unlimit != 0 { 1 } else { 0 };
    if !["auto", "daily", "battery", "game", "perf", "sleep"].contains(&c.mode.as_str()) {
        c.mode = "auto".into();
    }
    if !["official", "adpf", "light", "aggressive"].contains(&c.game_mode.as_str()) {
        c.game_mode = "official".into();
    }
}

/// 读 config.ini；文件未变化返回 false
pub fn cfg_load() -> bool {
    let pconf = st().p.conf.clone();
    let mt = Some(mtime(&pconf));
    if st().conf_mtime == mt {
        return false;
    }
    let was_loaded = st().conf_mtime.is_some();
    st().conf_mtime = mt;
    let mut c = Cfg::default();
    let mut legacy: Vec<String> = Vec::new();
    if let Ok(text) = fs::read_to_string(&pconf) {
        for line in text.lines() {
            let s = line.trim();
            if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
                continue;
            }
            let Some((k, v)) = s.split_once('=') else { continue };
            let key = k.trim();
            let v = v.split('#').next().unwrap_or("").trim();
            let b = |d: i32| atoi_safe(v, d);
            match key {
                "enable" => c.enable = b(1),
                "mode" => c.mode = v.to_string(),
                "intensity" => c.intensity = b(50),
                "auto_game" => c.auto_game = b(1),
                "screen_off_saver" => c.screen_off_saver = b(1),
                "touch_aware" => c.touch_aware = b(1),
                "touch_hold_ms" => c.touch_hold_ms = b(1500),
                "launch_boost" => c.launch_boost = b(1),
                "boost_ms" => c.boost_ms = b(3000),
                "kill_boost" => c.kill_boost = b(0),
                "thread_opt" => c.thread_opt = b(1),
                "game_mode" => c.game_mode = v.to_string(),
                "game_min_pct" => c.game_min_pct = b(42),
                "hmbird_tune" => c.hmbird_tune = b(0),
                "hmbird_coeff" => c.hm_coeff = v.to_string(),
                "hmbird_high_ratio" => c.hm_high = v.to_string(),
                "hmbird_heavy" => c.hm_heavy = v.to_string(),
                "hmbird_frame_per_sec" => c.hmbird_frame = b(0),
                "io_tune" => c.io_tune = b(0),
                "log_level" => c.log_level = b(1),
                "daemon_pin" => c.daemon_pin = b(1),
                "charge_ctrl" => c.charge_ctrl = b(0),
                "charge_knee_soc" => c.charge_knee_soc = b(67),
                "charge_temp_wall" => c.charge_temp_wall = b(50),
                "charge_resume_temp" => c.charge_resume_temp = b(45),
                "charge_curve" => c.chg_curve = v.to_string(),
                "battery_cells" => c.battery_cells = b(0),
                "cvchg_enable" => c.cvchg_enable = b(0),
                "cvchg_thermal_target" => c.cvchg_thermal_target = b(450),
                "cvchg_max_temp" => c.cvchg_max_temp = b(500),
                "cvchg_resume_temp" => c.cvchg_resume_temp = b(480),
                "cvchg_setpoint" => c.cvchg_setpoint = b(0),
                "cvchg_pps_setpoint" => c.cvchg_pps_setpoint = b(0),
                "cvchg_cap_max" => c.cvchg_cap_max = b(0),
                "cvchg_pps_cap_max" => c.cvchg_pps_cap_max = b(5000),
                "cvchg_derate_floor" => c.cvchg_derate_floor = b(910),
                "cvchg_kmod_enable" => c.cvchg_kmod_enable = b(1),
                "cvchg_ladder_hook" => c.cvchg_ladder_hook = b(1),
                "cvchg_full_hook" => c.cvchg_full_hook = b(0),
                "cvchg_warm_hook" => c.cvchg_warm_hook = b(1),
                "cvchg_pdo_hook" => c.cvchg_pdo_hook = b(1),
                "cvchg_timer_reset" => c.cvchg_timer_reset = b(1),
                "cvchg_peak_boost" => c.cvchg_peak_boost = b(0),
                "cvchg_ufcs_enable" => c.cvchg_ufcs_enable = b(1),
                "cvchg_vooc_enable" => c.cvchg_vooc_enable = b(1),
                "cvchg_pps_enable" => c.cvchg_pps_enable = b(1),
                "cvchg_bypass_buck" => c.cvchg_bypass_buck = b(0),
                "cvchg_shell_inject" => c.cvchg_shell_inject = b(0),
                "cvchg_shell_val" => c.cvchg_shell_val = b(360),
                "adpf_enable" => c.adpf_enable = b(1),
                "adpf_target_fps" => c.adpf_target_fps = b(0),
                "adpf_uclamp_min_max" => c.adpf_uclamp_min_max = b(640),
                "adpf_worker_max" => c.adpf_worker_max = b(512),
                "adpf_boost_load_up" => c.adpf_boost_load_up = b(320),
                "adpf_boost_launch" => c.adpf_boost_launch = b(512),
                "adpf_sf_enable" => c.adpf_sf_enable = b(1),
                "adpf_thermal_headroom" => c.adpf_thermal_headroom = b(1),
                "prop_sf_adpf" => c.prop_sf_adpf = b(0),
                "prop_hwui_hint" => c.prop_hwui_hint = b(0),
                "prop_adreno_no_aff" => c.prop_adreno_no_aff = b(0),
                "core_alloc" => c.core_alloc = b(0),
                "core_alloc_cpuset" => c.core_alloc_cpuset = b(1),
                "core_alloc_game_yield" => c.core_alloc_game_yield = b(1),
                "core_alloc_skip_self" => c.core_alloc_skip_self = b(0),
                "bouncing_guard" => c.bouncing_guard = b(0),
                "game_opt_unlimit" => c.game_opt_unlimit = b(0),
                // v1.x 已移除的功能：温度伪装（安全风险）、游戏 cpuset（风驰下无效）、GPU 空操作
                "accel_ctrl" | "accel_tbat" | "accel_stop_temp" | "accel_resume_temp" | "accel_gentle"
                | "accel_gauge" | "game_bg_cpus" | "gpu_tune"
                    if v != "0" =>
                {
                    legacy.push(key.to_string());
                }
                _ => {}
            }
        }
    }
    clamp_cfg(&mut c);
    // 曲线只保留升序、合法的点（v1.2.6 的 ",43:0" 尾巴会被丢弃）
    let mut out = String::new();
    let mut last_t = i64::MIN;
    for tok in c.chg_curve.split(',') {
        if let Some((a, b)) = tok.split_once(':') {
            if let (Ok(t), Ok(p)) = (a.trim().parse::<i64>(), b.trim().parse::<i64>()) {
                if t >= last_t && t <= 90 && (20..=100).contains(&p) {
                    last_t = t;
                    if !out.is_empty() {
                        out.push(',');
                    }
                    out.push_str(&format!("{}:{}", t, p));
                }
            }
        }
    }
    c.chg_curve = if out.is_empty() { Cfg::default().chg_curve } else { out };
    st().c = c;
    if was_loaded && st().daemon {
        st().rt.cfg_changed = true;
    }
    if !legacy.is_empty() && st().daemon {
        logmsg(&format!("cfg: 以下旧版功能已在 v2.0 移除并忽略：{}", legacy.join(",")));
    }
    true
}

/// 写一项配置（先校验），原子替换文件
pub fn cfg_set(key: &str, val: &str) -> Result<(), &'static str> {
    validate(key, val)?;
    let pconf = st().p.conf.clone();
    let old = fs::read_to_string(&pconf).unwrap_or_default();
    let mut out = String::new();
    let mut done = false;
    for line in old.lines() {
        let s = line.trim_start();
        let matched = !s.starts_with('#')
            && !s.starts_with(';')
            && s.split_once('=').map(|(k, _)| k.trim() == key).unwrap_or(false);
        if matched {
            if !done {
                out.push_str(&format!("{}={}\n", key, val));
                done = true;
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        out.push_str(&format!("{}={}\n", key, val));
    }
    if !write_atomic(&pconf, out.as_bytes(), true) {
        return Err("write");
    }
    st().conf_mtime = Some((-1, -1));
    cfg_load();
    Ok(())
}

// ------------------------------------------------------------------- apps ----
pub const APP_MODES: [&str; 7] = ["custom", "daily", "battery", "game", "perf", "sleep", "follow"];

pub fn apps_load() -> bool {
    let papps = st().p.apps.clone();
    let mt = Some(mtime(&papps));
    if st().apps_mtime == mt {
        return false;
    }
    let was_loaded = st().apps_mtime.is_some();
    st().apps_mtime = mt;
    st().apps.clear();
    let text = fs::read_to_string(&papps).unwrap_or_default();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 2 || f[1] == "follow" || !pkg_ok(f[0]) || !APP_MODES.contains(&f[1]) {
            continue;
        }
        if st().apps.len() >= MAX_APPS {
            break;
        }
        let num = |i: usize, d: i32| f.get(i).map(|s| atoi_safe(s, d)).unwrap_or(d);
        st().apps.push(AppRule {
            pkg: f[0].to_string(),
            mode: f[1].to_string(),
            perf: num(2, 100).clamp(20, 100),
            prime: num(3, 100).clamp(20, 100),
            floor: num(4, 0).clamp(0, 95),
            threads: num(5, 1),
        });
    }
    if was_loaded && st().daemon {
        st().rt.cfg_changed = true;
    }
    true
}

pub fn app_find(pkg: &str) -> isize {
    if pkg.is_empty() {
        return -1;
    }
    st().apps.iter().position(|a| a.pkg == pkg).map(|i| i as isize).unwrap_or(-1)
}

// ----------------------------------------------------------------- labels ----
pub fn labels_load() -> bool {
    let pl = st().p.labels.clone();
    let mt = Some(mtime(&pl));
    if st().labels_mtime == mt {
        return false;
    }
    st().labels_mtime = mt;
    st().labels.clear();
    let text = fs::read_to_string(&pl).unwrap_or_default();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        if st().labels.len() >= MAX_LABELS {
            break;
        }
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            if pkg_ok(k) && !v.is_empty() {
                st().labels.push(Label { pkg: k.to_string(), name: v.to_string() });
            }
        }
    }
    true
}

pub fn label_of(pkg: &str) -> Option<String> {
    st().labels.iter().find(|l| l.pkg == pkg).map(|l| l.name.clone())
}

// ------------------------------------------------------------------ games ----
pub fn games_load() -> bool {
    let pg = st().p.games.clone();
    let mt = Some(mtime(&pg));
    if st().games_mtime == mt {
        return false;
    }
    let was_loaded = st().games_mtime.is_some();
    st().games_mtime = mt;
    st().games.clear();
    let text = fs::read_to_string(&pg).unwrap_or_default();
    for line in text.lines() {
        let s = line.split('#').next().unwrap_or("").trim();
        if pkg_ok(s) && st().games.len() < MAX_GAMES && !st().games.iter().any(|g| g == s) {
            st().games.push(s.to_string());
        }
    }
    if was_loaded && st().daemon {
        st().rt.cfg_changed = true;
    }
    true
}

pub fn is_game(pkg: &str) -> bool {
    !pkg.is_empty() && st().games.iter().any(|g| g == pkg)
}

// ------------------------------------------------------------------ rules ----
pub fn rules_load() -> bool {
    let pr = st().p.rules.clone();
    let mt = Some(mtime(&pr));
    if st().rules_mtime == mt {
        return false;
    }
    let was_loaded = st().rules_mtime.is_some();
    st().rules_mtime = mt;
    st().rules.clear();
    let text = fs::read_to_string(&pr).unwrap_or_default();
    for line in text.lines() {
        if st().rules.len() >= MAX_RULES {
            break;
        }
        let s = line.split('#').next().unwrap_or("").trim();
        if s.is_empty() {
            continue;
        }
        // 第一个字段是包名或 *，最后一个字段是目标，中间整段是正则（可含空格）
        let Some(last) = s.rfind([' ', '\t']) else { continue };
        let tgt = s[last + 1..].trim();
        let head = s[..last].trim_end();
        let Some(sp) = head.find([' ', '\t']) else { continue };
        let pkg = head[..sp].to_string();
        let pat = head[sp..].trim().to_string();
        if pat.is_empty() || tgt.is_empty() || (pkg != "*" && !pkg_ok(&pkg)) {
            continue;
        }
        if !crate::hmbird::target_valid(tgt) {
            logmsg(&format!("rules: 跳过未知目标 '{}'", tgt));
            continue;
        }
        let re = Regex::new(&pat);
        if !re.valid {
            logmsg(&format!("rules: 正则无效，跳过 '{}'", pat));
            continue;
        }
        st().rules.push(Rule { pkg, pat, target: tgt.to_string(), re });
    }
    if was_loaded && st().daemon {
        st().rt.cfg_changed = true;
    }
    true
}

// ------------------------------------------------------------- build.prop ----
/// 机型/系统信息：先扫 build.prop，缺的再 getprop 补齐（只在启动时做一次）
pub fn read_buildprops() {
    fn set_prop(k: &str, v: &str) {
        let v = v.trim();
        if v.is_empty() || v.len() > 96 {
            return;
        }
        let s = st();
        match k {
            "ro.product.marketname" if s.market.is_empty() => s.market = v.to_string(),
            "ro.product.model" if s.model.is_empty() => s.model = v.to_string(),
            "ro.product.device" if s.device.is_empty() => s.device = v.to_string(),
            "ro.board.platform" if s.platform.is_empty() => s.platform = v.to_string(),
            "ro.build.version.release" if s.android.is_empty() => s.android = v.to_string(),
            _ => {}
        }
    }
    for f in [
        "/my_product/build.prop",
        "/system/build.prop",
        "/vendor/build.prop",
        "/odm/etc/build.prop",
        "/product/build.prop",
        "/system_ext/build.prop",
    ] {
        let Ok(text) = fs::read_to_string(f) else { continue };
        for line in text.lines() {
            let s = line.trim();
            if s.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = s.split_once('=') {
                set_prop(k.trim(), v);
            }
        }
    }
    if !exists("/system/bin/getprop") {
        return;
    }
    for k in ["ro.product.marketname", "ro.product.model", "ro.product.device", "ro.board.platform", "ro.build.version.release"] {
        let need = match k {
            "ro.product.marketname" => st().market.is_empty(),
            "ro.product.model" => st().model.is_empty(),
            "ro.product.device" => st().device.is_empty(),
            "ro.board.platform" => st().platform.is_empty(),
            _ => st().android.is_empty(),
        };
        if need {
            if let Some(v) = run_first_line(&["getprop", k], 2000) {
                set_prop(k, &v);
            }
        }
    }
}
