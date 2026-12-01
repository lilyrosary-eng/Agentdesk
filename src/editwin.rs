//! `--editwin`：AgentDesk **自己的**测试靶标窗口（一个顶层窗口 + 一个多行 Edit 控件）。
//!
//! ## 为什么必须自己造靶子
//!
//! 之前所有自检/验收都拿 `notepad.exe` 当目标。这有两个真事故：
//!
//! 1. **Win11 记事本是单实例应用**。从隐藏桌面 `CreateProcess` 起它，系统会把请求
//!    重定向到用户已经开着的那个实例 —— 我们拿到的"目标窗口"其实是**用户的窗口**，
//!    注入打进去、退出时连它一起 `TerminateProcess`。用户正在用的记事本被反复关掉。
//! 2. 换成 `mspaint.exe` 虽然是多实例、不会再误伤，但它**没有可读的文本控件**，
//!    `type` / `read` / `click X Y` 这一整套断言就没法验了。
//!
//! 所以靶子由我们自己提供：多实例、绝对不与用户任何程序混淆、有可读可写的 Edit 控件。
//! 启动方式（由 `tools/test-minimized.ps1` 用）：
//!
//! ```powershell
//! Copy-Item agentdesk.exe "$env:TEMP\agentdesk\editwin.exe"
//! .\agentdesk.exe --launch "$env:TEMP\agentdesk\editwin.exe" --editwin
//! ```
//!
//! 复制成 `editwin.exe` 有两个目的：文件名唯一（不会被"同名进程"检查误拦），
//! 以及万一它有残留，一眼就知道是测试靶子而不是正式实例。
//!
//! 这个进程**不建隐藏桌面、不开 ctl、不抓帧**：它只是被 `--launch` 丢进某个任务桌面后
//! 老老实实显示一个窗口，等宿主来点它、给它打字。

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::util::log;
use crate::win::*;

const ES_MULTILINE: u32 = 0x0004;
const ES_AUTOVSCROLL: u32 = 0x0040;
const WS_VSCROLL: u32 = 0x0020_0000;
const WS_BORDER: u32 = 0x0080_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const CW_USEDEFAULT: i32 = 0x8000_0000u32 as i32;
/// `COLOR_WINDOW` 系统颜色索引（不是 RGB 值），`COLOR_WINDOW + 1` 才是刷子句柄的约定写法。
const COLOR_WINDOW: usize = 5;
const CS_HREDRAW: u32 = 0x0002;
const CS_VREDRAW: u32 = 0x0001;
const SW_SHOWNORMAL: i32 = 1;
const WM_SETFONT: u32 = 0x0030;
const WM_SETFOCUS: u32 = 0x0007;
const DEFAULT_CHARSET: u32 = 1;
const FW_NORMAL: i32 = 400;
const CLEARTYPE_QUALITY: u32 = 5;

type HFONT = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(lpModuleName: *const u16) -> HINSTANCE;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateFontW(
        cHeight: i32,
        cWidth: i32,
        cEscapement: i32,
        cOrientation: i32,
        cWeight: i32,
        bItalic: u32,
        bUnderline: u32,
        bStrikeOut: u32,
        iCharSet: u32,
        iOutPrecision: u32,
        iClipPrecision: u32,
        iQuality: u32,
        iPitchAndFamily: u32,
        pszFaceName: *const u16,
    ) -> HFONT;
}

