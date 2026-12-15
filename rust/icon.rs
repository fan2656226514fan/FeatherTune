// ============================================================================
//  icon.rs —— 从 APK 抠应用图标（WebUI 在管理器原生接口不可用时的兜底）
//
//  v2.0：所有外部命令用参数数组执行（不经 shell）；APK 路径与条目名做白名单
//  校验。旧版把 APK 条目名拼进 shell 命令，恶意资源名可导致 root 命令注入。
// ============================================================================
use std::fs;

use crate::state::st;
use crate::util::*;

const UNZIP_CANDS: [&[&str]; 6] = [
    &["/data/adb/ksu/bin/busybox", "unzip"],
    &["/data/adb/ap/bin/busybox", "unzip"],
    &["/data/adb/magisk/busybox", "unzip"],
    &["busybox", "unzip"],
    &["unzip"],
    &["toybox", "unzip"],
];
const ICON_MISS_TTL: i64 = 30 * 60;
const ICON_CACHE_VER: &str = "4";

fn safe_path(p: &str) -> bool {
    p.starts_with('/')
        && p.ends_with(".apk")
        && !p.contains("..")
        && p.len() < 512
        && p.bytes().all(|c| c.is_ascii_alphanumeric() || b"/._-=+~@,".contains(&c))
}

fn safe_entry(e: &str) -> bool {
    e.starts_with("res/") && !e.contains("..") && e.len() < 256 && e.bytes().all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
}

fn apk_paths(pkg: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some((s, 0)) = run_argv(&["pm", "path", pkg], 5000, 64 * 1024) {
        for line in s.lines() {
            if let Some(p) = line.trim().strip_prefix("package:") {
                if safe_path(p) && !out.iter().any(|x| x == p) {
                    out.push(p.to_string());
                }
            }
        }
    }
    out.sort_by_key(|p| if p.ends_with("/base.apk") { 0 } else { 1 });
    out
}

fn unzip_cmd(tool: &[String], extra: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = tool.to_vec();
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

fn run_vec(v: &[String], timeout: u64, max: usize) -> Option<(String, i32)> {
    let refs: Vec<&str> = v.iter().map(|s| s.as_str()).collect();
    run_argv(&refs, timeout, max)
}

fn try_list(tool: &[String], apk: &str) -> Option<String> {
    let (s, rc) = run_vec(&unzip_cmd(tool, &["-l", apk]), 8000, 4 * 1024 * 1024)?;
    (rc == 0 && s.contains("res/")).then_some(s)
}

fn unzip_list(apk: &str) -> Option<(Vec<String>, String)> {
    let cached = st().unzip.clone();
    if !cached.is_empty() {
        let tool: Vec<String> = cached.split(' ').map(|s| s.to_string()).collect();
        if let Some(l) = try_list(&tool, apk) {
            return Some((tool, l));
        }
        st().unzip.clear();
    }
    if st().unzip_none {
        return None;
    }
    for c in UNZIP_CANDS {
        let tool: Vec<String> = c.iter().map(|s| s.to_string()).collect();
        if let Some(l) = try_list(&tool, apk) {
            st().unzip = tool.join(" ");
            return Some((tool, l));
        }
    }
    st().unzip_none = true;
    logv("icon: 没有可用的 unzip，图标退化为首字母");
    None
}

fn icon_score(low: &str) -> i32 {
    let file = low.rsplit('/').next().unwrap_or(low);
    let stem = file.split('.').next().unwrap_or(file);
    for bad in [
        "foreground", "background", "monochrome", "notification", "statusbar", "stat_sys", "qs_", "widget", "splash", "banner",
        "shadow", "watermark", "_bg", "bg_", "badge", "-bg", "_mask",
    ] {
        if stem.contains(bad) {
            return -1;
        }
    }
    let mut s = if stem == "ic_launcher" {
        1000
    } else if stem.starts_with("ic_launcher") {
        800
    } else if stem == "icon" || stem.starts_with("app_icon") {
        900
    } else if stem.contains("icon") || stem.contains("logo") {
        600
    } else if low.contains("/mipmap") {
        400
    } else if low.contains("/drawable") {
        200
    } else {
        50
    };
    for (d, v) in [("xxxhdpi", 60), ("xxhdpi", 50), ("xhdpi", 40), ("hdpi", 30), ("mdpi", 20), ("ldpi", 10)] {
        if low.contains(d) {
            s += v;
            break;
        }
    }
    if stem.ends_with("_round") {
        s -= 150;
    }
    s
}

struct Cand {
    apk: String,
    name: String,
    score: i32,
    size: i64,
}

fn candidates(list: &str, apk: &str) -> Vec<Cand> {
    let mut v: Vec<Cand> = Vec::new();
    for line in list.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let name = *cols.last().unwrap();
        let low = name.to_ascii_lowercase();
        if !safe_entry(name) || !(low.ends_with(".png") || low.ends_with(".webp") || low.ends_with(".jpg") || low.ends_with(".jpeg")) {
            continue;
        }
        let size = parse_leading_num(cols[0]);
        let score = icon_score(&low);
        if size > 0 && score > 0 {
            v.push(Cand { apk: apk.to_string(), name: name.to_string(), score, size });
        }
    }
    v.sort_by(|a, b| b.score.cmp(&a.score).then(b.size.cmp(&a.size)));
    v
}

