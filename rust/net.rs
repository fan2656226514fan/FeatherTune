// ============================================================================
//  net.rs —— 独立控制面服务线程（UNIX socket + 127.0.0.1 HTTP 桥）
//
//  v3.2 架构解耦：
//    * 所有 socket accept、慢客户端 HTTP 读/写（Slowloris 250ms/500ms）、静态文件、
//      /rules、/log、/icon、以及耗时 10s 的 `pm list packages -3`（/apps）全部在独立
//      服务线程与有界工作线程（MAX_WORKERS=8）中执行，实时调度/ADPF/cvchg 200ms 过压
//      保护主循环实现零阻塞、零抖动，且服务线程永不直接接触主线程 State；
//    * 修正 Linux AArch64 O_NOFOLLOW=0x8000（原 0x20000 仅适用于 x86_64），
//      动态匹配 FEATHER_HTTP_PORT 生成 CSP，UNIX socket 改为循环读至换行或 EOF。
// ============================================================================
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::icon::img_ctype;
use crate::state::{st, APP_VC, APP_VER};
use crate::util::*;

const SOCK_TIMEOUT: Duration = Duration::from_secs(1);
const HTTP_READ_TIMEOUT: Duration = Duration::from_millis(250);
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const REPLY_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_HTTP_HEADER: usize = 8192;
const MAX_SOCK_CMD: usize = 4096;
const MAX_WORKERS: usize = 8;

#[cfg(target_arch = "aarch64")]
const O_NOFOLLOW: i32 = 0x8000;
#[cfg(not(target_arch = "aarch64"))]
const O_NOFOLLOW: i32 = 0x20000;

pub struct SrvReq {
    pub cmd: String,
    pub pm_pkgs: Option<Vec<String>>,
    pub reply: mpsc::SyncSender<String>,
}

#[derive(Clone)]
struct ServerCtx {
    web_dir: String,
    rules_path: String,
    log_path: String,
    icons_dir: String,
    http_port: i32,
    web_token: Option<String>,
    req_tx: mpsc::SyncSender<SrvReq>,
    wake_wr: i32,
}

pub struct ServerHandle {
    stop_wr: i32,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
    pub fn shutdown(mut self) {
        if self.stop_wr >= 0 {
            let b = [1u8];
            unsafe {
                let _ = write(self.stop_wr, b.as_ptr() as *const std::ffi::c_void, 1);
                close(self.stop_wr);
            }
            self.stop_wr = -1;
        }
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

struct WorkerGuard(Arc<AtomicUsize>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_enter_worker(active: &Arc<AtomicUsize>) -> Option<WorkerGuard> {
    let mut cur = active.load(Ordering::Acquire);
    loop {
        if cur >= MAX_WORKERS {
            return None;
        }
        match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(WorkerGuard(Arc::clone(active))),
            Err(next) => cur = next,
        }
    }
}

fn sock_listen_at(path: &str) -> Option<UnixListener> {
    let _ = fs::remove_file(path);
    let old = unsafe { umask(0o077) };
    let r = UnixListener::bind(path);
    unsafe { umask(old) };
    let l = r.ok()?;
    if fs::set_permissions(path, fs::Permissions::from_mode(0o600)).is_err() {
        let _ = fs::remove_file(path);
        return None;
    }
    let _ = l.set_nonblocking(true);
    Some(l)
}

fn http_listen_at(port: i32) -> Result<TcpListener, i32> {
    let addr = std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port as u16);
    match TcpListener::bind(addr) {
        Ok(l) => {
            let _ = l.set_nonblocking(true);
            Ok(l)
        }
        Err(e) => Err(e.raw_os_error().unwrap_or(-1)),
    }
}

// ------------------------------------------------------------------ token ----
fn load_web_token(data_dir: &str) -> std::io::Result<String> {
    let path = format!("{}/webui.token", data_dir);
    let flags = O_NOFOLLOW | O_NONBLOCK;
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(flags)
        .open(&path)
    {
        Ok(mut f) => {
            let mut random = [0u8; 32];
            fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
            let token: String = random.iter().map(|b| format!("{:02x}", b)).collect();
            f.write_all(format!("{}\n", token).as_bytes())?;
            f.sync_all()?;
            return Ok(token);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            fs::OpenOptions::new().read(true).custom_flags(flags).open(&path)?
        }
        Err(e) => return Err(e),
    };
    let md = file.metadata()?;
    if !md.is_file() || md.len() > 128 || md.nlink() != 1 || md.uid() != unsafe { geteuid() } {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "unsafe token file"));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let t = text.trim();
    if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid token"));
    }
    Ok(t.to_string())
}

