// ============================================================================
//  chglog.rs —— 充电会话 CSV 曲线记录、梯形积分分析与极值保真降采样
//
//  对齐 op13-cvchg 的 9 列 CSV 口径：
//    ts,soc,vbat_mv,ibat_ma,temp01,vbus_mv,chgtype,target_ma,note
//  无论是否开启 cvchg 闭环（原厂 SVOOC / PD / UFCS / PPS / 兼容限流），
//  只要处于充电态即自动低开销记录（3s 采样、内存缓冲、30s 合并落盘、
//  自动保留最近 20 个会话），并支持按需刷盘读取与删除历史会话。
// ============================================================================
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::charge;
use crate::state::st;
use crate::util::*;

const CSV_HEADER: &str = "ts,soc,vbat_mv,ibat_ma,temp01,vbus_mv,chgtype,target_ma,note\n";
const SAMPLE_INTERVAL_MS: u64 = 3000;
const FLUSH_INTERVAL_MS: u64 = 30_000;
const FLUSH_BUF_LIMIT: usize = 10;
const UNPLUG_GRACE_MS: u64 = 15_000;
const IDLE_GRACE_MS: u64 = 60_000;
const MAX_SESSIONS: usize = 20;
const MAX_SESSION_ROWS: usize = 6000;
const MAX_READ_POINTS: usize = 180;

#[derive(Default)]
pub struct ChgLogState {
    pub active_file: String,
    pub buf: Vec<String>,
    pub rows_written: usize,
    pub last_sample_mono_ms: u64,
    pub last_flush_mono_ms: u64,
    pub unplug_since_mono_ms: u64,
    pub pending_note: String,
    pub last_ts_ms: u64,
    pub row_cache: HashMap<String, ((i64, i64), u64, usize)>,
}

fn dir_path() -> PathBuf {
    PathBuf::from(&st().p.data).join("chglogs")
}

pub fn validate_csv_name(bn: &str) -> bool {
    if bn.len() < 10 || bn.len() > 40 {
        return false;
    }
    let Some(mid) = bn.strip_prefix("chg_").and_then(|s| s.strip_suffix(".csv")) else {
        return false;
    };
    !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 标记关键控充事件：终态保护事件（FAILSAFE/HIGH_TEMP_RELEASE/TERMINATE/BUS_DROP）在会话活跃时立即采集并落盘，
/// 精准留存触发瞬间的电压/温度，绝不因 CHG_DISABLE 断流或停机而丢失
pub fn note_event(note: &str) {
    if note.is_empty() {
        return;
    }
    let clean: String = note
        .chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != ',')
        .take(48)
        .collect();
    if clean.is_empty() {
        return;
    }
    if st().daemon
        && !st().chglog.active_file.is_empty()
        && matches!(clean.as_str(), "FAILSAFE" | "HIGH_TEMP_RELEASE" | "TERMINATE" | "BUS_DROP")
    {
        let ps = charge::read_power_state();
        if ps.vbat_mv > 0 {
            let mono_ms = now_boottime_ms();
            append_row(&ps, mono_ms, clean);
            flush();
            st().chglog.pending_note.clear();
            return;
        }
    }
    st().chglog.pending_note = clean;
}

fn list_files_sorted() -> Vec<(String, PathBuf)> {
    let dir = dir_path();
    let Ok(rd) = fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_file() {
                return None;
            }
            let bn = e.file_name().to_string_lossy().to_string();
            validate_csv_name(&bn).then_some((bn, p))
        })
        .collect();
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out
}

fn prune_old_sessions() {
    let files = list_files_sorted();
    let active = st().chglog.active_file.clone();
    for (bn, p) in files.into_iter().skip(MAX_SESSIONS) {
        if bn != active {
            let _ = fs::remove_file(p);
        }
    }
}

