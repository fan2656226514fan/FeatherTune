// ============================================================================
//  util.rs —— 底层 IO / 日志 / 外部命令 / 迷你正则 / libc 绑定
//
//  约束：静态链接、零第三方 crate、单线程守护进程。
//  外部命令一律 fork + execvp（参数数组），不经过 shell，杜绝命令注入。
// ============================================================================
#![allow(static_mut_refs)]

use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;

use crate::state::st;

// ------------------------------------------------------------------ libc ----
pub type CInt = i32;

extern "C" {
    pub fn prctl(option: CInt, a2: u64, a3: u64, a4: u64, a5: u64) -> CInt;
    pub fn flock(fd: CInt, op: CInt) -> CInt;
    pub fn kill(pid: CInt, sig: CInt) -> CInt;
    pub fn getpid() -> CInt;
    pub fn sched_setaffinity(pid: CInt, len: usize, mask: *const u8) -> CInt;
    pub fn sched_getaffinity(pid: CInt, len: usize, mask: *mut u8) -> CInt;
    pub fn sysconf(name: CInt) -> isize;
    pub fn fork() -> CInt;
    pub fn setsid() -> CInt;
    pub fn setpgid(pid: CInt, pgid: CInt) -> CInt;
    pub fn _exit(code: CInt) -> !;
    pub fn dup2(a: CInt, b: CInt) -> CInt;
    pub fn fcntl(fd: CInt, cmd: CInt, arg: CInt) -> CInt;
    pub fn open(path: *const std::ffi::c_char, flags: CInt, ...) -> CInt;
    pub fn chdir(p: *const u8) -> CInt;
    pub fn close(fd: CInt) -> CInt;
    pub fn read(fd: CInt, buf: *mut std::ffi::c_void, n: usize) -> isize;
    pub fn pread(fd: CInt, buf: *mut std::ffi::c_void, count: usize, offset: i64) -> isize;
    pub fn write(fd: CInt, buf: *const std::ffi::c_void, n: usize) -> isize;
    pub fn pipe2(fds: *mut CInt, flags: CInt) -> CInt;
    pub fn execvp(file: *const std::ffi::c_char, argv: *const *const std::ffi::c_char) -> CInt;
    pub fn execv(path: *const std::ffi::c_char, argv: *const *const std::ffi::c_char) -> CInt;
    pub fn waitpid(pid: CInt, status: *mut CInt, options: CInt) -> CInt;
    pub fn signal(sig: CInt, handler: usize) -> usize;
    pub fn poll(fds: *mut PollFd, nfds: u64, timeout: CInt) -> CInt;
    pub fn clock_gettime(clk_id: CInt, tp: *mut Timespec) -> CInt;
    pub fn umask(mask: u32) -> u32;
    pub fn geteuid() -> u32;
    pub fn inotify_init1(flags: CInt) -> CInt;
    pub fn inotify_add_watch(fd: CInt, path: *const std::ffi::c_char, mask: u32) -> CInt;
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

pub const POLLIN: i16 = 1;
pub const POLLERR: i16 = 8;
pub const POLLHUP: i16 = 16;
pub const POLLNVAL: i16 = 32;
pub const CLOCK_BOOTTIME: CInt = 7;
pub const F_DUPFD_CLOEXEC: CInt = 1030;
pub const O_WRONLY: CInt = 1;
pub const EINTR: CInt = 4;
pub const ENFILE: CInt = 23;
pub const EMFILE: CInt = 24;
pub const PR_SET_PDEATHSIG: CInt = 1;
pub const PR_SET_NAME: CInt = 15;
pub const PR_SET_TIMERSLACK: CInt = 29;
pub const LOCK_EX: CInt = 2;
pub const LOCK_NB: CInt = 4;
pub const SIGTERM: CInt = 15;
pub const SIGKILL: CInt = 9;
pub const SIGINT: CInt = 2;
pub const SIGHUP: CInt = 1;
pub const SIGPIPE: CInt = 13;
pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;
pub const O_CLOEXEC: CInt = 0o2000000;
pub const O_NONBLOCK: CInt = 0o4000;
pub const WNOHANG: CInt = 1;

pub fn cstr(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}

/// 关闭所有编号 >= min_fd 的继承句柄（通过 /proc/self/fd 扫描），避免持有 KSU 管道或锁文件
pub fn close_fds_from(min_fd: CInt) {
    let mut fds: Vec<CInt> = Vec::new();
    if let Ok(rd) = fs::read_dir("/proc/self/fd") {
        for e in rd.flatten() {
            if let Ok(fd) = e.file_name().to_string_lossy().parse::<CInt>() {
                if fd >= min_fd {
                    fds.push(fd);
                }
            }
        }
    }
    for fd in fds {
        unsafe {
            close(fd);
        }
    }
}

/// 将当前进程迁移至全部已挂载 cgroup v1/v2 根层级（cgroup2 / freezer / cpuset / cpuctl / blkio），
/// 彻底逃离 KernelSU Manager WebUI 应用 cgroup，防止划掉管理器触发 cgroup.kill 或 ColorOS Hans 冻结。
pub fn escape_app_cgroups() {
    if st().p.sys != "/sys" || unsafe { geteuid() } != 0 {
        return;
    }
    let pid = unsafe { getpid() };
    if pid <= 1 {
        return;
    }
    let payload = format!("{}\n", pid);
    let mut mounts: Vec<String> = Vec::new();
    if let Some(txt) = read_all("/proc/mounts") {
        for line in txt.lines() {
            let mut it = line.split_whitespace();
            let _dev = it.next();
            let Some(mnt) = it.next() else { continue };
            let Some(fstype) = it.next() else { continue };
            if fstype == "cgroup" || fstype == "cgroup2" {
                let p = format!("{}/cgroup.procs", mnt);
                if !mounts.contains(&p) {
                    mounts.push(p);
                }
            }
        }
    }
    for fallback in [
        "/sys/fs/cgroup/cgroup.procs",
        "/dev/freezer/cgroup.procs",
        "/dev/cpuset/cgroup.procs",
        "/dev/cpuctl/cgroup.procs",
        "/dev/blkio/cgroup.procs",
    ] {
        let s = fallback.to_string();
        if !mounts.contains(&s) {
            mounts.push(s);
        }
    }
    for procs in mounts {
        // 切勿带 O_TRUNC 打开 cgroup.procs；仅 O_WRONLY 写入自身 PID
        if let Ok(mut f) = fs::OpenOptions::new().write(true).open(&procs) {
            let _ = f.write_all(payload.as_bytes());
        }
    }
}

// -------------------------------------------------------------------- io ----
/// 读首行：去掉尾部换行与首尾空白。失败或空文件返回 None。
pub fn rdline(path: &str) -> Option<String> {
    let b = fs::read(path).ok()?;
    if b.is_empty() {
        return None;
    }
    let end = b.iter().position(|&c| c == b'\n').unwrap_or(b.len());
    let s = String::from_utf8_lossy(&b[..end]);
    Some(s.trim_matches(|c| c == ' ' || c == '\t' || c == '\r').to_string())
}

/// 整文件读（cgroup.procs 是多行的）
pub fn read_all(path: &str) -> Option<String> {
    let b = fs::read(path).ok()?;
    if b.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&b).to_string())
}

