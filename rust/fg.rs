// ============================================================================
//  fg.rs —— 前台应用识别
//
//  主路径：top-app cgroup 成员 + oom_score_adj。
//    * ActivityManager 把前台进程放进 top-app，并给真正的 TOP 进程 adj=0；
//      常驻的 systemui 等 adj 为负，绑定在前台的服务/输入法通常 >0。
//    * 成员签名不变时不做任何额外读取；成员变化由 inotify 唤醒（见 events.rs）。
//  兜底：只有 cgroup 完全识别不出包名时，才低频调用 dumpsys（游戏中禁用）。
//  旧版每 10 秒 dumpsys window 一次：它持有 WindowManager 全局锁，游戏中会造成
//  周期性卡顿，v2.0 删除。
// ============================================================================
use std::time::{Duration, Instant};

use crate::cfg::is_game;
use crate::state::st;
use crate::util::*;

const DUMPSYS_MIN_GAP: Duration = Duration::from_secs(60);

pub fn topapp_procs_path() -> String {
    format!("{}/top-app/cgroup.procs", st().p.cpuset)
}

pub fn is_system_pkg(pkg: &str) -> bool {
    const PRE: [&str; 9] = [
        "android",
        "com.android.",
        "com.oplus.",
        "com.coloros.",
        "com.oneplus.",
        "com.heytap.",
        "com.google.android.",
        "com.qualcomm.",
        "com.qti.",
    ];
    PRE.iter().any(|p| pkg == *p || pkg.starts_with(p))
}

/// 厂商为相机准备了专门的 hmbird 场景（hmbird_CameraScene），模块不对相机压频
pub fn is_camera_pkg(pkg: &str) -> bool {
    const CAM: [&str; 6] = [
        "com.oplus.camera",
        "com.oneplus.camera",
        "com.android.camera",
        "com.android.camera2",
        "com.google.android.GoogleCamera",
        "org.codeaurora.snapcam",
    ];
    CAM.contains(&pkg)
}

fn is_ime_pkg(pkg: &str) -> bool {
    (!st().fg.ime.is_empty() && pkg == st().fg.ime) || pkg.contains("inputmethod") || pkg.contains(".ime") || pkg.contains("sogou")
}

fn load_ime() {
    if st().fg.ime_loaded {
        return;
    }
    st().fg.ime_loaded = true;
    if let Some(line) = run_first_line(&["settings", "get", "secure", "default_input_method"], 3000) {
        let pkg = line.split('/').next().unwrap_or("").trim();
        if pkg_ok(pkg) {
            st().fg.ime = pkg.to_string();
        }
    }
}

fn cmdline_pkg(pid: i64) -> Option<String> {
    let b = std::fs::read(format!("{}/{}/cmdline", st().p.proc_, pid)).ok()?;
    let first = b.split(|&c| c == 0).next().unwrap_or(&[]);
    let s = String::from_utf8_lossy(first).trim().to_string();
    if s.contains(':') || s.contains('/') || !pkg_ok(&s) {
        return None; // 子进程（pkg:remote）、可执行文件路径、预初始化进程
    }
    Some(s)
}