fn be(b: &[u8], o: usize, n: usize) -> i64 {
    if o + n > b.len() {
        return 0;
    }
    b[o..o + n].iter().fold(0i64, |a, &x| (a << 8) | x as i64)
}

fn le(b: &[u8], o: usize, n: usize) -> i64 {
    if o + n > b.len() {
        return 0;
    }
    b[o..o + n].iter().rev().fold(0i64, |a, &x| (a << 8) | x as i64)
}

/// 只读文件头得到 (宽, 高)：PNG / WebP / JPEG
fn img_dims(b: &[u8]) -> Option<(i64, i64)> {
    if b.len() > 24 && &b[0..4] == b"\x89PNG" {
        let (w, h) = (be(b, 16, 4), be(b, 20, 4));
        return (w > 0 && h > 0).then_some((w, h));
    }
    if b.len() > 30 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        match &b[12..16] {
            b"VP8X" => return Some((le(b, 24, 3) + 1, le(b, 27, 3) + 1)),
            b"VP8L" if b[20] == 0x2f => {
                let bits = le(b, 21, 4);
                return Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1));
            }
            b"VP8 " => {
                for i in 20..b.len().saturating_sub(9) {
                    if b[i] == 0x9d && b[i + 1] == 0x01 && b[i + 2] == 0x2a {
                        let (w, h) = (le(b, i + 3, 2) & 0x3fff, le(b, i + 5, 2) & 0x3fff);
                        return (w > 0 && h > 0).then_some((w, h));
                    }
                }
            }
            _ => {}
        }
    }
    if b.len() > 16 && b[0] == 0xFF && b[1] == 0xD8 {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let m = b[i + 1];
            if m == 0xD8 || m == 0xD9 || (0xD0..=0xD7).contains(&m) {
                i += 2;
                continue;
            }
            let len = be(b, i + 2, 2) as usize;
            if len < 2 {
                break;
            }
            if matches!(m, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
                let (h, w) = (be(b, i + 5, 2), be(b, i + 7, 2));
                return (w > 0 && h > 0).then_some((w, h));
            }
            i += 2 + len;
        }
    }
    None
}

pub fn img_ctype(b: &[u8]) -> &'static str {
    if b.len() > 8 && &b[0..4] == b"\x89PNG" {
        "image/png"
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "image/webp"
    } else if b.len() > 3 && b[0] == 0xFF && b[1] == 0xD8 {
        "image/jpeg"
    } else {
        "application/octet-stream"
    }
}

fn missed(pkg: &str) -> bool {
    let text = fs::read_to_string(format!("{}/.miss", st().p.icons)).unwrap_or_default();
    let now = now_s();
    text.lines().any(|l| {
        let mut it = l.split('\t');
        it.next() == Some(pkg) && it.next().and_then(|s| s.parse::<i64>().ok()).map(|ts| ts > 0 && now >= ts && now - ts < ICON_MISS_TTL).unwrap_or(false)
    })
}

fn mark_miss(pkg: &str, add: bool) {
    let mf = format!("{}/.miss", st().p.icons);
    let now = now_s();
    let mut out = String::new();
    for l in fs::read_to_string(&mf).unwrap_or_default().lines().take(400) {
        let mut it = l.split('\t');
        let p = it.next().unwrap_or("");
        let ts = it.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        if p.is_empty() || p == pkg || ts == 0 || now - ts >= ICON_MISS_TTL {
            continue;
        }
        out.push_str(&format!("{}\t{}\n", p, ts));
    }
    if add {
        out.push_str(&format!("{}\t{}\n", pkg, now));
    }
    let _ = fs::write(&mf, out);
}

fn ver_check() {
    if st().icon_ver_checked {
        return;
    }
    st().icon_ver_checked = true;
    let dir = st().p.icons.clone();
    mkdir_p(&dir);
    let vp = format!("{}/.ver", dir);
    if fs::read_to_string(&vp).map(|s| s.trim() == ICON_CACHE_VER).unwrap_or(false) {
        return;
    }
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
    let _ = fs::write(&vp, format!("{}\n", ICON_CACHE_VER));
}