// ----------------------------------------------------------------- FD LRU ----
/// 有界文件描述符 LRU 缓存（O_RDONLY|O_CLOEXEC 打开，热路径 pread(..., 0) 零重开）。
/// Linux `/proc` seq_file 在 offset=0 执行 pread 时原地刷新内核快照；若线程退出或返回 <=0，
/// 立即 close 并从缓存剔除。在 EMFILE/ENFILE 压力下自动缩容退让，切应用/还原/Drop 时全量关闭。
pub struct FdLru {
    map: HashMap<String, (CInt, u64)>,
    cap: usize,
    seq: u64,
    pub hits: u64,
    pub misses: u64,
}

impl Default for FdLru {
    fn default() -> Self {
        Self::new(128)
    }
}

impl Drop for FdLru {
    fn drop(&mut self) {
        self.close_all();
    }
}

impl FdLru {
    pub fn new(cap: usize) -> Self {
        Self { map: HashMap::new(), cap: cap.max(1), seq: 0, hits: 0, misses: 0 }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn pread_fd(fd: CInt, max_len: usize, stop_on_nl: bool) -> Option<Vec<u8>> {
        let cap = max_len.clamp(64, 64 * 1024);
        let mut buf = vec![0u8; cap];
        let mut off = 0usize;
        while off < cap {
            let n = unsafe {
                pread(
                    fd,
                    buf[off..].as_mut_ptr() as *mut std::ffi::c_void,
                    cap - off,
                    off as i64,
                )
            };
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(EINTR) {
                    continue;
                }
                return None;
            }
            if n == 0 {
                break;
            }
            off += n as usize;
            if stop_on_nl && buf[..off].contains(&b'\n') {
                break;
            }
        }
        if off == 0 {
            return None;
        }
        buf.truncate(off);
        Some(buf)
    }

    fn evict_oldest(&mut self) {
        if let Some(oldest_k) = self.map.iter().min_by_key(|(_, (_, s))| *s).map(|(k, _)| k.clone()) {
            if let Some((fd, _)) = self.map.remove(&oldest_k) {
                if fd >= 0 {
                    unsafe { close(fd) };
                }
            }
        }
    }

    fn shrink_on_fd_pressure(&mut self) {
        let target = (self.map.len() / 2).max(1);
        self.cap = self.cap.min(target).max(16);
        while self.map.len() >= target && !self.is_empty() {
            self.evict_oldest();
        }
    }

    fn read_bytes(&mut self, path: &str, max_len: usize, stop_on_nl: bool) -> Option<Vec<u8>> {
        if let Some(&(fd, _)) = self.map.get(path) {
            if let Some(bytes) = Self::pread_fd(fd, max_len, stop_on_nl) {
                self.seq = self.seq.wrapping_add(1);
                self.hits = self.hits.saturating_add(1);
                if let Some(slot) = self.map.get_mut(path) {
                    slot.1 = self.seq;
                }
                return Some(bytes);
            }
            if let Some((old_fd, _)) = self.map.remove(path) {
                if old_fd >= 0 {
                    unsafe { close(old_fd) };
                }
            }
        }
        self.misses = self.misses.saturating_add(1);
        let cpath = CString::new(path).ok()?;
        let mut fd = unsafe { open(cpath.as_ptr(), O_CLOEXEC, 0u32) };
        if fd < 0 {
            let err = std::io::Error::last_os_error().raw_os_error();
            if matches!(err, Some(EMFILE) | Some(ENFILE)) && !self.is_empty() {
                self.shrink_on_fd_pressure();
                fd = unsafe { open(cpath.as_ptr(), O_CLOEXEC, 0u32) };
            }
        }
        if fd < 0 {
            return None;
        }
        let Some(bytes) = Self::pread_fd(fd, max_len, stop_on_nl) else {
            unsafe { close(fd) };
            return None;
        };
        while self.map.len() >= self.cap {
            self.evict_oldest();
        }
        self.seq = self.seq.wrapping_add(1);
        self.map.insert(path.to_string(), (fd, self.seq));
        Some(bytes)
    }

