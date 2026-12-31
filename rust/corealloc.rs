// ============================================================================
//  corealloc.rs —— Scene 风格 CPU 核心分配（全局 4 分组 + 单应用整进程 cpuset）
//
//  v6.0 重构原则：
//    * 彻底移除旧版复杂的线程级正则、top2 匿名线程与 Auto 线程绑定；
//    * 借鉴 Scene 经典 CPU 核心分配设计，仅保留两层直观可靠的物理核分配：
//        1) 全局 4 组 cpuset（@top-app / @foreground / @background / @system-background），
//           支持按物理核号（0-7 / 0-5 / 0-3 / 0-1,6-7）或语义名（all/perf/prime/bg）配置，
//           提供 balanced / perf / eco 三套 Scene 一键方案；
//        2) 单应用整进程隔离 cpuset（<pkg>=<cpulist>）：将指定前台应用整体移入
//           /dev/cpuset/feathertune/<cpulist>/cgroup.procs，零线程级冲突；
//    * 全程 Fail-Closed：全局组记入 .restore.journal，进程租约记入 .corealloc.journal
//      （均绑定 boot_id），自动过滤高通 core_ctl_isolated 停放核；
//    * 与 Linux 6.12 sched_ext (scx_feather) 原生正交协同（BPF 尊重 p->cpus_ptr），
//      进入一加风驰 official 游戏或相机时默认自动让渡还原，停用/卸载/崩溃 100% 恢复。
// ============================================================================
use std::fs;
use std::io::Write;
use std::time::Instant;

use crate::journal;
use crate::state::st;
use crate::topo;
use crate::util::*;

pub const CPUSET_GROUPS: [&str; 4] = ["top-app", "foreground", "background", "system-background"];
const LEASE_ROOT: &str = "feathertune";
const MAX_APP_RULES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppCoreRule {
    pub pkg: String,
    pub spec: String, // 规范化 CPU 列表或语义名，如 "0-5" / "0-3" / "0-7"
    pub mask: u64,
}

#[derive(Clone, Debug)]
pub struct ActiveLease {
    pub pid: i64,
    pub pkg: String,
    pub cpulist: String,
    pub orig_cpuset: String,
}

#[derive(Default)]
pub struct CoreAllocState {
    pub groups: [Option<String>; 4], // 对应 CPUSET_GROUPS 的规范化规则字符串
    pub group_masks: [u64; 4],
    pub app_rules: Vec<AppCoreRule>,
    pub mtime: Option<(i64, i64)>,
    pub active_lease: Option<ActiveLease>,
    pub groups_applied: bool,
    pub parked_mask: u64,
    pub mode: String, // "off" | "groups" | "app" | "yield_hmbird" | "yield_camera"
}

fn journal_path() -> String {
    format!("{}/.corealloc.journal", st().p.data)
}

fn lease_root_dir() -> String {
    format!("{}/{}", st().p.cpuset, LEASE_ROOT)
}

fn group_cpus_path(group: &str) -> String {
    format!("{}/{}/{}", st().p.cpuset, group, st().p.cset_node)
}

fn all_online_mask() -> u64 {
    let mut m = 0u64;
    for p in &st().pol {
        for &c in &p.cpus {
            if c < 64 {
                m |= 1u64 << c;
            }
        }
    }
    if m == 0 {
        0xff
    } else {
        m
    }
}

/// 读取高通 core_ctl 停放核掩码（绝不把进程孤立到停放核上）
pub fn read_parked_mask() -> u64 {
    let path = format!("{}/core_ctl_isolated", st().p.cpu);
    let mut parked = 0u64;
    if let Some(s) = rdline(&path) {
        parked = cpulist_mask(&s);
    }
    for c in 0..16u32 {
        let iso = format!("{}/cpu{}/isolated", st().p.cpu, c);
        if rdnum(&iso) == 1 {
            parked |= 1u64 << c;
        }
    }
    parked
}

/// 过滤停放核：若目标掩码全部被停放，自动扩回同簇或全核兜底，确保永远非空
pub fn filter_parked_mask(want: u64, parked: u64, all: u64) -> u64 {
    let eff = (want & all) & !parked;
    if eff != 0 {
        return eff;
    }
    let fallback = all & !parked;
    if fallback != 0 {
        fallback
    } else if want & all != 0 {
        want & all
    } else {
        all.max(1)
    }
}

