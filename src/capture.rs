//! 抓帧线程：在 Agent 桌面里挑最上层可见窗口，用 PrintWindow 抓，落进共享缓冲。
//!
//! 为什么不在主桌面抓？——DWM 只合成"活动桌面"的输出。Agent 桌面不是活动桌面，
//! 从 Default 上 BitBlt/WGC 去抓通常只能拿到黑帧。所以抓取动作放在"能看到那块桌面"的
//! 上下文里做（这里用 EnumDesktopWindows + PrintWindow，不需要在桌面内起 helper）。

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::frame::{self, Shared};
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

/// 抓帧宽度上限：超过就等比缩小再取像素（4K 窗口下能省掉大半的内存拷贝）
const MAX_CAPTURE_W: i32 = 1280;

/// 有人操作的时间窗（毫秒时间戳）：窗口内用快帧率，空闲时降到慢帧率。
/// 这是"多任务/长时间挂着也只占一点点"的关键——抓帧成本几乎全在 PrintWindow + GetDIBits。
static WAKE_UNTIL: AtomicU64 = AtomicU64::new(0);

/// UI 线程每次有输入/切换任务时调用，让抓帧线程快跑一会儿。
pub fn poke() {
    let now = unsafe { GetTickCount64() };
    WAKE_UNTIL.store(now.saturating_add(1500), Ordering::Relaxed);
}

