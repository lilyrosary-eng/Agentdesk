//! 控制台输入通道：绕开窗口消息，直接往目标控制台的**输入缓冲区**写记录。
//!
//! 为什么必须单独开一条路：实测（真 Windows 10 24H2）往 conhost 窗口投 `WM_CHAR` 完全无效——
//! 不是"看起来没反应"，而是命令根本没执行（探针文件不生成）。控制台应用读的是
//! `ReadConsoleInput`，不是窗口消息；`SendInput` 又在隐藏桌面上恒 err=5（不是输入桌面）。
//!
//! 可行的用户态做法：`FreeConsole` → `AttachConsole(目标 pid)` → `GetStdHandle(STD_INPUT_HANDLE)`
//! → `WriteConsoleInputW(KEY_EVENT_RECORD)`。全程不需要驱动、不需要提权；
//! 限制是必须同会话（我们的子进程就在同会话的隐藏桌面里，满足）。
//!
//! 两个必须留意的副作用，都在代码里处理了：
//! 1. 控制台归属是**进程级**的，多个任务的注入线程会抢 → 整体上一把锁串行化；
//!    挂上之后不反复 detach（`ATTACHED_PID` 缓存），换目标时才 FreeConsole 重挂 ——
//!    逐字符 attach 一次实测要 60 多个来回，既慢又容易撞别人的输入。
//! 2. 挂上别人的控制台以后，**本进程的标准输出会指向那个控制台**，日志再打 stdout
//!    就等于往目标终端里写字。所以 `util::log` 在 `con::attached()` 之后只写文件。

use crate::util;
use crate::win::*;
use std::sync::Mutex;

/// 串行化"挂到某个控制台"的窗口期
static CON_LOCK: Mutex<()> = Mutex::new(());
/// 当前已经挂到谁的控制台（0 = 没挂）。控制台归属是进程级，一次只可能挂一个。
static ATTACHED_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// 首次成功打一条明细，之后只在失败/丢事件时说话（逐字符调用会刷屏）
static CON_OK_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn attached() -> bool {
    ATTACHED_PID.load(std::sync::atomic::Ordering::Relaxed) != 0
}