/// 解析 Scene 风格核分配表达式：支持语义名（all/perf/prime/bg）与物理核列表（0-5 / 0-1,6-7）
pub fn parse_core_spec(spec: &str) -> Option<(u64, String)> {
    let s = spec.trim();
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    let all = all_online_mask();
    let perf_m = topo::pol(st().idx_perf).map(|p| mask_of_cpus(&p.cpus)).unwrap_or(0x3f & all);
    let prime_m = topo::pol(st().idx_prime).map(|p| mask_of_cpus(&p.cpus)).unwrap_or(0xc0 & all);
    let mut bg_m = 0u64;
    let mut cnt = 0;
    for c in 0..64u32 {
        if (perf_m & (1u64 << c)) != 0 {
            bg_m |= 1u64 << c;
            cnt += 1;
            if cnt >= 4 {
                break;
            }
        }
    }
    let mask = match s.to_ascii_lowercase().as_str() {
        "all" => all,
        "perf" | "big" | "mid" => if perf_m != 0 { perf_m } else { all },
        "prime" => if prime_m != 0 { prime_m } else { all },
        "bg" | "low" => if bg_m != 0 { bg_m } else { perf_m.max(1) },
        _ => {
            if !s.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b',') {
                return None;
            }
            cpulist_mask(s) & all
        }
    };
    if mask == 0 {
        return None;
    }
    Some((mask, mask_to_cpulist(mask)))
}

fn group_index(name: &str) -> Option<usize> {
    CPUSET_GROUPS.iter().position(|&g| g == name)
}

/// 加载 $DATA/corealloc.conf（仅支持 @<group>=<cpulist> 与 <pkg>=<cpulist>，自动跳过旧版线程规则）
pub fn load_rules() -> bool {
    let path = st().p.corealloc.clone();
    let mt = Some(mtime(&path));
    if st().ca.mtime == mt {
        return false;
    }
    st().ca.mtime = mt;
    st().ca.groups = [None, None, None, None];
    st().ca.group_masks = [0; 4];
    st().ca.app_rules.clear();

    let Ok(txt) = fs::read_to_string(&path) else { return true };
    for raw in txt.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else { continue };
        let k = lhs.trim();
        let v = rhs.trim();
        // 明确丢弃旧版线程花括号与 auto(...) 规则，零线程分配
        if k.contains('{') || k.contains('}') || v.starts_with("auto") {
            continue;
        }
        let Some((mask, norm)) = parse_core_spec(v) else { continue };
        if let Some(gname) = k.strip_prefix('@') {
            if let Some(gi) = group_index(gname) {
                st().ca.groups[gi] = Some(norm);
                st().ca.group_masks[gi] = mask;
            }
        } else if pkg_ok(k) && st().ca.app_rules.len() < MAX_APP_RULES {
            if let Some(slot) = st().ca.app_rules.iter_mut().find(|r| r.pkg == k) {
                slot.spec = norm;
                slot.mask = mask;
            } else {
                st().ca.app_rules.push(AppCoreRule { pkg: k.to_string(), spec: norm, mask });
            }
        }
    }
    true
}

fn save_rules() -> bool {
    let path = st().p.corealloc.clone();
    let mut out = String::from(
        "# 羽量调校 · Scene 风格 CPU 核心分配（全局 4 分组 + 单应用整进程 cpuset，零线程规则）\n\
         # 全局分组：@top-app / @foreground / @background / @system-background = 物理核列表（如 0-7 / 0-5 / 0-3）\n\
         # 单应用整进程：包名=物理核列表（如 com.ss.android.ugc.aweme=0-5）\n",
    );
    for (i, g) in CPUSET_GROUPS.iter().enumerate() {
        if let Some(spec) = &st().ca.groups[i] {
            out.push_str(&format!("@{}={}\n", g, spec));
        }
    }
    for r in &st().ca.app_rules {
        out.push_str(&format!("{}={}\n", r.pkg, r.spec));
    }
    if !write_atomic(&path, out.as_bytes(), true) {
        return false;
    }
    st().ca.mtime = Some((-1, -1));
    load_rules();
    true
}

