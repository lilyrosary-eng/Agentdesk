//! 桌面生命周期：建桌面 / 在其中起进程 / 枚举窗口 / 收尾。
//!
//! 关键点：`CreateDesktopW` 只在**当前窗口站**（WinSta0）下建桌面；
//! 子进程必须用 `STARTUPINFO.lpDesktop = "WinSta0\\<name>"` 才会长在那块桌面上。

use std::ffi::c_void;

use crate::util::log;
use crate::win::*;

#[allow(dead_code)]
pub struct Job {
    pub desk: HDESK,
    pub desk_name: String,
    pub pi: PROCESS_INFORMATION,
    pub launched: String,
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

pub fn launch(desk_name: &str, exe: &str, extra: &[String]) -> Result<PROCESS_INFORMATION, u32> {
    let mut cmd = String::from("\"");
    cmd.push_str(exe);
    cmd.push('"');
    for a in extra {
        cmd.push(' ');
        cmd.push_str(a);
    }
    let mut cmdline = wide(&cmd);
    let desktop = wide(&format!("WinSta0\\{desk_name}"));

    let mut si = STARTUPINFOW::default();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desktop.as_ptr() as *mut u16;
    si.dwFlags = STARTF_USESHOWWINDOW;
    si.wShowWindow = SW_SHOWNORMAL as u16;

    let mut pi = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null::<c_void>(),
            std::ptr::null::<c_void>(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_CONSOLE,
            std::ptr::null::<c_void>(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        let e = unsafe { GetLastError() };
        log(&format!("[desktop] 启动 {cmd} 失败 err={e}"));
        return Err(e);
    }
    log(&format!(
        "[desktop] 已启动 {cmd} 于 WinSta0\\{desk_name} pid={} tid={}",
        pi.dwProcessId, pi.dwThreadId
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
