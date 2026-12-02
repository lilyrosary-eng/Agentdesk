//! 输入注入：一条独立的"桌面绑定线程" + 两条注入路径。
//!
//! 实测结论（本机 Windows 11 24H2）：
//!   1. `SetThreadDesktop(AgentDesk)` 能成功，但 `SendInput` 一律返回 `ERROR_ACCESS_DENIED(5)`
//!      —— 因为 SendInput 只往**当前会话的输入桌面**注射，隐藏桌面不是输入桌面。
//!   2. 所以必须有第二条路：`PostMessage` 直接往目标窗口投鼠标/键盘消息。它绕过输入队列，
//!      不要求桌面是活动桌面，代价是对"只认 RawInput / 只吃真实设备事件"的程序无效。
//!   3. 生产级要覆盖 UAC 与游戏，得上虚拟 HID / 注入驱动（设备级），那是另一条工程量。

use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::frame::Shared;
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
    /// 当前要操作的目标窗口（抓帧线程挑出来的那个）
    Target(usize),
    /// 绝对坐标（Agent 桌面坐标系）
    Move(i32, i32),
    Button { right: bool, down: bool },
    Wheel(i32),
    Key { vk: u16, scan: u16, ext: bool, up: bool },
    /// 直接投一个字符（WM_CHAR 语义），中文/符号都走这条，不用做 vk 映射
    Char(u16),
    /// 给 Chromium/Electron 类窗口"打字"：走 KEYDOWN+KEYUP（它们不认 WM_CHAR）
    KeyText(u16),
    Focus(usize),
}

struct Inj {
    target: usize,
    last: (i32, i32),
    use_post: bool,
    post_logged: bool,
    key_logged: bool,
    move_logged: bool,
    /// 目标是控制台时的宿主 pid（0 = 不是控制台）。控制台只读输入缓冲区，
    /// 窗口消息对它无效（实测 `WM_CHAR` 投进去命令根本不执行），必须走 `WriteConsoleInput`。
    con_pid: u32,
    con_logged: bool,
    /// 沿这块桌面的共享态：Move 之后要把光标位置写回，并通知 UI 线程挪覆盖层
    shared: Arc<Mutex<Shared>>,
    pip: HWND,
}

/// 控制台窗口的类名特征（经典 conhost 是 ConsoleWindowClass，Windows Terminal 另一套）
fn console_pid_of(top: HWND) -> u32 {
    if top.is_null() {
        return 0;
    }
    let cls = crate::desktop::window_class(top).to_ascii_lowercase();
    let is_con = cls.contains("console") || cls.contains("terminal") || cls.contains("cascadia");
    if !is_con {
        return 0;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(top, &mut pid) };
    pid
}

/// 换目标窗口时同步刷新控制台判定（Target / Focus 两条路都要走这里）
fn set_target(st: &mut Inj, x: usize) -> Result<(), u32> {
    st.target = x;
    let pid = console_pid_of(x as HWND);
    if pid != st.con_pid {
        st.con_pid = pid;
        if pid != 0 && !st.con_logged {
            st.con_logged = true;
            log(&format!(
                "[input] 目标判定为控制台（class='{}' pid={pid}）→ 键入改走 WriteConsoleInput",
                crate::desktop::window_class(x as HWND)
            ));
        } else if pid == 0 {
            log("[input] 目标不是控制台，回到窗口消息注入");
        }
    }
    Ok(())
}

