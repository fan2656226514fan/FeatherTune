// ============================================================================
//  net.rs —— 独立本地控制面服务线程（纯 UNIX Domain Socket，零网络端口）
//
//  v5.1 安全精简架构：
//    * 彻底移除 127.0.0.1 TCP/HTTP 网络监听端口与 webui.token，零对外/回环端口暴露；
//    * 仅监听 0600 root 专属的 UNIX 域套接字（/data/adb/feather/control.sock），
//      配合独立有界工作线程（MAX_WORKERS=8）承载耗时命令（pm list packages -3）与
//      Markdown 日志读取，确保实时 sched_ext 主循环零阻塞、零抖动。
// ============================================================================
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::state::st;
use crate::util::*;

const SOCK_TIMEOUT: Duration = Duration::from_secs(1);
const REPLY_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_SOCK_CMD: usize = 4096;
const MAX_WORKERS: usize = 8;

pub struct SrvReq {
    pub cmd: String,
    pub pm_pkgs: Option<Vec<String>>,
    pub reply: mpsc::SyncSender<String>,
}

#[derive(Clone)]
struct ServerCtx {
    log_path: String,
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

/// 启动独立本地 UNIX Socket 控制面服务线程（零 TCP 端口）
pub fn start_server(req_tx: mpsc::SyncSender<SrvReq>, wake_wr: i32) -> ServerHandle {
    let sock_path = st().p.sock.clone();
    let log_path = st().p.log.clone();

    let lsock = sock_listen_at(&sock_path);
    if lsock.is_none() {
        logmsg("socket: control.sock 绑定失败");
    }

    let mut stop_fds = [-1 as CInt; 2];
    if unsafe { pipe2(stop_fds.as_mut_ptr(), O_CLOEXEC | O_NONBLOCK) } != 0 {
        stop_fds = [-1, -1];
    }
    let (stop_rd, stop_wr) = (stop_fds[0], stop_fds[1]);

    let ctx = ServerCtx {
        log_path,
        req_tx,
        wake_wr,
    };

    let join = std::thread::Builder::new()
        .name("feather-srv".into())
        .spawn(move || server_loop(ctx, lsock, stop_rd))
        .ok();

    ServerHandle { stop_wr, join }
}

fn server_loop(ctx: ServerCtx, lsock: Option<UnixListener>, stop_rd: i32) {
    let active = Arc::new(AtomicUsize::new(0));

    loop {
        let mut fds: Vec<PollFd> = Vec::with_capacity(2);
        let mut kinds: Vec<u8> = Vec::with_capacity(2);
        if stop_rd >= 0 {
            fds.push(PollFd { fd: stop_rd, events: POLLIN, revents: 0 });
            kinds.push(0);
        }
        if let Some(l) = lsock.as_ref() {
            fds.push(PollFd { fd: l.as_raw_fd(), events: POLLIN, revents: 0 });
            kinds.push(1);
        }
        if fds.is_empty() {
            break;
        }
        let n = unsafe { poll(fds.as_mut_ptr(), fds.len() as u64, 5000) };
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
                    _ => {}
                }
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

/// 在工作线程预取 `pm list packages -3`（最长 10s），绝不阻塞实时调度主线程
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
        read_log_md_tail(&ctx.log_path, n)
    } else {
        dispatch_to_main(ctx, cmd, None)
    };
    let body = if out.is_empty() { "ok\n" } else { out.as_str() };
    let _ = s.set_write_timeout(Some(SOCK_TIMEOUT));
    let _ = s.write_all(body.as_bytes());
}