    /// 读取整文件（适合多行 `/proc/stat`）。缓存命中走 pread(0)，零重开。
    pub fn read_all(&mut self, path: &str, max_len: usize) -> Option<String> {
        let b = self.read_bytes(path, max_len, false)?;
        Some(String::from_utf8_lossy(&b).to_string())
    }

    /// 读取首行并去首尾空格/Tab/CR（等价 rdline，单行 `/proc/.../{stat,schedstat,comm}` 单次 pread 完成）。
    pub fn read_line(&mut self, path: &str, max_len: usize) -> Option<String> {
        let b = self.read_bytes(path, max_len, true)?;
        let end = b.iter().position(|&c| c == b'\n').unwrap_or(b.len());
        let s = String::from_utf8_lossy(&b[..end]);
        Some(s.trim_matches(|c| c == ' ' || c == '\t' || c == '\r').to_string())
    }

    /// 立即关闭并移除包含指定子串（如 `/task/1234/`）的缓存项。
    pub fn invalidate_contains(&mut self, needle: &str) {
        let drop_keys: Vec<String> = self.map.keys().filter(|k| k.contains(needle)).cloned().collect();
        for k in drop_keys {
            if let Some((fd, _)) = self.map.remove(&k) {
                if fd >= 0 {
                    unsafe { close(fd) };
                }
            }
        }
    }

    /// 仅保留满足条件的缓存键，其余立即 close 并移除。
    pub fn retain_keys<F: Fn(&str) -> bool>(&mut self, keep: F) {
        let drop_keys: Vec<String> = self.map.keys().filter(|k| !keep(k)).cloned().collect();
        for k in drop_keys {
            if let Some((fd, _)) = self.map.remove(&k) {
                if fd >= 0 {
                    unsafe { close(fd) };
                }
            }
        }
    }

    /// 立即关闭全部缓存 fd 并清空，确保零句柄泄漏。
    pub fn close_all(&mut self) {
        for (_, (fd, _)) in self.map.drain() {
            if fd >= 0 {
                unsafe { close(fd) };
            }
        }
    }
}

pub fn rdnum(path: &str) -> i64 {
    match rdline(path) {
        Some(s) => parse_leading_num(&s),
        None => -1,
    }
}

/// 等价 strtol(...,10)：解析开头的整数，没有数字返回 -1
pub fn parse_leading_num(s: &str) -> i64 {
    let b = s.trim_start().as_bytes();
    let mut i = 0;
    let mut neg = false;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        neg = b[i] == b'-';
        i += 1;
    }
    let start = i;
    let mut v: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = v.saturating_mul(10).saturating_add((b[i] - b'0') as i64);
        i += 1;
    }
    if i == start {
        return -1;
    }
    if neg {
        -v
    } else {
        v
    }
}

/// 写节点（O_WRONLY|O_TRUNC，不创建）。测试时可用 FEATHER_WR_TRACE 记录写入轨迹。
pub fn wrp(path: &str, value: &str) -> bool {
    let mut f = match fs::OpenOptions::new().write(true).truncate(true).open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    if f.write_all(value.as_bytes()).is_err() {
        return false;
    }
    if let Some(trace) = st().trace.as_ref() {
        if let Ok(mut tf) = fs::OpenOptions::new().create(true).append(true).open(trace) {
            let _ = writeln!(tf, "{} <- {}", path, value);
        }
    }
    true
}

pub fn wrl(path: &str, v: i64) -> bool {
    wrp(path, &v.to_string())
}

pub fn exists(path: &str) -> bool {
    fs::metadata(path).is_ok()
}

/// 普通文件且当前进程能以写方式打开
pub fn writable(path: &str) -> bool {
    match fs::metadata(path) {
        Ok(md) if md.is_file() => fs::OpenOptions::new().write(true).open(path).is_ok(),
        _ => false,
    }
}

pub fn readable(path: &str) -> bool {
    fs::File::open(path).is_ok()
}

pub fn is_dir(path: &str) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

pub fn mtime(path: &str) -> (i64, i64) {
    match fs::metadata(path) {
        Ok(m) => (m.mtime(), m.mtime_nsec()),
        Err(_) => (0, 0),
    }
}

pub fn mkdir_p(path: &str) {
    let _ = fs::create_dir_all(path);
}

/// 原子写文件：tmp + fsync + rename。用于配置、state、还原日志。
pub fn write_atomic(path: &str, data: &[u8], sync: bool) -> bool {
    let tmp = format!("{}.tmp{}", path, unsafe { getpid() });
    let ok = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        if sync {
            f.sync_all()?;
        }
        Ok(())
    })();
    if ok.is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

// ------------------------------------------------------------------- 时间 ----
pub fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Android 没有 glibc 能读的 zoneinfo，静态 glibc 的 localtime 只会给 UTC。
/// 守护进程启动时用 `date +%z` 取一次偏移，之后自己换算。
pub fn init_tz() {
    if let Some((out, 0)) = run_argv(&["date", "+%z"], 1500, 64) {
        let t = out.trim();
        if t.len() == 5 && (t.starts_with('+') || t.starts_with('-')) {
            let h: i64 = t[1..3].parse().unwrap_or(0);
            let m: i64 = t[3..5].parse().unwrap_or(0);
            let off = (h * 3600 + m * 60) * if t.starts_with('-') { -1 } else { 1 };
            st().tz_off = off;
        }
    }
}