pub fn start(desk: HDESK, shared: Arc<Mutex<Shared>>, pip: HWND) -> Sender<Action> {
    let (tx, rx) = channel::<Action>();
    let d = DeskPtr(desk);
    // 句柄裸指针不能跨线程捕获，转成地址带进去再还原
    let pip_addr = pip as usize;
    thread::spawn(move || {
        let hd = d.get();
        let ok = unsafe { SetThreadDesktop(hd) };
        let err = unsafe { GetLastError() };
        if ok == 0 {
            // 【2026-12-02 修，用户一手报告"主桌面光标被移来移去"】
            // 旧代码只打警告就继续跑。但注入线程若还留在**主桌面**，
            // 后面的 SetCursorPos / SendInput 会直接移动/注入用户的真实光标——
            // 这是最严重的越界，不能"警告后照做"。硬停：线程退出 → rx 全部断开，
            // 所有 ctl 注入命令立刻拿到显式错误，绝不碰主桌面。
            log(&format!(
                "[input] 致命：SetThreadDesktop 失败 err={err}，注入线程拒绝启动（防止移动主桌面光标）。\
                 常见原因：调用前该线程已创建过窗口。修复后重启实例。"
            ));
            return;
        }
        let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        log(&format!(
            "[input] 已绑定 Agent 桌面(handle=0x{:x})，该桌面尺寸 {sw}x{sh}",
            hd as usize
        ));

        // 【第二道保险】SetThreadDesktop 返回 1 不代表真的绑到了隐藏桌面：
        // 若该句柄其实指向主桌面，后面的 SetCursorPos 就会动用户光标。
        // 判据：非输入桌面上 GetCursorPos 恒 err=5（README §257 / capture.rs 实测同款）。
        // 这里若 GetCursorPos 居然成功，说明线程不在隐藏桌面 → 立刻退出，不发任何输入。
        {
            let mut probe = POINT { x: 0, y: 0 };
            let got = unsafe { GetCursorPos(&mut probe) };
            if got != 0 {
                log(&format!(
                    "[input] 致命：绑定后 GetCursorPos 仍成功({},{}) err={}，\
                     说明线程没在非输入桌面（可能绑到了主桌面）。注入线程拒绝启动，\
                     防止移动用户真实光标。",
                    probe.x,
                    probe.y,
                    unsafe { GetLastError() }
                ));
                return;
            }
            log("[input] 桌面归属自检通过：GetCursorPos=err5（非输入桌面），SetCursorPos 安全");
        }

        let mut st = Inj {
            target: 0,
            last: (0, 0),
            use_post: false,
            post_logged: false,
            key_logged: false,
            move_logged: false,
            con_pid: 0,
            con_logged: false,
            shared,
            pip: pip_addr as HWND,
        };
        while let Ok(a) = rx.recv() {
            if let Err(e) = apply(&mut st, a) {
                log(&format!("[input] 注入失败 {a:?} err={e}"));
            }
        }
        log("[input] 线程退出");
    });
    tx
}

