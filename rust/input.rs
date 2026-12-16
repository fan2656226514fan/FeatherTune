// ============================================================================
//  input.rs —— 触摸屏 / 电源键事件（只读，不 EVIOCGRAB，不影响系统输入）
//
//  思路来自 uperf 的交互提示与 Android PowerHAL 的 INTERACTION hint：
//  手指在屏幕上时放开日常上限，离手 touch_hold_ms 后再收紧。
//  为了不让滑动产生大量唤醒，每次读完触摸设备后静默 250ms 再加入 poll，
//  滑动期间守护进程每秒最多醒约 4 次。
// ============================================================================
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

use crate::state::{st, InputDev};
use crate::util::*;

const MUTE: Duration = Duration::from_millis(250);
const EV_KEY: u16 = 0x01;
const BTN_TOUCH: u16 = 0x14a;
const KEY_POWER: u16 = 116;
const KEY_WAKEUP: u16 = 143;
const ABS_MT_POSITION_X: usize = 0x35;
const ABS_MT_POSITION_Y: usize = 0x36;

/// capabilities 文件是十六进制 long 数组，最高位在前
fn bit_set(words: &str, bit: usize) -> bool {
    let ws: Vec<&str> = words.split_whitespace().rev().collect();
    let (w, b) = (bit / 64, bit % 64);
    ws.get(w).and_then(|s| u64::from_str_radix(s, 16).ok()).map(|v| v & (1u64 << b) != 0).unwrap_or(false)
}

pub fn scan() {
    if st().input.scanned {
        return;
    }
    st().input.scanned = true;
    let dir = format!("{}/class/input", st().p.sys);
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("event"))
        .collect();
    names.sort_by_key(|n| n.trim_start_matches("event").parse::<u32>().unwrap_or(999));
    for n in names {
        if st().input.devs.len() >= 6 {
            break;
        }
        let base = format!("{}/{}/device", dir, n);
        let abs = rdline(&format!("{}/capabilities/abs", base)).unwrap_or_default();
        let key = rdline(&format!("{}/capabilities/key", base)).unwrap_or_default();
        let touch = bit_set(&abs, ABS_MT_POSITION_X) && bit_set(&abs, ABS_MT_POSITION_Y);
        let power = bit_set(&key, KEY_POWER as usize);
        if !touch && !power {
            continue;
        }
        let path = format!("{}/input/{}", st().p.dev, n);
        if st().input.devs.iter().any(|d| d.path == path) {
            continue; // 重新扫描时跳过已打开的设备
        }
        let file = match OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(&path) {
            Ok(f) => f,
            Err(e) => {
                logv(&format!("input: 打开 {} 失败: {}", path, e));
                continue;
            }
        };
        let name = rdline(&format!("{}/name", base)).unwrap_or_else(|| n.clone());
        if touch {
            st().input.touch_ok = true;
        }
        if power {
            st().input.key_ok = true;
        }
        logv(&format!("input: {} ({}) touch={} power={}", path, name, touch, power));
        st().input.devs.push(InputDev { file, path, name, touch, power, muted_until: None });
    }
}

/// 当前应加入 poll 的设备：(fd, 下标)
pub fn poll_set(now: Instant) -> Vec<(i32, usize)> {
    let touch_wanted = st().c.touch_aware != 0;
    st().input
        .devs
        .iter()
        .enumerate()
        .filter(|(_, d)| {
            let needed = d.power || (d.touch && touch_wanted);
            let unmuted = d.power || d.muted_until.map(|t| now >= t).unwrap_or(true);
            needed && unmuted
        })
        .map(|(i, d)| (d.file.as_raw_fd(), i))
        .collect()
}

pub fn next_unmute(now: Instant) -> Option<Instant> {
    st().input.devs.iter().filter_map(|d| d.muted_until).filter(|&t| t > now).min()
}

#[derive(Default)]
pub struct Hit {
    pub touch: bool,
    pub down: Option<bool>,
    pub power: bool,
    pub dead: bool,
}

/// 读空某个设备的事件队列（避免跨 `st()` 重叠借用）
pub fn handle(idx: usize, now: Instant) -> Hit {
    let mut hit = Hit::default();
    let (fd, is_touch, is_power) = match st().input.devs.get(idx) {
        Some(d) => (d.file.as_raw_fd(), d.touch, d.power),
        None => return hit,
    };
    let mut buf = [0u8; 24 * 64];
    let mut count = 0u64;
    let mut saw_touch_activity = false;
    loop {
        let n = unsafe { read(fd, buf.as_mut_ptr() as *mut std::ffi::c_void, buf.len()) };
        if n == 0 {
            hit.dead = true; // 设备消失 / 测试 FIFO 没有写端
            break;
        }
        if n < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err != 11 && err != 4 {
                hit.dead = true; // 非 EAGAIN/EINTR
            }
            break;
        }
        let n = n as usize;
        let mut off = 0;
        while off + 24 <= n {
            let ty = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]);
            let code = u16::from_ne_bytes([buf[off + 18], buf[off + 19]]);
            let val = i32::from_ne_bytes(buf[off + 20..off + 24].try_into().unwrap());
            if is_power && ty == EV_KEY && (code == KEY_POWER || code == KEY_WAKEUP) && val == 1 {
                hit.power = true;
            }
            if is_touch {
                if ty == EV_KEY && code == BTN_TOUCH {
                    hit.down = Some(val != 0);
                    if val != 0 {
                        saw_touch_activity = true;
                    }
                } else if ty != 0 {
                    saw_touch_activity = true;
                }
            }
            off += 24;
        }
        count += (n / 24) as u64;
        if n < buf.len() {
            break;
        }
    }
    hit.touch = saw_touch_activity || hit.down.is_some();
    if is_touch && !is_power && !hit.dead {
        if let Some(dev) = st().input.devs.get_mut(idx) {
            dev.muted_until = Some(now + MUTE);
        }
    }
    st().input.events += count;
    if hit.dead {
        let name = st().input.devs.remove(idx).name;
        st().input.touch_ok = st().input.devs.iter().any(|d| d.touch);
        st().input.key_ok = st().input.devs.iter().any(|d| d.power);
        logv(&format!("input: 设备 {} 已失效，移除", name));
    }
    hit
}

/// 触摸屏或电源键缺失时周期性重新扫描（驱动晚注册、设备重建）
pub fn rescan_if_needed() {
    let need_touch = !st().input.touch_ok && st().c.touch_aware != 0;
    let need_key = !st().input.key_ok;
    if need_touch || need_key {
        st().input.scanned = false;
        scan();
    }
}
