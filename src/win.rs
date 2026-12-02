//! Win32 FFI 声明（手写，零依赖）。
//! 只声明原型用得到的函数，签名一律按 A/W 版本显式写出，避免隐式 A 版调用踩坑。

#![allow(non_snake_case, non_camel_case_types, dead_code, clippy::upper_case_acronyms)]

use std::ffi::c_void;

pub type BOOL = i32;
pub type BYTE = u8;
pub type WORD = u16;
pub type DWORD = u32;
pub type UINT = u32;
pub type INT = i32;
pub type LONG = i32;
pub type WPARAM = usize;
pub type LPARAM = isize;
pub type LRESULT = isize;

pub type HWND = *mut c_void;
pub type HDESK = *mut c_void;
pub type HDC = *mut c_void;
pub type HBITMAP = *mut c_void;
pub type HGDIOBJ = *mut c_void;
pub type HBRUSH = *mut c_void;
pub type HICON = *mut c_void;
pub type HCURSOR = *mut c_void;
pub type HINSTANCE = *mut c_void;
pub type HANDLE = *mut c_void;
pub type HMENU = *mut c_void;
pub type ATOM = u16;

// ---- desktop access rights ----
pub const DESKTOP_READOBJECTS: u32 = 0x0001;
pub const DESKTOP_CREATEWINDOW: u32 = 0x0002;
pub const DESKTOP_CREATEMENU: u32 = 0x0004;
pub const DESKTOP_HOOKCONTROL: u32 = 0x0008;
pub const DESKTOP_JOURNALRECORD: u32 = 0x0010;
pub const DESKTOP_JOURNALPLAYBACK: u32 = 0x0020;
pub const DESKTOP_ENUMERATE: u32 = 0x0040;
pub const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
pub const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;

// ---- window styles ----
pub const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_MINIMIZE: u32 = 0x2000_0000;
pub const GWL_STYLE: i32 = -16;
pub const GWLP_USERDATA: i32 = -21;

// ---- window messages ----
pub const WM_CREATE: u32 = 0x0001;
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_SIZE: u32 = 0x0005;
pub const WM_PAINT: u32 = 0x000F;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_ERASEBKGND: u32 = 0x0014;
/// 外部要求"把窗口内容画到我的 DC"：PrintWindow 发它，wParam=HDC、lParam=PRF_*
pub const WM_PRINT: u32 = 0x0317;
pub const WM_PRINTCLIENT: u32 = 0x0318;
pub const WM_SETCURSOR: u32 = 0x0020;
pub const WM_ACTIVATE: u32 = 0x0006;
pub const WM_SHOWWINDOW: u32 = 0x0018;
pub const WM_WINDOWPOSCHANGED: u32 = 0x0047;
pub const WM_SYSCOMMAND: u32 = 0x0112;

/// WM_WINDOWPOSCHANGED 带的 lParam 结构（只用前 6 个字段）
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct WINDOWPOS {
    pub hwnd: HWND,
    pub hwnd_insert_after: HWND,
    pub x: i32,
    pub y: i32,
    pub cx: i32,
    pub cy: i32,
    pub flags: u32,
}
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_CHAR: u32 = 0x0102;
pub const WM_GETTEXT: u32 = 0x000D;
/// SendMessageTimeoutW 标志：目标线程挂起就不再等
pub const SMTO_ABORTIFHUNG: u32 = 0x0002;
pub const WM_GETTEXTLENGTH: u32 = 0x000E;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_APP: u32 = 0x8000;

// ---- keys ----
pub const VK_RETURN: u32 = 0x0D;
pub const VK_TAB: u32 = 0x09;
pub const VK_BACK: u32 = 0x08;
pub const VK_SPACE: u32 = 0x20;
pub const VK_LEFT: u32 = 0x25;
pub const VK_UP: u32 = 0x26;
pub const VK_RIGHT: u32 = 0x27;
pub const VK_DOWN: u32 = 0x28;
pub const VK_DELETE: u32 = 0x2E;
pub const VK_F1: u32 = 0x70;
pub const VK_F2: u32 = 0x71;
pub const VK_F3: u32 = 0x72;
pub const VK_F4: u32 = 0x73;
pub const VK_F5: u32 = 0x74;
pub const VK_F6: u32 = 0x75;
pub const HWND_TOPMOST: isize = -1;
/// 取消置顶（SetWindowPos 的 hWndInsertAfter）
pub const HWND_NOTOPMOST: isize = -2;
/// SetWindowPos 的 z 序参数（child 窗口里用来保证盖在父窗口绘制内容之上）
pub const HWND_TOP: isize = 0;
pub const WS_EX_LAYERED: u32 = 0x0008_0000;
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const LWA_COLORKEY: u32 = 0x1;
pub const SWP_NOACTIVATE: u32 = 0x0010;
pub const SWP_NOSIZE: u32 = 0x0001;
pub const SWP_NOMOVE: u32 = 0x0002;
/// SetWindowPos 的 hWndInsertAfter 特殊值：压到所有窗口下面
pub const HWND_BOTTOM: HWND = 1 as HWND;
pub const SWP_SHOWWINDOW: u32 = 0x0040;
pub const SWP_HIDEWINDOW: u32 = 0x0080;
/// 只挪位置/尺寸，不动 z 序（owned 窗口靠这个待在 owner 那一层，不往上爬）
pub const SWP_NOZORDER: u32 = 0x0004;