fn apply(st: &mut Inj, a: Action) -> Result<(), u32> {
    // 目标切换与注入路径无关，在这里统一处理，顺便判定"这个目标是不是控制台"
    match a {
        Action::Target(x) | Action::Focus(x) => return set_target(st, x),
        _ => {}
    }
    // 字符走消息注入：SendInput 只能打键盘布局里有的键，中文/符号必然丢；
    // 控制台目标同理 —— 它只读输入缓冲区，消息和 SendInput 都无效，必须走 WriteConsoleInput，
    // 而那条路也只在 post_apply 里分流（native 分支用的是设备输入）。
    if st.con_pid != 0 || matches!(a, Action::Char(_) | Action::KeyText(_)) {
        return post_apply(st, a);
    }
    if st.use_post {
        return post_apply(st, a);
    }
    match unsafe { native_apply(st, a) } {
        Ok(()) => Ok(()),
        Err(5) => {
            // ACCESS_DENIED：非输入桌面，SendInput 不可用 → 一次性降级
            if !st.post_logged {
                log("[input] SendInput 被拒(err=5，隐藏桌面不是输入桌面) → 降级为消息注入");
                st.post_logged = true;
            }
            st.use_post = true;
            post_apply(st, a)
        }
        Err(e) => Err(e),
    }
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

unsafe fn native_apply(st: &mut Inj, a: Action) -> Result<(), u32> {
    match a {
        Action::Target(x) => {
            st.target = x;
            Ok(())
        }
        Action::Move(x, y) => {
            st.last = (x, y);
            move_abs(x, y)
        }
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
        // 字符一律走消息注入（apply 里已经先分流），native 分支不该收到它
        Action::Char(_) | Action::KeyText(_) => Err(5),
        Action::Focus(h) => {
            let hwnd = h as HWND;
            if hwnd.is_null() {
                return Ok(());
            }
            // 守卫：绝不对 PiP 自己（或它的子/父链）抢前台。
            // 以前 F8 重聚焦/click 的"补激活"如果把 PiP 当目标，SetForegroundWindow 就会
            // 把 AgentDesk 弹到用户面前 —— 用户明确要求"不抢前台"，这里直接拒。
            let pip = crate::pip_hwnd();
            if !pip.is_null() {
                let mut cur = hwnd;
                for _ in 0..8 {
                    if cur.is_null() {
                        break;
                    }
                    if cur == pip {
                        log(&format!(
                            "[input] focus 拒绝：目标是 PiP 自己（0x{:x}），不抢前台/不置顶",
                            hwnd as usize
                        ));
                        return Ok(());
                    }
                    cur = GetParent(cur);
                }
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

/// 消息注入：往目标窗口投消息，不要求桌面是输入桌面。
/// 三个必须做对的细节：
///   1. 鼠标要投给**命中的最内层窗口**（WindowFromPoint），不是顶层窗口；
///   2. 键盘要投给**目标线程的焦点控件**（GetGUIThreadInfo），不是顶层窗口；
///   3. 真正的 PostMessage 交给**未绑定桌面**的投递线程做——绑定线程投字会插两遍（见 start() 注释）。
fn post_apply(st: &mut Inj, a: Action) -> Result<(), u32> {
    let top = st.target as HWND;
    unsafe {
        match a {
            Action::Target(x) => {
                st.target = x;
                Ok(())
            }
            Action::Move(x, y) => {
                st.last = (x, y);
                // 先把那块桌面的真光标挪过去：GetCursorPos 是每桌面一份，
                // 这样 PiP 里显示的光标、"命中窗口"的点、后续点击位置三者才是一致的。
                // （SendInput 在非输入桌面上恒 err=5，SetCursorPos 没有这个限制。）
                if SetCursorPos(x, y) == 0 {
                    let e = GetLastError();
                    if !st.move_logged {
                        st.move_logged = true;
                        log(&format!("[input] SetCursorPos 失败 err={e}（光标位置可能不跟随）"));
                    }
                }
                // 写回共享态并让 UI 线程立刻挪覆盖层：不等抓帧循环那 250ms，
                // 否则手动拖 PiP 时"画面是实时的、光标却一格一格跳"。
                if let Ok(mut s) = st.shared.lock() {
                    s.cursor = POINT { x, y };
                }
                crate::request_overlay(st.pip);
                let h = hit_window(top, x, y).unwrap_or(top);
                if h.is_null() {
                    return Err(0);
                }
                let mut pt = POINT { x, y };
                ScreenToClient(h, &mut pt);
                post(h, WM_MOUSEMOVE, 0, mk_lparam(pt.x, pt.y));
                Ok(())
            }
            Action::Button { right, down } => {
                let (x, y) = st.last;
                let h = hit_window(top, x, y).unwrap_or(top);
                if h.is_null() {
                    return Err(0);
                }
                let (msg, wp) = match (right, down) {
                    (false, true) => (WM_LBUTTONDOWN, 1usize),
                    (false, false) => (WM_LBUTTONUP, 0),
                    (true, true) => (WM_RBUTTONDOWN, 2),
                    (true, false) => (WM_RBUTTONUP, 0),
                };
                let mut pt = POINT { x, y };
                ScreenToClient(h, &mut pt);
                post(h, msg, wp, mk_lparam(pt.x, pt.y));
                if down {
                    // 每次按下都留一条账：点在哪 → 命中哪个类 → 客户区坐标是多少。
                    // 点击频率低，不会淹日志；出问题时这一行就是"尺子"。
                    let cls = crate::win::class_of(h);
                    if let Ok(mut g) = LAST_HIT_CLASS.lock() {
                        *g = cls.clone();
                    }
                    log(&format!(
                        "[input] 点击：屏幕({x},{y}) → {cls} 客户区({},{}) msg=0x{msg:x}",
                        pt.x,
                        pt.y
                    ));
                }
                Ok(())
            }
            Action::Wheel(delta) => {
                let (x, y) = st.last;
                let h = hit_window(top, x, y).unwrap_or(top);
                if h.is_null() {
                    return Err(0);
                }
                // wParam 高字 = 滚动量，低字 = 键状态
                let wp = ((delta as isize) << 16) as WPARAM;
                post(h, WM_MOUSEWHEEL, wp, 0);
                Ok(())
            }
            Action::Key { vk, scan, up, .. } => {
                if st.con_pid != 0 {
                    // 控制台：连 vk 都不用映射成消息，直接写输入缓冲区
                    return if up {
                        Ok(())
                    } else {
                        crate::conin::press_key(st.con_pid, vk, true)
                    };
                }
                let h = focus_of(top).unwrap_or(top);
                if h.is_null() {
                    return Err(0);
                }
                // 目标是不是"文本插入型"控件：Edit/RichEdit/浏览器输入框这类，
                // 发 KEYDOWN 就够（它的消息循环 TranslateMessage 会生成 WM_CHAR），
                // 再补 KEYUP 会**插两遍**（实测记事本 "zz"）。而游戏/Chromium 必须收到
                // 完整的按下+抬起才能驱动游戏逻辑，所以按类名分流，两边的语义都不牺牲。
                let cls = crate::desktop::window_class(h).to_ascii_lowercase();
                let text_like = cls.contains("edit")
                    || cls.contains("richedit")
                    || cls.contains("textbox")
                    || cls.contains("scintilla");
                let sc = if scan != 0 { scan } else { MapVirtualKeyW(vk as u32, 0) as u16 };
                let lp_down = (1 | ((sc as isize) << 16)) as LPARAM;
                if up {
                    if text_like {
                        return Ok(());
                    }
                    post(h, WM_KEYUP, vk as usize, (lp_down | 0xC000_0000u32 as isize) as LPARAM);
                    return Ok(());
                }
                post(h, WM_KEYDOWN, vk as usize, lp_down);
                Ok(())
            }
            Action::Focus(x) => {
                st.target = x;
                Ok(())
            }
            Action::Char(c) => {
                if st.con_pid != 0 {
                    // 控制台的字符只认输入缓冲区里的 KEY_EVENT（UnicodeChar）
                    return crate::conin::type_text(st.con_pid, &char::from_u32(c as u32).map(String::from).unwrap_or_default()).map(|_| ());
                }
                let h = focus_of(top).unwrap_or(top);
                if h.is_null() {
                    return Err(0);
                }
                // 文本插入走 WM_CHAR：字符原样送达，大小写、中文都不会被键盘状态影响。
                // （早前试过把 type 也改成 KEYDOWN，结果大小写丢失 —— 目标进程的 shift 状态
                //   是空的，TranslateMessage 只能按 VK 出大写。所以"打字"和"按键"必须分开：
                //   打字 = WM_CHAR，游戏按键 = `key` 命令走 KEYDOWN。）
                post(h, WM_CHAR, c as usize, 1);
                Ok(())
            }
            Action::KeyText(c) => {
                // 专门给 Chromium/Electron 类窗口的"打字"：它们不认 WM_CHAR，
                // 只能靠 KEYDOWN 走 keydown 事件（再在其内部合成输入）。
                let h = focus_of(top).unwrap_or(top);
                if h.is_null() {
                    return Err(0);
                }
                if let Some(vk16) = crate::win::vk_for_char(c as u32) {
                    let vk = vk16 as u32;
                    let sc = MapVirtualKeyW(vk, 0) as u16;
                    post(h, WM_KEYDOWN, vk as usize, (1 | ((sc as isize) << 16)) as LPARAM);
                    post(h, WM_KEYUP, vk as usize, (1 | ((sc as isize) << 16) | 0xC000_0000u32 as isize) as LPARAM);
                    return Ok(());
                }
                post(h, WM_CHAR, c as usize, 1);
                Ok(())
            }
        }
    }
}

fn post(h: HWND, msg: u32, wp: usize, lp: isize) {
    if h.is_null() {
        log(&format!("[input] 丢弃消息 0x{msg:x}：目标窗口为空"));
        return;
    }
    let ok = unsafe { PostMessageW(h, msg, wp, lp) };
    if ok == 0 {
        let e = unsafe { GetLastError() };
        log(&format!(
            "[input] 投递失败 msg=0x{msg:x} hwnd=0x{:x} err={e}",
            h as usize
        ));
    }
}

/// 在**目标窗口树内**自顶向下找最内层窗口。
///
/// 这里曾经用 `WindowFromPoint`，那是错的：它只查**调用者所在的那张桌面**，
/// 目标窗口跑在隐藏桌面上，它根本看不见——跨桌面时会返回 null，或者返回主桌面上
/// 同坐标的无关窗口（连 PiP 窗口自己都可能被返回）。拿那个句柄做 `ScreenToClient`，
/// 换算出来就是错的客户区坐标，"点哪儿偏哪儿"、偏多少看运气。这就是用户报的点击错位。
///
/// `ChildWindowFromPointEx` 接受 hwnd 参数、按窗口树找，跨桌面可用，所以逐层下降即可。
unsafe fn hit_in_tree(top: HWND, x: i32, y: i32) -> HWND {
    if top.is_null() {
        return top;
    }
    let mut cur = top;
    let mut depth = 0;
    loop {
        depth += 1;
        if depth > 32 {
            log(&format!("[input] 命中链超过 32 层，停在 0x{:x}", cur as usize));
            break;
        }
        let mut cpt = POINT { x, y };
        ScreenToClient(cur, &mut cpt);
        let next = ChildWindowFromPointEx(
            cur,
            cpt,
            SKIPINVISIBLE | SKIPDISABLED,
        );
        if next.is_null() || next == cur {
            break;
        }
        cur = next;
    }
    cur
}

/// 最近一次点击**实际命中**的窗口类名（由注入线程写、ctl 线程读）。
///
/// 为什么不能由 ctl 自己去查：滚动/点击的命中是在**绑定到隐藏桌面**的注入线程里算的，
/// ctl 线程不在那块桌面上，`ChildWindowFromPointEx` 只能拿到顶层窗口，
/// 拿不到真正吃消息的那个子窗口（画图就是顶层普通窗口 + 内部 `Afx:...` 客户区）。
pub(crate) static LAST_HIT_CLASS: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub(crate) fn last_hit_class() -> String {
    LAST_HIT_CLASS.lock().map(|s| s.clone()).unwrap_or_default()
}

/// 命中窗口 + 打一次对账日志（把"尺子"也摆出来：点在哪、落到哪个类、客户区坐标是多少）
///
/// 对外可见：`ctl click` 用它来判断"这次点击实际落到了哪类窗口"，
/// 从而给出"这类程序常忽略合成消息"的提示（判据必须是**最内层**窗口，
/// 顶层窗口的类名看不出问题——画图的顶层是普通窗口，真正吃消息的是里面的 `Afx:...` 客户区）。
pub(crate) unsafe fn hit_window(top: HWND, x: i32, y: i32) -> Option<HWND> {
    let h = hit_in_tree(top, x, y);
    if h.is_null() {
        log(&format!("[input] 命中失败：WindowFromPoint/树内查找都没拿到 hwnd，点=({x},{y})"));
        return None;
    }
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let mut cpt = POINT { x, y };
        ScreenToClient(h, &mut cpt);
        log(&format!(
            "[input] 命中链：顶层=0x{:x}({}) → 最内层=0x{:x}({})，屏幕({x},{y}) → 客户区({},{})",
            top as usize,
            crate::win::class_of(top),
            h as usize,
            crate::win::class_of(h),
            cpt.x,
            cpt.y
        ));
    }
    Some(h)
}

/// 目标窗口所属线程的当前焦点控件（跨进程可用）。
unsafe fn focus_of(hwnd: HWND) -> Option<HWND> {
    if hwnd.is_null() {
        return None;
    }
    let tid = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
    let mut gti = GUITHREADINFO::default();
    gti.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    if GetGUIThreadInfo(tid, &mut gti) == 0 {
        return None;
    }
    if gti.hwndFocus.is_null() {
        None
    } else {
        Some(gti.hwndFocus)
    }
}
