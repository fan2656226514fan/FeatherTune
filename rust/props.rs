// ============================================================================
//  props.rs —— 纯内存一次性系统属性管理（白名单 + Fail-Closed 还原日志）
//
//  仅允许管理 3 项非持久化调试属性（绝不碰 persist.*、绝不改任何分区文件）：
//    1. debug.sf.enable_adpf_cpu_hint         (prop_sf_adpf)
//    2. debug.hwui.use_hint_manager           (prop_hwui_hint)
//    3. debug.adreno.disable_backend_affinity (prop_adreno_no_aff)
//
//  所有写入均通过 resetprop -n（纯内存 tmpfs 属性区，重启/卸载自然清零），
//  写入前先将原始值（或 __UNSET__）持久化至 $DATA/.prop.journal（绑定 boot_id）；
//  关闭开关、点击还原参数（restore / restore-sched）、守护进程退出或卸载回放时，
//  原值恢复或 resetprop -n -d 彻底删除，不留任何残留。
// ============================================================================
use std::fs;
use std::path::Path;

use crate::state::st;
use crate::util::*;

const HEADER: &str = "#feather-prop-journal v1";
const UNSET_MARK: &str = "__UNSET__";

pub const PROP_SF_ADPF: &str = "debug.sf.enable_adpf_cpu_hint";
pub const PROP_HWUI_HINT: &str = "debug.hwui.use_hint_manager";
pub const PROP_ADRENO_NO_AFF: &str = "debug.adreno.disable_backend_affinity";

const MANAGED: [&str; 3] = [PROP_SF_ADPF, PROP_HWUI_HINT, PROP_ADRENO_NO_AFF];

#[derive(Clone, Debug)]
pub struct PropEntry {
    pub name: String,
    pub orig: Option<String>, // None = 原本未定义 (__UNSET__)
    pub boot_stage: bool,     // 是否在 post-fs-data 早期（SurfaceFlinger 启动前）注入
}

#[derive(Default)]
pub struct PropState {
    pub entries: Vec<PropEntry>,
    pub adopted: bool,
    pub sf_live: String,
    pub hwui_live: String,
    pub adreno_live: String,
}

fn journal_path() -> String {
    format!("{}/.prop.journal", st().p.data)
}

fn is_allowed(name: &str) -> bool {
    !name.starts_with("persist.") && MANAGED.contains(&name)
}

fn find_in_path(bin: &str) -> Option<String> {
    let path_var = std::env::var("PATH").ok()?;
    for dir in path_var.split(':') {
        if dir.is_empty() {
            continue;
        }
        let cand = Path::new(dir).join(bin);
        if cand.is_file() {
            return Some(cand.to_string_lossy().to_string());
        }
    }
    None
}

fn find_resetprop() -> Option<String> {
    if let Ok(p) = std::env::var("FEATHER_RESETPROP") {
        if !p.is_empty() && exists(&p) {
            return Some(p);
        }
    }
    if let Some(p) = find_in_path("resetprop") {
        return Some(p);
    }
    for cand in [
        "/data/adb/ksu/bin/resetprop",
        "/data/adb/ap/bin/resetprop",
        "/data/adb/magisk/resetprop",
    ] {
        if exists(cand) {
            return Some(cand.to_string());
        }
    }
    None
}

/// 读取允许的属性当前值：
/// - Ok(Some(v))：属性存在且非空
/// - Ok(None)：确认属性当前未定义（空值或 resetprop 明确返回 rc=1）
/// - Err(())：工具执行失败/超时，调用方应放弃写入，避免误记 __UNSET__ 而在还原时误删原厂属性
fn prop_get_checked(name: &str) -> Result<Option<String>, ()> {
    if !is_allowed(name) {
        return Err(());
    }
    let mut rp_unset = false;
    if let Some(rp) = find_resetprop() {
        match run_argv(&[&rp, name], 1500, 256) {
            Some((out, 0)) => {
                let v = out.trim().to_string();
                return Ok(if v.is_empty() { None } else { Some(v) });
            }
            Some((_, 1)) => {
                // Magisk/KSU resetprop 对不存在属性返回 rc=1；再经 getprop 交叉确认
                rp_unset = true;
            }
            _ => {}
        }
    }
    if let Some((out, 0)) = run_argv(&["getprop", name], 1500, 256) {
        let v = out.trim().to_string();
        return Ok(if v.is_empty() { None } else { Some(v) });
    }
    if rp_unset {
        Ok(None)
    } else {
        Err(())
    }
}

pub fn prop_get(name: &str) -> Option<String> {
    prop_get_checked(name).ok().flatten()
}

fn prop_set_mem(name: &str, val: &str) -> bool {
    if !is_allowed(name) || val.is_empty() || val.contains(['\n', '\r', '\t']) {
        return false;
    }
    if let Some(rp) = find_resetprop() {
        if matches!(run_argv(&[&rp, "-n", name, val], 2000, 256), Some((_, 0))) {
            return true;
        }
        if matches!(run_argv(&[&rp, name, val], 2000, 256), Some((_, 0))) {
            return true;
        }
    }
    matches!(run_argv(&["setprop", name, val], 2000, 256), Some((_, 0)))
}