/// 每个任务一条抓帧线程：只有 `active` 为真时才抓，非活动任务几乎不耗 CPU。
pub fn start(
    desk: HDESK,
    pip: HWND,
    task_id: usize,
    shared: Arc<Mutex<Shared>>,
    active: Arc<AtomicBool>,
    target: Arc<AtomicUsize>,
) {
    let d = DeskPtr(desk);
    let pip_addr = pip as usize;
    thread::spawn(move || capture_loop(d.get(), pip_addr as HWND, task_id, shared, active, target));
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

fn capture_loop(
    desk: HDESK,
    pip: HWND,
    task_id: usize,
    shared: Arc<Mutex<Shared>>,
    active: Arc<AtomicBool>,
    target: Arc<AtomicUsize>,
) {
    // 抓帧间隔（毫秒）：抓帧是整窗 PrintWindow + GetDIBits，成本几乎全在这里。
    // 用 AGENTDESK_FRAME_MS 可以现场调（默认 50 ≈ 20fps）。
    let frame_ms: u32 = std::env::var("AGENTDESK_FRAME_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50);
    // 空闲时的慢帧率：窗口里没人动就不需要 20fps
    let idle_ms: u32 = std::env::var("AGENTDESK_IDLE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400);
    log(&format!("[capture#{task_id}] 启动，忙 {frame_ms}ms / 闲 {idle_ms}ms"));
    let pw_full = std::env::var("AGENTDESK_PW_FULL").ok().as_deref() != Some("0");
    log(&format!(
        "[capture#{task_id}] PrintWindow 模式 = {}",
        if pw_full { "FULL(先)" } else { "普通(先)" }
    ));
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            log("[capture] 致命：GetDC(NULL) 失败");
            return;
        }
        let mut memdc: HDC = std::ptr::null_mut();
        // 缩略图模式下每个任务最多持有一个 DWM 缩略图句柄
        let mut thumb: Option<(usize, crate::thumb::Thumb)> = None;
        let mut bmp: HBITMAP = std::ptr::null_mut();
        let mut sdc: HDC = std::ptr::null_mut();
        let mut sbmp: HBITMAP = std::ptr::null_mut();
        let mut scaled_w = 0i32;
        let mut scaled_h = 0i32;
        let mut cur_w = 0i32;
        let mut cur_h = 0i32;
        let mut buf: Vec<u8> = Vec::new();
        let mut n: u64 = 0;
        let mut empty_streak = 0u32;
        let mut fail_streak = 0u32;

        loop {
            n += 1;
            // 非活动任务不抓帧：这就是"多任务仍然像只开了一个"的主要来源
            if !active.load(Ordering::Relaxed) {
                // 切走的任务必须注销自己的缩略图，否则几张缩略图会叠在同一个 PiP 上
                if thumb.is_some() {
                    thumb = None;
                    log(&format!("[capture#{task_id}] 切走，注销缩略图"));
                }
                if n % 400 == 1 {
                    log(&format!("[capture#{task_id}] 非活动，暂停抓帧"));
                }
                Sleep(120);
                continue;
            }
            let mut slot: Option<(HWND, RECT)> = None;
            EnumDesktopWindows(desk, Some(enum_cb), &mut slot as *mut _ as LPARAM);

            // 任务内"选窗口"：override 有效就抓它，否则抓最上层
            let oh = target.load(Ordering::Relaxed) as HWND;
            let slot = if !oh.is_null() && IsWindow(oh) != 0 && IsWindowVisible(oh) != 0 {
                let mut rc = RECT::default();
                if GetWindowRect(oh, &mut rc) != 0 && rc.width() >= 200 && rc.height() >= 150 {
                    Some((oh, rc))
                } else {
                    slot
                }
            } else {
                slot
            };

            let Some((hwnd, rc)) = slot else {
                empty_streak += 1;
                if empty_streak % 20 == 1 {
                    log(&format!("[capture] 目标桌面暂无可见窗口（第 {empty_streak} 次）"));
                }
                Sleep(50);
                continue;
            };
            empty_streak = 0;

            // ---- 缩略图模式：画面交给 DWM 合成，本进程一次 PrintWindow 都不做 ----
            if crate::thumb::mode() {
                // 帧内容和映射必须同源：DWM 合成的是**可见表面**，而 GetWindowRect 带着
                // Win10 起那圈不可见缩放边框（250% 下每边 16~20 物理像素），拿它做映射就是
                // "点哪儿都偏一点、越靠边越偏"。这里统一改成可见矩形。
                let vr = crate::thumb::visible_rect(hwnd);
                ensure_thumb(&mut thumb, pip, hwnd, vr, task_id);
                // 标题必须在锁外取：window_title 是跨进程 GetWindowTextW，目标线程一忙就把锁拖住，
                // 而 UI 线程拿着 APP 锁等这把锁 → 整个程序假死（实测踩到过一次）。
                let title = crate::desktop::window_title(hwnd);
                if let Ok(mut s) = shared.lock() {
                    s.hwnd = hwnd as usize;
                    s.rect = vr;
                    s.title = title;
                    s.w = vr.width().max(1) as u32;
                    s.h = vr.height().max(1) as u32;
                    s.data.clear();
                    // 只在"光标还不知道在哪儿"时给个初值；之后一律交给 cursor_track 线程，
                    // 否则每 250ms 就把真光标位置覆盖成窗口中心，看起来就是"光标一秒动一次"。
                    if s.cursor.x < 0 || s.cursor.y < 0 {
                        s.cursor = POINT {
                            x: vr.left + vr.width() / 2,
                            y: vr.top + vr.height() / 2,
                        };
                    }
                }
                crate::sync_overlay(pip);
                Sleep(250);
                continue;
            }

            let w = rc.width().clamp(1, 4096);
            let h = rc.height().clamp(1, 4096);
            // 抓帧后再缩一档（窗口比 cap_w 宽就缩到 cap_w）。
            // PrintWindow 必须按原尺寸画，但 GetDIBits 的内存拷贝和后续绘制都按缩小后的尺寸走，
            // 4K 屏上这一项能省掉大半的拷贝量。
            let cap_w = MAX_CAPTURE_W.min(w).max(1);
            let tw = cap_w;
            let th = ((h as i64 * cap_w as i64) / w as i64).clamp(1, 4096) as i32;
            let need_scale = tw != w || th != h;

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
                log(&format!("[capture] 重建帧缓冲 {w}x{h}"));
            }
            if need_scale && (tw != scaled_w || th != scaled_h) {
                if !sbmp.is_null() {
                    DeleteObject(sbmp as HANDLE);
                }
                if !sdc.is_null() {
                    DeleteDC(sdc);
                }
                sdc = CreateCompatibleDC(screen);
                sbmp = CreateCompatibleBitmap(screen, tw, th);
                SelectObject(sdc, sbmp as HANDLE);
                scaled_w = tw;
                scaled_h = th;
                log(&format!("[capture] 抓帧尺寸 {w}x{h} → 缩到 {tw}x{th}"));
            }
            buf.resize((tw * th * 4) as usize, 0);

            // PW_RENDERFULLCONTENT 会走 DWM 重定向表面，抓到得全但贵；
            // 普通 PrintWindow 走 WM_PRINT，便宜但部分程序画不全。
            // AGENTDESK_PW_FULL=0 可以先试便宜的那条（失败再退回 FULL）。
            let mut ok = if pw_full {
                PrintWindow(hwnd, memdc, PW_RENDERFULLCONTENT)
            } else {
                PrintWindow(hwnd, memdc, 0)
            };
            if ok == 0 {
                let e = GetLastError();
                log(&format!(
                    "[capture] PrintWindow({}) 失败 err={e}，换另一种模式",
                    if pw_full { "FULL" } else { "普通" }
                ));
                ok = if pw_full {
                    PrintWindow(hwnd, memdc, 0)
                } else {
                    PrintWindow(hwnd, memdc, PW_RENDERFULLCONTENT)
                };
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

            // 缩小：整窗 → 小 DC
            let (src_dc, src_bmp) = if need_scale {
                SetStretchBltMode(sdc, HALFTONE);
                SetBrushOrgEx(sdc, 0, 0, std::ptr::null_mut());
                let s = StretchBlt(sdc, 0, 0, tw, th, memdc, 0, 0, w, h, SRCCOPY);
                if s == 0 {
                    log(&format!("[capture] StretchBlt 缩放失败 err={}", GetLastError()));
                }
                (sdc, sbmp)
            } else {
                (memdc, bmp)
            };

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = tw;
            bmi.bmiHeader.biHeight = -th; // 负值 = 自上而下，省一次翻转
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;
            let lines = GetDIBits(
                src_dc,
                src_bmp,
                0,
                th as u32,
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
                let mut s = shared.lock().unwrap();
                s.w = tw as u32;
                s.h = th as u32;
                s.rect = rc;
                s.hwnd = hwnd as usize;
                s.title = title.clone();
                s.seq += 1;
                s.last_ok = ok != 0;
                s.data.clear();
                s.data.extend_from_slice(&buf);
            }
            PostMessageW(pip, frame::WM_FRAME, task_id, 0);

            if n % 20 == 0 {
                let t = if title.is_empty() { "(无标题)".to_string() } else { title };
                let wt = wide(&format!("AgentDesk · 任务{task_id} · {t} · {tw}x{th} · frame#{n}"));
                SetWindowTextW(pip, wt.as_ptr());
            }
            // 自动落帧，方便无人值守验证抓帧链路（只看 0 号任务，避免多任务时写一堆文件）
            if task_id == 0 && (n == 20 || n == 60) {
                frame::dump_bmp(&format!("auto{n}"));
            }

            // 自适应节流：刚有操作时用忙帧率，冷下来用闲帧率
            let now = GetTickCount64();
            let hot = now < WAKE_UNTIL.load(Ordering::Relaxed);
            Sleep(if hot { frame_ms } else { idle_ms });
        }
    }
}

/// 每个任务一条**光标跟踪线程**：这是"光标看着一秒一帧"的正面修复。
///
/// 原来光标只能跟着抓帧循环走（缩略图模式 400ms 一次，而且那 400ms 只写了个"窗口中心"），
/// 而画面是 DWM 实时合成的 —— 于是画面流畅、光标一顿一顿。
/// 这里拆成独立线程：默认 16ms 读一次该桌面的 `GetCursorPos`，**只有位置变了**才写共享态并
/// 通知 UI 线程挪那个 16x16 覆盖层，鼠标不动时一次系统调用都不额外做。
pub fn start_cursor_track(
    desk: HDESK,
    pip: HWND,
    task_id: usize,
    shared: Arc<Mutex<Shared>>,
    active: Arc<AtomicBool>,
) {
    let d = DeskPtr(desk);
    let pip_addr = pip as usize;
    thread::spawn(move || {
        let hd = d.get();
        let ms: u32 = std::env::var("AGENTDESK_CURSOR_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(16);
        if unsafe { SetThreadDesktop(hd) } == 0 {
            let e = unsafe { GetLastError() };
            log(&format!("[cursor#{task_id}] 警告：SetThreadDesktop 失败 err={e}（光标跟踪可能不准）"));
        }
        log(&format!("[cursor#{task_id}] 光标跟踪启动，间隔 {ms}ms，仅位置变化时通知"));
        let mut last: (i32, i32) = (-1, -1);
        let mut moved: u64 = 0;
        let mut fail: u32 = 0;
        unsafe {
        loop {
            if !active.load(Ordering::Relaxed) {
                Sleep(150);
                continue;
            }
            let mut p = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut p) == 0 {
                fail += 1;
                let e = GetLastError();
                if fail >= 5 {
                    // 非输入桌面（隐藏桌面）上 GetCursorPos 直接 ACCESS_DENIED(5)，这是 Windows 的既定行为。
                    // 不硬撑：位置改由「输入线程在 Move 之后写回」+「PiP 鼠标事件」两条路维护，
                    // 这条线程退出，省掉一个空转的 16ms 循环。
                    log(&format!(
                        "[cursor#{task_id}] 连续 {fail} 次 GetCursorPos 失败(err={e})，退出跟踪：光标位置改由输入/鼠标事件维护"
                    ));
                    return;
                }
                if fail == 1 {
                    log(&format!("[cursor#{task_id}] GetCursorPos 失败 err={e}（第 1 次，再试 4 次）"));
                }
                Sleep(200);
                continue;
            }
            fail = 0;
            if (p.x, p.y) != last {
                last = (p.x, p.y);
                moved += 1;
                if let Ok(mut s) = shared.lock() {
                    s.cursor = p;
                }
                crate::request_overlay(pip_addr as HWND);
                if moved <= 5 || moved % 200 == 0 {
                    log(&format!("[cursor#{task_id}] 第 {moved} 次变化 ({},{})", p.x, p.y));
                }
            }
            Sleep(ms);
        }
        }
    });
}

/// 保证当前窗口有一张 DWM 缩略图挂在 PiP 上（换窗口/换任务就重挂）。
/// 挂不上就整体回退 PrintWindow，不能出现"黑着的空窗"。
fn ensure_thumb(
    slot: &mut Option<(usize, crate::thumb::Thumb)>,
    pip: HWND,
    hwnd: HWND,
    src: RECT,
    task_id: usize,
) {
    if let Some((src, _)) = slot {
        if *src == hwnd as usize {
            return;
        }
    }
    *slot = None; // 先注销旧的
    let mut cr = RECT::default();
    unsafe { GetClientRect(pip, &mut cr) };
    // 等比留边：缩略图把源窗口拉伸到目标矩形，不收边就会把 16:9 的窗口压扁
    let dst = crate::thumb::dst_rect(cr.right, cr.bottom, src.width(), src.height());
    match crate::thumb::attach(hwnd, pip, dst) {
        Some(t) => {
            log(&format!(
                "[capture#{task_id}] 缩略图模式：DWM 直接合成 hwnd=0x{:x} → {}x{}（PrintWindow 已停）",
                hwnd as usize,
                dst.width(),
                dst.height()
            ));
            *slot = Some((hwnd as usize, t));
        }
        None => {
            log(&format!("[capture#{task_id}] 挂缩略图失败，回退 PrintWindow"));
            crate::thumb::set_mode(false);
        }
    }
}