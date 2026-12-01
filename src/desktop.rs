//! 桌面生命周期：建桌面 / 在其中起进程 / 枚举窗口 / 收尾。
//!
//! 关键点：`CreateDesktopW` 只在**当前窗口站**（WinSta0）下建桌面；
//! 子进程必须用 `STARTUPINFO.lpDesktop = "WinSta0\\<name>"` 才会长在那块桌面上。

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::util::log;
use crate::win::*;

#[allow(dead_code)]
pub struct Job {
    pub desk: HDESK,
    pub desk_name: String,
    pub pi: PROCESS_INFORMATION,
    pub launched: String,
}

/// 全进程共用的一个 Job。所有启动出来的进程都塞进去，KILL_ON_JOB_CLOSE 一开，
/// 不管我们是正常退出、崩溃，还是被任务管理器强杀，整棵进程树都会被内核收掉。
///
/// 为什么不是"退出时逐个 TerminateProcess"：那只管直接子进程，
/// `--launch powershell.exe` 再在里面起的 GUI 程序是孙进程，早先版本全留在桌面上。
static JOB: OnceLock<usize> = OnceLock::new();

fn job() -> Option<HANDLE> {
    let v = JOB.get_or_init(|| unsafe {
        let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if h.is_null() {
            log(&format!(
                "[desktop] CreateJobObject 失败 err={}（回收退化为逐进程杀）",
                GetLastError()
            ));
            return 0;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            h,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            &info as *const _ as *const c_void,
            std::mem::size_of_val(&info) as u32,
        );
        if ok == 0 {
            log(&format!(
                "[desktop] SetInformationJobObject 失败 err={}（不会有自动回收）",
                GetLastError()
            ));
        }
        h as usize
    });
    if *v == 0 {
        None
    } else {
        Some(*v as HANDLE)
    }
}

fn access_mask() -> u32 {
    DESKTOP_CREATEWINDOW
        | DESKTOP_CREATEMENU
        | DESKTOP_ENUMERATE
        | DESKTOP_READOBJECTS
        | DESKTOP_WRITEOBJECTS
        | DESKTOP_SWITCHDESKTOP
        | DESKTOP_HOOKCONTROL
}

pub fn create(name: &str) -> Result<HDESK, u32> {
    let wname = wide(name);
    let h = unsafe {
        CreateDesktopW(
            wname.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            access_mask(),
            std::ptr::null(),
        )
    };
    if h.is_null() {
        let e = unsafe { GetLastError() };
        log(&format!("[desktop] CreateDesktopW({name}) 失败 err={e}"));
        return Err(e);
    }
    log(&format!("[desktop] 已创建桌面 WinSta0\\{name} handle={h:p}"));
    Ok(h)
}