fn ensure_lease_dir(cpulist: &str) -> Option<String> {
    let root = lease_root_dir();
    let sub = format!("{}/{}", root, cpulist.replace(',', "_"));
    let _ = fs::create_dir_all(&sub);
    let mems = rdline(&format!("{}/mems", st().p.cpuset))
        .or_else(|| rdline(&format!("{}/cpuset.mems", st().p.cpuset)))
        .unwrap_or_else(|| "0".into());
    for dir in [&root, &sub] {
        for mn in ["mems", "cpuset.mems"] {
            let p = format!("{}/{}", dir, mn);
            if exists(&p) {
                let _ = wrp(&p, &mems);
            }
        }
    }
    let root_cpus = format!("{}/{}", root, st().p.cset_node);
    if exists(&root_cpus) {
        let _ = wrp(&root_cpus, &mask_to_cpulist(all_online_mask()));
    }
    let sub_cpus = format!("{}/{}", sub, st().p.cset_node);
    if !exists(&sub_cpus) {
        let _ = fs::write(&sub_cpus, cpulist.as_bytes());
    } else if !wrp(&sub_cpus, cpulist) {
        return None;
    }
    Some(sub)
}

fn write_procs(dir: &str, pid: i64) -> bool {
    let p = format!("{}/cgroup.procs", dir);
    let payload = format!("{}\n", pid);
    // 不可截断 cgroup.procs；仅 O_WRONLY 写入目标 PID
    if let Ok(mut f) = fs::OpenOptions::new().write(true).open(&p) {
        if f.write_all(payload.as_bytes()).is_ok() {
            return true;
        }
    }
    // 假文件树测试环境兜底：若 cgroup.procs 尚不存在则创建
    let p2 = format!("{}/tasks", dir);
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
        .or_else(|_| fs::OpenOptions::new().create(true).append(true).open(&p2))
        .and_then(|mut f| f.write_all(payload.as_bytes()))
        .is_ok()
}

fn normalize_orig_cpuset(raw: &str) -> String {
    let rel = raw.trim().trim_start_matches('/');
    if rel.is_empty() || rel == LEASE_ROOT || rel.starts_with(&format!("{}/", LEASE_ROOT)) {
        "top-app".into()
    } else {
        rel.to_string()
    }
}

fn read_pid_cpuset(pid: i64) -> String {
    let p = format!("{}/{}/cgroup", st().p.proc_, pid);
    if let Some(txt) = read_all(&p) {
        for line in txt.lines() {
            let mut it = line.splitn(3, ':');
            let _id = it.next();
            let ctrl = it.next().unwrap_or("");
            let path = it.next().unwrap_or("");
            if ctrl.split(',').any(|c| c == "cpuset") {
                return normalize_orig_cpuset(path);
            }
        }
    }
    "top-app".into()
}

fn persist_lease_journal(lease: Option<&ActiveLease>) {
    let jp = journal_path();
    let Some(l) = lease else {
        let _ = fs::remove_file(&jp);
        return;
    };
    let bid = boot_id();
    let data = format!("#feather-corealloc v2 boot={}\n{}\t{}\t{}\n", bid, l.pid, l.orig_cpuset, l.pkg);
    let _ = write_atomic(&jp, data.as_bytes(), true);
}

fn cleanup_lease_dirs() {
    let root = lease_root_dir();
    if let Ok(rd) = fs::read_dir(&root) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                let _ = fs::remove_dir(&p);
            }
        }
    }
    let _ = fs::remove_dir(&root);
}

fn release_active_lease() {
    if let Some(l) = st().ca.active_lease.take() {
        let dest = format!("{}/{}", st().p.cpuset, l.orig_cpuset);
        if pid_alive(l.pid) || exists(&format!("{}/{}", st().p.proc_, l.pid)) {
            let _ = write_procs(&dest, l.pid);
        }
        persist_lease_journal(None);
        cleanup_lease_dirs();
    }
}