/// 日历换算（Howard Hinnant 的 civil_from_days）
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn ts_string() -> String {
    let t = now_s() + st().tz_off;
    let days = t.div_euclid(86400);
    let sec = t.rem_euclid(86400);
    let (_, m, d) = civil(days);
    format!("{:02}-{:02} {:02}:{:02}:{:02}", m, d, sec / 3600, (sec / 60) % 60, sec % 60)
}

// --------------------------------------------------------------- Markdown 日志 ----
const LOG_MAX: u64 = 256 * 1024;
const MD_DOC_HEADER: &str = "# 羽量调校 · FeatherTune 运行日志\n\n> 路径：`/data/adb/feather/feather.md` · 标准 Markdown 表格日志，支持任意 Markdown 查看器、MT 管理器或 WebUI 直接可视化阅读。\n";
const MD_TABLE_HEADER: &str = "| 时间 | 级别 | 模块 | 事件详情 |\n| :--- | :---: | :--- | :--- |\n";

pub fn log_md_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '|' => out.push_str("\\|"),
            '\r' | '\n' => out.push(' '),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

fn classify_log(msg: &str) -> (&'static str, String, String) {
    let (module, body) = match msg.split_once(':') {
        Some((p, rest))
            if !p.is_empty()
                && p.len() <= 16
                && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') =>
        {
            (p.to_ascii_lowercase(), rest.trim())
        }
        _ => ("daemon".to_string(), msg.trim()),
    };
    let has_fail = msg.contains("失败") && !msg.contains("失败 0");
    let badge = if has_fail
        || msg.contains("异常")
        || msg.contains("错误")
        || msg.contains("拒绝")
        || msg.contains("无法")
        || msg.contains("中断")
    {
        "🔴 `ERR`"
    } else if msg.contains("警告")
        || msg.contains("跳过")
        || msg.contains("丢弃")
        || msg.contains("回退")
        || msg.contains("不可用")
        || msg.contains("看门狗")
    {
        "🟡 `WARN`"
    } else {
        match module.as_str() {
            "scx" => "⚡ `SCX`",
            "corealloc" | "threads" => "🧩 `CORE`",
            "switch" | "policy" | "profile" | "scene" | "hmbird" | "caps" | "app" => "🎯 `SCENE`",
            "journal" | "restore" | "props" | "uclamp" | "boost" | "oplus" => "🛡️ `SAFE`",
            _ => "🟢 `INFO`",
        }
    };
    (badge, module, log_md_escape(body))
}

fn log_prev_path(p: &str) -> String {
    if let Some(stem) = p.strip_suffix(".md") {
        format!("{}.prev.md", stem)
    } else {
        format!("{}.prev", p)
    }
}

fn ensure_md_header(p: &str, with_table: bool) {
    let need = fs::metadata(p).map(|m| m.len() == 0).unwrap_or(true);
    if !need {
        return;
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = f.write_all(MD_DOC_HEADER.as_bytes());
        if with_table {
            let _ = f.write_all(b"\n");
            let _ = f.write_all(MD_TABLE_HEADER.as_bytes());
        }
    }
}

/// 写入新一轮守护进程启动的 Markdown 会话标题、摘要块与 GFM 表格表头
pub fn log_session_start(summary: &str) {
    let p = st().p.log.clone();
    if p.is_empty() || st().c.log_level <= 0 {
        return;
    }
    log_rotate();
    ensure_md_header(&p, false);
    let block = format!(
        "\n## 会话启动 · {} (`{}` · PID `{}`)\n\n> {}\n\n{}",
        ts_string(),
        crate::state::APP_VER,
        unsafe { getpid() },
        log_md_escape(summary),
        MD_TABLE_HEADER
    );
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = f.write_all(block.as_bytes());
    }
}

pub fn logmsg(msg: &str) {
    let p = st().p.log.clone();
    if p.is_empty() {
        return;
    }
    if st().c.log_level <= 0 && !msg.starts_with("journal:") {
        return;
    }
    st().log_writes += 1;
    if st().log_writes % 64 == 1 {
        log_rotate();
    }
    ensure_md_header(&p, true);
    let (badge, module, body) = classify_log(msg);
    let line = format!("| `{}` | {} | `{}` | {} |\n", ts_string(), badge, module, body);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = f.write_all(line.as_bytes());
    }
}

pub fn logv(msg: &str) {
    if st().c.log_level >= 2 {
        logmsg(msg);
    }
}

pub fn log_rotate() {
    let p = st().p.log.clone();
    if let Ok(md) = fs::metadata(&p) {
        if md.len() > LOG_MAX {
            let _ = fs::rename(&p, log_prev_path(&p));
        }
    }
}

