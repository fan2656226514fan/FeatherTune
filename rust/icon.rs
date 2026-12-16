// ============================================================================
//  icon.rs —— 从 APK 抠应用图标（线程安全缓存 + 有界后台线程提取）
//
//  v3.2 重构：
//    * 取消 fork 子进程抠图，改用进程内 Mutex<IconCache> + 有界后台线程（最多 2 路），
//      彻底解决子进程退出丢弃 unzip 探针缓存、高号 fd 泄漏、孤儿进程与 .miss 竞态；
//    * 同一包名并发请求自动去重，.miss 改用 write_atomic 原子写；
//    * 兼容 AAB split APK（不再在低分条目上过早 break），修复 JPEG 0xFF 填充解析，
//      即使高分条目也强制校验图片头维度有效（杜绝脏文本写入缓存）。
// ============================================================================
use std::collections::HashSet;
use std::fs;
use std::sync::{Mutex, OnceLock};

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
const MAX_EXTRACT_WORKERS: usize = 2;

#[derive(Default)]
struct IconCache {
    unzip: Option<Vec<String>>,
    unzip_none: bool,
    ver_checked_dir: String,
    in_flight: HashSet<String>,
}

fn cache() -> &'static Mutex<IconCache> {
    static CACHE: OnceLock<Mutex<IconCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(IconCache::default()))
}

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
    // base.apk 在前，密度分包（split_config.*dpi.apk）紧随其后
    out.sort_by_key(|p| {
        if p.ends_with("/base.apk") {
            0
        } else if p.contains("dpi") {
            1
        } else {
            2
        }
    });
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
    let (cached, none) = {
        let g = cache().lock().unwrap_or_else(|e| e.into_inner());
        (g.unzip.clone(), g.unzip_none)
    };
    if let Some(tool) = cached {
        if let Some(l) = try_list(&tool, apk) {
            return Some((tool, l));
        }
    } else if none {
        return None;
    }
    for c in UNZIP_CANDS {
        let tool: Vec<String> = c.iter().map(|s| s.to_string()).collect();
        if let Some(l) = try_list(&tool, apk) {
            let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
            g.unzip = Some(tool.clone());
            g.unzip_none = false;
            return Some((tool, l));
        }
    }
    // 仅在尚未找到任何可用工具时标 unzip_none（避免某张空分包不含 res/ 误判全系统无 unzip）
    let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
    if g.unzip.is_none() {
        g.unzip_none = true;
    }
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