fn apply_global_groups(parked: u64, all: u64) {
    let mut touched = false;
    for (i, g) in CPUSET_GROUPS.iter().enumerate() {
        let path = group_cpus_path(g);
        let want = st().ca.group_masks[i];
        if want == 0 {
            journal::restore_where(|p| p == path);
            continue;
        }
        let eff = filter_parked_mask(want, parked, all);
        let cpulist = mask_to_cpulist(eff);
        let Some(cur) = rdline(&path) else { continue };
        let orig = journal::orig_of(&path).unwrap_or_else(|| cur.clone());
        if cur == cpulist {
            touched = true;
            continue;
        }
        if !journal::record(&path, &orig) {
            continue;
        }
        if wrp(&path, &cpulist) {
            touched = true;
        }
    }
    st().ca.groups_applied = touched;
}

fn restore_global_groups() {
    let root = st().p.cpuset.clone();
    let node = st().p.cset_node.clone();
    journal::restore_where(|p| {
        CPUSET_GROUPS
            .iter()
            .any(|g| p == format!("{}/{}/{}", root, g, node))
    });
    st().ca.groups_applied = false;
}

/// 崩溃恢复回放（由 journal::replay_leftover 调用）
pub fn replay_leftover() -> usize {
    let jp = journal_path();
    let Ok(txt) = fs::read_to_string(&jp) else {
        cleanup_lease_dirs();
        return 0;
    };
    let mut lines = txt.lines();
    let head = lines.next().unwrap_or("");
    let cur_boot = boot_id();
    if let Some(saved) = head.split("boot=").nth(1).map(str::trim) {
        if !cur_boot.is_empty() && saved != cur_boot {
            let _ = fs::remove_file(&jp);
            cleanup_lease_dirs();
            return 0;
        }
    }
    let mut restored = 0usize;
    for l in lines {
        let mut it = l.split('\t');
        let pid = it.next().map(|s| atoi_safe(s, 0) as i64).unwrap_or(0);
        let orig = normalize_orig_cpuset(it.next().unwrap_or("top-app"));
        if pid > 1 {
            let dest = format!("{}/{}", st().p.cpuset, orig);
            if write_procs(&dest, pid) {
                restored += 1;
            }
        }
    }
    let _ = fs::remove_file(&jp);
    cleanup_lease_dirs();
    if restored > 0 {
        logmsg(&format!("corealloc: 崩溃回放已还原 {} 条进程核心租约", restored));
    }
    restored
}

pub fn restore_all() {
    release_active_lease();
    restore_global_groups();
    st().ca.mode = "off".into();
}

pub fn on_app_switch(_now: Instant, _tgid: i64, pkg: &str) {
    if let Some(cur) = st().ca.active_lease.as_ref() {
        if cur.pkg != pkg {
            release_active_lease();
        }
    }
}

pub fn next_wake(_now: Instant) -> Option<Instant> {
    None
}

/// 主同步入口：按场景应用 Scene 风格全局分组 cpuset 与当前前台应用整进程核分配
pub fn tick(_now: Instant) {
    load_rules();
    let cur = st().rt.cur.clone();
    if st().c.enable == 0 || st().c.core_alloc == 0 || cur == "off" || cur == "sleep" {
        restore_all();
        return;
    }
    if cur == "camera" {
        restore_all();
        st().ca.mode = "yield_camera".into();
        return;
    }
    let fg_pkg = st().rt.last_fg.clone();
    let app_rule = st().ca.app_rules.iter().find(|r| r.pkg == fg_pkg).cloned();
    // 一加风驰 official 游戏默认自动让渡（除非用户为该游戏显式设了单应用核规则或关闭让渡开关）
    if cur == "game" && st().c.game_mode == "official" && st().c.core_alloc_game_yield != 0 && app_rule.is_none() {
        restore_all();
        st().ca.mode = "yield_hmbird".into();
        return;
    }

    let parked = read_parked_mask();
    let all = all_online_mask();
    st().ca.parked_mask = parked;

    apply_global_groups(parked, all);

    if let Some(rule) = app_rule {
        let tgid = crate::fg::top_pid();
        let eff = filter_parked_mask(rule.mask, parked, all);
        let cpulist = mask_to_cpulist(eff);
        let already = st()
            .ca
            .active_lease
            .as_ref()
            .map(|l| l.pid == tgid && l.pkg == rule.pkg && l.cpulist == cpulist)
            .unwrap_or(false);
        if tgid > 1 && !already {
            release_active_lease();
            if let Some(sub) = ensure_lease_dir(&cpulist) {
                let orig = read_pid_cpuset(tgid);
                let lease = ActiveLease {
                    pid: tgid,
                    pkg: rule.pkg.clone(),
                    cpulist: cpulist.clone(),
                    orig_cpuset: orig,
                };
                persist_lease_journal(Some(&lease));
                if write_procs(&sub, tgid) {
                    logv(&format!("corealloc: 应用 {} (pid={}) -> cpuset {}", rule.pkg, tgid, cpulist));
                    st().ca.active_lease = Some(lease);
                } else {
                    persist_lease_journal(None);
                }
            }
        }
        st().ca.mode = "app".into();
    } else {
        release_active_lease();
        st().ca.mode = if st().ca.groups_applied { "groups".into() } else { "idle".into() };
    }
}

