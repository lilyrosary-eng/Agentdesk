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

/// 目标 exe 的基名（不带路径、小写）。
fn exe_base(exe: &str) -> String {
    std::path::Path::new(exe)
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| exe.to_ascii_lowercase())
}

/// 数一下"用户会话里已经在跑的同名进程"。
///
/// 为什么必须有这一步：记事本这类应用是**单实例**的。从隐藏桌面 `CreateProcess` 起它时，
/// 系统会把请求**重定向到用户已经在跑的那个实例**（窗口在主桌面上）。后果是本程序
/// 拿到的"目标窗口"其实是用户的窗口，注入和退出清理都会打到用户身上。
/// 这是实测事故，不是理论风险 —— 所以启动前必须查，查到就拒绝启动。
fn running_same_name(exe: &str) -> Vec<u32> {
    let base = exe_base(exe);
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            log(&format!(
                "[desktop] 进程快照失败 err={}（无法做单实例检查）",
                GetLastError()
            ));
            return out;
        }
        let me = std::process::id();
        let mut e: ProcessEntry32W = std::mem::zeroed();
        e.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        if Process32FirstW(snap, &mut e) != 0 {
            loop {
                let name: String = e
                    .sz_exe_file
                    .iter()
                    .take_while(|c| **c != 0)
                    .map(|c| *c as u8 as char)
                    .collect();
                if name.to_ascii_lowercase() == base && e.th32_process_id != me {
                    // 只把"不在我们 Job 里"的算作外部实例：
                    // 我们自己 --tasks 2 起的两个 mspaint 都在 Job 里，不该互相拦。
                    let ours = match job() {
                        Some(j) => {
                            let mut in_job: BOOL = 0;
                            let hp = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, e.th32_process_id);
                            let r = if hp.is_null() {
                                0
                            } else {
                                let r = IsProcessInJob(hp, j, &mut in_job);
                                CloseHandle(hp);
                                r
                            };
                            r != 0 && in_job != 0
                        }
                        None => false,
                    };
                    if !ours {
                        out.push(e.th32_process_id);
                    }
                }
                if Process32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

/// 通用命令行宿主白名单：这些程序天生多实例、没有"单实例重定向到用户已有窗口"的语义。
/// 挡它们只会制造假红——用户跑任何 .bat/.ps1 都得先设 AGENTDESK_ALLOW_SHARED=1。
/// 注意这里只放**宿主**，不放记事本/资源管理器这类真正单实例、会重定向到主桌面的 GUI 程序。
fn is_multi_instance_host(exe: &str) -> bool {
    matches!(
        exe_base(exe).as_str(),
        "cmd.exe"
            | "cmd"
            | "powershell.exe"
            | "powershell"
            | "pwsh.exe"
            | "pwsh"
            | "bash.exe"
            | "bash"
            | "wsl.exe"
            | "wsl"
            | "conhost.exe"
            | "wt.exe"
            | "python.exe"
            | "python"
            | "python3.exe"
            | "py.exe"
            | "node.exe"
            | "node"
    )
}

/// 判断是否需要用 `conhost.exe` 包一层再启动。
///
/// 只包**会创建控制台窗口的宿主**：`cmd` / `powershell` / `pwsh` / `bash` / `wsl`。
/// 不包 GUI 程序（`wt.exe` 是 GUI 客户端，包了反而怪），不包已经是 `conhost` 的。
///
/// 原因见 `launch()` 里的注释：Windows 的"默认终端应用"会把控制台委派给主桌面上的
/// WindowsTerminal，终端窗口就会出现在用户屏幕上；conhost 包装能完全绕开。
fn needs_conhost_wrap(exe: &str) -> bool {
    matches!(
        exe_base(exe).as_str(),
        "cmd.exe" | "cmd" | "powershell.exe" | "powershell" | "pwsh.exe" | "pwsh" | "bash.exe"
            | "bash" | "wsl.exe" | "wsl"
            // 这些宿主启动后也会拿一个控制台窗口（REPL / 脚本输出），同样会被委派到主桌面。
            // pythonw.exe 是 GUI 版，不在此列。
            | "python.exe" | "python" | "python3.exe" | "python3" | "py.exe" | "py"
            | "node.exe" | "node" | "npm.exe" | "npm" | "npx.exe" | "npx"
    )
}

pub fn launch(
    desk_name: &str,
    exe: &str,
    extra: &[String],
    env_extra: &[(String, String)],
) -> Result<PROCESS_INFORMATION, u32> {
    // 单实例应用会把启动请求重定向到用户已经在跑的那个实例（窗口在主桌面）。
    // 之前没有这道检查，测试用 notepad.exe 当靶子时直接打到并杀掉了用户的记事本。
    // AGENTDESK_ALLOW_SHARED=1 可显式放行（知道自己在做什么的时候）。
    //
    // **靶标豁免**：`editwin.exe` 是我们自己造的多实例测试靶子（见 src/editwin.rs），
    // 天然支持多实例、绝不会和用户的程序串到一起。不加这条豁免，多实例并发测试的第一实例
    // 跑起来之后，第二实例会被这道检查直接拒掉（实测：read 读不到内容 → 验收假红）。
    if exe_base(exe).starts_with("editwin") {
        log(&format!(
            "[desktop] {exe} 是测试靶标（editwin），多实例安全，跳过单实例检查"
        ));
    } else if is_multi_instance_host(exe) {
        log(&format!(
            "[desktop] {exe} 是通用命令行宿主（多实例安全，无重定向语义），跳过单实例检查"
        ));
    } else if std::env::var("AGENTDESK_ALLOW_SHARED").as_deref() != Ok("1") {
        let same = running_same_name(exe);
        if !same.is_empty() {
            log(&format!(
                "[desktop] 拒绝启动 {exe}：本机已有 {} 个同名进程 {:?}。单实例应用会把请求重定向到
                 用户已有的窗口（在主桌面上），注入/退出清理会误伤用户。
                 要强制放行设 AGENTDESK_ALLOW_SHARED=1；换一个多实例程序（如 mspaint --tasks）也可以。",
                same.len(),
                same
            ));
            return Err(5);
        }
    }
    // ---- 控制台程序必须用 conhost 包一层，否则终端会跑到用户主桌面 ----
    //
    // 实测（2026-12-02，本机默认终端 = Windows Terminal）：
    //   `--launch powershell.exe` 会新增 OpenConsole + WindowsTerminal，
    //   并在**主桌面**弹出一个 CASCADIA_HOSTING_WINDOW_CLASS 窗口（标题 "Windows PowerShell 5.1"）。
    //   根因是 Windows 的"默认终端应用"把新建控制台的 conhost **委派**给主桌面上已运行的
    //   WindowsTerminal；`STARTUPINFO.lpDesktop` 能管住进程长在哪块桌面，管不住这个委派。
    //   `-WindowStyle Hidden` 也挡不住（实测仍弹 WT）。
    //   `conhost.exe powershell.exe ...` 可以完全绕开委派：实测主桌面新增可见窗口 0 个。
    // 所以这里对"会创建控制台的宿主"统一包一层。已经是 conhost 的不再套。
    let (launch_exe, launch_args): (String, Vec<String>) = if needs_conhost_wrap(exe) {
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let conhost = format!("{sysroot}\\System32\\conhost.exe");
        let mut v = Vec::with_capacity(extra.len() + 1);
        v.push(exe.to_string());
        v.extend(extra.iter().cloned());
        log(&format!(
            "[desktop] {exe} 是控制台程序 → 用 conhost 包一层启动，避免终端被委派到主桌面"
        ));
        (conhost, v)
    } else {
        (exe.to_string(), extra.to_vec())
    };

    let mut cmd = String::from("\"");
    cmd.push_str(&launch_exe);
    cmd.push('"');
    for a in &launch_args {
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
    // 【2026-12-02 修】子进程"启动后立刻消失"以前只留一行"已启动 pid"，
    // 看起来就是"窗口没出现"——实测一次是 create_dir_all 失败 os error 1921 + Rust panic，
    // 靠外层包装器才抓到。这里起一个轻量守护线程轮询退出码并落日志，
    // 至少让"进程起来了又没了 + 退出码"这件事显式可见。
    // 不重定向 stdout/stderr：CREATE_NEW_CONSOLE 的控制台程序依赖自己的控制台，
    // 改管道会破坏隐藏桌面里看终端的场景；需要时用 AGENTDESK_CAPTURE_STDOUT 另做。
    {
        let pid = pi.dwProcessId;
        let mut watch_handle: *mut c_void = std::ptr::null_mut();
        // 线程必须用自己的句柄副本：直接用 pi.hProcess 会和 shutdown() 的 CloseHandle
        // 形成 use-after-close / double-close。DuplicateHandle 拿到独立句柄，线程自己关。
        let dup_ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                pi.hProcess,
                GetCurrentProcess(),
                &mut watch_handle,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if dup_ok == 0 {
            log(&format!(
                "[desktop] pid={pid} DuplicateHandle 失败 err={}，不做退出码监视",
                unsafe { GetLastError() }
            ));
        }
        // HANDLE 是 `*mut c_void`，不满足 Send，不能直接 move 进线程；
        // 按裸地址传，线程内再还原成 HANDLE。句柄本身由本进程持有，生命周期够。
        let hproc_raw = watch_handle as usize;
        let cmd_for_log = cmd.clone();
        let t0 = std::time::Instant::now();
        std::thread::spawn(move || {
            let hproc = hproc_raw as HANDLE;
            if hproc.is_null() {
                return;
            }
            loop {
                let mut code: u32 = 0;
                let got = unsafe { GetExitCodeProcess(hproc, &mut code) };
                if got == 0 {
                    let e = unsafe { GetLastError() };
                    log(&format!(
                        "[desktop] pid={pid} 退出码查询失败 err={e}，停止监视（{cmd_for_log}）"
                    ));
                    break;
                }
                // STILL_ACTIVE = 259
                if code != 259 {
                    log(&format!(
                        "[desktop] pid={pid} 已退出：exit_code={code}（0=正常，非0=失败）\
                         存活 {}ms，命令={cmd_for_log}。若窗口没出现，先看这个退出码。",
                        t0.elapsed().as_millis()
                    ));
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            unsafe { CloseHandle(hproc) }; // 这是 DuplicateHandle 出来的独立副本
        });
    }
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

/// 同 window_list 的筛选条件，但**不取标题**：抓帧线程每帧只需要 hwnd+矩形，
/// 标题要跨进程 SendMessage（GetWindowTextW），每帧最多 8 次是实打实的 IPC 开销。
/// 给 ctl 展示用的 window_list 仍带标题（只在调用时取一次）。
pub fn window_rects(desk: HDESK) -> Vec<(usize, RECT)> {
    let mut v: Vec<(usize, RECT)> = Vec::new();
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let v = &mut *(lparam as *mut Vec<(usize, RECT)>);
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
        v.push((hwnd as usize, rc));
        1
    }
    unsafe { EnumDesktopWindows(desk, Some(cb), &mut v as *mut _ as LPARAM) };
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
