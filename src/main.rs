//! AgentDesk 原型：给 Agent 一块"完全隔离的独立小桌面"，并在一个 PiP 小窗里实时看/操作。
//!
//! 结构：
//!   Default 桌面 ── PiP 窗口（渲染帧 + 捕获宿主输入）
//!        │ 帧(共享缓冲)
//!   AgentDesk 桌面 ── 目标应用（cmd/notepad/浏览器…）+ 注入线程
//!
//! 键盘：F8 = 把目标窗口拉到前台并聚焦；F9 = 存一帧 BMP；Alt+F4 = 退出。

#![allow(non_snake_case)]

mod capture;
mod desktop;
mod frame;
mod input;
mod util;
mod win;

use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use frame::SHARED;
use input::Action;
use win::*;

const CLASS_NAME: &str = "AgentDeskPipV1";
const WIN_W: i32 = 1100;
const WIN_H: i32 = 720;

static TX: Mutex<Option<std::sync::mpsc::Sender<Action>>> = Mutex::new(None);
static PIP: AtomicIsize = AtomicIsize::new(0);
static LAST_TARGET: AtomicIsize = AtomicIsize::new(0);

fn send(a: Action) {
    if let Ok(g) = TX.lock() {
        if let Some(tx) = g.as_ref() {
            if tx.send(a).is_err() {
                util::log("[main] 注入线程已退出，指令丢弃");
            }
        }
    }
}