/// 读取最新 N 条 Markdown 日志记录，并保留最近会话横幅与 GFM 表头，确保切片本身为完整合法 Markdown
pub fn read_log_md_tail(log_path: &str, n: i32) -> String {
    let text = fs::read_to_string(log_path).unwrap_or_default();
    if text.trim().is_empty() {
        return "# 羽量调校 · FeatherTune 运行日志\n\n> 当前暂无运行日志记录。\n".into();
    }
    let limit = n.clamp(1, 500) as usize;
    let mut last_session: Option<&str> = None;
    let mut last_quote: Option<&str> = None;
    let mut rows: Vec<&str> = Vec::new();
    for raw in text.lines() {
        let l = raw.trim();
        if l.starts_with("## ") {
            last_session = Some(l);
            last_quote = None;
        } else if l.starts_with("> ") && last_session.is_some() && last_quote.is_none() {
            last_quote = Some(l);
        } else if l.starts_with("| `") {
            rows.push(l);
        }
    }
    if rows.is_empty() {
        let lines: Vec<&str> = text.lines().collect();
        let skip = lines.len().saturating_sub(limit);
        let mut out = lines[skip..].join("\n");
        out.push('\n');
        return out;
    }
    let skip = rows.len().saturating_sub(limit);
    let mut out = String::with_capacity(4096);
    if let Some(sh) = last_session {
        out.push_str(sh);
        out.push('\n');
        if let Some(sq) = last_quote {
            out.push_str(sq);
            out.push('\n');
        }
        out.push('\n');
    } else {
        out.push_str("# 羽量调校 · FeatherTune 运行日志\n\n");
    }
    out.push_str(MD_TABLE_HEADER);
    for r in &rows[skip..] {
        out.push_str(r);
        out.push('\n');
    }
    out
}

// ------------------------------------------------------------- 进程/线程 ----
/// pid 是否真的活着：僵尸（Z/X）不算
pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    match fs::read(format!("/proc/{}/stat", pid)) {
        Ok(b) => {
            let s = String::from_utf8_lossy(&b);
            match s.rfind(')') {
                Some(pos) => match s[pos + 1..].trim_start().chars().next() {
                    Some(ch) => ch != 'Z' && ch != 'X',
                    None => false,
                },
                None => false,
            }
        }
        Err(_) => false,
    }
}

/// 读线程亲和：返回低 64 核位掩码
pub fn get_affinity(tid: i64) -> Option<u64> {
    let mut set = [0u8; 128];
    if unsafe { sched_getaffinity(tid as CInt, set.len(), set.as_mut_ptr()) } != 0 {
        return None;
    }
    let mut mask = 0u64;
    for i in 0..64u32 {
        if set[(i / 8) as usize] & (1 << (i % 8)) != 0 {
            mask |= 1u64 << i;
        }
    }
    Some(mask)
}

/// 设线程亲和：掩码按位 0..63
pub fn set_affinity(tid: i64, mask: u64) -> bool {
    if mask == 0 {
        return false;
    }
    let mut set = [0u8; 128];
    for i in 0..64u32 {
        if mask & (1u64 << i) != 0 {
            set[(i / 8) as usize] |= 1 << (i % 8);
        }
    }
    unsafe { sched_setaffinity(tid as CInt, set.len(), set.as_ptr()) == 0 }
}

/// 位掩码 → 紧凑 Linux CPU 范围字符串（如 0x3f -> "0-5"，0xc3 -> "0-1,6-7"）
pub fn mask_to_cpulist(mask: u64) -> String {
    let mut out = String::new();
    let mut i = 0u32;
    while i < 64 {
        if mask & (1u64 << i) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i + 1 < 64 && mask & (1u64 << (i + 1)) != 0 {
            i += 1;
        }
        if !out.is_empty() {
            out.push(',');
        }
        if start == i {
            out.push_str(&start.to_string());
        } else {
            out.push_str(&format!("{}-{}", start, i));
        }
        i += 1;
    }
    out
}

/// 统一读取内核本次启动唯一 ID（优先兼容 FEATHER_PROC_ROOT 测试路径）
pub fn boot_id() -> String {
    let p = format!("{}/sys/kernel/random/boot_id", st().p.proc_);
    rdline(&p)
        .or_else(|| rdline("/proc/sys/kernel/random/boot_id"))
        .unwrap_or_default()
}

/// 跨深度休眠持续计时的单调毫秒时钟（CLOCK_BOOTTIME，至少返回 1 避免与 0 哨兵混淆）
pub fn now_boottime_ms() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { clock_gettime(CLOCK_BOOTTIME, &mut ts) } == 0 && ts.tv_sec >= 0 {
        let ms = (ts.tv_sec as u64).saturating_mul(1000).saturating_add((ts.tv_nsec.max(0) as u64) / 1_000_000);
        return ms.max(1);
    }
    1
}

pub fn parse_hex(s: &str) -> u64 {
    let t = s.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u64::from_str_radix(t, 16).unwrap_or(0)
}

pub fn atoi_safe(s: &str, def: i32) -> i32 {
    let t = s.trim();
    let rest = t.strip_prefix('-').or_else(|| t.strip_prefix('+')).unwrap_or(t);
    if !rest.as_bytes().first().map(|b| b.is_ascii_digit()).unwrap_or(false) {
        return def;
    }
    let v = parse_leading_num(t);
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// "0-5" / "0 1 2" / "0-1,6" → 掩码
pub fn cpulist_mask(s: &str) -> u64 {
    let mut m = 0u64;
    for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once('-') {
            if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                for c in a..=b.min(63) {
                    m |= 1u64 << c;
                }
            }
            continue;
        }
        if let Ok(c) = part.parse::<u32>() {
            if c < 64 {
                m |= 1u64 << c;
            }
        }
    }
    m
}

pub fn mask_of_cpus(cpus: &[u32]) -> u64 {
    cpus.iter().filter(|&&c| c < 64).fold(0u64, |a, &c| a | (1u64 << c))
}

/// Android 包名：字母数字 . _ -，至少一个点，长度受限
pub fn pkg_ok(pkg: &str) -> bool {
    !pkg.is_empty()
        && pkg.len() <= 128
        && pkg.contains('.')
        && !pkg.starts_with('.')
        && pkg.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'_' || c == b'-')
}

