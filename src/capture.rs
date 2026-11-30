//! 抓帧线程：在 Agent 桌面里挑最上层可见窗口，用 PrintWindow 抓，落进共享缓冲。
//!
//! 为什么不在主桌面抓？——DWM 只合成"活动桌面"的输出。Agent 桌面不是活动桌面，
//! 从 Default 上 BitBlt/WGC 去抓通常只能拿到黑帧。所以抓取动作放在"能看到那块桌面"的
//! 上下文里做（这里用 EnumDesktopWindows + PrintWindow，不需要在桌面内起 helper）。

use std::ffi::c_void;
use std::thread;

use crate::frame::{self, SHARED};
use crate::util::log;
use crate::win::*;

pub struct DeskPtr(pub HDESK);
unsafe impl Send for DeskPtr {}

impl DeskPtr {
    // 注意：必须通过方法取值。Rust 2021 的闭包按字段精确捕获，
    // 直接写 `d.0` 会把裸指针捕获进闭包，编译期就报 `*mut c_void cannot be sent`。
    fn get(&self) -> HDESK {
        self.0
    }
}

pub fn start(desk: HDESK, pip: HWND) {
    let d = DeskPtr(desk);
    let pip_addr = pip as usize;
    thread::spawn(move || capture_loop(d.get(), pip_addr as HWND));
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let slot = &mut *(lparam as *mut Option<(HWND, RECT)>);
    if slot.is_some() {
        return 0;
    }
    if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        return 1;
    }
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    if style & WS_CHILD != 0 || style & WS_MINIMIZE != 0 {
        return 1;
    }
    let mut rc = RECT::default();
    if GetWindowRect(hwnd, &mut rc) == 0 {
        return 1;
    }
    if rc.width() < 200 || rc.height() < 150 {
        return 1;
    }
    *slot = Some((hwnd, rc));
    0
}

fn capture_loop(desk: HDESK, pip: HWND) {
    log("[capture] 启动");
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            log("[capture] 致命：GetDC(NULL) 失败");
            return;
        }
        let mut memdc: HDC = std::ptr::null_mut();
        let mut bmp: HBITMAP = std::ptr::null_mut();
        let mut cur_w = 0i32;
        let mut cur_h = 0i32;
        let mut buf: Vec<u8> = Vec::new();
        let mut n: u64 = 0;
        let mut empty_streak = 0u32;
        let mut fail_streak = 0u32;

        loop {
            n += 1;
            let mut slot: Option<(HWND, RECT)> = None;
            EnumDesktopWindows(desk, Some(enum_cb), &mut slot as *mut _ as LPARAM);

            let Some((hwnd, rc)) = slot else {
                empty_streak += 1;
                if empty_streak % 20 == 1 {
                    log(&format!("[capture] 目标桌面暂无可见窗口（第 {empty_streak} 次）"));
                }
                Sleep(50);
                continue;
            };
            empty_streak = 0;

            let w = rc.width().clamp(1, 4096);
            let h = rc.height().clamp(1, 4096);
            if w != cur_w || h != cur_h {
                if !bmp.is_null() {
                    DeleteObject(bmp as HANDLE);
                }
                if !memdc.is_null() {
                    DeleteDC(memdc);
                }
                memdc = CreateCompatibleDC(screen);
                bmp = CreateCompatibleBitmap(screen, w, h);
                SelectObject(memdc, bmp as HANDLE);
                cur_w = w;
                cur_h = h;
                buf.resize((w * h * 4) as usize, 0);
                log(&format!("[capture] 重建帧缓冲 {w}x{h}"));
            }

            let mut ok = PrintWindow(hwnd, memdc, PW_RENDERFULLCONTENT);
            if ok == 0 {
                let e = GetLastError();
                log(&format!("[capture] PrintWindow(FULL) 失败 err={e}，降级普通模式"));
                ok = PrintWindow(hwnd, memdc, 0);
            }
            if ok == 0 {
                fail_streak += 1;
                if fail_streak % 20 == 1 {
                    log(&format!(
                        "[capture] PrintWindow 连续失败 {fail_streak} 次 err={}（窗口可能不支持 WM_PRINT）",
                        GetLastError()
                    ));
                }
            } else {
                fail_streak = 0;
            }

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h; // 负值 = 自上而下，省一次翻转
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;
            let lines = GetDIBits(
                memdc,
                bmp,
                0,
                h as u32,
                buf.as_mut_ptr() as *mut c_void,
                &mut bmi,
                DIB_RGB_COLORS,
            );
            if lines == 0 {
                log(&format!("[capture] GetDIBits 失败 err={}", GetLastError()));
                Sleep(50);
                continue;
            }

            let title = crate::desktop::window_title(hwnd);
            {
                let mut s = SHARED.lock().unwrap();
                s.w = w as u32;
                s.h = h as u32;
                s.rect = rc;
                s.hwnd = hwnd as usize;
                s.title = title.clone();
                s.seq += 1;
                s.last_ok = ok != 0;
                s.data.clear();
                s.data.extend_from_slice(&buf);
            }
            PostMessageW(pip, frame::WM_FRAME, 0, 0);

            if n % 20 == 0 {
                let t = if title.is_empty() { "(无标题)".to_string() } else { title };
                let wt = wide(&format!("AgentDesk · {t} · {w}x{h} · frame#{n}"));
                SetWindowTextW(pip, wt.as_ptr());
            }
            // 自动落帧，方便无人值守验证抓帧链路
            if n == 20 || n == 60 || n == 120 {
                frame::dump_bmp(&format!("auto{n}"));
            }

            // 大约 20fps
            Sleep(50);
        }
    }
}