fn token_matches(expected: &Option<String>, provided: &str) -> bool {
    match expected.as_deref() {
        Some(exp) if provided.len() == exp.len() => {
            exp.bytes().zip(provided.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
        }
        _ => false,
    }
}

fn valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().map(|n| n != 0).unwrap_or(false)
}

fn loopback_host(host: &str) -> bool {
    let hostname = if let Some(tail) = host.strip_prefix('[') {
        let Some(end) = tail.find(']') else { return false };
        let suffix = &tail[end + 1..];
        if !suffix.is_empty() && !valid_port(suffix.strip_prefix(':').unwrap_or("")) {
            return false;
        }
        &tail[..end]
    } else {
        let mut parts = host.split(':');
        let name = parts.next().unwrap_or("");
        if let Some(port) = parts.next() {
            if !valid_port(port) || parts.next().is_some() {
                return false;
            }
        }
        name
    };
    hostname.eq_ignore_ascii_case("localhost") || hostname.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

fn allowed_origin(origin: &str) -> bool {
    origin == "null"
        || origin == "https://mui.kernelsu.org"
        || origin == "https://appassets.androidplatform.net"
        || origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")).map(loopback_host).unwrap_or(false)
}

/// 启动独立控制面服务线程（在主线程初始化完成后调用）
pub fn start_server(req_tx: mpsc::SyncSender<SrvReq>, wake_wr: i32) -> ServerHandle {
    let data_dir = st().p.data.clone();
    let sock_path = st().p.sock.clone();
    let web_dir = st().p.web.clone();
    let rules_path = st().p.rules.clone();
    let log_path = st().p.log.clone();
    let icons_dir = st().p.icons.clone();
    let http_port = st().http_port;

    let web_token = match load_web_token(&data_dir) {
        Ok(t) => {
            st().web_token = Some(t.clone());
            Some(t)
        }
        Err(_) => {
            logv("http: webui.token 暂不可用，拒绝需认证接口");
            None
        }
    };

    let lsock = sock_listen_at(&sock_path);
    if lsock.is_none() {
        logmsg("socket: control.sock 绑定失败");
    }
    let hsock = match http_listen_at(http_port) {
        Ok(l) => Some(l),
        Err(e) => {
            st().http_errno = e;
            logmsg(&format!("http: 127.0.0.1:{} 绑定失败 errno={}，稍后重试", http_port, e));
            None
        }
    };

    let mut stop_fds = [-1 as CInt; 2];
    if unsafe { pipe2(stop_fds.as_mut_ptr(), O_CLOEXEC | O_NONBLOCK) } != 0 {
        stop_fds = [-1, -1];
    }
    let (stop_rd, stop_wr) = (stop_fds[0], stop_fds[1]);

    let ctx = ServerCtx {
        web_dir,
        rules_path,
        log_path,
        icons_dir,
        http_port,
        web_token,
        req_tx,
        wake_wr,
    };

    let join = std::thread::Builder::new()
        .name("feather-srv".into())
        .spawn(move || server_loop(ctx, lsock, hsock, stop_rd))
        .ok();

    ServerHandle { stop_wr, join }
}

fn server_loop(ctx: ServerCtx, lsock: Option<UnixListener>, mut hsock: Option<TcpListener>, stop_rd: i32) {
    let active = Arc::new(AtomicUsize::new(0));
    let mut next_http_retry = Instant::now() + Duration::from_secs(15);

    loop {
        let mut fds: Vec<PollFd> = Vec::with_capacity(3);
        let mut kinds: Vec<u8> = Vec::with_capacity(3);
        if stop_rd >= 0 {
            fds.push(PollFd { fd: stop_rd, events: POLLIN, revents: 0 });
            kinds.push(0);
        }
        if let Some(l) = lsock.as_ref() {
            fds.push(PollFd { fd: l.as_raw_fd(), events: POLLIN, revents: 0 });
            kinds.push(1);
        }
        if let Some(l) = hsock.as_ref() {
            fds.push(PollFd { fd: l.as_raw_fd(), events: POLLIN, revents: 0 });
            kinds.push(2);
        }
        if fds.is_empty() {
            break;
        }
        let timeout_ms = if hsock.is_none() { 2000 } else { 5000 };
        let n = unsafe { poll(fds.as_mut_ptr(), fds.len() as u64, timeout_ms) };
        if n > 0 {
            for (f, &kind) in fds.iter().zip(kinds.iter()) {
                if f.revents == 0 {
                    continue;
                }
                match kind {
                    0 => {
                        if stop_rd >= 0 {
                            unsafe { close(stop_rd) };
                        }
                        return;
                    }
                    1 => {
                        if let Some(l) = lsock.as_ref() {
                            for _ in 0..8 {
                                match l.accept() {
                                    Ok((stream, _)) => {
                                        if let Some(guard) = try_enter_worker(&active) {
                                            let c = ctx.clone();
                                            let _ = std::thread::Builder::new()
                                                .name("feather-sock".into())
                                                .spawn(move || {
                                                    let _g = guard;
                                                    sock_handle_bg(stream, &c);
                                                });
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                    2 => {
                        if let Some(l) = hsock.as_ref() {
                            for _ in 0..8 {
                                match l.accept() {
                                    Ok((stream, _)) => {
                                        if let Some(guard) = try_enter_worker(&active) {
                                            let c = ctx.clone();
                                            let _ = std::thread::Builder::new()
                                                .name("feather-http".into())
                                                .spawn(move || {
                                                    let _g = guard;
                                                    http_handle_bg(stream, &c);
                                                });
                                        } else {
                                            let _ = stream.set_nonblocking(false);
                                            let mut conn = Conn { stream, cors: String::new(), deadline: None };
                                            text(&mut conn, "503 Service Unavailable", "err=busy\n");
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if hsock.is_none() && Instant::now() >= next_http_retry {
            next_http_retry = Instant::now() + Duration::from_secs(15);
            if let Ok(l) = http_listen_at(ctx.http_port) {
                hsock = Some(l);
            }
        }
    }
    if stop_rd >= 0 {
        unsafe { close(stop_rd) };
    }
}

fn dispatch_to_main(ctx: &ServerCtx, cmd: String, pm_pkgs: Option<Vec<String>>) -> String {
    let (rtx, rrx) = mpsc::sync_channel::<String>(1);
    let req = SrvReq { cmd, pm_pkgs, reply: rtx };
    if ctx.req_tx.try_send(req).is_err() {
        return "err=busy\n".into();
    }
    if ctx.wake_wr >= 0 {
        let b = [1u8];
        unsafe {
            let _ = write(ctx.wake_wr, b.as_ptr() as *const std::ffi::c_void, 1);
        }
    }
    rrx.recv_timeout(REPLY_TIMEOUT).unwrap_or_else(|_| "err=timeout\n".into())
}

/// 在工作线程预取 `pm list packages -3`（最长 10s），绝不阻塞实时调度/控充主线程
fn fetch_pm_packages() -> Vec<String> {
    let mut pkgs = Vec::new();
    if let Some((t, 0)) = run_argv(&["pm", "list", "packages", "-3"], 10000, 1024 * 1024) {
        for ln in t.lines() {
            let p = ln.trim().strip_prefix("package:").unwrap_or(ln.trim());
            if pkg_ok(p) {
                pkgs.push(p.to_string());
                if pkgs.len() >= 2000 {
                    break;
                }
            }
        }
    }
    pkgs
}

fn read_log_tail(log_path: &str, n: i32) -> String {
    let text = fs::read_to_string(log_path).unwrap_or_default();
    if text.is_empty() {
        return "(空)\n".into();
    }
    let lines: Vec<&str> = text.lines().collect();
    let skip = lines.len().saturating_sub(n.clamp(1, 500) as usize);
    let mut out = lines[skip..].join("\n");
    out.push('\n');
    out
}

fn sock_handle_bg(mut s: UnixStream, ctx: &ServerCtx) {
    let _ = s.set_nonblocking(false);
    let deadline = Instant::now() + SOCK_TIMEOUT;
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 512];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || s.set_read_timeout(Some(left)).is_err() {
            return;
        }
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.contains(&b'\n') || buf.len() >= MAX_SOCK_CMD {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
    if buf.is_empty() {
        return;
    }
    let line = String::from_utf8_lossy(&buf);
    let cmd = line.lines().next().unwrap_or("").trim().to_string();
    if cmd.is_empty() {
        return;
    }
    let out = if cmd == "apps" || cmd == "apps list" {
        let pkgs = fetch_pm_packages();
        dispatch_to_main(ctx, cmd, Some(pkgs))
    } else if cmd == "log" || cmd.starts_with("log ") {
        let n = cmd.split_whitespace().nth(1).map(|v| atoi_safe(v, 60)).unwrap_or(60);
        read_log_tail(&ctx.log_path, n)
    } else {
        dispatch_to_main(ctx, cmd, None)
    };
    let body = if out.is_empty() { "ok\n" } else { out.as_str() };
    let _ = s.set_write_timeout(Some(SOCK_TIMEOUT));
    let _ = s.write_all(body.as_bytes());
}

// ------------------------------------------------------------------- http ----
struct Conn {
    stream: TcpStream,
    cors: String,
    deadline: Option<Instant>,
}

impl Write for Conn {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let d = *self.deadline.get_or_insert_with(|| Instant::now() + HTTP_WRITE_TIMEOUT);
        let left = d.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout"));
        }
        self.stream.set_write_timeout(Some(left))?;
        self.stream.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

fn send_with(s: &mut Conn, status: &str, body: &[u8], ctype: &str, cache: &str, extra_hdr: &str) {
    let hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Cache-Control: {}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n{}Connection: close\r\n\r\n",
        status,
        ctype,
        body.len(),
        s.cors,
        cache,
        extra_hdr
    );
    let _ = s.write_all(hdr.as_bytes());
    let _ = s.write_all(body);
}

fn send(s: &mut Conn, status: &str, body: &[u8], ctype: &str, cache: &str) {
    send_with(s, status, body, ctype, cache, "");
}

fn text(s: &mut Conn, status: &str, body: &str) {
    send(s, status, body.as_bytes(), "text/plain; charset=utf-8", "no-store");
}

fn serve_file(s: &mut Conn, web_dir: &str, http_port: i32, name: &str) {
    let path = format!("{}/{}", web_dir, name);
    match fs::read(&path) {
        Ok(b) if b.len() <= 4 * 1024 * 1024 => {
            if name.ends_with(".html") {
                let csp = format!(
                    "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' ksu: blob: data: http://127.0.0.1:{p}; connect-src 'self' http://127.0.0.1:{p}; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
                    p = http_port
                );
                let extra = format!("Content-Security-Policy: {}\r\n", csp);
                send_with(s, "200 OK", &b, "text/html; charset=utf-8", "no-store", &extra);
            } else if name.ends_with(".css") {
                send(s, "200 OK", &b, "text/css; charset=utf-8", "no-store");
            } else {
                send(s, "200 OK", &b, "application/javascript; charset=utf-8", "no-store");
            }
        }
        _ => text(s, "404 Not Found", "err=no_webroot\n"),
    }
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() {
            out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("00"), 16).unwrap_or(0));
            i += 3;
        } else {
            out.push(if b[i] == b'+' { b' ' } else { b[i] });
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn q(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        if k != key {
            return None;
        }
        let v = url_decode(v);
        (!v.is_empty() && v.len() <= 256 && !v.chars().any(|c| c.is_whitespace() || c.is_control())).then_some(v)
    })
}

fn http_handle_bg(stream: TcpStream, ctx: &ServerCtx) {
    let _ = stream.set_nonblocking(false);
    let mut s = Conn { stream, cors: String::new(), deadline: None };
    let deadline = Instant::now() + HTTP_READ_TIMEOUT;
    let mut req = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || s.stream.set_read_timeout(Some(left)).is_err() {
            return text(&mut s, "408 Request Timeout", "err=request_timeout\n");
        }
        let mut chunk = [0u8; 1024];
        match s.stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => req.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return text(&mut s, "408 Request Timeout", "err=request_timeout\n"),
        }
        if req.len() > MAX_HTTP_HEADER {
            return text(&mut s, "431 Request Header Fields Too Large", "err=header_too_large\n");
        }
        if req.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let Ok(textreq) = std::str::from_utf8(&req) else { return text(&mut s, "400 Bad Request", "err=bad_request\n") };
    let (header, body) = textreq.split_once("\r\n\r\n").unwrap_or(("", ""));
    let mut lines = header.split("\r\n");
    let parts: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
    if parts.len() != 3 || parts[2] != "HTTP/1.1" || !parts[1].starts_with('/') || !body.is_empty() {
        return text(&mut s, "400 Bad Request", "err=bad_request\n");
    }
    let (method, rawpath) = (parts[0], parts[1]);
    let (mut host, mut origin, mut token, mut req_method, mut req_headers) = (None, None, None, None, None);
    for line in lines {
        let (name, value) = match line.split_once(':') {
            Some((n, v))
                if !n.is_empty()
                    && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && !v.bytes().any(|b| (b < 32 && b != b'\t') || b == 127) =>
            {
                (n, v.trim())
            }
            _ => return text(&mut s, "400 Bad Request", "err=bad_header\n"),
        };
        let slot = match name.to_ascii_lowercase().as_str() {
            "host" => Some(&mut host),
            "origin" => Some(&mut origin),
            "x-feather-token" => Some(&mut token),
            "access-control-request-method" => Some(&mut req_method),
            "access-control-request-headers" => Some(&mut req_headers),
            "content-length" if value != "0" => return text(&mut s, "400 Bad Request", "err=body_not_supported\n"),
            "transfer-encoding" => return text(&mut s, "400 Bad Request", "err=body_not_supported\n"),
            _ => None,
        };
        if let Some(slot) = slot {
            if slot.replace(value).is_some() {
                return text(&mut s, "400 Bad Request", "err=duplicate_header\n");
            }
        }
    }
    if !host.map(loopback_host).unwrap_or(false) {
        return text(&mut s, "403 Forbidden", "err=bad_host\n");
    }
    if let Some(o) = origin {
        if !allowed_origin(o) {
            return text(&mut s, "403 Forbidden", "err=bad_origin\n");
        }
        s.cors = format!("Access-Control-Allow-Origin: {}\r\nVary: Origin\r\n", o);
    }
    if method == "OPTIONS" {
        let headers_ok = req_headers
            .map(|h| h.split(',').all(|x| matches!(x.trim().to_ascii_lowercase().as_str(), "x-feather-token" | "content-type")))
            .unwrap_or(true);
        if !matches!(req_method, Some("GET") | Some("POST")) || !headers_ok {
            return text(&mut s, "403 Forbidden", "err=bad_preflight\n");
        }
        s.cors.push_str("Access-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: X-Feather-Token, Content-Type\r\nAccess-Control-Allow-Private-Network: true\r\nAccess-Control-Max-Age: 600\r\n");
        return send(&mut s, "204 No Content", b"", "text/plain", "no-store");
    }
    if method != "GET" && method != "POST" {
        return text(&mut s, "405 Method Not Allowed", "err=method_not_allowed\n");
    }
    let (path, query) = rawpath.split_once('?').unwrap_or((rawpath, ""));
    match path {
        "/" | "/index.html" => return serve_file(&mut s, &ctx.web_dir, ctx.http_port, "index.html"),
        "/style.css" => return serve_file(&mut s, &ctx.web_dir, ctx.http_port, "style.css"),
        "/app.js" => return serve_file(&mut s, &ctx.web_dir, ctx.http_port, "app.js"),
        "/favicon.ico" => return send(&mut s, "204 No Content", b"", "image/x-icon", "max-age=86400"),
        "/version" => return text(&mut s, "200 OK", &format!("{} ({})\n", APP_VER, APP_VC)),
        _ => {}
    }
    if !token.map(|t| token_matches(&ctx.web_token, t)).unwrap_or(false) {
        return text(&mut s, "403 Forbidden", "err=unauthorized\n");
    }
    // 纯只读文件/异步抠图路由直接在工作线程完成，不打扰实时控制线程
    match path {
        "/rules" => {
            let t = fs::read_to_string(&ctx.rules_path).unwrap_or_default();
            return text(&mut s, "200 OK", &t);
        }
        "/log" => {
            let n = q(query, "n").map(|v| atoi_safe(&v, 60)).unwrap_or(60);
            return text(&mut s, "200 OK", &read_log_tail(&ctx.log_path, n));
        }
        "/icon" => {
            let Some(pk) = q(query, "p").filter(|p| pkg_ok(p)) else {
                return text(&mut s, "400 Bad Request", "err=bad_pkg\n");
            };
            let force = matches!(q(query, "r").as_deref(), Some("1") | Some("force"));
            if !force {
                if let Some(b) = crate::icon::cached_in(&ctx.icons_dir, &pk) {
                    if b.len() <= 4 * 1024 * 1024 {
                        return send(&mut s, "200 OK", &b, img_ctype(&b), "private, max-age=3600");
                    }
                }
            }
            return if crate::icon::spawn_extract_in(&ctx.icons_dir, &pk, force) {
                text(&mut s, "404 Not Found", "err=pending\n")
            } else {
                text(&mut s, "404 Not Found", "err=no_icon\n")
            };
        }
        "/apps" => {
            let pkgs = fetch_pm_packages();
            let out = dispatch_to_main(ctx, "apps".into(), Some(pkgs));
            return text(&mut s, "200 OK", &out);
        }
        _ => {}
    }
    let cmd: String = match path {
        "/status" => "status".into(),
        "/doctor" => "doctor".into(),
        "/apply" => "apply".into(),
        "/restore" => "restore".into(),
        "/restore-sched" => "restore-sched".into(),
        "/labels" => "labels".into(),
        "/apprule" => match q(query, "p") {
            Some(p) if pkg_ok(&p) => format!("apprule {}", p),
            Some(_) => return text(&mut s, "400 Bad Request", "err=bad_pkg\n"),
            None => "apprule".into(),
        },
        "/adpf" => "adpf".into(),
        "/corealloc" => "corealloc status".into(),
        "/corealloc/rules" => "corealloc rules".into(),
        "/corealloc/app" => match q(query, "p") {
            Some(p) if pkg_ok(&p) => format!("corealloc app {}", p),
            _ => return text(&mut s, "400 Bad Request", "err=bad_pkg\n"),
        },
        "/corealloc/set" => match (q(query, "p"), q(query, "s")) {
            (Some(p), Some(spec)) if pkg_ok(&p) => format!("corealloc set {} {}", p, spec),
            _ => return text(&mut s, "400 Bad Request", "err=bad_query\n"),
        },
        "/corealloc/add" => match q(query, "r") {
            Some(r) => format!("corealloc add {}", r),
            None => return text(&mut s, "400 Bad Request", "err=bad_query\n"),
        },
        "/corealloc/del" => match q(query, "r") {
            Some(r) => format!("corealloc del {}", r),
            None => return text(&mut s, "400 Bad Request", "err=bad_query\n"),
        },
        "/corealloc/presets" => "corealloc presets".into(),
        "/corealloc/preset" => match (q(query, "p"), q(query, "id")) {
            (Some(p), Some(id)) if pkg_ok(&p) => format!("corealloc preset {} {}", p, id),
            _ => return text(&mut s, "400 Bad Request", "err=bad_query\n"),
        },
        "/charge" => "charge".into(),
        "/chglog" => "chglog list".into(),
        "/chglog/read" => format!("chglog read {}", q(query, "f").unwrap_or_else(|| "latest".into())),
        "/chglog/del" => match q(query, "f") {
            Some(f) if crate::chglog::validate_csv_name(&f) => format!("chglog del {}", f),
            _ => return text(&mut s, "400 Bad Request", "err=bad_file\n"),
        },
        "/power" => "power".into(),
        "/boost" => "boost".into(),
        "/masks" => "masks".into(),
        "/games" => "pkg list".into(),
        "/games/add" | "/games/del" => match q(query, "p") {
            Some(p) if pkg_ok(&p) => format!("pkg {} {}", if path.ends_with("add") { "add" } else { "del" }, p),
            _ => return text(&mut s, "400 Bad Request", "err=bad_pkg\n"),
        },
        "/mode" => match q(query, "m") {
            Some(m) => format!("mode {}", m),
            None => return text(&mut s, "400 Bad Request", "err=missing_mode\n"),
        },
        "/set" => match (q(query, "k"), q(query, "v")) {
            (Some(k), Some(v)) => format!("set {} {}", k, v),
            _ => return text(&mut s, "400 Bad Request", "err=bad_query\n"),
        },
        "/app" => {
            let Some(pk) = q(query, "p").filter(|p| pkg_ok(p)) else {
                return text(&mut s, "400 Bad Request", "err=bad_pkg\n");
            };
            if q(query, "op").as_deref() == Some("del") {
                format!("app del {}", pk)
            } else {
                let num = |k: &str, d: i32| q(query, k).map(|v| atoi_safe(&v, d)).unwrap_or(d);
                format!(
                    "app set {} {} {} {} {} {}",
                    pk,
                    q(query, "m").unwrap_or("custom".into()),
                    num("a", 100),
                    num("b", 100),
                    num("c", 0),
                    num("d", 1)
                )
            }
        }
        _ => return text(&mut s, "404 Not Found", "err=not_found\n"),
    };
    let out = dispatch_to_main(ctx, cmd, None);
    text(&mut s, "200 OK", &out);
}