/// 拼环境块：继承本进程环境，再按 `extra` 覆盖/追加（大小写不敏感）。
/// 返回 UTF-16 的 "K=V\0K=V\0\0"，配合 CREATE_UNICODE_ENVIRONMENT 传给 CreateProcessW。
fn build_env(extra: &[(String, String)]) -> Vec<u16> {
    let mut items: Vec<String> = Vec::new();
    unsafe {
        let raw = GetEnvironmentStringsW();
        if !raw.is_null() {
            let mut p = raw;
            while *p != 0 {
                let mut n = 0usize;
                while *p.add(n) != 0 {
                    n += 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
                items.push(s);
                p = p.add(n + 1);
            }
            FreeEnvironmentStringsW(raw);
        }
    }
    for (k, v) in extra {
        let hit = items.iter().position(|s| {
            // "=C:=..." 这种驱动器当前目录项不要碰，只覆盖正常键
            if s.starts_with('=') {
                return false;
            }
            // 用 split_once 比对键名，避免按字节切片切到多字节字符上
            match s.split_once('=') {
                Some((key, _)) => key.eq_ignore_ascii_case(k),
                None => false,
            }
        });
        match hit {
            Some(i) => items[i] = format!("{k}={v}"),
            None => items.push(format!("{k}={v}")),
        }
    }
    let mut out: Vec<u16> = Vec::new();
    for s in &items {
        out.extend(s.encode_utf16());
        out.push(0);
    }
    out.push(0);
    log(&format!("[desktop] 环境块 {} 项，{} 个 wchar", items.len(), out.len()));
    out
}

/// 按 Windows 命令行规则给单个参数加引号。
/// 之前是"用空格硬拼"，只要任务命令里带空格（powershell -Command 基本都是）
/// 就会被拆成多个参数，子进程收到半截命令 —— 这是多任务真正跑起来的拦路虎。
fn quote_arg(s: &str) -> String {
    if s.is_empty() {
        return "\"\"".to_string();
    }
    let needs = s.contains(' ')
        || s.contains('\t')
        || s.contains('\n')
        || s.contains('\u{0b}')
        || s.contains('"');
    if !needs {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut bs = 0usize;
    for c in s.chars() {
        match c {
            '\\' => {
                bs += 1;
                out.push('\\');
            }
            '"' => {
                out.push_str(&"\\".repeat(bs + 1));
                out.push('"');
                bs = 0;
            }
            _ => {
                bs = 0;
                out.push(c);
            }
        }
    }
    // 结尾的反斜杠要加倍，否则会被外层引号吃掉
    if bs > 0 {
        out.push_str(&"\\".repeat(bs));
    }
    out.push('"');
    out
}

/// `env_extra` 用来给每个任务挂独立可写目录（LOCALAPPDATA/TEMP…），
/// 程序本体仍来自同一份只读安装目录 —— 就是"共享底座 + 每任务写时复制"的用户态近似。
pub fn launch(
    desk_name: &str,
    exe: &str,
    extra: &[String],
    env_extra: &[(String, String)],
) -> Result<PROCESS_INFORMATION, u32> {
    let mut cmd = String::from("\"");
    cmd.push_str(exe);
    cmd.push('"');
    for a in extra {
        cmd.push(' ');
        cmd.push_str(&quote_arg(a));
    }
    let mut cmdline = wide(&cmd);
    let desktop = wide(&format!("WinSta0\\{desk_name}"));
    let mut env_block = build_env(env_extra);

    let mut si = STARTUPINFOW::default();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desktop.as_ptr() as *mut u16;
    si.dwFlags = STARTF_USESHOWWINDOW;
    si.wShowWindow = SW_SHOWNORMAL as u16;

    // 子进程工作目录 = 目标 exe 所在目录。
    // 不设的话继承本进程的 cwd，很多程序（游戏/工具链）会去 cwd 里找相对路径资源，
    // 从别的目录启动就"能跑但找不到文件"。AGENTDESK_CWD 可显式覆盖。
    let cwd_str = std::env::var("AGENTDESK_CWD").unwrap_or_else(|_| {
        std::path::Path::new(exe)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let cwd = wide(&cwd_str);
    let cwd_ptr = if cwd_str.is_empty() {
        std::ptr::null()
    } else {
        cwd.as_ptr()
    };

    let mut pi = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null::<c_void>(),
            std::ptr::null::<c_void>(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_CONSOLE,
            env_block.as_mut_ptr() as *const c_void,
            cwd_ptr,
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        let e = unsafe { GetLastError() };
        log(&format!("[desktop] 启动 {cmd} 失败 err={e}（cwd={cwd_str}）"));
        return Err(e);
    }
    // 立刻挂到 job 上：这之后即使本进程立刻死掉，子进程也不会变成孤儿。
    if let Some(j) = job() {
        let ok = unsafe { AssignProcessToJobObject(j, pi.hProcess) };
        if ok == 0 {
            // 常见原因：本进程自己已在某个不允许嵌套的 job 里（Win7 及更早）。
            // 不当致命错误处理，只是退回"退出时逐个杀"的老行为。
            log(&format!(
                "[desktop] pid={} 加入 job 失败 err={}（回收可能留残余）",
                pi.dwProcessId,
                unsafe { GetLastError() }
            ));
        }
    }
    log(&format!(
        "[desktop] 已启动 {cmd} 于 WinSta0\\{desk_name} pid={} tid={}（注入环境变量 {} 项）",
        pi.dwProcessId,
        pi.dwThreadId,
        env_extra.len()
    ));
    Ok(pi)
}

unsafe extern "system" fn pick_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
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

/// 取最上层可见窗口（EnumDesktopWindows 按 Z 序返回，取第一个符合条件的即可）。
pub fn top_window(desk: HDESK) -> Option<(HWND, RECT)> {
    let mut slot: Option<(HWND, RECT)> = None;
    unsafe {
        EnumDesktopWindows(desk, Some(pick_cb), &mut slot as *mut _ as LPARAM);
    }
    slot
}

#[allow(dead_code)]
unsafe extern "system" fn dump_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let v = &mut *(lparam as *mut Vec<(usize, String, String, RECT, i32, i32)>);
    if v.len() >= 40 {
        return 0;
    }
    let mut rc = RECT::default();
    let _ = GetWindowRect(hwnd, &mut rc);
    v.push((
        hwnd as usize,
        window_class(hwnd),
        window_title(hwnd),
        rc,
        IsWindowVisible(hwnd),
        GetWindowLongW(hwnd, GWL_STYLE),
    ));
    1
}

/// 调试用：把目标桌面上所有顶层窗口（不做任何过滤）打出来。
#[allow(dead_code)]
pub fn dump_windows(desk: HDESK, tag: &str) {
    let mut v: Vec<(usize, String, String, RECT, i32, i32)> = Vec::new();
    let ok = unsafe { EnumDesktopWindows(desk, Some(dump_cb), &mut v as *mut _ as LPARAM) };
    log(&format!(
        "[desk] {tag} EnumDesktopWindows(ok={ok}) 共 {} 个顶层窗口",
        v.len()
    ));
    for (h, cls, title, rc, vis, style) in v.iter() {
        log(&format!(
            "[desk]   hwnd=0x{h:x} cls='{cls}' title='{title}' rect=({},{},{},{}) visible={vis} style=0x{:08x}",
            rc.left, rc.top, rc.right, rc.bottom, style
        ));
    }
}

unsafe extern "system" fn child_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let v = &mut *(lparam as *mut Vec<(usize, String, String)>);
    if v.len() >= 80 {
        return 0;
    }
    v.push((hwnd as usize, window_class(hwnd), window_title(hwnd)));
    1
}

/// 枚举所有后代控件（递归）。文本注入通常要打到内层 Edit，而不是顶层窗口。
pub fn children(parent: HWND) -> Vec<(usize, String, String)> {
    let mut v: Vec<(usize, String, String)> = Vec::new();
    unsafe {
        EnumChildWindows(parent, Some(child_cb), &mut v as *mut _ as LPARAM);
    }
    v
}

/// 目标桌面上"可用作视图"的窗口列表（可见、非最小化、够大），按 Z 序。
pub fn window_list(desk: HDESK) -> Vec<(usize, String, RECT)> {
    let mut v: Vec<(usize, String, RECT)> = Vec::new();
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let v = &mut *(lparam as *mut Vec<(usize, String, RECT)>);
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return 1;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        if style & WS_CHILD != 0 {
            return 1;
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc) == 0 || rc.width() < 200 || rc.height() < 150 {
            return 1;
        }
        v.push((hwnd as usize, window_title(hwnd), rc));
        1
    }
    unsafe { EnumDesktopWindows(desk, Some(cb), &mut v as *mut _ as LPARAM) };
    v
}

pub fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

pub fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

/// 收尾：先温和等待，再强杀；桌面句柄必须关掉。
pub fn shutdown(job: &mut Job) {
    unsafe {
        if !job.pi.hProcess.is_null() {
            let r = WaitForSingleObject(job.pi.hProcess, 300);
            if r != 0 {
                log(&format!("[desktop] pid={} 未自行退出，TerminateProcess", job.pi.dwProcessId));
                TerminateProcess(job.pi.hProcess, 0);
            }
            CloseHandle(job.pi.hProcess);
            CloseHandle(job.pi.hThread);
        }
        if !job.desk.is_null() {
            let ok = CloseDesktop(job.desk);
            log(&format!("[desktop] CloseDesktop(ok={ok}) err={}", GetLastError()));
            job.desk = std::ptr::null_mut();
        }
    }
}