fn prop_delete_mem(name: &str) -> bool {
    if !is_allowed(name) {
        return false;
    }
    if let Some(rp) = find_resetprop() {
        if matches!(run_argv(&[&rp, "-n", "-d", name], 2000, 256), Some((_, 0))) {
            return true;
        }
        if matches!(run_argv(&[&rp, "-d", name], 2000, 256), Some((_, 0))) {
            return true;
        }
    }
    matches!(run_argv(&["setprop", name, ""], 2000, 256), Some((_, 0)))
}

fn restore_one(e: &PropEntry) -> bool {
    match &e.orig {
        Some(v) => prop_set_mem(&e.name, v),
        None => prop_delete_mem(&e.name),
    }
}

fn persist() -> bool {
    let p = journal_path();
    if st().props.entries.is_empty() {
        let _ = fs::remove_file(&p);
        return true;
    }
    let mut out = format!("{} boot={}\n", HEADER, boot_id());
    for e in &st().props.entries {
        let orig = e.orig.as_deref().unwrap_or(UNSET_MARK);
        out.push_str(&format!("{}\t{}\t{}\n", e.name, orig, e.boot_stage as i32));
    }
    write_atomic(&p, out.as_bytes(), false)
}

fn parse_journal(text: &str) -> Option<Vec<PropEntry>> {
    let cur = boot_id();
    if cur.is_empty() {
        return None;
    }
    let first = text.lines().next()?;
    let hb = first.split("boot=").nth(1).unwrap_or("").trim();
    if hb != cur {
        return None;
    }
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('\t');
        let Some(name) = parts.next() else { continue };
        let Some(orig_raw) = parts.next() else { continue };
        let boot_stage = parts.next().map(|v| v.trim() == "1").unwrap_or(false);
        if !is_allowed(name) {
            continue;
        }
        let orig = if orig_raw == UNSET_MARK { None } else { Some(orig_raw.to_string()) };
        if !out.iter().any(|e: &PropEntry| e.name == name) {
            out.push(PropEntry { name: name.to_string(), orig, boot_stage });
        }
    }
    Some(out)
}

/// 守护进程启动时接管同一次开机中 post-fs-data.sh 写入的属性日志（跨重启则自动丢弃）
pub fn adopt_boot_journal() {
    if st().props.adopted {
        return;
    }
    st().props.adopted = true;
    let p = journal_path();
    let Ok(text) = fs::read_to_string(&p) else { return };
    match parse_journal(&text) {
        Some(entries) => {
            for e in &entries {
                set_live_slot(&e.name, "true");
            }
            st().props.entries = entries;
        }
        None => {
            let _ = fs::remove_file(&p);
            logv("props: 丢弃上一次开机遗留的属性还原日志");
        }
    }
}

/// 离线回放（卸载脚本 / 守护进程崩溃兜底 / journal-restore）；失败项保留落盘不静默丢弃
pub fn replay_leftover() -> usize {
    let p = journal_path();
    let Ok(text) = fs::read_to_string(&p) else { return 0 };
    let Some(entries) = parse_journal(&text) else {
        let _ = fs::remove_file(&p);
        return 0;
    };
    let n = entries.len();
    let mut remain_rev = Vec::new();
    for e in entries.iter().rev() {
        if !restore_one(e) {
            logmsg(&format!("props: 回放还原失败 {}", e.name));
            remain_rev.push(e.clone());
        }
    }
    remain_rev.reverse();
    let ok = n - remain_rev.len();
    st().props.entries = remain_rev;
    let _ = persist();
    if n > 0 {
        logmsg(&format!("props: 回放还原 {}/{} 项一次性内存属性", ok, n));
    }
    ok
}