fn main() {
    util::init();

    // ---- 参数：--launch <exe> [args...] / --selftest ----
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut exe = String::from("notepad.exe");
    let mut extra: Vec<String> = Vec::new();
    let mut selftest = false;
    let mut after_launch = false;
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].clone();
        if a == "--launch" {
            if i + 1 < argv.len() {
                exe = argv[i + 1].clone();
                after_launch = true;
                i += 2;
                continue;
            }
            util::log("[main] --launch 后面缺少程序路径，忽略");
        } else if a == "--selftest" {
            selftest = true;
        } else if after_launch && !a.starts_with("--") {
            extra.push(a);
        } else {
            // 关键：未知参数绝不能透传给目标程序，否则 it 会把它当文件名/命令解析
            util::log(&format!("[main] 忽略未知参数 {a}"));
        }
        i += 1;
    }
    util::log(&format!("[main] 目标程序 = {exe} {extra:?} selftest={selftest}"));

    unsafe {
        let ok = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        util::log(&format!("[main] PerMonitorV2 DPI 感知 ok={ok} err={}", GetLastError()));
    }

    // ---- 1) 先建 PiP 窗口（抓帧线程要往里 PostMessage） ----
    let hinst: HINSTANCE = std::ptr::null_mut();
    let class_w = wide(CLASS_NAME);
    let brush = unsafe { CreateSolidBrush(rgb(0, 0, 0)) };
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: std::ptr::null_mut(),
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW as *const u16) },
        hbrBackground: brush,
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_w.as_ptr(),
    };
    let atom = unsafe { RegisterClassW(&wc) };
    if atom == 0 {
        util::log(&format!("[main] 致命：RegisterClassW 失败 err={}", unsafe { GetLastError() }));
        return;
    }

    let title = wide("AgentDesk 原型 · 独立桌面（F8 聚焦 / F9 存帧 / Alt+F4 退出）");
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_w.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            120,
            80,
            WIN_W,
            WIN_H,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        util::log(&format!("[main] 致命：CreateWindowExW 失败 err={}", unsafe { GetLastError() }));
        return;
    }
    PIP.store(hwnd as isize, Ordering::SeqCst);

    // ---- 2) 建 Agent 桌面 + 在其中起目标程序 ----
    // 桌面名带 pid：CreateDesktopW 遇到同名桌面会直接返回旧句柄，
    // 用固定名会导致上一轮没清干净时把旧窗口一起"继承"过来。
    let desk_name = format!("AgentDesk-{}", std::process::id());
    let hdesk = match desktop::create(&desk_name) {
        Ok(h) => h,
        Err(_) => {
            util::log("[main] 建桌面失败，退出");
            return;
        }
    };
    let pi = match desktop::launch(&desk_name, &exe, &extra) {
        Ok(p) => p,
        Err(_) => {
            util::log("[main] 目标程序启动失败，先显示空桌面（可用 --launch 指定）");
            PROCESS_INFORMATION::default()
        }
    };
    let mut job = desktop::Job {
        desk: hdesk,
        desk_name: desk_name.clone(),
        pi,
        launched: exe.clone(),
    };

    // ---- 3) 注入线程（桌面绑定）+ 抓帧线程 ----
    let tx = input::start(hdesk);
    *TX.lock().unwrap() = Some(tx.clone());

    // 目标窗口起得慢，1.5s 后再抢一次焦点（抢不到也不致命，点一下也能激活）
    {
        let tx2 = tx.clone();
        let desk = hdesk as usize;
        std::thread::spawn(move || {
            unsafe { Sleep(1500) };
            desktop::dump_windows(desk as HDESK, "1.5s");
            match desktop::top_window(desk as HDESK) {
                Some((h, _)) => {
                    util::log(&format!(
                        "[main] 找到目标窗口 {:p} 标题=\"{}\" 类=\"{}\"",
                        h,
                        desktop::window_title(h),
                        desktop::window_class(h)
                    ));
                    let _ = tx2.send(Action::Focus(h as usize));
                }
                None => util::log("[main] 1.5s 后仍未发现可见窗口"),
            }
        });
    }

    capture::start(hdesk, hwnd);

    // ---- 3.5) 自检：走**生产路径**（Target + Focus + Key）打一串字符，再落帧 ----
    if selftest {
        let tx3 = tx.clone();
        let desk = hdesk as usize;
        std::thread::spawn(move || {
            unsafe { Sleep(2500) };
            let Some((h, _)) = desktop::top_window(desk as HDESK) else {
                util::log("[selftest] 没找到可用窗口，放弃");
                return;
            };
            util::log(&format!(
                "[selftest] 目标 0x{:x} title='{}'",
                h as usize,
                desktop::window_title(h)
            ));
            for (kh, kc, _) in desktop::children(h).iter().take(6) {
                util::log(&format!("[selftest]   子控件 0x{kh:x} cls='{kc}'"));
            }
            let _ = tx3.send(Action::Target(h as usize));
            let _ = tx3.send(Action::Focus(h as usize));
            unsafe { Sleep(500) };
            for ch in "hello agentdesk".chars() {
                let vk = ch.to_ascii_uppercase() as u16;
                let _ = tx3.send(Action::Key { vk, scan: 0, ext: false, up: false });
                let _ = tx3.send(Action::Key { vk, scan: 0, ext: false, up: true });
                unsafe { Sleep(50) };
            }
            unsafe { Sleep(1500) };
            let edit = desktop::children(h)
                .iter()
                .find(|(_, c, _)| c.contains("Edit") || c.contains("RICHEDIT"))
                .map(|(eh, _, _)| *eh);
            if let Some(eh) = edit {
                let n = unsafe { SendMessageW(eh as HWND, WM_GETTEXTLENGTH, 0, 0) };
                util::log(&format!(
                    "[selftest] 文本控件 0x{:x} 当前长度={n} （投了 15 个字符）",
                    eh
                ));
            }

            // ---- 鼠标自检：点进 Edit 中部，再打一个字符，看它插在"中间"而不是末尾 ----
            // 状态栏的列号读不到（状态栏文本要走 SB_GETTEXT，WM_GETTEXT 只返回窗口标题），
            // 所以改用行为验证：光标被点击挪走后，新字符会插在文本中间。
            if let Some(eh) = edit {
                let before = get_text(eh).unwrap_or_default();
                util::log(&format!("[mousetest] 点击前文本='{before}'"));

                // Edit 客户端坐标 → 桌面屏幕坐标（注入线程按屏幕坐标做 WindowFromPoint）
                let mut pt = POINT { x: 60, y: 30 };
                let c2s = unsafe { ClientToScreen(eh as HWND, &mut pt) };
                util::log(&format!(
                    "[mousetest] 点击屏幕坐标 ({}, {}) ClientToScreen={c2s}",
                    pt.x, pt.y
                ));
                let _ = tx3.send(Action::Move(pt.x, pt.y));
                unsafe { Sleep(150) };
                let _ = tx3.send(Action::Button { right: false, down: true });
                unsafe { Sleep(80) };
                let _ = tx3.send(Action::Button { right: false, down: false });
                unsafe { Sleep(400) };

                // 点完再打一个标记字符
                let _ = tx3.send(Action::Key { vk: 'Z' as u16, scan: 0, ext: false, up: false });
                unsafe { Sleep(600) };

                let after = get_text(eh).unwrap_or_default();
                util::log(&format!("[mousetest] 点击后文本='{after}'"));
                // vk_to_char 不处理 Shift，VK_Z 投下去是小写 'z'
                let mid = after.contains('z') && !after.ends_with('z') && after.len() == before.len() + 1;
                if mid {
                    util::log("[mousetest] 通过：点击把光标挪到了文本中间，'Z' 插在中段");
                } else {
                    util::log(&format!(
                        "[mousetest] 未通过：'Z' 没有插在中间（文本='{after}'），点击可能没落到 Edit 上"
                    ));
                }
            }
            frame::dump_bmp("selftest");
            util::log("[selftest] 落帧完成");
        });
    }

    // ---- 4) 显示 + 消息循环 ----
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
    }
    util::log("[main] 窗口已显示，进入消息循环");

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r == 0 {
            break;
        }
        if r == -1 {
            util::log(&format!("[main] GetMessageW 错误 err={}", unsafe { GetLastError() }));
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    *TX.lock().unwrap() = None; // 关门 → 注入线程退出
    desktop::shutdown(&mut job);
    util::log("[main] 退出");
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            0
        }
        frame::WM_FRAME => {
            // 目标窗口可能换（切前后台/新弹窗），变了就把注入目标同步过去
            let h = SHARED.lock().map(|s| s.hwnd).unwrap_or(0);
            if h != 0 && h as isize != LAST_TARGET.swap(h as isize, Ordering::Relaxed) {
                send(Action::Target(h));
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_SETCURSOR => {
            // 小窗内隐藏系统光标，改用画面里的虚拟光标，避免"双光标"
            SetCursor(std::ptr::null_mut());
            1
        }
        WM_MOUSEMOVE => {
            let (x, y) = get_xy(l);
            if let Some((dx, dy)) = map_pointer(hwnd, x, y) {
                send(Action::Move(dx, dy));
            }
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            SetCapture(hwnd);
            let (x, y) = get_xy(l);
            if let Some((dx, dy)) = map_pointer(hwnd, x, y) {
                send(Action::Move(dx, dy));
                send(Action::Button { right: msg == WM_RBUTTONDOWN, down: true });
            }
            0
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            ReleaseCapture();
            send(Action::Button { right: msg == WM_RBUTTONUP, down: false });
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((w >> 16) & 0xFFFF) as u16 as i16 as i32;
            if delta != 0 {
                send(Action::Wheel(delta));
            }
            0
        }
        WM_KEYDOWN | WM_KEYUP => {
            let vk = (w & 0xFF) as u32;
            let up = msg == WM_KEYUP;
            if !up {
                if vk == VK_F9 {
                    frame::dump_bmp("f9");
                    return 0;
                }
                if vk == VK_F8 {
                    let target = SHARED.lock().map(|s| s.hwnd).unwrap_or(0);
                    send(Action::Focus(target));
                    return 0;
                }
            }
            let scan = ((l >> 16) & 0xFF) as u16;
            let ext = ((l >> 24) & 1) != 0;
            send(Action::Key { vk: vk as u16, scan, ext, up });
            0
        }
        WM_CHAR => {
            // 中文/输入法字符不走键码，直接投给目标窗口（ASCII 仍走键码，避免重复）
            let ch = w as u32;
            if ch >= 0x80 {
                let target = SHARED.lock().map(|s| s.hwnd).unwrap_or(0);
                if target != 0 {
                    PostMessageW(target as HWND, WM_CHAR, w, l);
                }
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// 客户端坐标 → Agent 桌面坐标（扣掉 letterbox 黑边、按缩放反算），并记录虚拟光标位置。
fn map_pointer(hwnd: HWND, cx: i32, cy: i32) -> Option<(i32, i32)> {
    let mut s = SHARED.lock().ok()?;
    if s.w == 0 || s.h == 0 || s.data.is_empty() {
        return None;
    }
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) };
    let cw = rc.width() as f64;
    let ch = rc.height() as f64;
    if cw <= 0.0 || ch <= 0.0 {
        return None;
    }
    let scale = (cw / s.w as f64).min(ch / s.h as f64);
    if scale <= 0.0 {
        return None;
    }
    let dw = s.w as f64 * scale;
    let dh = s.h as f64 * scale;
    let ox = (cw - dw) / 2.0;
    let oy = (ch - dh) / 2.0;
    let ix = (cx as f64 - ox) / scale;
    let iy = (cy as f64 - oy) / scale;
    if ix < 0.0 || iy < 0.0 || ix >= s.w as f64 || iy >= s.h as f64 {
        return None;
    }
    let dx = s.rect.left + ix as i32;
    let dy = s.rect.top + iy as i32;
    s.cursor = POINT { x: dx, y: dy };
    Some((dx, dy))
}

fn cursor_bitmap() -> &'static (Vec<u8>, i32) {
    static C: OnceLock<(Vec<u8>, i32)> = OnceLock::new();
    C.get_or_init(|| {
        let d = 14i32;
        let mut v = vec![0u8; (d * d * 4) as usize];
        let c = (d as f32 - 1.0) / 2.0;
        for y in 0..d {
            for x in 0..d {
                let dx = x as f32 - c;
                let dy = y as f32 - c;
                let r = (dx * dx + dy * dy).sqrt();
                if r <= 6.4 {
                    let i = ((y * d + x) * 4) as usize;
                    // BGRA：外圈白，内部蓝
                    let (b, g, rr) = if r > 5.2 { (255, 255, 255) } else { (255, 150, 60) };
                    v[i] = b;
                    v[i + 1] = g;
                    v[i + 2] = rr;
                    v[i + 3] = 255;
                }
            }
        }
        (v, d)
    })
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        let (cw, ch) = (rc.width(), rc.height());

        if let Ok(s) = SHARED.lock() {
            if s.w > 0 && s.h > 0 && !s.data.is_empty() {
                let scale = (cw as f64 / s.w as f64).min(ch as f64 / s.h as f64);
                let dw = (s.w as f64 * scale) as i32;
                let dh = (s.h as f64 * scale) as i32;
                let ox = (cw - dw) / 2;
                let oy = (ch - dh) / 2;

                let mut bmi = BITMAPINFO::default();
                bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = s.w as i32;
                bmi.bmiHeader.biHeight = -(s.h as i32);
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = BI_RGB;

                SetStretchBltMode(hdc, HALFTONE);
                StretchDIBits(
                    hdc,
                    ox,
                    oy,
                    dw,
                    dh,
                    0,
                    0,
                    s.w as i32,
                    s.h as i32,
                    s.data.as_ptr() as *const c_void,
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );

                if s.cursor.x >= 0 {
                    let (cb, d) = cursor_bitmap();
                    let px = ox as f64 + (s.cursor.x - s.rect.left) as f64 * scale;
                    let py = oy as f64 + (s.cursor.y - s.rect.top) as f64 * scale;
                    let mut cbi = bmi;
                    cbi.bmiHeader.biWidth = *d;
                    cbi.bmiHeader.biHeight = -*d;
                    StretchDIBits(
                        hdc,
                        px as i32 - d / 2,
                        py as i32 - d / 2,
                        *d,
                        *d,
                        0,
                        0,
                        *d,
                        *d,
                        cb.as_ptr() as *const c_void,
                        &cbi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                }
            }
        }
        EndPaint(hwnd, &ps);
    }
}

/// 跨进程读控件文本：WM_GETTEXT / WM_GETTEXTLENGTH 是系统特批会做跨进程编组的两个消息，
/// 直接传本进程缓冲区即可（其它带指针的消息不行，必须 VirtualAllocEx）。
fn get_text(h: usize) -> Option<String> {
    if h == 0 {
        return None;
    }
    let mut buf = [0u16; 512];
    let n = unsafe {
        SendMessageW(
            h as HWND,
            WM_GETTEXT,
            buf.len() - 1,
            buf.as_mut_ptr() as isize,
        )
    };
    if n <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..n as usize]))
}
