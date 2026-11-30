//! 输入注入：一条独立的"桌面绑定线程"。
//!
//! 铁律：`SetThreadDesktop` 必须在**该线程创建任何窗口/钩子之前**调用，
//! 否则会稳定失败 `ERROR_BUSY(170)`——并且失败后 `SendInput` 会静默打偏。
//! 所以这里专门开一条干净线程，一辈子不建窗口，只收指令。

use std::sync::mpsc::{channel, Sender};
use std::thread;

use crate::util::log;
use crate::win::*;

pub struct DeskPtr(pub HDESK);
unsafe impl Send for DeskPtr {}

impl DeskPtr {
    // 必须走方法：闭包按字段精确捕获，`d.0` 会把裸指针直接捕进去而编译失败。
    fn get(&self) -> HDESK {
        self.0
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    /// 绝对坐标（Agent 桌面坐标系）
    Move(i32, i32),
    Button { right: bool, down: bool },
    Wheel(i32),
    Key { vk: u16, scan: u16, ext: bool, up: bool },
    Focus(usize),
}

pub fn start(desk: HDESK) -> Sender<Action> {
    let (tx, rx) = channel::<Action>();
    let d = DeskPtr(desk);
    thread::spawn(move || {
        let hd = d.get();
        let ok = unsafe { SetThreadDesktop(hd) };
        let err = unsafe { GetLastError() };
        if ok == 0 {
            log(&format!("[input] 致命：SetThreadDesktop 失败 err={err}，后续注入会打偏"));
        } else {
            let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
            let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
            log(&format!(
                "[input] 已绑定 Agent 桌面(handle=0x{:x})，该桌面尺寸 {sw}x{sh}",
                hd as usize
            ));
        }
        while let Ok(a) = rx.recv() {
            if let Err(e) = unsafe { apply(a) } {
                log(&format!("[input] 注入失败 {a:?} err={e}"));
            }
        }
        log("[input] 线程退出");
    });
    tx
}

unsafe fn send(inputs: &[INPUT]) -> Result<(), u32> {
    let sent = SendInput(
        inputs.len() as u32,
        inputs.as_ptr(),
        std::mem::size_of::<INPUT>() as i32,
    );
    if sent as usize != inputs.len() {
        return Err(GetLastError());
    }
    Ok(())
}

unsafe fn apply(a: Action) -> Result<(), u32> {
    match a {
        Action::Move(x, y) => move_abs(x, y),
        Action::Button { right, down } => {
            let flag = match (right, down) {
                (false, true) => MOUSEEVENTF_LEFTDOWN,
                (false, false) => MOUSEEVENTF_LEFTUP,
                (true, true) => MOUSEEVENTF_RIGHTDOWN,
                (true, false) => MOUSEEVENTF_RIGHTUP,
            };
            send(&[INPUT {
                type_: INPUT_MOUSE,
                u: INPUT_UNION {
                    mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flag, time: 0, dwExtraInfo: 0 },
                },
            }])
        }
        Action::Wheel(delta) => send(&[INPUT {
            type_: INPUT_MOUSE,
            u: INPUT_UNION {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: delta as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]),
        Action::Key { vk, scan, ext, up } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if ext {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if up {
                flags |= KEYEVENTF_KEYUP;
            }
            // 少数键（如中文输入法相关）scancode 可能为 0，退回 VK 模式
            let (wvk, wscan, flags) = if scan == 0 {
                (vk, 0, flags & !KEYEVENTF_SCANCODE)
            } else {
                (0, scan, flags)
            };
            send(&[INPUT {
                type_: INPUT_KEYBOARD,
                u: INPUT_UNION {
                    ki: KEYBDINPUT { wVk: wvk, wScan: wscan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
                },
            }])
        }
        Action::Focus(h) => {
            let hwnd = h as HWND;
            if hwnd.is_null() {
                return Ok(());
            }
            let tid_target = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
            let tid_self = GetCurrentThreadId();
            let attached = if tid_target != tid_self {
                AttachThreadInput(tid_self, tid_target, 1)
            } else {
                0
            };
            let fg = SetForegroundWindow(hwnd);
            let fo = SetFocus(hwnd);
            if attached != 0 {
                AttachThreadInput(tid_self, tid_target, 0);
            }
            log(&format!(
                "[input] focus hwnd=0x{:x} attach={attached} fg={fg} setfocus_ok={}",
                hwnd as usize,
                !fo.is_null() as i32
            ));
            Ok(())
        }
    }
}

unsafe fn move_abs(x: i32, y: i32) -> Result<(), u32> {
    let sw = GetSystemMetrics(SM_CXSCREEN).max(2);
    let sh = GetSystemMetrics(SM_CYSCREEN).max(2);
    let nx = (x.clamp(0, sw - 1) as i64 * 65535 / (sw - 1) as i64) as i32;
    let ny = (y.clamp(0, sh - 1) as i64 * 65535 / (sh - 1) as i64) as i32;
    send(&[INPUT {
        type_: INPUT_MOUSE,
        u: INPUT_UNION {
            mi: MOUSEINPUT {
                dx: nx,
                dy: ny,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }])
}