fn hash_pids(pids: &[i64]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for p in pids {
        h ^= *p as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 读 top-app 成员；成员没变返回 false
pub fn refresh() -> bool {
    let text = read_all(&topapp_procs_path()).unwrap_or_default();
    let mut pids: Vec<i64> = text.lines().map(parse_leading_num).filter(|&p| p > 0).collect();
    pids.sort_unstable();
    pids.dedup();
    pids.truncate(64);
    let sig = hash_pids(&pids);
    // 成员没变也每 15 秒重新解析一次：防止 PID 复用导致缓存的包名过期
    let stale = st().fg.refreshed.map(|t| t.elapsed() >= Duration::from_secs(15)).unwrap_or(true);
    if sig == st().fg.sig && !st().fg.cands.is_empty() && !stale {
        return false;
    }
    st().fg.refreshed = Some(Instant::now());
    let mut cands = Vec::new();
    for pid in pids {
        if let Some(pkg) = cmdline_pkg(pid) {
            let adj = rdnum(&format!("{}/{}/oom_score_adj", st().p.proc_, pid));
            let adj = if adj == -1 && !exists(&format!("{}/{}/oom_score_adj", st().p.proc_, pid)) { 0 } else { adj };
            if !cands.iter().any(|(_, p, _): &(i64, String, i32)| *p == pkg) {
                cands.push((pid, pkg, adj as i32));
            }
        }
    }
    let changed = sig != st().fg.sig;
    st().fg.sig = sig;
    st().fg.cands = cands;
    changed
}

fn pick(list: &[&(i64, String, i32)]) -> Option<String> {
    list.iter()
        .find(|(_, p, _)| is_game(p))
        .or_else(|| list.iter().find(|(_, p, _)| !is_system_pkg(p) && !is_ime_pkg(p)))
        .or_else(|| list.iter().find(|(_, p, _)| !is_ime_pkg(p)))
        .map(|(_, p, _)| p.clone())
}

fn pkg_from_dumpsys_line(line: &str) -> Option<String> {
    // "mCurrentFocus=Window{1a2b u0 com.pkg/com.pkg.Act}" / "topResumedActivity=ActivityRecord{.. u0 com.pkg/.Act t42}"
    let tail = line.split(" u0 ").nth(1).or_else(|| line.split(" u10 ").nth(1))?;
    let tok = tail.split(|c: char| c.is_whitespace() || c == '}').next()?;
    let pkg = tok.split('/').next()?.trim();
    pkg_ok(pkg).then(|| pkg.to_string())
}

fn from_dumpsys() -> Option<String> {
    let now = Instant::now();
    if st().fg.last_dumpsys.map(|t| now.duration_since(t) < DUMPSYS_MIN_GAP).unwrap_or(false) {
        return None;
    }
    st().fg.last_dumpsys = Some(now);
    for (argv, keys) in [
        (&["dumpsys", "activity", "activities"][..], &["topResumedActivity", "mResumedActivity"][..]),
        (&["dumpsys", "window", "displays"][..], &["mCurrentFocus", "mFocusedApp"][..]),
    ] {
        if let Some((out, _)) = run_argv(argv, 3000, 2 * 1024 * 1024) {
            for line in out.lines() {
                if keys.iter().any(|k| line.contains(k)) {
                    if let Some(p) = pkg_from_dumpsys_line(line) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

/// 当前前台主进程的 PID（直接来自 top-app 候选表，零 /proc 全表扫描）
pub fn top_pid() -> i64 {
    let fg = st().fg.cache.clone();
    if fg.is_empty() {
        return 0;
    }
    st().fg
        .cands
        .iter()
        .find(|(_, p, a)| *p == fg && *a == 0)
        .or_else(|| st().fg.cands.iter().find(|(_, p, _)| *p == fg))
        .map(|(pid, _, _)| *pid)
        .unwrap_or(0)
}

/// 当前前台包名；识别不出时保留上次结果，避免状态在空与有之间抖动
pub fn foreground(allow_dumpsys: bool) -> String {
    load_ime();
    refresh();
    let cands = st().fg.cands.clone();
    let top: Vec<&(i64, String, i32)> = cands.iter().filter(|(_, p, a)| *a == 0 && !is_ime_pkg(p)).collect();
    let all: Vec<&(i64, String, i32)> = cands.iter().collect();
    let res = if let Some(p) = pick(&top) {
        st().fg.source = 1;
        Some(p)
    } else if let Some(p) = pick(&all) {
        st().fg.source = 2;
        Some(p)
    } else {
        None
    };
    match res {
        Some(p) => {
            st().fg.fail_n = 0;
            st().fg.cache = p.clone();
            p
        }
        None => {
            st().fg.fail_n += 1;
            if allow_dumpsys && st().fg.fail_n >= 3 {
                if let Some(p) = from_dumpsys() {
                    st().fg.source = 3;
                    st().fg.cache = p.clone();
                    return p;
                }
            }
            st().fg.cache.clone()
        }
    }
}