// ------------------------------------------------------------- 外部命令 ----
// 不用 std::process::Command：它走 posix_spawn(CLONE_VFORK)，在 qemu-user 下子进程
// 不会 exec（arm64 回归整片假失败）。这里手写 fork+execvp，子进程里只调用
// async-signal-safe 的函数，且全部参数在 fork 前准备好。

/// 运行命令（参数数组，不经 shell），返回 (stdout, 退出码)。超时整组 SIGKILL。
pub fn run_argv(argv: &[&str], timeout_ms: u64, max_out: usize) -> Option<(String, i32)> {
    run_argv_bytes(argv, timeout_ms, max_out).map(|(b, c)| (String::from_utf8_lossy(&b).to_string(), c))
}

/// 同上，输出保持原始字节（用于图片等二进制数据）
pub fn run_argv_bytes(argv: &[&str], timeout_ms: u64, max_out: usize) -> Option<(Vec<u8>, i32)> {
    run_argv_impl(argv, timeout_ms, max_out)
}

/// 若 fd 落入 0..=2，将其挪到 >=3（带 CLOEXEC），避免 dup2(x, x) 不清除 O_CLOEXEC 导致子进程丢 stdio
fn move_above_stdio(fd: CInt) -> CInt {
    if !(0..3).contains(&fd) {
        return fd;
    }
    let nfd = unsafe { fcntl(fd, F_DUPFD_CLOEXEC, 3) };
    if nfd >= 3 {
        unsafe { close(fd) };
        nfd
    } else {
        fd
    }
}

/// 在 fork 后的子进程内以 async-signal-safe 方式把 oom_score_adj 复位为 0，
/// 防止 pm / dumpsys / unzip 继承守护进程的 -1000 不可杀权重
pub unsafe fn child_reset_oom_adj() {
    const PATH: &[u8] = b"/proc/self/oom_score_adj\0";
    const ZERO: &[u8] = b"0";
    let fd = open(PATH.as_ptr() as *const std::ffi::c_char, O_WRONLY | O_CLOEXEC, 0u32);
    if fd >= 0 {
        let _ = write(fd, ZERO.as_ptr() as *const std::ffi::c_void, ZERO.len());
        close(fd);
    }
}

fn run_argv_impl(argv: &[&str], timeout_ms: u64, max_out: usize) -> Option<(Vec<u8>, i32)> {
    if argv.is_empty() {
        return None;
    }
    let cargs: Vec<CString> = argv.iter().map(|s| CString::new(*s).ok()).collect::<Option<_>>()?;
    let mut ptrs: Vec<*const std::ffi::c_char> = cargs.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // execvp 失败（PATH 被管理器裁剪）时再试 /system/bin 下的同名工具
    let fallback = CString::new(format!("/system/bin/{}", argv[0].rsplit('/').next().unwrap_or(argv[0]))).ok()?;
    let devnull_raw = unsafe {
        const DN: &[u8] = b"/dev/null\0";
        open(DN.as_ptr() as *const std::ffi::c_char, 2 /* O_RDWR */ | O_CLOEXEC, 0u32)
    };
    if devnull_raw < 0 {
        return None;
    }
    let dn = move_above_stdio(devnull_raw);
    let mut fds = [0 as CInt; 2];
    if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
        unsafe { close(dn) };
        return None;
    }
    fds[0] = move_above_stdio(fds[0]);
    fds[1] = move_above_stdio(fds[1]);
    let pid = unsafe { fork() };
    if pid < 0 {
        unsafe {
            close(dn);
            close(fds[0]);
            close(fds[1]);
        }
        return None;
    }
    if pid == 0 {
        unsafe {
            setpgid(0, 0);
            signal(SIGPIPE, SIG_DFL);
            signal(SIGTERM, SIG_DFL);
            signal(SIGINT, SIG_DFL);
            // 外部工具（pm/dumpsys/unzip）不继承小核绑定与 -1000 OOM 免疫权重
            let all = [0xffu8; 128];
            sched_setaffinity(0, all.len(), all.as_ptr());
            child_reset_oom_adj();
            dup2(dn, 0);
            dup2(fds[1], 1);
            dup2(dn, 2);
            execvp(ptrs[0], ptrs.as_ptr());
            execv(fallback.as_ptr(), ptrs.as_ptr());
            _exit(127);
        }
    }
    unsafe {
        setpgid(pid, pid); // 与子进程里的 setpgid 互为兜底，保证超时时能整组杀掉
        close(fds[1]);
        close(dn);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut out: Vec<u8> = Vec::new();
    let mut killed = false;
    let mut buf = [0u8; 8192];
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            unsafe { kill(-pid, SIGKILL) };
            killed = true;
            break;
        }
        let mut pfd = [PollFd { fd: fds[0], events: POLLIN, revents: 0 }];
        let n = unsafe { poll(pfd.as_mut_ptr(), 1, left.as_millis().min(i32::MAX as u128) as i32) };
        if n < 0 {
            continue; // EINTR
        }
        if n == 0 {
            continue; // 下一圈判定超时
        }
        let r = unsafe { read(fds[0], buf.as_mut_ptr() as *mut std::ffi::c_void, buf.len()) };
        if r < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(EINTR) {
                continue;
            }
            break;
        }
        if r == 0 {
            break;
        }
        out.extend_from_slice(&buf[..r as usize]);
        if out.len() >= max_out {
            unsafe { kill(-pid, SIGKILL) };
            killed = true;
            break;
        }
    }
    unsafe { close(fds[0]) };
    let mut status: CInt = 0;
    loop {
        let w = unsafe { waitpid(pid, &mut status, WNOHANG) };
        if w == pid {
            break;
        }
        if w < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(EINTR) {
                continue;
            }
            break;
        }
        if std::time::Instant::now() >= deadline {
            unsafe { kill(-pid, SIGKILL) };
            loop {
                let wr = unsafe { waitpid(pid, &mut status, 0) };
                if wr == pid || (wr < 0 && std::io::Error::last_os_error().raw_os_error() != Some(EINTR)) {
                    break;
                }
            }
            killed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let code = if killed {
        -2
    } else if status & 0x7f != 0 {
        128 + (status & 0x7f)
    } else {
        (status >> 8) & 0xff
    };
    Some((out, code))
}