/// Edit 子控件的句柄。窗口过程是 `extern "system"`、单线程创建，用静态量传最省事，
/// 不用纠结 `GWLP_USERDATA` 的布局。
static EDIT: AtomicUsize = AtomicUsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            // Edit 永远铺满客户区。不重算的话窗口一放大，可点区域和实际控件就对不上，
            // 反算出来的点击坐标会落到空白处。
            let e = EDIT.load(Ordering::SeqCst) as HWND;
            if !e.is_null() {
                let mut rc = RECT::default();
                GetClientRect(h, &mut rc);
                SetWindowPos(e, std::ptr::null_mut(), 0, 0, rc.width(), rc.height(), SWP_NOZORDER);
            }
        }
        // **焦点必须始终落在 Edit 上**。窗口被激活/获得焦点时把焦点转给 Edit，
        // 否则 `type` 打进来的字符会被顶层窗口吞掉（实测：第二个实例 read 读不到任何内容）。
        // 记事本天然就是这个行为（它的顶层窗口就是 Edit），靶子必须自己补上。
        WM_ACTIVATE | WM_SETFOCUS => {
            let e = EDIT.load(Ordering::SeqCst) as HWND;
            if !e.is_null() {
                SetFocus(e);
            }
        }
        // 兜底：字符/按键直接转发给 Edit。
        // 注入方（`ctl type`）在没有点击过的窗口上只会 `PostMessage(top, WM_CHAR)` ——
        // 焦点还没建立时这条消息落在顶层窗口上，不转发就"打了但没进去"。
        // 焦点已经在 Edit 时这些消息根本不会到顶层窗口，所以不存在双插。
        WM_CHAR | WM_KEYDOWN | WM_KEYUP => {
            let e = EDIT.load(Ordering::SeqCst) as HWND;
            if !e.is_null() {
                SendMessageW(e, msg, w, l);
                return 0;
            }
        }
        WM_DESTROY => {
            log("[editwin] 窗口销毁，退出消息循环");
            PostQuitMessage(0);
        }
        _ => {}
    }
    DefWindowProcW(h, msg, w, l)
}

/// 建靶标窗口并进入消息循环（阻塞直到窗口关闭）。
pub fn run() {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = wide("AgentDeskEditTarget");
        let title = wide("AgentDesk 测试靶标（可点/可打字/可读）");

        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.hbrBackground = (COLOR_WINDOW + 1) as HBRUSH;
        wc.lpszClassName = cls.as_ptr();
        let atom = RegisterClassW(&wc);
        if atom == 0 {
            log(&format!("[editwin] RegisterClassW 失败 err={}", GetLastError()));
            return;
        }

        let h = CreateWindowExW(
            0,
            cls.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1400,
            900,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut::<c_void>(),
        );
        if h.is_null() {
            log(&format!("[editwin] CreateWindowExW 失败 err={}", GetLastError()));
            return;
        }

        let mut rc = RECT::default();
        GetClientRect(h, &mut rc);
        let edit_cls = wide("EDIT");
        let empty = wide("");
        let e = CreateWindowExW(
            0,
            edit_cls.as_ptr(),
            empty.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_VSCROLL | WS_BORDER | WS_TABSTOP | ES_MULTILINE | ES_AUTOVSCROLL,
            0,
            0,
            rc.width(),
            rc.height(),
            h,
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut::<c_void>(),
        );
        if e.is_null() {
            log(&format!("[editwin] Edit 创建失败 err={}", GetLastError()));
        } else {
            EDIT.store(e as usize, Ordering::SeqCst);
            // 大字号（32px 高）：靶子要"看得清"。默认系统字体在 250% 缩放下只占很小一块，
            // 会导致"像素级变化"取证采不到点（实测只命中 12 个采样点，阈值是 50）。
            let face = wide("Consolas");
            let font = CreateFontW(
                -44,
                0,
                0,
                0,
                FW_NORMAL,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                0,
                0,
                CLEARTYPE_QUALITY,
                0,
                face.as_ptr(),
            );
            if font.is_null() {
                log(&format!("[editwin] CreateFontW 失败 err={}（用默认字体）", GetLastError()));
            } else {
                SendMessageW(e, WM_SETFONT, font as usize, 1);
            }
            SetFocus(e);
        }

        ShowWindow(h, SW_SHOWNORMAL);
        // ShowWindow 之后焦点可能被顶层窗口抢回，再钉一次。
        if !e.is_null() {
            SetFocus(e);
        }
        log(&format!(
            "[editwin] 靶标就绪 hwnd=0x{:x} edit=0x{:x} client={}x{} pid={}（多实例安全，可点可打字）",
            h as usize,
            e as usize,
            rc.width(),
            rc.height(),
            std::process::id()
        ));

        let mut m: MSG = std::mem::zeroed();
        loop {
            let r = GetMessageW(&mut m, std::ptr::null_mut(), 0, 0);
            if r == 0 || r == -1 {
                break;
            }
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        log("[editwin] 消息循环结束");
    }
}
