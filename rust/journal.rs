// ============================================================================
//  journal.rs —— 持久化还原日志
//
//  任何被模块修改的内核节点，在第一次写入之前先把「应还原成什么」记进
//  $DATA/.restore.journal（原子写，附带 boot_id）。正常还原后条目被删除；
//  守护进程崩溃 / 被杀 / 掉电后，下一次启动或卸载脚本会先回放日志，
//  避免把「被我们改过的值」误当成原值。
// ============================================================================
use crate::state::{st, JournalEntry};
use crate::util::*;

const HEADER: &str = "#feather-journal v1";

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n").replace('\t', "\\t")
}

fn unesc(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn persist() -> bool {
    let p = st().p.journal.clone();
    if st().journal.is_empty() {
        let _ = std::fs::remove_file(&p);
        return true;
    }
    let mut s = format!("{} boot={}\n", HEADER, boot_id());
    for e in st().journal.iter() {
        s.push_str(&format!("{}\t{}\n", e.path, esc(&e.orig)));
    }
    // 不 fsync：日志只在同一次开机内有效（掉电 = 重启 = 节点回到默认值，日志按 boot_id 作废），
    // 而进程崩溃不会丢页缓存。省掉每次切换场景时的闪存同步写。
    write_atomic(&p, s.as_bytes(), false)
}

fn parse(text: &str) -> Vec<JournalEntry> {
    let mut v = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some((path, orig)) = line.split_once('\t') {
            // 只接受绝对路径；其它内容视为损坏，跳过
            if path.starts_with('/') && !path.contains("..") {
                v.push(JournalEntry { path: path.to_string(), orig: unesc(orig) });
            }
        }
    }
    v
}

/// 写回节点；原权限只读时临时提权写入并恢复原权限
fn write_node(path: &str, val: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if wrp(path, val) {
        return true;
    }
    let Ok(md) = std::fs::metadata(path) else { return false };
    let orig_mode = md.permissions().mode();
    if (orig_mode & 0o200) != 0 {
        return false;
    }
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
    let ok = wrp(path, val);
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(orig_mode & 0o7777));
    ok
}

/// 按逆序回放条目，并返回「未能还原成功的条目列表」供调用方保留重试，绝不静默丢弃失败项。
fn replay_entries(entries: &[JournalEntry], tag: &str) -> Vec<JournalEntry> {
    let mut remain_rev: Vec<JournalEntry> = Vec::new();
    for e in entries.iter().rev() {
        if !write_node(&e.path, &e.orig) && exists(&e.path) {
            logmsg(&format!("journal: {}失败 {} <- {}", tag, e.path, e.orig));
            remain_rev.push(e.clone());
        }
    }
    remain_rev.reverse();
    remain_rev
}

/// 启动 / 卸载时调用：把上次遗留的修改全部还原，仅在全部成功时清空日志；失败项写回磁盘待下次重试。
pub fn replay_leftover() -> usize {
    let adpf_n = crate::adpf::replay_leftover_journal();
    let ca_n = crate::corealloc::replay_leftover_journal();
    // 守护进程启动时已由 adopt_boot_journal() 接管同次开机的 post-fs-data 内存属性，
    // 仅在离线回放（journal-restore / 卸载 / 停用恢复）时回放 .prop.journal
    let prop_n = if !st().daemon {
        crate::props::replay_leftover()
    } else {
        0
    };
    let p = st().p.journal.clone();
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(_) => return adpf_n + ca_n + prop_n,
    };
    let cur_boot = boot_id();
    let header_boot = text.lines().next().and_then(|l| l.split("boot=").nth(1)).unwrap_or("").trim().to_string();
    if cur_boot.is_empty() || header_boot != cur_boot {
        let _ = std::fs::remove_file(&p);
        logmsg("journal: 丢弃上一次开机遗留的还原日志（重启后节点已是默认值）");
        return adpf_n + ca_n + prop_n;
    }
    let entries = parse(&text);
    let n = entries.len();
    let remain = replay_entries(&entries, "回放还原");
    let failed = remain.len();
    if remain.is_empty() {
        let _ = std::fs::remove_file(&p);
    } else {
        let mut s = format!("{} boot={}\n", HEADER, cur_boot);
        for e in &remain {
            s.push_str(&format!("{}\t{}\n", e.path, esc(&e.orig)));
        }
        let _ = write_atomic(&p, s.as_bytes(), false);
    }
    if n > 0 {
        logmsg(&format!("journal: 回放上次遗留的 {} 项修改（成功 {} / 失败 {}）", n, n - failed, failed));
    }
    (n - failed) + adpf_n + ca_n + prop_n
}

pub fn has(path: &str) -> bool {
    st().journal.iter().any(|e| e.path == path)
}

pub fn orig_of(path: &str) -> Option<String> {
    st().journal.iter().find(|e| e.path == path).map(|e| e.orig.clone())
}

/// 记录「还原值」。已记录的节点不覆盖（保留最早的原值）；持久化失败则返回 false，
/// 调用方应放弃修改内核节点，保证崩溃可还原不变量。
pub fn record(path: &str, orig: &str) -> bool {
    if has(path) {
        return true;
    }
    st().journal.push(JournalEntry { path: path.to_string(), orig: orig.to_string() });
    if !persist() {
        st().journal.pop();
        logmsg(&format!("journal: 持久化失败，放弃修改 {}", path));
        return false;
    }
    true
}

/// 记录节点当前值作为还原值；节点读不到或持久化失败时返回 false（调用方应放弃写入）。
pub fn record_current(path: &str) -> bool {
    if has(path) {
        return true;
    }
    match rdline(path) {
        Some(v) => record(path, &v),
        None => false,
    }
}

/// 按条件还原并移除成功条目；还原失败的条目保留在日志与磁盘中待下次重试
pub fn restore_where<F: Fn(&str) -> bool>(pred: F) -> usize {
    let mut keep = Vec::new();
    let mut todo = Vec::new();
    for e in st().journal.drain(..) {
        if pred(&e.path) {
            todo.push(e);
        } else {
            keep.push(e);
        }
    }
    let total = todo.len();
    let failed = replay_entries(&todo, "还原");
    let ok = total - failed.len();
    keep.extend(failed);
    st().journal = keep;
    if total > 0 {
        persist();
    }
    ok
}

pub fn restore_all() -> usize {
    restore_where(|_| true)
}