fn start_new_session() -> bool {
    let dir = dir_path();
    let dir_s = dir.to_string_lossy().to_string();
    mkdir_p(&dir_s);
    if !is_dir(&dir_s) {
        return false;
    }
    let base = file_ts_string();
    let mut bn = format!("chg_{}.csv", base);
    let mut seq = 1u32;
    while dir.join(&bn).exists() && seq < 100 {
        bn = format!("chg_{}_{:02}.csv", base, seq);
        seq += 1;
    }
    let p = dir.join(&bn);
    if fs::write(&p, CSV_HEADER.as_bytes()).is_err() {
        return false;
    }
    let cl = &mut st().chglog;
    cl.active_file = bn;
    cl.buf.clear();
    cl.rows_written = 0;
    cl.last_sample_mono_ms = 0;
    cl.last_flush_mono_ms = now_boottime_ms();
    cl.unplug_since_mono_ms = 0;
    cl.last_ts_ms = 0;
    prune_old_sessions();
    true
}

pub fn flush() {
    let active = st().chglog.active_file.clone();
    if active.is_empty() || st().chglog.buf.is_empty() {
        return;
    }
    let p = dir_path().join(&active);
    let need_header = fs::metadata(&p).map(|m| m.len() == 0).unwrap_or(true);
    let mut payload = String::with_capacity(st().chglog.buf.len() * 64 + if need_header { CSV_HEADER.len() } else { 0 });
    if need_header {
        payload.push_str(CSV_HEADER);
    }
    for line in st().chglog.buf.iter() {
        payload.push_str(line);
    }
    let prev_len = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        if f.write_all(payload.as_bytes()).is_ok() {
            st().chglog.rows_written += st().chglog.buf.len();
            st().chglog.buf.clear();
            st().chglog.last_flush_mono_ms = now_boottime_ms();
        } else {
            // 半写保护（如 ENOSPC）：回滚文件长度避免截断脏行与下次重发拼接
            let _ = f.set_len(prev_len);
        }
    }
}

pub fn shutdown() {
    flush();
    let cl = &mut st().chglog;
    cl.active_file.clear();
    cl.unplug_since_mono_ms = 0;
    cl.last_sample_mono_ms = 0;
    cl.last_ts_ms = 0;
}

fn append_row(ps: &charge::PowerState, mono_ms: u64, note: String) {
    let cur_epoch = now_epoch_ms();
    let ts_ms = if cur_epoch > st().chglog.last_ts_ms {
        cur_epoch
    } else {
        st().chglog.last_ts_ms + 10
    };
    st().chglog.last_ts_ms = ts_ms;
    st().chglog.last_sample_mono_ms = mono_ms;
    let target_ma = if st().cv.engaged { st().cv.target_current } else { 0 };
    let line = format!(
        "{}.{:03},{},{},{},{},{},{},{},{}\n",
        ts_ms / 1000,
        ts_ms % 1000,
        ps.soc,
        ps.vbat_mv,
        ps.ibat_ma,
        ps.temp01,
        ps.vbus_mv,
        ps.chgtype,
        target_ma,
        note
    );
    st().chglog.buf.push(line);
}

pub struct LiveTelemetry {
    pub soc: i64,
    pub vbat_mv: i64,
    pub ibat_ma: i64,
    pub ibus_ma: i64,
    pub dischg_ma: i64,
    pub temp01: i64,
    pub vbus_mv: i64,
    pub chgtype: i64,
    pub online: bool,
    pub discharging: bool,
}