pub const VK_F7: u32 = 0x76;
pub const VK_F8: u32 = 0x77;
pub const VK_F9: u32 = 0x78;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_MENU: u32 = 0x12;
pub const VK_HOME: u32 = 0x24;
pub const VK_END: u32 = 0x23;
pub const VK_PRIOR: u32 = 0x21;
pub const VK_NEXT: u32 = 0x22;

// ---- GDI 文本 ----
pub const TRANSPARENT: i32 = 1;
pub const DT_CENTER: u32 = 0x0000_0001;
pub const DT_RIGHT: u32 = 0x0000_0002;
pub const DT_VCENTER: u32 = 0x0000_0004;
pub const DT_SINGLELINE: u32 = 0x0000_0020;

// ---- ShowWindow ----
pub const SW_HIDE: i32 = 0;
pub const SW_SHOWNORMAL: i32 = 1;
pub const SW_SHOW: i32 = 5;
/// 显示但不激活：常驻后台窗口用这个，别把用户正在用的窗口挤下去
pub const SW_SHOWNOACTIVATE: i32 = 4;
/// 最小化显示且不激活：任务栏有条目、屏幕上不占位、也不抢前台
pub const SW_SHOWMINNOACTIVE: i32 = 7;

// ---- ShowWindow / process ----
pub const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;

/// Job 关掉时杀掉整棵进程树。这是"agentdesk 被强杀也不留孤儿"的关键：
/// 我们持有 job 的唯一句柄，进程一退出（哪怕被 TerminateProcess），
/// 内核就会把 job 里所有进程一起收掉。
pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
pub const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
    pub PerProcessUserTimeLimit: i64,
    pub PerJobUserTimeLimit: i64,
    pub LimitFlags: u32,
    pub MinimumWorkingSetSize: usize,
    pub MaximumWorkingSetSize: usize,
    pub ActiveProcessLimit: u32,
    pub Affinity: usize,
    pub PriorityClass: u32,
    pub SchedulingClass: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IO_COUNTERS {
    pub ReadOperationCount: u64,
    pub WriteOperationCount: u64,
    pub OtherOperationCount: u64,
    pub ReadTransferCount: u64,
    pub WriteTransferCount: u64,
    pub OtherTransferCount: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
    pub BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION,
    pub IoInfo: IO_COUNTERS,
    pub ProcessMemoryLimit: usize,
    pub JobMemoryLimit: usize,
    pub PeakProcessMemoryUsed: usize,
    pub PeakJobMemoryUsed: usize,
}
/// 必须加：否则控制台子进程（cmd）会挂到父进程的控制台上，**不会在自己桌面上建窗口**
pub const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
pub const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;

// ---- input ----
pub const INPUT_MOUSE: u32 = 0;
pub const INPUT_KEYBOARD: u32 = 1;
pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_SCANCODE: u32 = 0x0008;

// ---- GDI ----
pub const CAPTUREBLT: u32 = 0x4000_0000;
pub const SRCCOPY: u32 = 0x00CC_0020;
pub const HALFTONE: i32 = 4;
/// 逐像素覆盖的伸展模式（不抖动、不插值）—— 窗口画面同尺寸搬运用它
pub const COLORONCOLOR: i32 = 3;
pub const DIB_RGB_COLORS: u32 = 0;
pub const BI_RGB: u32 = 0;
pub const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

// ---- system metrics ----
/// 控制台归属探测用（TH32CS_SNAPPROCESS）
#[repr(C)]
pub struct ProcessEntry32W {
    pub dw_size: u32,
    pub cnt_usage: u32,
    pub th32_process_id: u32,
    pub th32_default_heap_id: usize,
    pub th32_module_id: u32,
    pub cnt_threads: u32,
    pub th32_parent_process_id: u32,
    pub pc_pri_class_base: i32,
    pub dw_flags: u32,
    pub sz_exe_file: [u16; 260],
}

pub const TH32CS_SNAPPROCESS: u32 = 0x2;
pub const INVALID_HANDLE_VALUE: HANDLE = -1isize as *mut core::ffi::c_void;

