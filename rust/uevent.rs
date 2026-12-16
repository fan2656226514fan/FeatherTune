// ============================================================================
//  uevent.rs —— Linux 内核 NETLINK_KOBJECT_UEVENT 充电插拔事件监听
//
//  非阻塞 AF_NETLINK / NETLINK_KOBJECT_UEVENT (group=1) 直接接入守护进程
//  单线程 poll() 循环：仅验证 nl_pid == 0（内核多播），收到 SUBSYSTEM=power_supply
//  事件后立即唤醒电源状态刷新、控充与充电曲线采样，毫秒级响应插拔且空闲 0 唤醒。
// ============================================================================
use crate::state::st;
use crate::util::*;

const AF_NETLINK: CInt = 16;
const SOCK_DGRAM: CInt = 2;
const SOCK_NONBLOCK: CInt = 0o4000;
const SOCK_CLOEXEC: CInt = 0o2000000;
const NETLINK_KOBJECT_UEVENT: CInt = 15;
const NL_GROUP_KERNEL: u32 = 1;
const SOL_SOCKET: CInt = 1;
const SO_RCVBUF: CInt = 8;
const RCVBUF_SZ: CInt = 128 * 1024;
const EAGAIN: i32 = 11;
const EINTR: i32 = 4;
const ENOBUFS: i32 = 105;

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrNl {
    nl_family: u16,
    nl_pad: u16,
    nl_pid: u32,
    nl_groups: u32,
}

extern "C" {
    fn socket(domain: CInt, ty: CInt, protocol: CInt) -> CInt;
    fn setsockopt(fd: CInt, level: CInt, optname: CInt, optval: *const std::ffi::c_void, optlen: u32) -> CInt;
    fn bind(fd: CInt, addr: *const SockAddrNl, addrlen: u32) -> CInt;
    fn recvfrom(
        fd: CInt,
        buf: *mut u8,
        len: usize,
        flags: CInt,
        src_addr: *mut SockAddrNl,
        addrlen: *mut u32,
    ) -> isize;
}

#[derive(Default)]
pub struct UeventState {
    pub fd: i32,
    pub ok: bool,
    pub events: u64,
    pub last_online: Option<bool>,
    pub last_status: String,
    pub last_type: String,
}

impl UeventState {
    pub fn fresh() -> Self {
        Self { fd: -1, ..Default::default() }
    }
}

/// 解析内核 NUL 分隔 uevent 数据报：仅匹配 SUBSYSTEM=power_supply
pub fn parse_power_uevent(buf: &[u8]) -> Option<(Option<bool>, Option<String>, Option<String>)> {
    let mut is_ps = false;
    let mut online: Option<bool> = None;
    let mut status: Option<String> = None;
    let mut ps_type: Option<String> = None;
    for part in buf.split(|&b| b == 0) {
        if part == b"SUBSYSTEM=power_supply" {
            is_ps = true;
        } else if let Some(v) = part.strip_prefix(b"POWER_SUPPLY_ONLINE=") {
            if v == b"1" {
                online = Some(true);
            } else if v == b"0" {
                online = Some(false);
            }
        } else if let Some(v) = part.strip_prefix(b"POWER_SUPPLY_STATUS=") {
            let s = String::from_utf8_lossy(v).trim().to_string();
            if !s.is_empty() {
                status = Some(s);
            }
        } else if let Some(v) = part.strip_prefix(b"POWER_SUPPLY_TYPE=") {
            let s = String::from_utf8_lossy(v).trim().to_string();
            if !s.is_empty() {
                ps_type = Some(s);
            }
        }
    }
    if is_ps { Some((online, status, ps_type)) } else { None }
}

pub fn init() {
    // 隔离假 sysfs 回归环境不绑定宿主机真实 netlink，避免宿主机电池事件干扰测试
    if st().p.sys != "/sys" {
        return;
    }
    let fd = unsafe { socket(AF_NETLINK, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT) };
    if fd < 0 {
        logv("uevent: socket(AF_NETLINK) 不可用，回退 sysfs 轮询");
        return;
    }
    let sz: CInt = RCVBUF_SZ;
    unsafe {
        let _ = setsockopt(fd, SOL_SOCKET, SO_RCVBUF, (&sz as *const CInt).cast(), std::mem::size_of::<CInt>() as u32);
    }
    let sa = SockAddrNl {
        nl_family: AF_NETLINK as u16,
        nl_pad: 0,
        nl_pid: 0,
        nl_groups: NL_GROUP_KERNEL,
    };
    if unsafe { bind(fd, &sa, std::mem::size_of::<SockAddrNl>() as u32) } < 0 {
        unsafe { close(fd) };
        logv("uevent: bind(NETLINK_KOBJECT_UEVENT) 失败，回退 sysfs 轮询");
        return;
    }
    st().uev.fd = fd;
    st().uev.ok = true;
    logmsg("uevent: 内核 power_supply 事件监听已就绪");
}

pub fn fd() -> i32 {
    st().uev.fd
}

/// 排空可读的内核 uevent；若包含 power_supply 事件或发生 ENOBUFS 返回 true
pub fn drain() -> bool {
    let f = st().uev.fd;
    if f < 0 {
        return false;
    }
    let mut hit = false;
    let mut buf = [0u8; 4096];
    for _ in 0..32 {
        let mut src = SockAddrNl { nl_family: 0, nl_pad: 0, nl_pid: 1, nl_groups: 0 };
        let mut srclen = std::mem::size_of::<SockAddrNl>() as u32;
        let n = unsafe { recvfrom(f, buf.as_mut_ptr(), buf.len(), 0, &mut src, &mut srclen) };
        if n < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == EINTR {
                continue;
            }
            if err == ENOBUFS {
                hit = true;
                continue;
            }
            if err == EAGAIN {
                break;
            }
            break;
        }
        if n == 0 {
            break;
        }
        if (srclen as usize) < std::mem::size_of::<SockAddrNl>()
            || src.nl_family != AF_NETLINK as u16
            || src.nl_pid != 0
        {
            continue;
        }
        if let Some((online, status, ps_type)) = parse_power_uevent(&buf[..n as usize]) {
            hit = true;
            st().uev.events += 1;
            if let Some(o) = online {
                st().uev.last_online = Some(o);
            }
            if let Some(s) = status {
                st().uev.last_status = s;
            }
            if let Some(t) = ps_type {
                st().uev.last_type = t;
            }
        }
    }
    hit
}

pub fn shutdown() {
    let f = st().uev.fd;
    if f >= 0 {
        unsafe { close(f) };
        st().uev.fd = -1;
        st().uev.ok = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_power_supply_uevent() {
        let msg = b"change@/devices/platform/usb\0SUBSYSTEM=power_supply\0POWER_SUPPLY_NAME=usb\0POWER_SUPPLY_ONLINE=1\0POWER_SUPPLY_TYPE=USB\0POWER_SUPPLY_STATUS=Charging\0";
        let got = parse_power_uevent(msg).expect("should match power_supply");
        assert_eq!(got.0, Some(true));
        assert_eq!(got.1.as_deref(), Some("Charging"));
        assert_eq!(got.2.as_deref(), Some("USB"));

        let other = b"change@/devices/virtual/thermal\0SUBSYSTEM=thermal\0";
        assert!(parse_power_uevent(other).is_none());
    }
}