/// 复用本拍 PowerState 采样（消除单拍重复读 sysfs；全节流/超时切用单调 CLOCK_BOOTTIME，免疫 NTP 墙钟回跳）
pub fn tick_with_ps(ps: &charge::PowerState) {
    if !st().daemon || ps.vbat_mv <= 0 {
        return;
    }
    let active_recording = ps.plugged && ps.charging && !ps.net_dischg && (ps.ibat_ma >= 50 || st().cv.engaged);
    let mono_ms = now_boottime_ms();

    if !active_recording {
        if !st().chglog.active_file.is_empty() {
            // 终态关键保护事件（FAILSAFE / TERMINATE / HIGH_TEMP_RELEASE / BUS_DROP）必须立即落盘，绝不静默丢弃！
            if !st().chglog.pending_note.is_empty() {
                let note = std::mem::take(&mut st().chglog.pending_note);
                append_row(ps, mono_ms, note);
            }
            flush();
            let grace = if !ps.plugged { UNPLUG_GRACE_MS } else { IDLE_GRACE_MS };
            if st().chglog.unplug_since_mono_ms == 0 {
                st().chglog.unplug_since_mono_ms = mono_ms;
            } else if mono_ms.saturating_sub(st().chglog.unplug_since_mono_ms) >= grace {
                let cl = &mut st().chglog;
                cl.active_file.clear();
                cl.rows_written = 0;
                cl.unplug_since_mono_ms = 0;
                cl.last_sample_mono_ms = 0;
                cl.last_ts_ms = 0;
                cl.pending_note.clear();
            }
        }
        return;
    }

    st().chglog.unplug_since_mono_ms = 0;
    if st().chglog.active_file.is_empty() && !start_new_session() {
        return;
    }
    let total_rows = st().chglog.rows_written + st().chglog.buf.len();
    if total_rows >= MAX_SESSION_ROWS {
        flush();
        return;
    }

    let has_note = !st().chglog.pending_note.is_empty();
    let due = total_rows == 0
        || has_note
        || st().chglog.last_sample_mono_ms == 0
        || mono_ms.saturating_sub(st().chglog.last_sample_mono_ms) >= SAMPLE_INTERVAL_MS;
    if !due {
        if !st().chglog.buf.is_empty() && mono_ms.saturating_sub(st().chglog.last_flush_mono_ms) >= FLUSH_INTERVAL_MS {
            flush();
        }
        return;
    }

    let note = if has_note {
        std::mem::take(&mut st().chglog.pending_note)
    } else if st().cv.engaged {
        if st().cv.cv_only {
            "CV_ONLY".to_string()
        } else {
            "PID".to_string()
        }
    } else {
        String::new()
    };
    append_row(ps, mono_ms, note);

    if st().chglog.buf.len() >= FLUSH_BUF_LIMIT
        || has_note
        || mono_ms.saturating_sub(st().chglog.last_flush_mono_ms) >= FLUSH_INTERVAL_MS
    {
        flush();
    }
}

pub fn active_status() -> (String, usize) {
    let cl = &st().chglog;
    (cl.active_file.clone(), cl.rows_written + cl.buf.len())
}

fn count_csv_rows_cached(bn: &str, p: &Path) -> usize {
    let Ok(md) = fs::metadata(p) else { return 0 };
    let key = ((md.mtime(), md.mtime_nsec()), md.len());
    if let Some(&(k_mt, k_len, rows)) = st().chglog.row_cache.get(bn) {
        if k_mt == key.0 && k_len == key.1 {
            return rows;
        }
    }
    let Ok(txt) = fs::read_to_string(p) else { return 0 };
    let rows = txt.lines().skip(1).filter(|l| !l.trim().is_empty()).count();
    if st().chglog.row_cache.len() > 64 {
        st().chglog.row_cache.clear();
    }
    st().chglog.row_cache.insert(bn.to_string(), (key.0, key.1, rows));
    rows
}

pub fn cmd_list() -> String {
    flush();
    let active = st().chglog.active_file.clone();
    let files = list_files_sorted();
    let mut out = String::from("RESULT=ok\n");
    for (bn, p) in files.into_iter().take(MAX_SESSIONS) {
        let rows = count_csv_rows_cached(&bn, &p);
        let is_act = if bn == active { 1 } else { 0 };
        out.push_str(&format!("CSV={}|{}|{}\n", bn, rows, is_act));
    }
    out
}

fn is_plain_note(note: &str) -> bool {
    note.is_empty() || note == "PID" || note.starts_with("PID ") || note.starts_with("PID:")
}