// --------------------------------------------------------------- CLI/命令 ----
pub fn cmd_rules_raw() -> String {
    fs::read_to_string(&st().p.corealloc).unwrap_or_default()
}

pub fn cmd_set_group(group: &str, spec: &str) -> String {
    load_rules();
    let Some(gi) = group_index(group) else {
        return "err=bad_group\n".into();
    };
    if spec == "clear" || spec == "default" || spec == "reset" {
        st().ca.groups[gi] = None;
        st().ca.group_masks[gi] = 0;
        return if save_rules() { format!("ok=group_cleared:{}\n", group) } else { "err=write\n".into() };
    }
    let Some((mask, norm)) = parse_core_spec(spec) else {
        return "err=bad_spec\n".into();
    };
    st().ca.groups[gi] = Some(norm.clone());
    st().ca.group_masks[gi] = mask;
    if save_rules() {
        format!("ok=group:{}={}\n", group, norm)
    } else {
        "err=write\n".into()
    }
}

pub fn cmd_app_info(pkg: &str) -> String {
    load_rules();
    if !pkg_ok(pkg) {
        return "err=bad_pkg\n".into();
    }
    if let Some(r) = st().ca.app_rules.iter().find(|r| r.pkg == pkg) {
        format!("found=1\npkg={}\ncpus={}\nmask=0x{:x}\n", r.pkg, r.spec, r.mask)
    } else {
        format!("found=0\npkg={}\ncpus=\nmask=0x0\n", pkg)
    }
}

pub fn cmd_set_pkg(pkg: &str, spec: &str) -> String {
    load_rules();
    if !pkg_ok(pkg) {
        return "err=bad_pkg\n".into();
    }
    if spec == "clear" || spec == "follow" || spec == "del" {
        st().ca.app_rules.retain(|r| r.pkg != pkg);
        return if save_rules() { format!("ok=cleared:{}\n", pkg) } else { "err=write\n".into() };
    }
    let Some((mask, norm)) = parse_core_spec(spec) else {
        return "err=bad_spec\n".into();
    };
    if let Some(slot) = st().ca.app_rules.iter_mut().find(|r| r.pkg == pkg) {
        slot.spec = norm.clone();
        slot.mask = mask;
    } else {
        if st().ca.app_rules.len() >= MAX_APP_RULES {
            return "err=limit\n".into();
        }
        st().ca.app_rules.push(AppCoreRule { pkg: pkg.to_string(), spec: norm.clone(), mask });
    }
    if save_rules() {
        format!("ok=app:{}={}\n", pkg, norm)
    } else {
        "err=write\n".into()
    }
}

pub fn cmd_apply_preset(id: &str) -> String {
    load_rules();
    let specs: Option<[Option<&str>; 4]> = match id {
        "balanced" => Some([Some("all"), Some("perf"), Some("bg"), Some("bg")]),
        "perf" => Some([Some("all"), Some("perf"), Some("0-1"), Some("0-1")]),
        "eco" => Some([Some("perf"), Some("bg"), Some("0-1"), Some("0-1")]),
        "reset" => Some([None, None, None, None]),
        _ => None,
    };
    let Some(list) = specs else {
        return "err=bad_preset\n".into();
    };
    for (i, sp) in list.iter().enumerate() {
        if let Some(raw) = sp {
            if let Some((mask, norm)) = parse_core_spec(raw) {
                st().ca.groups[i] = Some(norm);
                st().ca.group_masks[i] = mask;
            }
        } else {
            st().ca.groups[i] = None;
            st().ca.group_masks[i] = 0;
        }
    }
    if id == "reset" {
        st().ca.app_rules.clear();
    }
    if save_rules() {
        format!("ok=preset:{}\n", id)
    } else {
        "err=write\n".into()
    }
}

