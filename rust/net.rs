// ============================================================================
//  net.rs —— UNIX socket 控制口 + 127.0.0.1 HTTP 桥（浏览器 / WebUI 兜底通道）
//
//  安全：socket 0600 仅 root；HTTP 只监听回环，校验 Host / Origin，
//  除静态页面外所有接口都要求 X-Feather-Token（本机其它 App 也能连 127.0.0.1，
//  前台应用记录、日志都属于隐私）。请求头限长、读写超时、禁止请求体。
// ============================================================================
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use crate::cmd::run_cmd;
use crate::icon::img_ctype;
use crate::state::st;
use crate::util::*;

const SOCK_TIMEOUT: Duration = Duration::from_secs(1);
const HTTP_READ_TIMEOUT: Duration = Duration::from_millis(250);
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_HTTP_HEADER: usize = 8192;
const HTML_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' ksu: blob: data: http://127.0.0.1:7891; connect-src 'self' http://127.0.0.1:7891; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";

pub fn sock_listen() -> Option<UnixListener> {
    let p = st().p.sock.clone();
    let _ = fs::remove_file(&p);
    let old = unsafe { umask(0o077) };
    let r = UnixListener::bind(&p);
    unsafe { umask(old) };
    let l = r.ok()?;
    if fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).is_err() {
        let _ = fs::remove_file(&p);
        return None;
    }
    let _ = l.set_nonblocking(true);
    Some(l)
}

pub fn http_listen() -> Option<TcpListener> {
    let _ = web_token();
    let addr = std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, st().http_port as u16);
    match TcpListener::bind(addr) {
        Ok(l) => {
            let _ = l.set_nonblocking(true);
            Some(l)
        }
        Err(e) => {
            st().http_errno = e.raw_os_error().unwrap_or(-1);
            None
        }
    }
}

pub fn sock_handle(s: UnixStream) {
    let mut s = s;
    let _ = s.set_nonblocking(false);
    if s.set_read_timeout(Some(SOCK_TIMEOUT)).is_err() || s.set_write_timeout(Some(SOCK_TIMEOUT)).is_err() {
        return;
    }
    let mut req = [0u8; 512];
    let n = match s.read(&mut req) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let line = String::from_utf8_lossy(&req[..n]).to_string();
    let cmd = line.lines().next().unwrap_or("").trim().to_string();
    if cmd.is_empty() {
        return;
    }
    let mut out = run_cmd(&cmd);
    if out.is_empty() {
        out = "ok\n".into();
    }
    let _ = s.write_all(out.as_bytes());
}

// ------------------------------------------------------------------ token ----
fn load_web_token() -> std::io::Result<String> {
    let path = format!("{}/webui.token", st().p.data);
    let flags = 0x20000 | 0x800; // O_NOFOLLOW | O_NONBLOCK
    let mut file = match fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).custom_flags(flags).open(&path) {
        Ok(mut f) => {
            let mut random = [0u8; 32];
            fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
            let token: String = random.iter().map(|b| format!("{:02x}", b)).collect();
            f.write_all(format!("{}\n", token).as_bytes())?;
            f.sync_all()?;
            return Ok(token);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => fs::OpenOptions::new().read(true).custom_flags(flags).open(&path)?,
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

fn web_token() -> Option<String> {
    if let Some(t) = st().web_token.as_ref() {
        return Some(t.clone());
    }
    match load_web_token() {
        Ok(t) => {
            st().web_token = Some(t.clone());
            Some(t)
        }
        Err(_) => {
            logv("http: webui.token 暂不可用，拒绝需认证接口");
            None
        }
    }
}

fn token_matches(provided: &str) -> bool {
    match web_token() {
        Some(exp) if provided.len() == exp.len() => exp.bytes().zip(provided.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0,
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

fn serve_file(s: &mut Conn, name: &str) {
    let path = format!("{}/{}", st().p.web, name);
    match fs::read(&path) {
        Ok(b) if b.len() <= 4 * 1024 * 1024 => {
            if name.ends_with(".html") {
                let extra = format!("Content-Security-Policy: {}\r\n", HTML_CSP);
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

/// 取查询参数；值里不允许空白与控制字符（它们会改变命令分词）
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

pub fn http_handle(stream: TcpStream) {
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
            Some((n, v)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && !v.bytes().any(|b| (b < 32 && b != b'\t') || b == 127) => (n, v.trim()),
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
        "/" | "/index.html" => return serve_file(&mut s, "index.html"),
        "/style.css" => return serve_file(&mut s, "style.css"),
        "/app.js" => return serve_file(&mut s, "app.js"),
        "/favicon.ico" => return send(&mut s, "204 No Content", b"", "image/x-icon", "max-age=86400"),
        // 版本号用于 WebUI 探测通道，不含隐私
        "/version" => return text(&mut s, "200 OK", &format!("{} ({})\n", crate::state::APP_VER, crate::state::APP_VC)),
        _ => {}
    }
    if !token.map(token_matches).unwrap_or(false) {
        return text(&mut s, "403 Forbidden", "err=unauthorized\n");
    }
    let cmd: String = match path {
        "/status" => "status".into(),
        "/doctor" => "doctor".into(),
        "/apply" => "apply".into(),
        "/restore" => "restore".into(),
        "/restore-sched" => "restore-sched".into(),
        "/labels" => "labels".into(),
        "/apps" => "apps".into(),
        "/adpf" => "adpf".into(),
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
        "/log" => format!("log {}", q(query, "n").map(|v| atoi_safe(&v, 60)).unwrap_or(60)),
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
            let Some(pk) = q(query, "p").filter(|p| pkg_ok(p)) else { return text(&mut s, "400 Bad Request", "err=bad_pkg\n") };
            if q(query, "op").as_deref() == Some("del") {
                format!("app del {}", pk)
            } else {
                let num = |k: &str, d: i32| q(query, k).map(|v| atoi_safe(&v, d)).unwrap_or(d);
                format!("app set {} {} {} {} {} {}", pk, q(query, "m").unwrap_or("custom".into()), num("a", 100), num("b", 100), num("c", 0), num("d", 1))
            }
        }
        "/rules" => {
            let t = fs::read_to_string(&st().p.rules).unwrap_or_default();
            return text(&mut s, "200 OK", &t);
        }
        "/icon" => {
            let Some(pk) = q(query, "p").filter(|p| pkg_ok(p)) else { return text(&mut s, "400 Bad Request", "err=bad_pkg\n") };
            let force = matches!(q(query, "r").as_deref(), Some("1") | Some("force"));
            if !force {
                if let Some(b) = crate::icon::cached(&pk) {
                    if b.len() <= 4 * 1024 * 1024 {
                        return send(&mut s, "200 OK", &b, img_ctype(&b), "private, max-age=3600");
                    }
                }
            }
            // 缓存未命中：后台抠图，不阻塞调度循环
            return if crate::icon::spawn_extract(&pk, force) {
                text(&mut s, "404 Not Found", "err=pending\n")
            } else {
                text(&mut s, "404 Not Found", "err=no_icon\n")
            };
        }
        _ => return text(&mut s, "404 Not Found", "err=not_found\n"),
    };
    let out = run_cmd(&cmd);
    text(&mut s, "200 OK", &out);
}
