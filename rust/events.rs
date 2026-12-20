// ============================================================================
//  events.rs —— inotify 事件源
//
//  * top-app/cgroup.procs：ActivityManager 写入它（vfs_write → fsnotify_modify），
//    应用切换在毫秒级唤醒守护进程，不再依赖每秒轮询；
//  * 数据目录：配置文件保存、stop 标记；
//  * 模块目录：管理器创建 disable / remove 标记；
//  * 背光：显示 HAL 通过 sysfs 写亮度时可立即感知亮灭屏（不保证所有机型触发）。
//  inotify 只是加速器：任何一路失效，周期 tick 仍会按轮询得到同样结果。
// ============================================================================
use std::ffi::CString;

use crate::state::st;
use crate::util::*;

const IN_MODIFY: u32 = 0x2;
const IN_CLOSE_WRITE: u32 = 0x8;
const IN_MOVED_TO: u32 = 0x80;
const IN_CREATE: u32 = 0x100;
const IN_DELETE: u32 = 0x200;
const IN_NONBLOCK: i32 = 0o4000;
const IN_CLOEXEC: i32 = 0o2000000;

#[derive(Default, Clone, Copy)]
pub struct Flags {
    pub fg: bool,
    pub cfg: bool,
    pub stop: bool,
    pub screen: bool,
}

fn add(fd: i32, path: &str, mask: u32) -> i32 {
    match CString::new(path) {
        Ok(c) => unsafe { inotify_add_watch(fd, c.as_ptr(), mask) },
        Err(_) => -1,
    }
}

pub fn init() {
    let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
    if fd < 0 {
        logmsg("events: inotify 不可用，退回周期轮询");
        return;
    }
    let ev = &mut st().ev;
    ev.ino_fd = fd;
    let topapp = crate::fg::topapp_procs_path();
    let w = add(fd, &topapp, IN_MODIFY);
    if w >= 0 {
        st().ev.wd_topapp = w;
    }
    let data = st().p.data.clone();
    // 监听数据目录用于配置变更与 stop 标记（drain 中按白名单过滤，避免日志/状态/csv 写入反复触发）
    st().ev.wd_data = add(fd, &data, IN_CLOSE_WRITE | IN_MOVED_TO | IN_CREATE | IN_DELETE);
    let moddir = st().p.moddir.clone();
    if is_dir(&moddir) {
        st().ev.wd_mod = add(fd, &moddir, IN_CREATE | IN_MOVED_TO);
    }
    let bright = st().p.bright.clone();
    if !bright.is_empty() {
        st().ev.wd_bright = add(fd, &bright, IN_MODIFY | IN_CLOSE_WRITE);
    }
    st().ev.ok = true;
    logv(&format!(
        "events: inotify topapp={} data={} mod={} bright={}",
        st().ev.wd_topapp >= 0,
        st().ev.wd_data >= 0,
        st().ev.wd_mod >= 0,
        st().ev.wd_bright >= 0
    ));
}

pub fn close_and_reset() {
    let fd = st().ev.ino_fd;
    if fd >= 0 {
        unsafe { close(fd) };
    }
    st().ev = crate::state::EventState {
        ino_fd: -1,
        wd_topapp: -1,
        wd_data: -1,
        wd_mod: -1,
        wd_bright: -1,
        ok: false,
    };
}

pub fn fd() -> i32 {
    st().ev.ino_fd
}

/// 读空 inotify 队列，汇总成标志位
pub fn drain() -> Flags {
    let mut f = Flags::default();
    let fd = st().ev.ino_fd;
    if fd < 0 {
        return f;
    }
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe { read(fd, buf.as_mut_ptr() as *mut std::ffi::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        let n = n as usize;
        let mut off = 0usize;
        while off + 16 <= n {
            let wd = i32::from_ne_bytes(buf[off..off + 4].try_into().unwrap());
            let len = u32::from_ne_bytes(buf[off + 12..off + 16].try_into().unwrap()) as usize;
            let name_end = (off + 16 + len).min(n);
            let raw = &buf[off + 16..name_end];
            let name = String::from_utf8_lossy(raw.split(|&c| c == 0).next().unwrap_or(&[])).to_string();
            let ev = &st().ev;
            if ev.wd_topapp >= 0 && wd == ev.wd_topapp {
                f.fg = true;
            } else if wd == ev.wd_bright {
                f.screen = true;
            } else if wd == ev.wd_data {
                match name.as_str() {
                    "config.ini" | "apps.conf" | "games.conf" | "rules.conf" | "corealloc.conf" | "labels.conf" => f.cfg = true,
                    "stop" => f.stop = true,
                    _ => {}
                }
            } else if wd == ev.wd_mod && (name == "disable" || name == "remove") {
                f.stop = true;
            }
            off += 16 + len;
        }
    }
    f
}