/// 成功返回缓存文件路径
pub fn icon_get(pkg: &str, force: bool) -> Option<String> {
    if !pkg_ok(pkg) {
        return None;
    }
    ver_check();
    let out = format!("{}/{}", st().p.icons, pkg);
    if force {
        let _ = fs::remove_file(&out);
        mark_miss(pkg, false);
    } else {
        if fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false) {
            return Some(out);
        }
        if missed(pkg) {
            return None;
        }
    }
    let apks = apk_paths(pkg);
    let mut cands: Vec<Cand> = Vec::new();
    let mut tool: Vec<String> = Vec::new();
    for apk in &apks {
        if let Some((t, list)) = unzip_list(apk) {
            tool = t;
            cands.extend(candidates(&list, apk));
            if !cands.is_empty() {
                break;
            }
        }
    }
    if cands.is_empty() {
        mark_miss(pkg, true);
        return None;
    }
    let mut best: Option<(i64, Vec<u8>)> = None;
    for c in cands.iter().take(5) {
        // 图片是二进制：必须按字节取输出，不能经过 UTF-8 转换
        let Some(raw) = run_bytes(&unzip_cmd(&tool, &["-p", &c.apk, &c.name])) else { continue };
        if raw.len() < 64 {
            continue;
        }
        let dims = img_dims(&raw);
        let square = dims.map(|(w, h)| w == h && w >= 48).unwrap_or(false);
        let confident = c.score >= 600;
        if confident {
            if dims.map(|(w, h)| w < 16 || h < 16).unwrap_or(false) {
                continue;
            }
            if write_atomic(&out, &raw, false) {
                return Some(out);
            }
            continue;
        }
        if !square {
            continue;
        }
        let area = dims.map(|(w, h)| w * h).unwrap_or(0);
        if best.as_ref().map(|b| area > b.0).unwrap_or(true) {
            best = Some((area, raw));
        }
    }
    if let Some((_, raw)) = best {
        if write_atomic(&out, &raw, false) {
            return Some(out);
        }
    }
    mark_miss(pkg, true);
    None
}

/// 二进制输出版本（图片不能经过 UTF-8 转换）
fn run_bytes(v: &[String]) -> Option<Vec<u8>> {
    let refs: Vec<&str> = v.iter().map(|s| s.as_str()).collect();
    crate::util::run_argv_bytes(&refs, 10000, 4 * 1024 * 1024).and_then(|(b, rc)| (rc == 0).then_some(b))
}

// ------------------------------------------------------------ 异步抠图 ----
// 抠一个图标要跑 pm + 多次 unzip（数百毫秒到数秒）。浏览器模式下应用列表一次
// 会请求上百个图标，同步执行会把调度循环卡住数分钟（期间触控/切换都无法响应）。
// HTTP 路径改为 fork 子进程在后台抠图，本次返回 pending，WebUI 先显示首字母。
static mut KIDS: Vec<i32> = Vec::new();
const MAX_KIDS: usize = 2;

pub fn cached(pkg: &str) -> Option<Vec<u8>> {
    if !pkg_ok(pkg) {
        return None;
    }
    fs::read(format!("{}/{}", st().p.icons, pkg)).ok().filter(|b| !b.is_empty())
}

/// 返回 true 表示已在后台开始抠图
#[allow(static_mut_refs)]
pub fn spawn_extract(pkg: &str, force: bool) -> bool {
    if !pkg_ok(pkg) || (!force && missed(pkg)) {
        return false;
    }
    reap();
    if unsafe { KIDS.len() } >= MAX_KIDS {
        return true; // 已有任务在跑：让前端稍后重试
    }
    let pid = unsafe { fork() };
    if pid < 0 {
        return false;
    }
    if pid == 0 {
        // 子进程：先关掉继承来的 fd（单实例锁、监听 socket、inotify、输入设备），
        // 否则守护进程退出后子进程仍持有锁，新守护进程会被误判为「已有实例」
        for fd in 3..1024 {
            unsafe { close(fd) };
        }
        icon_get(pkg, force);
        unsafe { _exit(0) };
    }
    unsafe { KIDS.push(pid) };
    true
}

#[allow(static_mut_refs)]
pub fn reap() {
    unsafe {
        KIDS.retain(|&pid| {
            let mut status = 0;
            waitpid(pid, &mut status, 1 /* WNOHANG */) == 0
        });
    }
}