/// 只读文件头得到 (宽, 高)：PNG / WebP / JPEG（正确跳过 0xFF 填充字节）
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
        while i + 4 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            // 跳过合法的连续 0xFF 填充字节
            while i + 1 < b.len() && b[i + 1] == 0xFF {
                i += 1;
            }
            if i + 1 >= b.len() {
                break;
            }
            let m = b[i + 1];
            if m == 0x00 || m == 0x01 || m == 0xD8 || m == 0xD9 || (0xD0..=0xD7).contains(&m) {
                i += 2;
                continue;
            }
            if i + 4 > b.len() {
                break;
            }
            let len = be(b, i + 2, 2) as usize;
            if len < 2 || i + 2 + len > b.len() {
                break;
            }
            if matches!(m, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) && len >= 7 {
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

fn missed_in(dir: &str, pkg: &str) -> bool {
    let _g = cache().lock().unwrap_or_else(|e| e.into_inner());
    let text = fs::read_to_string(format!("{}/.miss", dir)).unwrap_or_default();
    let now = now_s();
    text.lines().any(|l| {
        let mut it = l.split('\t');
        it.next() == Some(pkg)
            && it
                .next()
                .and_then(|s| s.parse::<i64>().ok())
                .map(|ts| ts > 0 && now >= ts && now - ts < ICON_MISS_TTL)
                .unwrap_or(false)
    })
}

fn mark_miss_in(dir: &str, pkg: &str, add: bool) {
    let _g = cache().lock().unwrap_or_else(|e| e.into_inner());
    let mf = format!("{}/.miss", dir);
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
    let _ = write_atomic(&mf, out.as_bytes(), false);
}

fn ver_check_dir(dir: &str) {
    let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
    if g.ver_checked_dir == dir {
        return;
    }
    g.ver_checked_dir = dir.to_string();
    mkdir_p(dir);
    let vp = format!("{}/.ver", dir);
    if fs::read_to_string(&vp).map(|s| s.trim() == ICON_CACHE_VER).unwrap_or(false) {
        return;
    }
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
    let _ = write_atomic(&vp, format!("{}\n", ICON_CACHE_VER).as_bytes(), false);
}

fn run_bytes(v: &[String]) -> Option<Vec<u8>> {
    let refs: Vec<&str> = v.iter().map(|s| s.as_str()).collect();
    run_argv_bytes(&refs, 10000, 4 * 1024 * 1024).and_then(|(b, rc)| (rc == 0).then_some(b))
}

/// 线程安全的图标提取（供 CLI 同步调用与 HTTP 后台线程共用，零 st() 依赖）
pub fn icon_get_in(icons_dir: &str, pkg: &str, force: bool) -> Option<String> {
    if !pkg_ok(pkg) {
        return None;
    }
    ver_check_dir(icons_dir);
    let out = format!("{}/{}", icons_dir, pkg);
    if force {
        let _ = fs::remove_file(&out);
        mark_miss_in(icons_dir, pkg, false);
    } else {
        if fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false) {
            return Some(out);
        }
        if missed_in(icons_dir, pkg) {
            return None;
        }
    }
    let apks = apk_paths(pkg);
    let mut cands: Vec<Cand> = Vec::new();
    let mut tool: Vec<String> = Vec::new();
    for apk in &apks {
        if let Some((t, list)) = unzip_list(apk) {
            tool = t;
            let found = candidates(&list, apk);
            let strong = found.first().map(|c| c.score >= 800).unwrap_or(false);
            cands.extend(found);
            // 仅命中高置信 launcher 图标才提前终止，兼容 AAB 密度分包（split_config.*dpi.apk）
            if strong {
                break;
            }
        }
    }
    cands.sort_by(|a, b| b.score.cmp(&a.score).then(b.size.cmp(&a.size)));
    if cands.is_empty() || tool.is_empty() {
        mark_miss_in(icons_dir, pkg, true);
        return None;
    }
    let mut best: Option<(i64, Vec<u8>)> = None;
    for c in cands.iter().take(6) {
        let Some(raw) = run_bytes(&unzip_cmd(&tool, &["-p", &c.apk, &c.name])) else { continue };
        if raw.len() < 64 {
            continue;
        }
        // 强制校验真实图片头与有效宽高，杜绝损坏数据或 unzip 文本写入缓存
        let Some((w, h)) = img_dims(&raw) else { continue };
        if w < 16 || h < 16 {
            continue;
        }
        if c.score >= 600 {
            if write_atomic(&out, &raw, false) {
                return Some(out);
            }
            continue;
        }
        if w != h || w < 48 {
            continue;
        }
        let area = w * h;
        if best.as_ref().map(|b| area > b.0).unwrap_or(true) {
            best = Some((area, raw));
        }
    }
    if let Some((_, raw)) = best {
        if write_atomic(&out, &raw, false) {
            return Some(out);
        }
    }
    mark_miss_in(icons_dir, pkg, true);
    None
}

pub fn icon_get(pkg: &str, force: bool) -> Option<String> {
    let dir = crate::state::st().p.icons.clone();
    icon_get_in(&dir, pkg, force)
}

pub fn cached_in(icons_dir: &str, pkg: &str) -> Option<Vec<u8>> {
    if !pkg_ok(pkg) {
        return None;
    }
    ver_check_dir(icons_dir);
    fs::read(format!("{}/{}", icons_dir, pkg)).ok().filter(|b| !b.is_empty())
}

/// 后台有界线程抠图（去重 + 最多 2 并发线程，进程内复用 unzip 探测缓存）
pub fn spawn_extract_in(icons_dir: &str, pkg: &str, force: bool) -> bool {
    if !pkg_ok(pkg) || (!force && missed_in(icons_dir, pkg)) {
        return false;
    }
    {
        let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
        if g.in_flight.contains(pkg) {
            return true;
        }
        if g.in_flight.len() >= MAX_EXTRACT_WORKERS {
            return true;
        }
        g.in_flight.insert(pkg.to_string());
    }
    let dir_owned = icons_dir.to_string();
    let pkg_owned = pkg.to_string();
    let spawned = std::thread::Builder::new()
        .name("feather-icon".into())
        .spawn(move || {
            let _ = icon_get_in(&dir_owned, &pkg_owned, force);
            let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
            g.in_flight.remove(&pkg_owned);
        });
    if spawned.is_err() {
        let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
        g.in_flight.remove(pkg);
        return false;
    }
    true
}