pub fn status_lines() -> String {
    let s = &*st();
    let ca = &s.ca;
    let g = |i: usize| ca.groups[i].as_deref().unwrap_or("-");
    let (apkg, acpus) = ca
        .active_lease
        .as_ref()
        .map(|l| (l.pkg.as_str(), l.cpulist.as_str()))
        .unwrap_or(("", ""));
    format!(
        "cfg_core_alloc={}\ncfg_core_alloc_game_yield={}\ncore_alloc_mode={}\ncore_alloc_top={}\ncore_alloc_fg={}\ncore_alloc_bg={}\ncore_alloc_sbg={}\ncore_alloc_pkg={}\ncore_alloc_pkg_cpus={}\ncore_alloc_apps={}\ncore_alloc_parked=0x{:x}\n",
        s.c.core_alloc,
        s.c.core_alloc_game_yield,
        if ca.mode.is_empty() { "off" } else { ca.mode.as_str() },
        g(0),
        g(1),
        g(2),
        g(3),
        apkg,
        acpus,
        ca.app_rules.len(),
        ca.parked_mask
    )
}

pub fn doctor_lines() -> String {
    let s = &*st();
    let ca = &s.ca;
    let g = |i: usize| ca.groups[i].as_deref().unwrap_or("-");
    let lease = ca
        .active_lease
        .as_ref()
        .map(|l| format!("pid={} pkg={} cpus={}", l.pid, l.pkg, l.cpulist))
        .unwrap_or_else(|| "none".into());
    format!(
        "corealloc(scene-cpuset) enable={} yield_game={} mode={} parked=0x{:x}\n  groups @top-app={} @foreground={} @background={} @system-background={}\n  app_rules={} active_lease={}\n",
        s.c.core_alloc,
        s.c.core_alloc_game_yield,
        if ca.mode.is_empty() { "off" } else { ca.mode.as_str() },
        ca.parked_mask,
        g(0),
        g(1),
        g(2),
        g(3),
        ca.app_rules.len(),
        lease
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_core_spec_parsing_and_parked_core_filtering() {
        let _guard = crate::state::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::state::state_init();
        st().pol = vec![
            crate::state::Policy { name: "policy0".into(), cpus: vec![0, 1, 2, 3, 4, 5], max: 3628800, min: 384000, capacity: 762, ..Default::default() },
            crate::state::Policy { name: "policy6".into(), cpus: vec![6, 7], max: 4608000, min: 768000, capacity: 1024, ..Default::default() },
        ];
        st().idx_perf = 0;
        st().idx_prime = 1;

        assert_eq!(parse_core_spec("0-5"), Some((0x3f, "0-5".into())));
        assert_eq!(parse_core_spec("0-1,6-7"), Some((0xc3, "0-1,6-7".into())));
        assert_eq!(parse_core_spec("perf"), Some((0x3f, "0-5".into())));
        assert_eq!(parse_core_spec("prime"), Some((0xc0, "6-7".into())));
        assert_eq!(parse_core_spec("bg"), Some((0x0f, "0-3".into())));
        assert_eq!(parse_core_spec("bad{thread}"), None);

        // CPU7 被 core_ctl 停放时：分配 6-7 自动缩为 6；单分配 7 自动扩回全部在线核防进程饿死
        assert_eq!(filter_parked_mask(0xc0, 1 << 7, 0xff), 1 << 6);
        assert_eq!(filter_parked_mask(1 << 7, 1 << 7, 0xff), 0x7f);
    }

    #[test]
    fn normalize_orig_cpuset_blocks_owned_path_pollution() {
        assert_eq!(normalize_orig_cpuset("/feathertune/0-5"), "top-app");
        assert_eq!(normalize_orig_cpuset("feathertune"), "top-app");
        assert_eq!(normalize_orig_cpuset("/foreground"), "foreground");
    }
}