pub fn cmd_read(target: &str) -> String {
    flush();
    let active = st().chglog.active_file.clone();
    let bn = if target.is_empty() || target == "latest" {
        if !active.is_empty() {
            active.clone()
        } else {
            match list_files_sorted().first() {
                Some((f, _)) => f.clone(),
                None => return "RESULT=empty\n".into(),
            }
        }
    } else {
        target.to_string()
    };
    if !validate_csv_name(&bn) {
        return "err=bad_file\n".into();
    }
    let path = dir_path().join(&bn);
    let Ok(text) = fs::read_to_string(&path) else {
        return "err=not_found\n".into();
    };

    let cells = charge::battery_cells();
    let series_f = cells as f64;
    let mut rows: Vec<String> = Vec::new();
    let mut bad = 0usize;
    let mut started = false;
    let mut prev_raw = 0.0f64;

    let mut start_ts_s = "0".to_string();
    let mut end_ts_s = "0".to_string();
    let mut start_ts = 0.0f64;
    let mut end_ts = 0.0f64;
    let mut start_soc = 0.0f64;
    let mut end_soc = 0.0f64;

    let (mut maxp, mut minp) = (0.0f64, 0.0f64);
    let (mut maxi, mut mini) = (0.0f64, 0.0f64);
    let (mut maxt, mut mint) = (0.0f64, 0.0f64);
    let (mut minv, mut maxv, mut maxvbus) = (0.0f64, 0.0f64, 0.0f64);
    let (mut idx_maxp, mut idx_minp) = (0usize, 0usize);
    let (mut idx_maxi, mut idx_mini) = (0usize, 0usize);
    let (mut idx_maxv, mut idx_minv) = (0usize, 0usize);
    let (mut idx_maxt, mut idx_mint) = (0usize, 0usize);

    let (mut ah, mut wh) = (0.0f64, 0.0f64);
    let (mut prev_ts, mut prev_i, mut prev_pw) = (0.0f64, 0.0f64, 0.0f64);

    let mut evt_idx: Vec<usize> = Vec::new();
    let mut prev_evt_note = String::new();
    let (mut tr, mut prot) = (0usize, 0usize);
    let mut cv_soc: i64 = -1;
    let mut proto = String::new();

    for (line_no, raw_line) in text.lines().enumerate() {
        if line_no == 0 {
            continue;
        }
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 9 {
            bad += 1;
            continue;
        }
        let c0 = cols[0].trim();
        let Ok(ts) = c0.parse::<f64>() else { bad += 1; continue };
        if !ts.is_finite() || ts < 0.0 {
            bad += 1;
            continue;
        }
        let Ok(soc_u) = cols[1].trim().parse::<u64>() else { bad += 1; continue };
        let Ok(v_u) = cols[2].trim().parse::<u64>() else { bad += 1; continue };
        if v_u == 0 || (started && ts <= prev_raw) {
            bad += 1;
            continue;
        }
        prev_raw = ts;
        started = true;

        let soc = soc_u as f64;
        let v = v_u as f64;
        let i = cols[3].trim().parse::<f64>().unwrap_or(0.0).abs();
        let tp = cols[4].trim().parse::<f64>().unwrap_or(0.0);
        let vbus = cols[5].trim().parse::<f64>().unwrap_or(0.0);
        let chgtype_s = cols[6].trim();
        let note = cols[8].trim();
        let pw = (series_f * v * i) / 1_000_000.0;

        let idx = rows.len();
        rows.push(line.to_string());

        if idx == 0 {
            start_ts_s = c0.to_string();
            start_ts = ts;
            start_soc = soc;
            maxp = pw; minp = pw;
            maxi = i; mini = i;
            maxt = tp; mint = tp;
            minv = v; maxv = v; maxvbus = vbus;
        } else {
            if pw > maxp { maxp = pw; idx_maxp = idx; }
            if pw < minp { minp = pw; idx_minp = idx; }
            if i > maxi { maxi = i; idx_maxi = idx; }
            if i < mini { mini = i; idx_mini = idx; }
            if tp > maxt { maxt = tp; idx_maxt = idx; }
            if tp < mint { mint = tp; idx_mint = idx; }
            if v < minv { minv = v; idx_minv = idx; }
            if v > maxv { maxv = v; idx_maxv = idx; }
            if vbus > maxvbus { maxvbus = vbus; }
            if prev_ts > 0.0 && ts > 0.0 {
                let dt = ts - prev_ts;
                if dt > 0.0 && dt <= 60.0 {
                    ah += ((i + prev_i) * 0.5) * dt / 3_600_000.0;
                    wh += ((pw + prev_pw) * 0.5) * dt / 3600.0;
                }
            }
        }
        end_ts_s = c0.to_string();
        end_ts = ts;
        end_soc = soc;
        prev_ts = ts;
        prev_i = i;
        prev_pw = pw;

        if !is_plain_note(note) {
            if note != prev_evt_note {
                if evt_idx.len() < 40 {
                    evt_idx.push(idx);
                }
                prev_evt_note = note.to_string();
            }
        } else {
            prev_evt_note.clear();
        }
        if note == "TIMER_DONE" || note == "PEAK_HOLD" {
            tr += 1;
        }
        if matches!(note, "FAILSAFE" | "HARD_RED" | "EMERG" | "HIGH_TEMP_RELEASE" | "BUS_DROP") {
            prot += 1;
        }
        if cv_soc < 0 && note == "CV_ONLY" {
            cv_soc = (soc + 0.5) as i64;
        }
        if !chgtype_s.is_empty() && chgtype_s != "0" {
            proto = chgtype_s.to_string();
        }
    }

    let n = rows.len();
    let dur = if n > 0 && end_ts > start_ts { (end_ts - start_ts + 0.5) as i64 } else { 0 };
    let dsoc = end_soc - start_soc;
    let fcc = if n >= 20 && dsoc >= 20.0 && ah > 0.0 {
        format!("{:.2}", ah * 100.0 / dsoc)
    } else {
        "NA".to_string()
    };
    let cv_s = if cv_soc >= 0 { cv_soc.to_string() } else { "NA".to_string() };
    let is_act = if bn == active { 1 } else { 0 };

    let mut out = String::with_capacity(8192);
    out.push_str("RESULT=ok\n");
    out.push_str(&format!("FILE={}\nACTIVE={}\nCELL_SERIES={}\n", bn, is_act, cells));
    out.push_str(&format!(
        "ROWS={}\nSTART_TS={}\nEND_TS={}\nDURATION_S={}\nSTART_SOC={}\nEND_SOC={}\n",
        n, start_ts_s, end_ts_s, dur, (start_soc + 0.5) as i64, (end_soc + 0.5) as i64
    ));
    out.push_str(&format!(
        "PEAK_W={:.1}\nMIN_W={:.1}\nPEAK_MA={}\nMIN_MA={}\nPEAK_T={:.1}\nMIN_T={:.1}\n",
        maxp, minp, (maxi + 0.5) as i64, (mini + 0.5) as i64, maxt / 10.0, mint / 10.0
    ));
    out.push_str(&format!(
        "MIN_VBAT_MV={}\nMAX_VBAT_MV={}\nPEAK_VBUS_MV={}\n",
        (minv + 0.5) as i64, (maxv + 0.5) as i64, (maxvbus + 0.5) as i64
    ));
    out.push_str(&format!(
        "CHARGE_AH={:.3}\nCHARGE_WH={:.2}\nEST_FCC_AH={}\nPROTECT_HITS={}\nCV_ONLY_SOC={}\n",
        ah, wh, fcc, prot, cv_s
    ));
    out.push_str(&format!("TIMER_DONE={}\nPROTO={}\nBAD_ROWS={}\n---BEGIN---\n", tr, proto, bad));

    // 极值 + 事件保真降采样至 <= MAX_READ_POINTS，确保前端 120Hz 零卡顿渲染
    if n <= MAX_READ_POINTS {
        for r in &rows {
            out.push_str(r);
            out.push('\n');
        }
    } else {
        let mut keep: Vec<usize> = Vec::with_capacity(MAX_READ_POINTS + 16);
        let step = (n - 1) as f64 / (MAX_READ_POINTS - 1) as f64;
        for k in 0..MAX_READ_POINTS {
            keep.push(((k as f64) * step).round() as usize);
        }
        keep.extend_from_slice(&[0, n - 1, idx_maxp, idx_minp, idx_maxi, idx_mini, idx_maxv, idx_minv, idx_maxt, idx_mint]);
        keep.extend_from_slice(&evt_idx);
        keep.sort_unstable();
        keep.dedup();
        for idx in keep {
            if let Some(r) = rows.get(idx) {
                out.push_str(r);
                out.push('\n');
            }
        }
    }
    out
}

pub fn cmd_delete(bn: &str) -> String {
    if !validate_csv_name(bn) {
        return "err=bad_file\n".into();
    }
    if !st().chglog.active_file.is_empty() && st().chglog.active_file == bn {
        return "err=csv_in_use\n".into();
    }
    let path = dir_path().join(bn);
    if !path.is_file() {
        return "err=not_found\n".into();
    }
    match fs::remove_file(&path) {
        Ok(()) => format!("ok=deleted:{}\n", bn),
        Err(_) => "err=delete_failed\n".into(),
    }
}