pub const SM_CXSCREEN: i32 = 0;
pub const SM_CYSCREEN: i32 = 1;
/// GetStdHandle 的"标准输入"索引（(HANDLE)-10）
pub const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RECT {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct POINT {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SIZE {
    pub cx: i32,
    pub cy: i32,
}

/// UpdateLayeredWindow 的混合参数（AC_SRC_OVER + AC_SRC_ALPHA）
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct BLENDFUNCTION {
    pub BlendOp: u8,
    pub BlendFlags: u8,
    pub SourceConstantAlpha: u8,
    pub AlphaFormat: u8,
}

pub const AC_SRC_OVER: u8 = 0;
pub const AC_SRC_ALPHA: u8 = 1;
pub const ULW_ALPHA: u32 = 0x2;
pub const DI_NORMAL: u32 = 0x3;
pub const GCLP_HCURSOR: i32 = -12;
pub const GCLP_HICONSM: i32 = -34;
pub const WS_CLIPCHILDREN: u32 = 0x0200_0000;

#[repr(C)]
pub struct STARTUPINFOW {
    pub cb: u32,
    pub lpReserved: *mut u16,
    pub lpDesktop: *mut u16,
    pub lpTitle: *mut u16,
    pub dwX: u32,
    pub dwY: u32,
    pub dwXSize: u32,
    pub dwYSize: u32,
    pub dwXCountChars: u32,
    pub dwYCountChars: u32,
    pub dwFillAttribute: u32,
    pub dwFlags: u32,
    pub wShowWindow: u16,
    pub cbReserved2: u16,
    pub lpReserved2: *mut u8,
    pub hStdInput: HANDLE,
    pub hStdOutput: HANDLE,
    pub hStdError: HANDLE,
}

impl Default for STARTUPINFOW {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default)]
pub struct PROCESS_INFORMATION {
    pub hProcess: HANDLE,
    pub hThread: HANDLE,
    pub dwProcessId: u32,
    pub dwThreadId: u32,
}

#[repr(C)]
pub struct WNDCLASSW {
    pub style: u32,
    pub lpfnWndProc: Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>,
    pub cbClsExtra: i32,
    pub cbWndExtra: i32,
    pub hInstance: HINSTANCE,
    pub hIcon: HICON,
    pub hCursor: HCURSOR,
    pub hbrBackground: HBRUSH,
    pub lpszMenuName: *const u16,
    pub lpszClassName: *const u16,
}

#[repr(C)]
pub struct MSG {
    pub hwnd: HWND,
    pub message: u32,
    pub wParam: WPARAM,
    pub lParam: LPARAM,
    pub time: u32,
    pub pt: POINT,
    pub lPrivate: u32,
}

#[repr(C)]
pub struct PAINTSTRUCT {
    pub hdc: HDC,
    pub fErase: BOOL,
    pub rcPaint: RECT,
    pub fRestore: BOOL,
    pub fIncUpdate: BOOL,
    pub rgbReserved: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RGBQUAD {
    pub rgbBlue: u8,
    pub rgbGreen: u8,
    pub rgbRed: u8,
    pub rgbReserved: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BITMAPINFOHEADER {
    pub biSize: u32,
    pub biWidth: i32,
    pub biHeight: i32,
    pub biPlanes: u16,
    pub biBitCount: u16,
    pub biCompression: u32,
    pub biSizeImage: u32,
    pub biXPelsPerMeter: i32,
    pub biYPelsPerMeter: i32,
    pub biClrUsed: u32,
    pub biClrImportant: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BITMAPINFO {
    pub bmiHeader: BITMAPINFOHEADER,
    pub bmiColors: [RGBQUAD; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MOUSEINPUT {
    pub dx: i32,
    pub dy: i32,
    pub mouseData: u32,
    pub dwFlags: u32,
    pub time: u32,
    pub dwExtraInfo: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KEYBDINPUT {
    pub wVk: u16,
    pub wScan: u16,
    pub dwFlags: u32,
    pub time: u32,
    pub dwExtraInfo: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union INPUT_UNION {
    pub mi: MOUSEINPUT,
    pub ki: KEYBDINPUT,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct INPUT {
    pub type_: u32,
    pub u: INPUT_UNION,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GUITHREADINFO {
    pub cbSize: u32,
    pub flags: u32,
    pub hwndActive: HWND,
    pub hwndFocus: HWND,
    pub hwndCapture: HWND,
    pub hwndMenuOwner: HWND,
    pub hwndMoveSize: HWND,
    pub hwndCaret: HWND,
    pub rcCaret: RECT,
}

impl Default for GUITHREADINFO {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetLastError() -> u32;
    pub fn GetCurrentThreadId() -> u32;
    pub fn GetSystemMetrics(nIndex: i32) -> i32;
    /// 取工作区（排除任务栏）。`SPI_GETWORKAREA = 0x0030`，`uiParam` 传 0。
    /// 用于把 PiP 放到"不压住用户正在用的东西"的位置。
    pub fn SystemParametersInfoW(uiAction: u32, uiParam: u32, pvParam: *mut core::ffi::c_void, fWinIni: u32) -> BOOL;
    /// 控制台通道：进程级挂到目标控制台（同会话内可用，无需驱动/提权）
    pub fn AttachConsole(dwProcessId: u32) -> BOOL;
    pub fn FreeConsole() -> BOOL;
    pub fn GetStdHandle(nStdHandle: u32) -> HANDLE;
    pub fn WriteConsoleInputW(
        hConsoleInput: HANDLE,
        lpBuffer: *const crate::conin::InputRecord,
        nLength: u32,
        lpNumberOfEventsWritten: *mut u32,
    ) -> BOOL;
    /// 当前进程连的是哪个控制台窗口（attach 之后用来核对"是不是目标那个"）
    pub fn GetConsoleWindow() -> HWND;
    pub fn GetNumberOfConsoleInputEvents(hConsoleInput: HANDLE, lpcNumberOfEvents: *mut u32) -> BOOL;
    pub fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> HANDLE;
    pub fn Process32FirstW(hSnapshot: HANDLE, lppe: *mut ProcessEntry32W) -> BOOL;
    pub fn Process32NextW(hSnapshot: HANDLE, lppe: *mut ProcessEntry32W) -> BOOL;
    pub fn CreateProcessW(
        lpApplicationName: *const u16,
        lpCommandLine: *mut u16,
        lpProcessAttributes: *const c_void,
        lpThreadAttributes: *const c_void,
        bInheritHandles: BOOL,
        dwCreationFlags: u32,
        lpEnvironment: *const c_void,
        lpCurrentDirectory: *const u16,
        lpStartupInfo: *const STARTUPINFOW,
        lpProcessInformation: *mut PROCESS_INFORMATION,
    ) -> BOOL;
    pub fn CloseHandle(hObject: HANDLE) -> BOOL;
    pub fn Sleep(dwMilliseconds: u32);
    pub fn GetTickCount64() -> u64;
    pub fn GetEnvironmentStringsW() -> *mut u16;
    pub fn FreeEnvironmentStringsW(env: *mut u16) -> BOOL;
    pub fn TerminateProcess(hProcess: HANDLE, uExitCode: u32) -> BOOL;
    /// 判断进程是否属于某个 Job。用来区分"我们自己起的"和"用户本来就在跑的"。
    pub fn IsProcessInJob(hProcess: HANDLE, hJob: HANDLE, result: *mut BOOL) -> BOOL;
    pub fn WaitForSingleObject(hHandle: HANDLE, dwMilliseconds: u32) -> u32;
    // ---- Job Object：进程树回收（见 desktop::job） ----
    pub fn CreateJobObjectW(lpJobAttributes: *const c_void, lpName: *const u16) -> HANDLE;
    pub fn SetInformationJobObject(
        hJob: HANDLE,
        JobObjectInformationClass: i32,
        lpJobObjectInformation: *const c_void,
        cbJobObjectInformationLength: u32,
    ) -> BOOL;
    pub fn AssignProcessToJobObject(hJob: HANDLE, hProcess: HANDLE) -> BOOL;
}

#[link(name = "user32")]
extern "system" {
    pub fn CreateDesktopW(
        lpszDesktop: *const u16,
        lpszDevice: *const u16,
        pDevmode: *const c_void,
        dwFlags: u32,
        dwDesiredAccess: u32,
        lpsa: *const c_void,
    ) -> HDESK;
    pub fn OpenDesktopW(
        lpszDesktop: *const u16,
        dwFlags: u32,
        fInherit: BOOL,
        dwDesiredAccess: u32,
    ) -> HDESK;
    pub fn CloseDesktop(hDesktop: HDESK) -> BOOL;
    pub fn SwitchDesktop(hDesktop: HDESK) -> BOOL;
    pub fn SetThreadDesktop(hDesktop: HDESK) -> BOOL;
    pub fn EnumDesktopWindows(
        hDesktop: HDESK,
        lpfn: Option<unsafe extern "system" fn(HWND, LPARAM) -> BOOL>,
        lParam: LPARAM,
    ) -> BOOL;
    pub fn EnumWindows(
        lpfn: Option<unsafe extern "system" fn(HWND, LPARAM) -> BOOL>,
        lParam: LPARAM,
    ) -> BOOL;
    pub fn EnumChildWindows(
        hWndParent: HWND,
        lpfn: Option<unsafe extern "system" fn(HWND, LPARAM) -> BOOL>,
        lParam: LPARAM,
    ) -> BOOL;
    pub fn GetParent(hWnd: HWND) -> HWND;
    pub fn GetFocus() -> HWND;
    /// 跨进程拿"那个线程当前焦点在哪个控件"，这是消息注入能不能真的打进输入框的关键
    pub fn GetGUIThreadInfo(idThread: u32, pgui: *mut GUITHREADINFO) -> BOOL;
    /// 只在"已 SetThreadDesktop 到目标桌面"的线程里才有意义：按屏幕坐标命中最内层窗口
    pub fn WindowFromPoint(Point: POINT) -> HWND;
    /// 同理：光标位置是"每块桌面各自一份"，绑定桌面后读写到的就是那块桌面的光标
    pub fn GetCursorPos(lpPoint: *mut POINT) -> BOOL;
    pub fn SetCursorPos(X: i32, Y: i32) -> BOOL;

    pub fn RegisterClassW(lpWndClass: *const WNDCLASSW) -> ATOM;
    pub fn CreateWindowExW(
        dwExStyle: u32,
        lpClassName: *const u16,
        lpWindowName: *const u16,
        dwStyle: u32,
        X: i32,
        Y: i32,
        nWidth: i32,
        nHeight: i32,
        hWndParent: HWND,
        hMenu: HMENU,
        hInstance: HINSTANCE,
        lpParam: *const c_void,
    ) -> HWND;
    pub fn DefWindowProcW(hWnd: HWND, Msg: u32, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    pub fn ShowWindow(hWnd: HWND, nCmdShow: i32) -> BOOL;
    pub fn UpdateWindow(hWnd: HWND) -> BOOL;
    pub fn GetMessageW(lpMsg: *mut MSG, hWnd: HWND, wMsgFilterMin: u32, wMsgFilterMax: u32) -> BOOL;
    pub fn TranslateMessage(lpMsg: *const MSG) -> BOOL;
    pub fn DispatchMessageW(lpMsg: *const MSG) -> LRESULT;
    pub fn PostQuitMessage(nExitCode: i32);
    pub fn DestroyWindow(hWnd: HWND) -> BOOL;
    pub fn InvalidateRect(hWnd: HWND, lpRect: *const RECT, bErase: BOOL) -> BOOL;
    pub fn BeginPaint(hWnd: HWND, lpPaint: *mut PAINTSTRUCT) -> HDC;
    pub fn EndPaint(hWnd: HWND, lpPaint: *const PAINTSTRUCT) -> BOOL;
    pub fn GetClientRect(hWnd: HWND, lpRect: *mut RECT) -> BOOL;
    pub fn GetWindowRect(hWnd: HWND, lpRect: *mut RECT) -> BOOL;
    pub fn IsWindowVisible(hWnd: HWND) -> BOOL;
    pub fn IsWindow(hWnd: HWND) -> BOOL;
    pub fn IsIconic(hWnd: HWND) -> BOOL;
    pub fn GetWindowTextW(hWnd: HWND, lpString: *mut u16, nMaxCount: i32) -> i32;
    pub fn GetClassNameW(hWnd: HWND, lpClassName: *mut u16, nMaxCount: i32) -> i32;
    pub fn GetWindowLongW(hWnd: HWND, nIndex: i32) -> i32;    pub fn GetWindowThreadProcessId(hWnd: HWND, lpdwProcessId: *mut u32) -> u32;
    pub fn PostMessageW(hWnd: HWND, Msg: u32, wParam: WPARAM, lParam: LPARAM) -> BOOL;
    pub fn SendMessageW(hWnd: HWND, Msg: u32, wParam: WPARAM, lParam: LPARAM) -> isize;
    /// 取窗口进程的 exe 名字（任务栏上"这是什么程序"最直接的信息）
    pub fn QueryFullProcessImageNameW(
        hProcess: HANDLE,
        dwFlags: u32,
        lpExeName: *mut u16,
        lpdwSize: *mut u32,
    ) -> BOOL;
    pub fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: BOOL, dwProcessId: u32) -> HANDLE;

    pub fn SendMessageTimeoutW(
        hWnd: HWND,
        Msg: u32,
        wParam: WPARAM,
        lParam: LPARAM,
        fuFlags: u32,
        uTimeout: u32,
        lpdwResult: *mut usize,
    ) -> isize;
    pub fn SetWindowTextW(hWnd: HWND, lpString: *const u16) -> BOOL;
    pub fn SetCursor(hCursor: HCURSOR) -> HCURSOR;
    pub fn SetCapture(hWnd: HWND) -> HWND;
    pub fn ReleaseCapture() -> BOOL;
    pub fn SendInput(cInputs: u32, pInputs: *const INPUT, cbSize: i32) -> u32;
    pub fn AttachThreadInput(idAttach: u32, idAttachTo: u32, fAttach: BOOL) -> BOOL;
    pub fn SetForegroundWindow(hWnd: HWND) -> BOOL;
    pub fn SetLayeredWindowAttributes(hWnd: HWND, key: u32, alpha: u8, flags: u32) -> BOOL;
    pub fn SetWindowPos(hWnd: HWND, after: HWND, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> BOOL;
    pub fn SetFocus(hWnd: HWND) -> HWND;
    pub fn ScreenToClient(hWnd: HWND, lpPoint: *mut POINT) -> BOOL;
    pub fn ClientToScreen(hWnd: HWND, lpPoint: *mut POINT) -> BOOL;
    pub fn GetForegroundWindow() -> HWND;
    pub fn PrintWindow(hWnd: HWND, hdcBlt: HDC, nFlags: u32) -> BOOL;
    pub fn GetDC(hWnd: HWND) -> HDC;
    pub fn GetWindowDC(hWnd: HWND) -> HDC;
    pub fn ReleaseDC(hWnd: HWND, hDC: HDC) -> i32;
    /// 取单点像素（COLORREF = 0x00BBGGRR）。用来判断"这块画面是不是空的"：
    /// GPU 合成窗口的 PrintWindow 会返回成功但客户区纯白，只有看像素才认得出来。
    pub fn GetPixel(hDC: HDC, x: i32, y: i32) -> u32;
    pub fn LoadCursorW(hInstance: HINSTANCE, lpCursorName: *const u16) -> HCURSOR;
    /// 窗口类光标：记事本的输入框会挂 IDC_IBEAM，用它才能画出"该有的那支光标"
    pub fn GetClassLongPtrW(hWnd: HWND, nIndex: i32) -> usize;
    /// 把系统光标图标画进 32bpp DIB（DI_NORMAL 会做 alpha 混合，边缘不留锯齿）
    pub fn DrawIconEx(
        hdc: HDC,
        xLeft: i32,
        yTop: i32,
        hIcon: HANDLE,
        cxWidth: i32,
        cyWidth: i32,
        istepIfAniCur: u32,
        hbrFlickerFreeDraw: HANDLE,
        diFlags: u32,
    ) -> BOOL;
    /// 按 alpha 提交分层窗口画面：光标图标带阴影/抗锯齿的外观靠它
    pub fn UpdateLayeredWindow(
        hWnd: HWND,
        hdcDst: HDC,
        pptDst: *const POINT,
        psize: *const SIZE,
        hdcSrc: HDC,
        pptSrc: *const POINT,
        crKey: u32,
        pblend: *const BLENDFUNCTION,
        dwFlags: u32,
    ) -> BOOL;
    pub fn SetProcessDpiAwarenessContext(value: isize) -> BOOL;
    pub fn GetDpiForSystem() -> u32;
    pub fn ChildWindowFromPointEx(hWnd: HWND, pt: POINT, flags: u32) -> HWND;
    pub fn GetWindowDisplayAffinity(hWnd: HWND, pdwAffinity: *mut u32) -> BOOL;
    pub fn MapVirtualKeyW(uCode: u32, uMapType: u32) -> u32;
    /// 字符 → 虚拟键（低位 vk，bit8 = 需要 Shift）；查不到返回 -1
    pub fn VkKeyScanW(ch: i16) -> i16;
    pub fn GetKeyState(nVirtKey: i32) -> i16;
    pub fn FillRect(hdc: HDC, lprc: *const RECT, hbr: HBRUSH) -> i32;
    pub fn DrawTextW(hdc: HDC, lpchText: *const u16, cchText: i32, lprc: *mut RECT, format: u32) -> i32;
    pub fn SetBkMode(hdc: HDC, mode: i32) -> i32;
    pub fn SetTextColor(hdc: HDC, color: u32) -> u32;
    pub fn StretchBlt(
        hdcDest: HDC,
        xDest: i32,
        yDest: i32,
        wDest: i32,
        hDest: i32,
        hdcSrc: HDC,
        xSrc: i32,
        ySrc: i32,
        wSrc: i32,
        hSrc: i32,
        rop: u32,
    ) -> BOOL;
    pub fn SetBrushOrgEx(hdc: HDC, x: i32, y: i32, lppt: *mut POINT) -> BOOL;
}

#[link(name = "gdi32")]
extern "system" {
    pub fn CreateCompatibleDC(hdc: HDC) -> HDC;
    pub fn CreateCompatibleBitmap(hdc: HDC, cx: i32, cy: i32) -> HBITMAP;
    /// 32bpp 带 alpha 的 DIB：绘制系统光标图标时靠它保留抗锯齿边缘
    pub fn CreateDIBSection(
        hdc: HDC,
        pbmi: *const BITMAPINFO,
        usage: u32,
        ppvBits: *mut *mut c_void,
        hSection: HANDLE,
        offset: u32,
    ) -> HBITMAP;
    pub fn SelectObject(hdc: HDC, h: HANDLE) -> HANDLE;
    pub fn DeleteDC(hdc: HDC) -> BOOL;
    pub fn DeleteObject(ho: HANDLE) -> BOOL;
    pub fn GetDIBits(
        hdc: HDC,
        hbm: HBITMAP,
        start: u32,
        cLines: u32,
        lpvBits: *mut c_void,
        lpbmi: *mut BITMAPINFO,
        usage: u32,
    ) -> i32;
    pub fn StretchDIBits(
        hdc: HDC,
        xDest: i32,
        yDest: i32,
        wDest: i32,
        hDest: i32,
        xSrc: i32,
        ySrc: i32,
        wSrc: i32,
        hSrc: i32,
        lpBits: *const c_void,
        lpbmi: *const BITMAPINFO,
        iUsage: u32,
        rop: u32,
    ) -> i32;
    pub fn SetStretchBltMode(hdc: HDC, mode: i32) -> i32;
    pub fn BitBlt(
        hdc: HDC,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        hdcSrc: HDC,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> BOOL;
    pub fn CreateSolidBrush(color: u32) -> HBRUSH;
}

// ---------------- 小工具 ----------------

pub const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
pub const IDC_ARROW: usize = 32512;
pub const IDC_IBEAM: usize = 32513;
pub const IDC_WAIT: usize = 32514;
pub const IDC_CROSS: usize = 32515;
pub const IDC_UPARROW: usize = 32516;
pub const IDC_SIZENWSE: usize = 32642;
pub const IDC_SIZENESW: usize = 32643;
pub const IDC_SIZEWE: usize = 32644;
pub const IDC_SIZENS: usize = 32645;
pub const IDC_SIZEALL: usize = 32646;
pub const IDC_NO: usize = 32648;
pub const IDC_HAND: usize = 32649;
pub const IDC_APPSTARTING: usize = 32650;
pub const IDC_HELP: usize = 32651;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `ChildWindowFromPointEx` 的跳过标志
pub const DT_END_ELLIPSIS: u32 = 0x0000_8000;
pub const SKIPINVISIBLE: u32 = 0x0001;
pub const SKIPDISABLED: u32 = 0x0002;

pub fn rgb(r: u8, g: u8, b: u8) -> u32 {
    // COLORREF: 0x00BBGGRR
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// `GetPixel` 失败时的返回值。
pub const CLR_INVALID: u32 = 0xFFFF_FFFF;

/// 窗口类名（小写），用于日志/判定。读不到时返回 "?"，不 panic。
pub fn class_of(h: HWND) -> String {
    if h.is_null() {
        return "?".to_string();
    }
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return "?".to_string();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

pub fn get_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

pub fn mk_lparam(x: i32, y: i32) -> LPARAM {
    (((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF)) as isize
}

/// 原型级 vk → 字符（不处理 Shift/大小写，够验证链路用）
pub fn vk_to_char(vk: u16) -> Option<u16> {
    match vk {
        0x41..=0x5A => Some(b'a' as u16 + (vk - 0x41)),
        0x30..=0x39 => Some(b'0' as u16 + (vk - 0x30)),
        0x20 => Some(b' ' as u16),
        0x08 => Some(0x08),
        0x0D => Some(0x0D),
        0x09 => Some(0x09),
        _ => None,
    }
}

/// 字符 → 虚拟键（用于把"打字"变成 KEYDOWN/KEYUP，Chromium 才认）。
/// 只覆盖 ASCII 可打印字符；中文等没有对应 VK 的一律返回 None（退回 WM_CHAR）。
pub fn vk_for_char(c: u32) -> Option<u16> {
    // 交给系统映射：VkKeyScanW 低字节就是 VK，0xFF 表示无对应键
    let r = unsafe { VkKeyScanW(c as i16) };
    if r == -1 {
        // 非 ASCII / 无映射
        return if (0x20..0x7f).contains(&c) {
            Some(c as u16)
        } else {
            None
        };
    }
    let vk = (r & 0xFF) as u16;
    if vk == 0xFF {
        None
    } else {
        Some(vk)
    }
}

// ---------------- DWM 缩略图（省 CPU 的候选后端）----------------
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct DWM_THUMBNAIL_PROPERTIES {
    pub dwFlags: u32,
    pub rcDestination: RECT,
    pub rcSource: RECT,
    pub opacity: u8,
    pub fVisible: BOOL,
    pub fSourceClientAreaOnly: BOOL,
}

pub const DWM_TNP_RECTDESTINATION: u32 = 0x0000_0001;
pub const DWM_TNP_RECTSOURCE: u32 = 0x0000_0002;
pub const DWM_TNP_OPACITY: u32 = 0x0000_0004;
pub const DWM_TNP_VISIBLE: u32 = 0x0000_0008;
pub const DWM_TNP_SOURCECLIENTAREAONLY: u32 = 0x0000_0010;

#[link(name = "dwmapi")]
extern "system" {
    pub fn DwmRegisterThumbnail(dest: HWND, src: HWND, out: *mut isize) -> i32;
    pub fn DwmUnregisterThumbnail(thumb: isize) -> i32;
    pub fn DwmUpdateThumbnailProperties(thumb: isize, props: *const DWM_THUMBNAIL_PROPERTIES) -> i32;
    /// 拿"缩略图真正的源尺寸"——这是判断映射该用哪个矩形的事实依据，不再靠推测
    pub fn DwmQueryThumbnailSourceSize(thumb: isize, pSize: *mut SIZE) -> i32;
    pub fn DwmGetWindowAttribute(hWnd: HWND, attr: u32, pv: *mut c_void, cb: u32) -> i32;
}

/// 窗口**可见**表面矩形（不含 Win10 起那圈不可见的缩放边框）。
/// `GetWindowRect` 会给带阴影外扩的那版，和 DWM 合成出来的画面不是同一个域 ——
/// 250% 缩放下每边能差 16~20 物理像素，正好体现为"点击错位、越靠边越明显"。
pub const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
// ---------------- 注册表（每任务私有 hive 探针）----------------
pub type HKEY = *mut c_void;
pub const HKEY_CURRENT_USER: HKEY = 0x8000_0001usize as isize as HKEY;
pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
pub const WM_GETICON: u32 = 0x0007;
pub const ICON_SMALL2: usize = 2;
pub const KEY_ALL_ACCESS: u32 = 0x000F_003F;
pub const REG_SZ: u32 = 1;

#[link(name = "advapi32")]
extern "system" {
    pub fn RegCreateKeyExW(
        hKey: HKEY,
        lpSubKey: *const u16,
        Reserved: u32,
        lpClass: *const u16,
        dwOptions: u32,
        samDesired: u32,
        lpSecurityAttributes: *mut c_void,
        phkResult: *mut HKEY,
        lpdwDisposition: *mut u32,
    ) -> i32;
    pub fn RegOpenKeyExW(hKey: HKEY, lpSubKey: *const u16, ulOptions: u32, samDesired: u32, phkResult: *mut HKEY) -> i32;
    pub fn RegSetValueExW(hKey: HKEY, lpValueName: *const u16, Reserved: u32, dwType: u32, lpData: *const u8, cbData: u32) -> i32;
    pub fn RegQueryValueExW(hKey: HKEY, lpValueName: *const u16, lpReserved: *mut u32, lpType: *mut u32, lpData: *mut u8, lpcbData: *mut u32) -> i32;
    pub fn RegCloseKey(hKey: HKEY) -> i32;
    pub fn RegDeleteKeyW(hKey: HKEY, lpSubKey: *const u16) -> i32;
    pub fn RegSaveKeyW(hKey: HKEY, lpFile: *const u16, lpSecurityAttributes: *mut c_void) -> i32;
    pub fn RegLoadAppKeyW(lpFile: *const u16, phkResult: *mut HKEY, samDesired: u32, dwOptions: u32, Reserved: u32) -> i32;
    pub fn RegOverridePredefKey(hKey: HKEY, hNewHKey: HKEY) -> i32;
}
// ---------------- 令牌特权（RegSaveKey 需要 SeBackupPrivilege）----------------
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct LUID {
    pub LowPart: u32,
    pub HighPart: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct LUID_AND_ATTRIBUTES {
    pub Luid: LUID,
    pub Attributes: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct TOKEN_PRIVILEGES {
    pub PrivilegeCount: u32,
    pub Privileges: [LUID_AND_ATTRIBUTES; 1],
}

pub const TOKEN_ADJUST_PRIVILEGES: u32 = 0x0020;
pub const TOKEN_QUERY: u32 = 0x0008;
pub const SE_PRIVILEGE_ENABLED: u32 = 0x0002;

#[link(name = "advapi32")]
extern "system" {
    pub fn OpenProcessToken(process: HANDLE, desired: u32, token: *mut HANDLE) -> i32;
    pub fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut LUID) -> i32;
    pub fn AdjustTokenPrivileges(
        token: HANDLE,
        disable_all: i32,
        new_state: *const TOKEN_PRIVILEGES,
        buf_len: u32,
        prev: *mut TOKEN_PRIVILEGES,
        ret_len: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetCurrentProcess() -> HANDLE;
    /// 复制句柄给退出码监视线程用，避免和 desktop::shutdown() 的 CloseHandle 双关。
    pub fn DuplicateHandle(
        h_source_process: HANDLE,
        h_source_handle: HANDLE,
        h_target_process: HANDLE,
        lp_target_handle: *mut HANDLE,
        dw_desired_access: u32,
        b_inherit_handle: i32,
        dw_options: u32,
    ) -> i32;
    /// 查子进程退出码；STILL_ACTIVE(259) = 仍在运行。
    pub fn GetExitCodeProcess(h_process: HANDLE, lp_exit_code: *mut u32) -> i32;
}

pub const DUPLICATE_SAME_ACCESS: u32 = 0x0002;