pub const KEY_EVENT: u16 = 0x0001;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KeyEventRecord {
    pub b_key_down: i32,
    pub w_repeat_count: u16,
    pub w_virtual_key_code: u16,
    pub w_virtual_scan_code: u16,
    /// union { WCHAR UnicodeChar; ... } 只取 WCHAR 那半（2 字节，和真实 KEY_EVENT_RECORD 一致）
    pub unicode_char: u16,
    pub dw_control_key_state: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct InputRecord {
    pub event_type: u16,
    /// KEY_EVENT_RECORD 是 16 字节、4 字节对齐，所以这里补 2 字节，整体 20 字节
    _pad: u16,
    pub key: KeyEventRecord,
}

const _: () = assert!(std::mem::size_of::<KeyEventRecord>() == 16, "KEY_EVENT_RECORD 必须是 16 字节");
const _: () = assert!(std::mem::size_of::<InputRecord>() == 20, "INPUT_RECORD 必须是 20 字节");

fn rec_key(k: KeyEventRecord) -> InputRecord {
    InputRecord { event_type: KEY_EVENT, _pad: 0, key: k }
}

// 控制台按键状态位（wincon.h 的真实值，别猜）：
//   RIGHT_ALT 0x1 / LEFT_ALT 0x2 / RIGHT_CTRL 0x4 / LEFT_CTRL 0x8 / SHIFT 0x10 / ENHANCED 0x100
// 这里曾经把 SHIFT 写成 0x0004 —— 那是 RIGHT_CTRL_PRESSED，
// 于是所有大写和符号都被控制台当成 Ctrl+键（截图里能看到 `Set-ontent -^Path` 这种 ^X 回显）。
const SHIFT_PRESSED: u32 = 0x0010;
const ENHANCED_KEY: u32 = 0x0100;

/// 在目标控制台里执行一段写入；成功返回写入的事件数。
fn with_console<T>(pid: u32, f: impl FnOnce(HANDLE) -> (T, u32)) -> Result<T, u32> {
    // 中毒也要继续跑：这里唯一的 panic 源是内部逻辑，卡死注入比恢复更糟
    let _g = match CON_LOCK.lock() {
        Ok(g) => g,
        Err(e) => {
            util::log("[con] 控制台锁中毒，继续用（不阻塞注入）");
            e.into_inner()
        }
    };
    unsafe {
        let cur = ATTACHED_PID.load(std::sync::atomic::Ordering::Relaxed);
        if cur != pid {
            // 换目标（或第一次）：必须先脱开当前控制台。
            // 本进程是控制台程序，启动时自带一个控制台 —— 不脱开 AttachConsole 会直接
            // 返回 ERROR_ACCESS_DENIED(5)，这是文档写明的行为。
            // 已经脱开过再调一次会拿到 ERROR_INVALID_HANDLE(6)，那是正常现象，不报警。
            if FreeConsole() == 0 {
                let e = GetLastError();
                if e != 6 {
                    util::log(&format!("[con] FreeConsole 失败 err={e}（继续尝试 attach）"));
                }
            }
            if AttachConsole(pid) == 0 {
                let e = GetLastError();
                util::log(&format!("[con] AttachConsole(pid={pid}) 失败 err={e}"));
                ATTACHED_PID.store(0, std::sync::atomic::Ordering::Relaxed);
                return Err(e);
            }
            ATTACHED_PID.store(pid, std::sync::atomic::Ordering::Relaxed);
            util::log(&format!("[con] 已挂到 pid={pid} 的控制台（本进程标准输出随后会指向它，日志改走文件）"));
        }
        let h = GetStdHandle(STD_INPUT_HANDLE);
        if h.is_null() || h as isize == -1 {
            let e = GetLastError();
            util::log(&format!("[con] 拿不到控制台输入句柄 err={e}"));
            ATTACHED_PID.store(0, std::sync::atomic::Ordering::Relaxed);
            return Err(if e == 0 { 6 } else { e });
        }
        let (out, err) = f(h);
        if err != 0 {
            return Err(err);
        }
        Ok(out)
    }
}

/// 往目标控制台写一串字符（逐字符 down+up）。返回写入的键事件数。
pub fn type_text(pid: u32, s: &str) -> Result<usize, u32> {
    let mut recs: Vec<InputRecord> = Vec::with_capacity(s.len() * 2);
    for ch in s.encode_utf16() {
        let c = ch as u8 as char;
        let (vk, shift, enhanced) = if (c as u32) < 0x20 {
            // 控制字符：回车/Tab/退格有固定 vk，其余按 0 交给 UnicodeChar
            match ch {
                0x0D | 0x0A => (0x0Du16, false, false),
                0x09 => (0x09, false, false),
                0x08 => (0x08, false, false),
                _ => (0, false, false),
            }
        } else {
            unsafe {
                let r = VkKeyScanW(ch as i16);
                if r == -1 {
                    (0, false, false)
                } else {
                    let r = r as u16;
                    ((r & 0xFF) as u16, (r >> 8) & 1 == 1, false)
                }
            }
        };
        if vk == 0 && (c as u32) >= 0x20 {
            util::log(&format!("[con] 字符 U+{ch:04X} 找不到 vk，只送 UnicodeChar"));
        }
        let scan = if vk != 0 { unsafe { MapVirtualKeyW(vk as u32, 0) as u16 } } else { 0 };
        let mut state = if shift { SHIFT_PRESSED } else { 0 };
        if enhanced {
            state |= ENHANCED_KEY;
        }
        recs.push(rec_key(KeyEventRecord {
            b_key_down: 1,
            w_repeat_count: 1,
            w_virtual_key_code: vk,
            w_virtual_scan_code: scan,
            unicode_char: ch,
            dw_control_key_state: state,
        }));
        recs.push(rec_key(KeyEventRecord {
            b_key_down: 0,
            w_repeat_count: 1,
            w_virtual_key_code: vk,
            w_virtual_scan_code: scan,
            unicode_char: ch,
            dw_control_key_state: state,
        }));
    }
    let n = recs.len();
    with_console(pid, |h| {
        let mut written = 0u32;
        let ok = unsafe { WriteConsoleInputW(h, recs.as_ptr(), n as u32, &mut written) };
        if ok == 0 {
            (0usize, unsafe { GetLastError() })
        } else {
            (written as usize, 0)
        }
    })
    .map(|w| {
        if !CON_OK_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            util::log(&format!("[con] 首次写入成功：提交 {n} 条事件，实际写入 {w} 条"));
        }
        if w != n as usize {
            util::log(&format!("[con] 只写进 {w}/{} 个键事件（部分丢失）", n));
        }
        w
    })
}

/// 往目标控制台写一个虚拟键（用于 enter/esc/功能键）。
pub fn press_key(pid: u32, vk: u16, down: bool) -> Result<(), u32> {
    let scan = unsafe { MapVirtualKeyW(vk as u32, 0) as u16 };
    let recs = [
        rec_key(KeyEventRecord {
            b_key_down: 1,
            w_repeat_count: 1,
            w_virtual_key_code: vk,
            w_virtual_scan_code: scan,
            unicode_char: 0,
            dw_control_key_state: 0,
        }),
        rec_key(KeyEventRecord {
            b_key_down: 0,
            w_repeat_count: 1,
            w_virtual_key_code: vk,
            w_virtual_scan_code: scan,
            unicode_char: 0,
            dw_control_key_state: 0,
        }),
    ];
    let n = if down { 2 } else { 1 };
    with_console(pid, |h| {
        let mut written = 0u32;
        let ok = unsafe { WriteConsoleInputW(h, recs.as_ptr(), n as u32, &mut written) };
        if ok == 0 {
            ((), unsafe { GetLastError() })
        } else {
            ((), 0)
        }
    })
}