fn desired_list() -> [(&'static str, bool); 3] {
    let c = &st().c;
    [
        (PROP_SF_ADPF, c.prop_sf_adpf != 0),
        (PROP_HWUI_HINT, c.prop_hwui_hint != 0),
        (PROP_ADRENO_NO_AFF, c.prop_adreno_no_aff != 0),
    ]
}

/// 按当前配置同步 3 项一次性内存属性；boot_stage=true 用于 post-fs-data.sh 早期阶段
pub fn sync(boot_stage: bool) {
    adopt_boot_journal();
    if st().c.enable == 0 || st().rt.sched_paused {
        if !st().props.entries.is_empty() {
            restore_all();
        }
        return;
    }

    let desired = desired_list();
    // 快速路径：全部属性开关为 0 且当前未持有任何已改属性 -> 零 fork/exec 立即返回
    if st().props.entries.is_empty() && desired.iter().all(|(_, want)| !*want) {
        return;
    }

    for (name, want_on) in desired {
        let existing_idx = st().props.entries.iter().position(|e| e.name == name);
        if want_on {
            if existing_idx.is_some() {
                // 已由本模块写入并在 .prop.journal 受控中，跳过重复 fork
                set_live_slot(name, "true");
                continue;
            }
            let Ok(orig) = prop_get_checked(name) else {
                logmsg(&format!("props: 读取当前值失败，跳过设置 {}（避免误记原值）", name));
                continue;
            };
            let already_true = orig.as_deref() == Some("true");
            st().props.entries.push(PropEntry {
                name: name.to_string(),
                orig,
                boot_stage,
            });
            if !persist() {
                st().props.entries.pop();
                logmsg(&format!("props: 还原日志持久化失败，放弃设置 {}", name));
                continue;
            }
            if already_true || prop_set_mem(name, "true") {
                set_live_slot(name, "true");
                if !already_true {
                    logmsg(&format!(
                        "props: 已设置内存属性 {}=true{}",
                        name,
                        if boot_stage { " (post-fs-data)" } else { "" }
                    ));
                }
            } else {
                // 写入失败立即回滚内存与磁盘 journal，绝不残留假条目谎报已生效
                st().props.entries.pop();
                let _ = persist();
                set_live_slot(name, "");
                logmsg(&format!("props: 设置失败 {}（已回滚日志）", name));
            }
        } else if let Some(idx) = existing_idx {
            let entry = st().props.entries[idx].clone();
            if restore_one(&entry) {
                st().props.entries.remove(idx);
                set_live_slot(&entry.name, entry.orig.as_deref().unwrap_or(""));
                logmsg(&format!(
                    "props: 已还原内存属性 {} -> {}",
                    entry.name,
                    entry.orig.as_deref().unwrap_or("<unset>")
                ));
                let _ = persist();
            } else {
                logmsg(&format!("props: 还原失败 {}（保留日志待重试）", entry.name));
            }
        }
    }
}

fn set_live_slot(name: &str, val: &str) {
    match name {
        PROP_SF_ADPF => st().props.sf_live = val.to_string(),
        PROP_HWUI_HINT => st().props.hwui_live = val.to_string(),
        PROP_ADRENO_NO_AFF => st().props.adreno_live = val.to_string(),
        _ => {}
    }
}

/// 还原全部由本模块修改过的内存属性（原值恢复或 resetprop -d 彻底删除；失败项保留落盘重试）
pub fn restore_all() {
    adopt_boot_journal();
    if st().props.entries.is_empty() {
        let _ = fs::remove_file(journal_path());
        return;
    }
    let items = std::mem::take(&mut st().props.entries);
    let mut remain_rev = Vec::new();
    for e in items.iter().rev() {
        if restore_one(e) {
            set_live_slot(&e.name, e.orig.as_deref().unwrap_or(""));
            logmsg(&format!(
                "props: 已还原 {} -> {}",
                e.name,
                e.orig.as_deref().unwrap_or("<unset>")
            ));
        } else {
            logmsg(&format!("props: 还原失败 {}（保留日志待重试）", e.name));
            remain_rev.push(e.clone());
        }
    }
    remain_rev.reverse();
    st().props.entries = remain_rev;
    let _ = persist();
}

pub fn boot_props_cli() -> i32 {
    mkdir_p(&st().p.data.clone());
    crate::cfg::cfg_load();
    if st().c.enable == 0 {
        return 0;
    }
    let any = st().c.prop_sf_adpf != 0 || st().c.prop_hwui_hint != 0 || st().c.prop_adreno_no_aff != 0;
    if !any {
        return 0;
    }
    sync(true);
    0
}

pub fn status_lines() -> String {
    let s = &*st();
    let c = &s.c;
    let p = &s.props;
    let sf_boot = p.entries.iter().any(|e| e.name == PROP_SF_ADPF && e.boot_stage) as i32;
    format!(
        "cfg_prop_sf_adpf={}\ncfg_prop_hwui_hint={}\ncfg_prop_adreno_no_aff={}\nprop_sf_live={}\nprop_hwui_live={}\nprop_adreno_live={}\nprop_sf_boot={}\nprop_journal={}\n",
        c.prop_sf_adpf,
        c.prop_hwui_hint,
        c.prop_adreno_no_aff,
        p.sf_live,
        p.hwui_live,
        p.adreno_live,
        sf_boot,
        p.entries.len()
    )
}

pub fn doctor_lines() -> String {
    let rp = find_resetprop().unwrap_or_else(|| "none".into());
    format!(
        "props resetprop={} journal={} sf_adpf={} (cfg={}) hwui_hint={} (cfg={}) adreno_no_aff={} (cfg={})\n",
        rp,
        st().props.entries.len(),
        prop_get(PROP_SF_ADPF).unwrap_or_else(|| "<unset>".into()),
        st().c.prop_sf_adpf,
        prop_get(PROP_HWUI_HINT).unwrap_or_else(|| "<unset>".into()),
        st().c.prop_hwui_hint,
        prop_get(PROP_ADRENO_NO_AFF).unwrap_or_else(|| "<unset>".into()),
        st().c.prop_adreno_no_aff
    )
}