/// 只要首个非空行
pub fn run_first_line(argv: &[&str], timeout_ms: u64) -> Option<String> {
    let (s, _) = run_argv(argv, timeout_ms, 256 * 1024)?;
    s.lines().map(|l| l.trim()).find(|l| !l.is_empty()).map(|l| l.to_string())
}

// --------------------------------------------------------------- 迷你正则 ----
// rules.conf 用 POSIX ERE 子集：^ $ . * + ? [...] | \x。标准库没有正则，
// 这里是一个够用的回溯匹配器（规则与线程名都很短）。
#[derive(Clone, Debug)]
pub enum Node {
    Lit(u8),
    Any,
    Class { neg: bool, items: Vec<(u8, u8)> },
    Start,
    End,
    Quant(Box<Node>, u8), // 1='*' 2='+' 3='?'
}

#[derive(Clone, Debug)]
pub struct Seq {
    pub nodes: Vec<Node>,
}

#[derive(Clone, Debug, Default)]
pub struct Regex {
    pub alts: Vec<Seq>,
    pub valid: bool,
}

impl Regex {
    pub fn new(pat: &str) -> Regex {
        let mut re = Regex { alts: Vec::new(), valid: false };
        if pat.len() > 256 {
            return re;
        }
        let b = pat.as_bytes();
        let mut branches: Vec<&[u8]> = Vec::new();
        let (mut i, mut start, mut in_class) = (0, 0, false);
        while i < b.len() {
            match b[i] {
                b'\\' => i += 1,
                b'[' => in_class = true,
                b']' => in_class = false,
                b'|' if !in_class => {
                    branches.push(&b[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        branches.push(&b[start.min(b.len())..]);
        for br in branches {
            if br.is_empty() {
                re.alts.clear();
                return re;
            }
            match parse_seq(br) {
                Some(seq) => re.alts.push(seq),
                None => {
                    re.alts.clear();
                    return re;
                }
            }
        }
        re.valid = !re.alts.is_empty();
        re
    }

    pub fn is_match(&self, text: &str) -> bool {
        if !self.valid {
            return false;
        }
        let t = text.as_bytes();
        let mut budget: usize = 4096;
        for seq in &self.alts {
            if budget == 0 {
                return false;
            }
            if matches!(seq.nodes.first(), Some(Node::Start)) {
                if match_nodes(&seq.nodes[1..], t, 0, &mut budget) {
                    return true;
                }
            } else {
                for s in 0..=t.len() {
                    if budget == 0 {
                        return false;
                    }
                    if match_nodes(&seq.nodes, t, s, &mut budget) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn parse_seq(b: &[u8]) -> Option<Seq> {
    let mut nodes: Vec<Node> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let atom: Node = match c {
            b'\\' => {
                i += 1;
                if i >= b.len() {
                    Node::Lit(b'\\')
                } else {
                    let n = Node::Lit(b[i]);
                    i += 1;
                    n
                }
            }
            b'.' => {
                i += 1;
                Node::Any
            }
            b'^' if nodes.is_empty() => {
                i += 1;
                nodes.push(Node::Start);
                continue;
            }
            b'$' if i + 1 == b.len() => {
                i += 1;
                nodes.push(Node::End);
                continue;
            }
            b'[' => {
                let (node, ni) = parse_class(b, i)?;
                i = ni;
                node
            }
            _ => {
                i += 1;
                Node::Lit(c)
            }
        };
        let mut q = 0;
        if i < b.len() {
            q = match b[i] {
                b'*' => 1,
                b'+' => 2,
                b'?' => 3,
                _ => 0,
            };
            if q != 0 {
                i += 1;
            }
        }
        nodes.push(if q == 0 { atom } else { Node::Quant(Box::new(atom), q) });
    }
    Some(Seq { nodes })
}

fn parse_class(b: &[u8], mut i: usize) -> Option<(Node, usize)> {
    i += 1;
    let mut neg = false;
    if i < b.len() && b[i] == b'^' {
        neg = true;
        i += 1;
    }
    let mut items: Vec<(u8, u8)> = Vec::new();
    while i < b.len() && b[i] != b']' {
        let lo = if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            b[i]
        } else {
            b[i]
        };
        i += 1;
        if i + 1 < b.len() && b[i] == b'-' && b[i + 1] != b']' {
            items.push((lo, b[i + 1]));
            i += 2;
        } else {
            items.push((lo, lo));
        }
    }
    if i >= b.len() {
        return None; // 缺少 ']'
    }
    Some((Node::Class { neg, items }, i + 1))
}

fn one(n: &Node, t: &[u8], pos: usize) -> Option<usize> {
    match n {
        Node::Lit(c) => (pos < t.len() && t[pos] == *c).then_some(pos + 1),
        Node::Any => (pos < t.len()).then_some(pos + 1),
        Node::Class { neg, items } => {
            if pos >= t.len() {
                return None;
            }
            let c = t[pos];
            let hit = items.iter().any(|&(lo, hi)| c >= lo && c <= hi);
            (hit != *neg).then_some(pos + 1)
        }
        Node::Start => (pos == 0).then_some(pos),
        Node::End => (pos == t.len()).then_some(pos),
        Node::Quant(..) => None,
    }
}

fn match_nodes(nodes: &[Node], t: &[u8], pos: usize, budget: &mut usize) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    let Some(n) = nodes.first() else { return true };
    let rest = &nodes[1..];
    match n {
        Node::Quant(inner, q) => {
            let mut positions = vec![pos];
            let mut cur = pos;
            let max = if *q == 3 { 1 } else { usize::MAX };
            while positions.len() <= max {
                match one(inner, t, cur) {
                    Some(np) if np != cur => {
                        positions.push(np);
                        cur = np;
                    }
                    _ => break,
                }
            }
            let min = if *q == 2 { 1 } else { 0 };
            let mut k = positions.len();
            while k > min {
                k -= 1;
                if match_nodes(rest, t, positions[k], budget) {
                    return true;
                }
            }
            false
        }
        _ => match one(n, t, pos) {
            Some(np) => match_nodes(rest, t, np, budget),
            None => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fd_lru_hits_updates_in_place_evicts_and_closes() {
        let dir = format!("/tmp/ft_fdlru_test_{}", unsafe { getpid() });
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p1 = format!("{}/task_1_stat", dir);
        let p2 = format!("{}/task_2_stat", dir);
        let p3 = format!("{}/task_3_stat", dir);
        fs::write(&p1, "100 200\n").unwrap();
        fs::write(&p2, "300 400\n").unwrap();
        fs::write(&p3, "500 600\n").unwrap();

        let mut lru = FdLru::new(2);
        assert_eq!(lru.read_line(&p1, 256).as_deref(), Some("100 200"));
        assert_eq!((lru.hits, lru.misses, lru.len()), (0, 1, 1));

        // 命中缓存且原地覆写后 pread(0) 立即读到最新内容
        fs::write(&p1, "999 888\n").unwrap();
        assert_eq!(lru.read_line(&p1, 256).as_deref(), Some("999 888"));
        assert_eq!((lru.hits, lru.misses, lru.len()), (1, 1, 1));

        // 写满容量 2 后再读第 3 个文件：淘汰最久未用的 p2（因为 p1 随后又命中一次）
        assert_eq!(lru.read_line(&p2, 256).as_deref(), Some("300 400"));
        assert_eq!(lru.read_line(&p1, 256).as_deref(), Some("999 888"));
        assert_eq!(lru.read_line(&p3, 256).as_deref(), Some("500 600"));
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.read_line(&p1, 256).as_deref(), Some("999 888"));
        assert_eq!(lru.hits, 3); // p1 仍在缓存内

        lru.invalidate_contains("task_3_");
        assert_eq!(lru.len(), 1);
        lru.close_all();
        assert!(lru.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_log_formats_escapes_rotates_and_tails_valid_gfm() {
        let dir = format!("/tmp/ft_mdlog_test_{}", unsafe { getpid() });
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let logp = format!("{}/feather.md", dir);
        st().p.log = logp.clone();
        st().c.log_level = 1;
        st().log_writes = 0;

        log_session_start("**设备**：`PLK110` · **拓扑**：`2` 簇");
        logmsg("scx: feather_scx 已挂载并协同 schedutil 生效");
        logmsg("switch: daily -> game (fg=com.test|pipe\nnewline)");
        logmsg("journal: 回放上次遗留的 3 项修改（成功 3 / 失败 0）");
        logmsg("props: 设置失败 debug.test");

        let raw = fs::read_to_string(&logp).unwrap();
        assert!(raw.contains("# 羽量调校 · FeatherTune 运行日志"));
        assert!(raw.contains("## 会话启动 · "));
        assert!(raw.contains("| 时间 | 级别 | 模块 | 事件详情 |"));
        assert!(raw.contains("⚡ `SCX` | `scx`"));
        assert!(raw.contains("🎯 `SCENE` | `switch` | daily -> game (fg=com.test\\|pipe newline)"));
        assert!(raw.contains("🛡️ `SAFE` | `journal`"));
        assert!(raw.contains("🔴 `ERR` | `props`"));

        let tail = read_log_md_tail(&logp, 2);
        assert!(tail.contains("## 会话启动 · "));
        assert!(tail.contains("| 时间 | 级别 | 模块 | 事件详情 |"));
        let data_rows: Vec<&str> = tail.lines().filter(|l| l.starts_with("| `")).collect();
        assert_eq!(data_rows.len(), 2);
        assert!(data_rows[0].contains("`journal`"));
        assert!(data_rows[1].contains("`props`"));

        // 超过 LOG_MAX 触发轮转至 feather.prev.md，并自动为新 feather.md 重建 Markdown 标题与表头
        fs::write(&logp, vec![b'x'; (LOG_MAX + 64) as usize]).unwrap();
        log_rotate();
        assert!(exists(&format!("{}/feather.prev.md", dir)));
        assert!(!exists(&logp));
        logmsg("daemon: 轮转后首条记录");
        let after = fs::read_to_string(&logp).unwrap();
        assert!(after.starts_with("# 羽量调校 · FeatherTune 运行日志"));
        assert!(after.contains("| 时间 | 级别 | 模块 | 事件详情 |"));
        assert!(after.contains("轮转后首条记录"));

        let _ = fs::remove_dir_all(&dir);
    }
}
