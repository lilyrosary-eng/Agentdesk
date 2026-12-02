//! AgentDesk 原型（多任务版）：给每个 Agent 任务一块"完全隔离的独立小桌面"，
//! 在一个 PiP 小窗里用标签页切换查看/操作；桌面永远不成为输入桌面，所以不抢键鼠、锁屏也能干活。
//!
//! 结构：
//!   Default 桌面 ── PiP 窗口（标签栏 + 帧渲染 + 宿主输入捕获）
//!        │ 帧（每任务一份共享缓冲，只抓活动任务）
//!   任务 0..N ── 各自一块隐藏桌面 + 目标进程 + 注入线程 + 抓帧线程
//!
//! 快捷键：F1..F6 切任务 / Ctrl+N 新任务 / F8 重新聚焦目标 / F9 存帧 / Alt+F4 退出。

// 平台模块声明统一在 crate 根（main.rs），这里只放 Windows 侧的 UI / 状态 / 自检主体。

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

// 平台模块的声明在 crate 根（main.rs）。这里把模块名引入作用域，
// 这样文件里原有的 `util::log(..)` / `capture::start(..)` 这些写法不用逐条改成 `crate::`。
use crate::{capture, ctl, cursor, desktop, frame, input, registry, taskbar, thumb, util};

use crate::frame::Shared;
use crate::input::Action;
use crate::win::*;

const CLASS_NAME: &str = "AgentDeskPipV1";
const WIN_W: i32 = 1100;
const WIN_H: i32 = 760;

/// PiP 的默认物理尺寸：按主屏宽度取一半左右（4K/250% 上固定 1100 会小得没法看），
/// 1.45 的宽高比保住画面不变形。`AGENTDESK_WIN=<宽>x<高>` 可覆盖。
pub(crate) fn pip_size() -> (i32, i32) {
    static V: OnceLock<(i32, i32)> = OnceLock::new();
    *V.get_or_init(|| {
        if let Ok(s) = std::env::var("AGENTDESK_WIN") {
            let parts: Vec<i32> = s.split('x').filter_map(|p| p.trim().parse().ok()).collect();
            if parts.len() == 2 && parts[0] >= 400 && parts[1] >= 300 {
                util::log(&format!("[main] AGENTDESK_WIN={}x{}", parts[0], parts[1]));
                return (parts[0], parts[1]);
            }
            util::log(&format!("[main] AGENTDESK_WIN={s} 不合法（要 800x600 这种），用默认"));
        }
        let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        if sw <= 0 {
            return (WIN_W, WIN_H);
        }
        let w = ((sw as f64 * 0.55) as i32).clamp(900, 2400);
        let h = (w as f64 / 1.45) as i32;
        util::log(&format!("[main] 主屏 {sw} 宽 → PiP 默认 {w}x{h}（AGENTDESK_WIN 可覆盖）"));
        (w, h)
    })
}

/// 每个实例的任务目录根：`%TEMP%\agentdesk\tasks\<pid>`。
/// 多实例并发是核心用途，绝不能共用一个根（否则两实例的任务 0 互相覆盖临时目录）。
pub(crate) fn task_root() -> std::path::PathBuf {
    util::dir()
        .join("tasks")
        .join(std::process::id().to_string())
}

/// 多实例级联：数一下桌面上已存在的自家 PiP 窗口，把新窗口按序号错开，
/// 否则开第三个实例时它们完全重叠，用户只看得到一个（还会以为没起作用）。
unsafe fn cascade_pos(base_x: i32, base_y: i32) -> (i32, i32) {
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        if IsWindowVisible(h) == 0 {
            return 1;
        }
        let mut buf = [0u16; 160];
        let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
        if n > 0 {
            let s = String::from_utf16_lossy(&buf[..n as usize]);
            if s.starts_with("AgentDesk · 独立桌面") {
                let p = l as *mut i32;
                *p += 1;
            }
        }
        1
    }
    let mut n: i32 = 0;
    EnumWindows(Some(cb), &mut n as *mut i32 as LPARAM);
    if n <= 0 {
        return (base_x, base_y);
    }
    let off = n.min(6) * 44;
    let sw = GetSystemMetrics(SM_CXSCREEN);
    let sh = GetSystemMetrics(SM_CYSCREEN);
    let x = (base_x + off).min((sw - 700).max(base_x));
    let y = (base_y + off).min((sh - 500).max(base_y));
    util::log(&format!(
        "[main] 已有 {} 个实例窗口 → 本次初始位置错开到 ({x},{y})",
        n
    ));
    (x, y)
}


/// 底部任务栏几何。基准是 96dpi 下的 44 高 / 150 宽 / 56 加号，
/// 真机上按 DPI 放大 —— 否则 250% 屏上按钮又小又难点中。
/// 名字仍叫 tab（任务栏本质就是"标签 + 切换"），但坐标空间已经改成**底部扣**。
pub(crate) fn tab_h() -> i32 {
    (44.0 * dpi_scale()).round() as i32
}

static PIP: AtomicIsize = AtomicIsize::new(0);

static THUMBTEST: AtomicBool = AtomicBool::new(false);

pub(crate) fn pip_hwnd() -> HWND {
    PIP.load(Ordering::SeqCst) as HWND
}
static LAST_TARGET: AtomicIsize = AtomicIsize::new(0);

/// UI 线程 id：覆盖层/缩略图这类"有线程归属"的 Win32 调用只能在它上面做
static MAIN_TID: AtomicUsize = AtomicUsize::new(0);

/// 跨线程请求刷新覆盖层（wndproc 里处理）
const WM_OVERLAY: u32 = WM_APP + 3;

pub(crate) struct Task {
    pub(crate) id: usize,
    pub(crate) label: String,
    pub(crate) desk_name: String,
    pub(crate) desk: HDESK,
    pub(crate) launched: String,
    pub(crate) pi: PROCESS_INFORMATION,
    pub(crate) tx: Sender<Action>,
    pub(crate) shared: Arc<Mutex<Shared>>,
    pub(crate) active: Arc<AtomicBool>,
    /// 任务内"我要看哪个窗口"（0 = 跟最上层）
    pub(crate) target: Arc<AtomicUsize>,
    /// --spawn / --extra-win 起的同桌面进程（同一块桌面的多进程），收尾要一起杀
    spawn_pis: Vec<PROCESS_INFORMATION>,
}
unsafe impl Send for Task {}

pub(crate) struct App {
    pub(crate) tasks: Vec<Task>,
    pub(crate) active: usize,
    exe: String,
    extra: Vec<String>,
    /// --envtest：用 cmd 把子进程环境 dump 到文件，核对每任务 env 独立
    envtest: bool,
    /// --spawn（可重复）/ --extra-win：往每块任务桌面里再加进程
    spawns: Vec<String>,
}

static APP: Mutex<Option<App>> = Mutex::new(None);

pub(crate) fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    let app = APP.try_lock();
    match app {
        Ok(mut g) => g.as_mut().map(f),
        Err(std::sync::TryLockError::WouldBlock) => {
            // 锁被占超过这一刻，先打一条日志：真卡死时日志能指认"谁在等 APP 锁"。
            let t0 = std::time::Instant::now();
            util::log("[lock] APP 锁被占用，等待中 …");
            match APP.lock() {
                Ok(mut g) => {
                    util::log(&format!("[lock] APP 锁等了 {} ms 才拿到", t0.elapsed().as_millis()));
                    g.as_mut().map(f)
                }
                Err(_) => {
                    util::log("[lock] APP 锁已中毒（持锁线程 panic），本次放弃");
                    None
                }
            }
        }
        Err(std::sync::TryLockError::Poisoned(_)) => {
            util::log("[lock] APP 锁已中毒，本次放弃");
            None
        }
    }
}

fn active_tx() -> Option<Sender<Action>> {
    with_app(|a| a.tasks.get(a.active).map(|t| t.tx.clone())).flatten()
}

pub(crate) fn send(a: Action) {
    // 有输入就让抓帧线程快跑一会儿（空闲自动降帧，压住"挂着也不省电"的问题）
    capture::poke();
    match active_tx() {
        Some(tx) => {
            // 无头驱动（ctl）没有鼠标点 PiP，就不会走 WM_PAINT，注入线程的 target 可能还是 0；
            // 这里按"当前抓帧窗口"补一条 Target，保证消息注入一定有落点。
            if !matches!(a, Action::Target(_)) {
                if let Some(h) = frame::active()
                    .and_then(|s| s.lock().ok().map(|g| g.hwnd))
                {
                    if h != 0 && h as isize != LAST_TARGET.swap(h as isize, Ordering::Relaxed) {
                        if tx.send(Action::Target(h)).is_err() {
                            util::log("[main] 注入线程已退出，Target 丢弃");
                        }
                        util::log(&format!("[main] 补发 Target hwnd=0x{h:x}（无头驱动路径）"));
                    }
                }
            }
            if tx.send(a).is_err() {
                util::log("[main] 注入线程已退出，指令丢弃");
            }
        }
        None => util::log("[main] 还没有活动任务，指令丢弃"),
    }
}

pub fn run() {
    // 版本查询必须放在 util::init() 之前：init 会往 stdout 打启动日志，
    // 让 `--version` 的输出里混进别的东西，脚本就没法做严格字符串比对
    // （pack.ps1 靠这个判断"exe 是不是本次编译的"）。
    if std::env::args().skip(1).any(|a| a == "--version" || a == "-V") {
        println!("agentdesk {}", util::BUILD);
        std::process::exit(0);
    }
    util::init();
    // 版本号必须是日志第一行：拿到日志就知道这是哪个包跑的，不用再猜 exe 是哪次编的。
    util::log(&format!("[main] AgentDesk build={}（版本号=打包时间）", util::BUILD));

    // DPI 感知必须在**建任何窗口之前**设置，而且两条路径都要有：
    //   · 宿主：窗口尺寸/点击反算全按物理像素算；
    //   · 靶标：漏了它就会被系统按 250% 做 DPI 虚拟化 —— 创建 1400x900 的窗口，
    //     实际渲染只有 760x525，PrintWindow 抓出来右上和下方全黑（实测踩到，
    //     连带"像素级证明画面在动"只采到 49 个点）。
    unsafe {
        let ok = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        util::log(&format!(
            "[main] PerMonitorV2 DPI 感知 ok={ok} err={}",
            GetLastError()
        ));
    }

    // ---- 靶标模式：本 exe 被复制成 editwin.exe（测试脚本干的）→ 只显示靶标窗口 ----
    //
    // 为什么用**文件名**而不是 `--editwin` 参数：`--launch <exe> [args...]` 只把
    // 非 `--` 开头的参数透传给子进程，`--launch editwin.exe --editwin` 里的 `--editwin`
    // 会被**宿主自己**解析到，宿主当场退化成靶标 —— 一个自己坑自己的设计。
    // 文件名没有这个歧义：复制成 editwin.exe 就一定是靶标。
    //
    // 靶标存在的理由见 src/editwin.rs 顶部：记事本单实例会被重定向到用户的窗口
    // （真事故：用户正在用的记事本被反复关掉），mspaint 多实例但没有可读文本控件。
    if let Ok(p) = std::env::current_exe() {
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if name.starts_with("editwin") {
            util::log(&format!(
                "[main] 检测到靶标文件名 {name}：只作测试靶标，不建隐藏桌面/不开 ctl/不抓帧"
            ));
            crate::editwin::run();
            return;
        }
    }

    // ---- 参数：--launch <exe> [args...] / --selftest / --tasks N ----
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // 默认目标**不能**选记事本：Win11 记事本是单实例应用，从隐藏桌面启动会被
    // 重定向到用户已有的窗口，注入和退出清理都会打到用户身上（实测事故）。
    // mspaint 是多实例的，作为默认靶子安全得多。
    let mut exe = String::from("mspaint.exe");
    let mut extra: Vec<String> = Vec::new();
    let mut selftest = false;
    let mut envtest = false;
    let mut spawns: Vec<String> = Vec::new();
    let mut thumbtest = false;
    let mut hivetest = false;
    let mut ctl_test = false;
    let mut pw_force = false;
    let mut cursortest = false;
    let mut focustest = false;
    let mut geomtest = false;
    let mut bartest = false;
    let mut colorbmp = false;
    let mut barshot = false;
    let mut front = false;
    let mut task_count = 1usize;
    let mut after_launch = false;
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].clone();
        if a == "--help" || a == "-h" {
            // 【2026-12-02 修】此前 --help 未实现，落进"忽略未知参数"分支后
            // 静默启动完整实例（在用户桌面开 PiP + 拉起 mspaint）。帮助必须退 0 且不启动。
            println!(
                "AgentDesk — 隐藏桌面里的 GUI 自动化（agent 控制接口见 README）\n\
                 \n用法：agentdesk [选项]\n\
                   --launch <exe> [args...]   在隐藏桌面启动程序（-- 后的参数透传给子进程）\n\
                   --tasks N                  并发任务数 1..6\n\
                   --spawn <exe>              同一桌面再添一个进程\n\
                   --extra-win <exe>          同 --spawn\n\
                   --envtest                  环境块隔离探针\n\
                   --selftest / --ctltest     自检 / 控制接口自检\n\
                   --colorbmp / --geomtest    通道顺序 / 几何映射自检\n\
                   --focustest / --bartest    前台命中 / 任务栏探针\n\
                   --cursortest / --thumbtest / --hivetest / --barshot / --barshot 探针\n\
                   --front / --pw / --thumb   前台显示 / 强制 PrintWindow / DWM 缩略图\n\
                   --res <native|320..4096>   抓帧分辨率\n\
                   --version, -V              打印版本号（= 打包时间）后退出\n\
                   --help, -h                 本帮助（不启动任何实例）\n\
                 \n注意：--no-gui 仅 Linux 端支持（Windows 端没有无窗口 ctl 模式）。\n\
                 未知 --xxx 一律报错退 2，不会静默启动。"
            );
            std::process::exit(0);
        } else if a == "--launch" {
            if i + 1 < argv.len() {
                // 路径容错：`--launch C:\Program Files\X\X.exe` 这种**没加引号**的写法，
                // argv 会被空格拆成两段，直接取 argv[i+1] 就变成 `C:\Program`（err=2 启动失败）。
                // 本机上大多数第三方软件都装在 `Program Files` 下，这一步几乎是必踩的坑。
                // 做法：拼不出真实文件就把后面的参数一段段吞进来，直到路径真的存在。
                let mut cand = argv[i + 1].clone();
                let mut j = i + 1;
                // 只对**看起来是路径**的第一段做合并：含分隔符但文件不存在。
                // `--launch mspaint.exe foo` 这种"命令名 + 参数"不含分隔符，绝不能吞参数。
                let looks_like_path = cand.contains('\\') || cand.contains('/');
                if looks_like_path && !std::path::Path::new(&cand).is_file() {
                    while j + 1 < argv.len() && !argv[j + 1].starts_with("--") {
                        j += 1;
                        cand.push(' ');
                        cand.push_str(&argv[j]);
                        if std::path::Path::new(&cand).is_file() {
                            break;
                        }
                    }
                    if cand != argv[i + 1] {
                        util::log(&format!(
                            "[main] --launch 路径含空格且未加引号，已自动合并为 {cand}"
                        ));
                    }
                }
                exe = cand;
                after_launch = true;
                i = j + 1;
                continue;
            }
            util::log("[main] --launch 后面缺少程序路径，忽略");
        } else if a == "--front" {
            // 需要主动弹到最前（演示/截图）时用；默认行为是不抢前台
            front = true;
        } else if a == "--cursortest" {
            // 自检：连着移动目标桌面的光标，测"跟踪线程多久把位置同步到共享态"
            cursortest = true;
        } else if a == "--pw" {
            // 强制回到 PrintWindow 后端（默认已是 DWM 缩略图）
            pw_force = true;
            i += 1;
            continue;
        } else if a == "--ctltest" {
            // 自检：程序自己连自己的控制接口，跑一遍 use/type/read/click，把结果写进日志
            ctl_test = true;
        } else if a == "--focustest" {
            // 自检：全程盯 GetForegroundWindow，证明"显示/驱动/取证"都没有抢用户前台
            focustest = true;
        } else if a == "--geomtest" {
            // 自检：点 → 目标坐标 → 回推屏幕像素，验证"映射"和"绘制"用的是同一份几何
            geomtest = true;
        } else if a == "--barshot" {
            // 把任务栏单独渲进内存位图（不读屏幕，不受遮挡影响）
            barshot = true;
        } else if a == "--bartest" {
            // 自检：往 PiP 投 WM_LBUTTONDOWN 的任务栏坐标，验证"点任务 2 真的切过去、点＋真的新建"
            bartest = true;
        } else if a == "--colorbmp" {
            // 自检：验证"抓帧缓冲 → save_bmp 落盘"这一环的**通道顺序**。
            // "粉色变紫色"就是 R/B 互换的症状，必须有一条不依赖外部程序的自检钉住它。
            colorbmp = true;
        } else if a == "--res" {
            // --res native   按主屏物理分辨率 1:1 抓（"模拟真实分辨率"）
            // --res 2560     指定抓帧宽度
            if i + 1 < argv.len() {
                let v = argv[i + 1].clone();
                std::env::set_var("AGENTDESK_RES", &v);
                util::log(&format!("[main] --res {v} → 抓帧分辨率（native 或 320..4096）"));
                i += 2;
                continue;
            }
            util::log("[main] --res 后面缺少取值（native 或像素宽），忽略");
        } else if a == "--selftest" {
            selftest = true;
        } else if a == "--hivetest" {
            // 注册表层探针：每任务一份私有 hive，验证"进程内可重定向、子进程不继承"的边界
            hivetest = true;
            i += 1;
            continue;
        } else if a == "--thumb" {
            // 缩略图后端：画面由 DWM 合成，本进程不做 PrintWindow（CPU 从 ~10% 降到 ~0）。
            // 代价：DWM 缩略图要求"目的窗口（PiP）可见"才渲染 —— 最小化/被完全遮挡时画面停住。
            // 所以它现在是**可选的省 CPU 模式**，默认后端换成了 PrintWindow。
            thumb::set_mode(true);
            util::log("[main] 抓帧后端 = DWM 缩略图（省 CPU，但要求 PiP 可见才刷新）");
            i += 1;
            continue;
        } else if a == "--thumbtest" {
            // 探针：用 DWM 缩略图当抓帧后端，看隐藏桌面上的窗口能不能被合成出来
            thumbtest = true;
            THUMBTEST.store(true, Ordering::SeqCst);
            i += 1;
            continue;
        } else if a == "--extra-win" || a == "--spawn" {
            // 同一块桌面里再添进程。桌面才是隔离单位，一个任务天然可以装多个进程，
            // "只起一个"只是入口的便利假设（见 README §6.9）。
            if i + 1 < argv.len() {
                let v = argv[i + 1].clone();
                spawns.push(v.clone());
                util::log(&format!("[main] {a} 追加同桌面进程：{v}（共 {} 个）", spawns.len()));
                i += 2;
                continue;
            }
            util::log(&format!("[main] {a} 后面缺少程序路径，忽略"));
        } else if a == "--envtest" {
            // 只测环境块隔离：目标换成 cmd，把子进程环境 dump 到各任务目录
            envtest = true;
            exe = String::from("cmd.exe");
            extra.clear();
            after_launch = false;
        } else if a == "--tasks" {
            if i + 1 < argv.len() {
                match argv[i + 1].parse::<usize>() {
                    Ok(n) if n >= 1 && n <= 6 => {
                        task_count = n;
                        i += 2;
                        continue;
                    }
                    _ => util::log(&format!("[main] --tasks 取值非法：{}（允许 1..6）", argv[i + 1])),
                }
            } else {
                util::log("[main] --tasks 后面缺少数值");
            }
        } else if after_launch && !a.starts_with("--") {
            extra.push(a);
        } else if a == "--no-gui" {
            // 【2026-12-02 修】Linux 端支持 --no-gui（不建 PiP、只跑 ctl），Windows 端没有这条路径。
            // 以前它被静默忽略、落进正常启动流程（在用户桌面开 PiP），现在明确报错并指路。
            util::log(
                "[main] 错误：--no-gui 只在 Linux 端支持；Windows 端请用 --ctltest 自检，\
                 或 --session/--browser（若走浏览器通道）。不进入启动流程。",
            );
            std::process::exit(2);
        } else if a.starts_with("--") {
            // 【2026-12-02 修】静默忽略未知参数是危险的：
            // 打错一个字（--colorbmp 写成 --colorbmp2）不会报错，而是落进正常启动流程，
            // 在用户桌面无声开一个实例、拉起 mspaint。CLI 契约：未知 --xxx 必须硬失败。
            // 例外：`--launch` 之后透传给子进程的 --xxx 不在这里（上面 after_launch 分支处理）。
            util::log(&format!(
                "[main] 错误：未知参数 {a}（不进入启动流程）。可用参数见 --help 或 README。"
            ));
            std::process::exit(2);
        } else {
            util::log(&format!(
                "[main] 错误：无法识别的位置参数 {a}（不进入启动流程）"
            ));
            std::process::exit(2);
        }
        i += 1;
    }
    // 抓帧后端：**默认 PrintWindow 合成**。
    // 原因：DWM 缩略图要求 PiP 可见才渲染，于是"最小化/被遮挡就看不到虚拟桌面"，
    // 想要看到就得把 PiP 拉到前台 —— 这正是不能接受的地方。PrintWindow 抓的是目标窗口
    // 自己的绘制内容，与 PiP 是否可见、是否最小化、主桌面截不截图完全无关。
    // 要省 CPU 可以显式加 --thumb（画面由 DWM 合成，PiP 可见时几乎是零成本）。
    if pw_force {
        thumb::set_mode(false);
        util::log("[main] 抓帧后端 = PrintWindow（--pw 强制）");
    } else if !thumb::mode() {
        util::log("[main] 抓帧后端 = PrintWindow 合成（默认；与 PiP 可见性无关，最小化也照抓）");
    }
    if thumb::mode() {
        util::log("[main] 提示：--thumb 模式在 PiP 最小化/被完全遮挡时画面会停（DWM 语义），要后台可见请用默认后端");
    }
    util::log(&format!(
        "[main] 目标程序 = {exe} {extra:?} tasks={task_count} selftest={selftest}"
    ));

    // （DPI 感知已在本函数开头统一设置，这里不再重复）

    // ---- 1) 先建 PiP 窗口（抓帧线程要往里 PostMessage） ----
    let hinst: HINSTANCE = std::ptr::null_mut();
    let class_w = wide(CLASS_NAME);
    let brush = unsafe { CreateSolidBrush(rgb(20, 20, 22)) };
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

    let title = wide("AgentDesk · 独立桌面（F1-F6 切任务 / Ctrl+N 新任务 / F9 存帧）");
    let (win_w, win_h) = pip_size();
    // 多实例并发时，新窗口别正压在旧窗口上——数一下已存在的自家窗口，级联错开
    let (px, py) = unsafe { cascade_pos(120, 80) };
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_w.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            px,
            py,
            win_w,
            win_h,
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
    // 立刻把客户区尺寸记进缓存：PiP 马上会被最小化，之后 `GetClientRect` 只会返回 0x0，
    // 而点击坐标反算必须要有这个尺寸（这就是"最小化时 click 不可用"的根因）。
    {
        let (cw0, ch0) = capture::client_size(hwnd);
        util::log(&format!("[geom] PiP 客户区 {cw0}x{ch0}（用于点击反算的基准）"));
    }
    MAIN_TID.store(unsafe { GetCurrentThreadId() } as usize, Ordering::SeqCst);
    // 动画皮肤（link/busy/help/working）需要有人按帧推进覆盖层，静态皮肤下它只空转看开关
    start_anim_tick(hwnd);

    *APP.lock().unwrap() = Some(App { tasks: Vec::new(), active: 0, exe: exe.clone(), extra: extra.clone(), envtest, spawns });

    // ---- 2) 起 N 个任务：每个任务一块隐藏桌面 + 目标进程 + 注入线程 + 抓帧线程 ----
    for k in 0..task_count {
        if spawn_task(k).is_none() {
            util::log(&format!("[main] 任务 {k} 创建失败"));
        }
    }
    switch_task(0);

    // ---- 3) 自检：每个任务里打一串字，再互相核对"文本不串台" ----
    if selftest {
        std::thread::spawn(selftest_thread);
    }
    if envtest {
        std::thread::spawn(envtest_thread);
    }
    if colorbmp {
        std::thread::spawn(color_bmp_selftest);
    }
    if thumbtest {
        std::thread::spawn(thumbtest_thread);
    }
    if cursortest {
        std::thread::spawn(cursor_test_thread);
    }
    if focustest {
        std::thread::spawn(focus_test_thread);
    }
    if geomtest {
        std::thread::spawn(geom_test_thread);
    }
    if bartest {
        std::thread::spawn(bartest_thread);
    }
    if barshot {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(2500));
            let dir = std::env::temp_dir().join("agentdesk");
            let _ = std::fs::create_dir_all(&dir);
            let cw = with_app(|_| 0).unwrap_or(0);
            let _ = cw;
            // 用缓存尺寸：最小化时 GetClientRect 是 0x0，否则任务栏会按 0 宽排版
            let (cw_r, _ch_r) = capture::client_size(PIP.load(Ordering::SeqCst) as HWND);
            taskbar::render_bmp(&dir.join("bar_render.bmp"), cw_r.max(1200), dpi_scale());
        });
    }
    if hivetest {
        let n = task_count;
        std::thread::spawn(move || hivetest_thread(n));
    }
    // 自截图：AGENTDESK_SHOT=<毫秒>，从屏幕 DC 读自己的窗口（含 DWM 缩略图/覆盖层），避开外部脚本的 DPI 误差
    // 取证首选用 ctl 的 `shot` 命令（完全不动窗口位置/Z 序）；这条线程只是无人值守时的兜底。
    if let Ok(ms) = std::env::var("AGENTDESK_SHOT") {
        if let Ok(ms) = ms.parse::<u64>() {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(ms));
                let pip = pip_hwnd();
                // **完全不碰 Z 序、不碰前台**。截图走抓帧共享帧（PrintWindow 真像素），
                // 既不依赖窗口可见性，也不需要它压在任何窗口上面。
                // 历史上这里有过 TOPMOST + SetForegroundWindow（还有一段 SHOT_TOP 的
                // HWND_TOP 提序），两次都被用户当场抓到"抢前台/置顶" —— 现在这条路彻底封死：
                // AGENTDESK_SHOT_TOP 仍可设，但只打一行警告，不执行任何 Z 序操作。
                if std::env::var("AGENTDESK_SHOT_TOP").as_deref() == Ok("1") {
                    util::log("[shot] AGENTDESK_SHOT_TOP 已废弃：不碰 Z 序/前台（截图走抓帧真像素，不需要置顶）");
                }
                let _ = pip;
                std::thread::sleep(std::time::Duration::from_millis(800));
                match crate::ctl::snapshot_bmp("pip") {
                    Some((p, w, h, fresh)) => util::log(&format!("[shot] 完成 {} ({w}x{h} 与frame同源 新鲜={fresh})", p.display())),
                    None => util::log("[shot] 失败：拿不到画面"),
                }
            });
        } else {
            util::log(&format!("[main] AGENTDESK_SHOT 不是数字，忽略"));
        }
    }

    // ---- 3.5) 控制接口：让外部 Agent 能直接驱动（tabs/click/type/read）----
    if std::env::var("AGENTDESK_NO_CTL").is_err() {
        std::thread::spawn(ctl::serve);
    } else {
        util::log("[ctl] AGENTDESK_NO_CTL 已设置，控制接口不启动");
    }
    if ctl_test {
        std::thread::spawn(ctl::selftest);
    }

    // ---- 4) 显示 + 消息循环 ----
    // 默认状态是**真正最小化**（不是"沉到 Z 序底部"——那个窗口仍算可见，桌面上一眼就看到，
    // 用户最小化全部窗口时还会露出来，"看不见"是假的）。最小化才是诚实的后台：
    //   · 屏幕上不占一个像素，不遮挡任何窗口；
    //   · 任务栏里有条目（用户明确要求保留），点它就能看；
    //   · 不激活、不抢前台（SW_SHOWMINNOACTIVE 明确要求不激活）；
    //   · 抓帧完全不受影响（走 PrintWindow 合成 / frame，跟窗口可见性无关）。
    // 需要主动弹到前面时加 --front。
    unsafe {
        if front {
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
            util::log("[main] --front：窗口已显示并激活");
        } else {
            // Windows 对进程**第一次** ShowWindow 会忽略参数、改用 STARTUPINFO 的显示方式，
            // 先用 SW_HIDE 把这一次吃掉，再用 SW_SHOWMINNOACTIVE 真正生效。
            util::log(&format!(
                "[probe] 显示前：fg=0x{:x} 本窗口icon={} vis={}",
                GetForegroundWindow() as usize,
                IsIconic(hwnd),
                IsWindowVisible(hwnd)
            ));
            ShowWindow(hwnd, SW_HIDE);
            ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
            util::log(&format!(
                "[probe] 显示后：fg=0x{:x} 本窗口icon={} vis={}（最小化=后台，抓帧照跑）",
                GetForegroundWindow() as usize,
                IsIconic(hwnd),
                IsWindowVisible(hwnd)
            ));
        }
        UpdateWindow(hwnd);
    }
    util::log("[main] 进入消息循环");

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

    // ---- 5) 收尾：关掉每个任务的目标进程与桌面 ----
    if let Some(mut app) = APP.lock().unwrap().take() {
        for t in app.tasks.iter_mut() {
            let mut job = desktop::Job {
                desk: t.desk,
                desk_name: t.desk_name.clone(),
                pi: PROCESS_INFORMATION { hProcess: t.pi.hProcess, hThread: t.pi.hThread, dwProcessId: t.pi.dwProcessId, dwThreadId: t.pi.dwThreadId },
                launched: t.launched.clone(),
            };
            desktop::shutdown(&mut job);
            for ep in t.spawn_pis.iter() {
                unsafe {
                    if !ep.hProcess.is_null() {
                        TerminateProcess(ep.hProcess, 0);
                        CloseHandle(ep.hProcess);
                    }
                    if !ep.hThread.is_null() {
                        CloseHandle(ep.hThread);
                    }
                }
            }
        }
    }
    util::log("[main] 退出");
}

/// 起一个任务：建桌面 → 建任务可写目录 → 起目标程序 → 注入线程 → 抓帧线程（非活动时停抓）。
fn spawn_task(id: usize) -> Option<()> {
    let hwnd = PIP.load(Ordering::SeqCst) as HWND;
    let (exe, extra, envtest) = with_app(|a| (a.exe.clone(), a.extra.clone(), a.envtest))?;
    // 桌面名带 pid + 序号：CreateDesktopW 遇到同名桌面会返回旧句柄，
    // 固定名会把上一轮没清干净的窗口一起"继承"过来。
    let desk_name = format!("AgentDesk-{}-{id}", std::process::id());
    let desk = match desktop::create(&desk_name) {
        Ok(h) => h,
        Err(e) => {
            util::log(&format!("[task{id}] 建桌面失败 err={e}"));
            return None;
        }
    };

    // ---- 共享底座 + 每任务可写层（用户态近似）----
    // 程序本体来自同一份安装目录（只读共享），但每个任务有自己的 LOCALAPPDATA/APPDATA/TEMP，
    // 所以配置、缓存、临时文件互不污染。真镜像层要 minifilter，这里先用环境块做到等价效果。
    // 多实例并发时 `tasks/task<N>` 会互相踩（两个实例的任务 0 写同一份 local/temp），
    // 所以路径按实例 pid 分层：`tasks/<pid>/task<N>`。
    let base = task_root().join(format!("task{id}"));
    let dirs = [
        ("LOCALAPPDATA", base.join("local")),
        ("APPDATA", base.join("roaming")),
        ("TEMP", base.join("temp")),
        ("TMP", base.join("temp")),
    ];
    let mut env_extra: Vec<(String, String)> = Vec::new();
    for (k, d) in dirs.iter() {
        if let Err(e) = std::fs::create_dir_all(d) {
            util::log(&format!("[task{id}] 建目录 {} 失败: {e}", d.display()));
        }
        env_extra.push((k.to_string(), d.display().to_string()));
    }
    // 【2026-12-02 修】隔离 APPDATA 后，某些应用依赖放在宿主 APPDATA 根的 anchor 文件
    // （实测：安得云荟的 andeyunhui.dataroot.json 缺失 → setup 阶段断链崩溃）。
    // 通用解法：AGENTDESK_SEED_FILES 指定要 seed 进每任务 APPDATA 根的文件（分号分隔）。
    // 不复制整个 APPDATA（太重、会污染隔离），只搬显式列出的 anchor。
    let seed_files = std::env::var("AGENTDESK_SEED_FILES").unwrap_or_default();
    for src in seed_files.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let from = std::path::Path::new(src);
        let Some(name) = from.file_name() else {
            util::log(&format!("[task{id}] seed 跳过（无文件名）：{src}"));
            continue;
        };
        let to = base.join("roaming").join(name);
        match std::fs::copy(from, &to) {
            Ok(n) => util::log(&format!(
                "[task{id}] seed {} → {}（{n} 字节）",
                from.display(),
                to.display()
            )),
            Err(e) => util::log(&format!(
                "[task{id}] seed 失败 {} → {}：{e}（源文件缺失时应用可能 setup 崩溃）",
                from.display(),
                to.display()
            )),
        }
    }
    util::log(&format!(
        "[task{id}] 可写层 = {}（共享底座：{}）",
        base.display(),
        exe
    ));

    // --envtest：用 cmd 把子进程环境写进文件，便于核对"每任务 env 不同、程序同一份"
    let extra = if envtest {
        let f = base.join("env.txt");
        vec!["/c".to_string(), "set".to_string(), ">".to_string(), f.display().to_string()]
    } else {
        extra
    };

    let pi = match desktop::launch(&desk_name, &exe, &extra, &env_extra) {
        Ok(p) => p,
        Err(e) => {
            util::log(&format!("[task{id}] 目标程序启动失败 err={e}（桌面留着，可 --launch 指定）"));
            PROCESS_INFORMATION::default()
        }
    };
    // 同一块桌面里再起程序：桌面是隔离单位，一个任务可以装多个进程/多个窗口。
    // "只起一个"只是 --launch 的便利假设，不是架构限制。
    let mut spawn_pis: Vec<PROCESS_INFORMATION> = Vec::new();
    if !envtest {
        let list: Vec<String> = with_app(|a| a.spawns.clone()).unwrap_or_default();
        for x in list.iter() {
            match desktop::launch(&desk_name, x, &[], &env_extra) {
                Ok(p) => {
                    util::log(&format!("[task{id}] 同桌面进程 pid={} exe={x}", p.dwProcessId));
                    spawn_pis.push(p);
                }
                Err(e) => {
                    util::log(&format!("[task{id}] 同桌面进程启动失败 err={e} exe={x}"));
                }
            }
        }
    }

    let shared = frame::new_shared();
    // 注入线程要能写回光标位置（Move 之后立刻让覆盖层跟上），所以先把共享态建出来
    let tx = input::start(desk, shared.clone(), hwnd);
    // 先默认 inactive，switch_task 时再打开
    let active = Arc::new(AtomicBool::new(false));
    let target = Arc::new(AtomicUsize::new(0));
    if THUMBTEST.load(Ordering::SeqCst) {
        // 探针模式：不跑 PrintWindow，保证基线画面只有背景（否则测出来的是旧帧）
        util::log(&format!("[task{id}] thumbtest：跳过 PrintWindow 抓帧线程"));
    } else {
        capture::start(desk, hwnd, id, shared.clone(), active.clone(), target.clone());
    }
    // 光标跟踪与抓帧解耦：画面交 DWM，光标交这条 16ms 的轻线程（否则光标看着一秒动一次）
    capture::start_cursor_track(desk, hwnd, id, shared.clone(), active.clone());
    util::log(&format!("[task{id}] 就绪 桌面={desk_name} pid={}", pi.dwProcessId));

    with_app(|a| {
        a.tasks.push(Task {
            id,
            label: format!("任务 {}", id + 1),
            desk_name,
            desk,
            launched: exe,
            pi,
            tx,
            shared,
            active,
            target,
            spawn_pis,
        });
    });
    Some(())
}

/// 切换正在查看/操作的任务：只让这一个任务抓帧。
pub(crate) fn switch_task(idx: usize) {
    let hwnd = PIP.load(Ordering::SeqCst) as HWND;
    let changed = with_app(|a| {
        if a.tasks.is_empty() {
            return false;
        }
        let idx = idx.min(a.tasks.len() - 1);
        a.active = idx;
        for (i, t) in a.tasks.iter().enumerate() {
            t.active.store(i == idx, Ordering::Relaxed);
        }
        let shared = a.tasks[idx].shared.clone();
        let label = a.tasks[idx].label.clone();
        let desk = a.tasks[idx].desk_name.clone();
        // 【2026-12-02 修】切任务后新任务窗口还没起来时，shared.hwnd 可能还是旧任务的
        // （或上一次的残留）。send() 会按 frame::active().hwnd 补发 Target —— 于是 type/read
        // 会把文本打进上一个任务（实测 BBB 落进 task0）。这里显式清零，send() 见 0 就不补发。
        if let Ok(mut s) = shared.lock() {
            s.hwnd = 0;
        }
        frame::set_active(shared);
        LAST_TARGET.store(0, Ordering::Relaxed);
        util::log(&format!("[main] 切到 {label}（{desk}），其余任务暂停抓帧；目标 hwnd 清零，等新窗口就绪"));
        true
    })
    .unwrap_or(false);
    if changed {
        capture::poke();
        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
    }
}

/// 任务栏数据的快照：`EnumDesktopWindows` 是逐任务调的，鼠标一动就可能重画，
/// 所以 250ms 内复用同一份；窗口标题/新增窗口的延迟最多 250ms，肉眼无感。
struct BarSnap {
    at: std::time::Instant,
    items: Vec<taskbar::Item>,
    active: usize,
    target: usize,
}
static BAR_SNAP: Mutex<Option<BarSnap>> = Mutex::new(None);

pub(crate) fn bar_snapshot() -> (Vec<taskbar::Item>, usize, usize) {
    let now = std::time::Instant::now();
    if let Ok(g) = BAR_SNAP.lock() {
        if let Some(s) = g.as_ref() {
            if now.duration_since(s.at).as_millis() < 250 {
                return (s.items.clone(), s.active, s.target);
            }
        }
    }
    let (desks, active, target) = with_app(|a| {
        (
            a.tasks
                .iter()
                .map(|t| (t.desk as usize, t.label.clone()))
                .collect::<Vec<_>>(),
            a.active,
            a.tasks
                .get(a.active)
                .map(|t| t.target.load(Ordering::Relaxed))
                .unwrap_or(0),
        )
    })
    .unwrap_or((Vec::new(), 0, 0));
    let items = taskbar::collect(&desks, target, 8);
    if let Ok(mut g) = BAR_SNAP.lock() {
        *g = Some(BarSnap {
            at: now,
            items: items.clone(),
            active,
            target,
        });
    }
    (items, active, target)
}

/// 让 PiP 显示指定窗口：只改 target + 把该窗口提到**它自己桌面**的普通层最上面
/// （`SWP_NOACTIVATE`，绝不动用户前台 —— 跨桌面本来就抢不到，也不该抢）。
pub(crate) fn select_window(hwnd: usize) {
    let h = hwnd as HWND;
    if h.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            h,
            0isize as HWND, // HWND_TOP
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    LAST_TARGET.store(hwnd as isize, Ordering::Relaxed);
    capture::poke();
    unsafe { InvalidateRect(PIP.load(Ordering::SeqCst) as HWND, std::ptr::null(), 0) };
    util::log(&format!(
        "[ui] 画面切到窗口 hwnd=0x{hwnd:x} title=\"{}\"",
        desktop::window_title(h)
    ));
}

/// 任务栏命中与动作。返回 true 表示"这一下被任务栏吃掉了"（不再注入到画面）。
///
/// 布局和绘制共用 `taskbar::layout`，自检也走这一条 —— 不存在"自检过了、手点不行"。
pub(crate) fn taskbar_click(hwnd: HWND, x: i32, y: i32) -> bool {
    // 最小化时 GetClientRect=0x0，用缓存尺寸，否则任务栏命中区整体错位
    let (cw_c, ch) = capture::client_size(hwnd);
    let bar_top = ch - tab_h();
    if y < bar_top {
        return false; // 不在任务栏里
    }
    let (items, active, _target) = bar_snapshot();
    let cells = taskbar::layout(&items, cw_c, dpi_scale(), active);
    match taskbar::hit(&cells, x, y, bar_top) {
        Some(taskbar::Kind::Plus) => {
            let n = with_app(|a| a.tasks.len()).unwrap_or(0);
            util::log(&format!("[ui] 任务栏：点 ＋ 新建任务（原有 {n} 个）"));
            new_task();
            true
        }
        Some(taskbar::Kind::Win(i)) => {
            let it = &items[i];
            util::log(&format!(
                "[ui] 任务栏：点窗口「{}」（任务 {}，hwnd=0x{:x}）",
                it.title,
                it.task + 1,
                it.hwnd
            ));
            switch_task(it.task);
            select_window(it.hwnd);
            true
        }
        _ => {
            util::log(&format!(
                "[ui] 任务栏点击落在空白：x={x} y={y}（{0} 个按钮）",
                items.len()
            ));
            true
        }
    }
}

/// `--colorbmp`：验证"BGRA 抓帧缓冲 → save_bmp → 标准 BMP"的通道顺序。
///
/// 为什么要有它：屏幕读路径会经过系统色彩管理（宽色域/HDR），R/B 还可能被写反，
/// 表现出来就是"粉色调变紫色调"。这类错误用肉眼看图很容易被蒙混过去，
/// 必须有一份**不依赖任何外部程序**的确定性自检：写已知颜色 → 落盘 → 按 BMP 规范读回比对。
fn color_bmp_selftest() {
    use std::thread::sleep;
    use std::time::Duration;
    sleep(Duration::from_millis(300));
    let dir = std::env::temp_dir().join("agentdesk");
    let _ = std::fs::create_dir_all(&dir);
    let w = 8i32;
    let h = 8i32;
    // 取一个"三通道各不相同"的颜色：互换任意两个通道都会被立刻发现
    let (r, g, b) = (255u8, 128u8, 64u8);
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        // 抓帧缓冲是 BGRA（GetDIBits + BI_RGB 的约定）
        buf.extend_from_slice(&[b, g, r, 0]);
    }
    let path = dir.join("color_selftest.bmp");
    match crate::thumb::save_bmp(&path, w, h, &buf) {
        Ok(_) => {}
        Err(e) => {
            util::log(&format!("[colorbmp] 失败：写盘 {e}"));
            return;
        }
    }
    // 按 BMP 规范读回：54 字节头之后是自下而上的 BGR（每行 4 字节对齐）
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => {
            util::log(&format!("[colorbmp] 失败：读回 {e}"));
            return;
        }
    };
    if data.len() < 54 + (w * h * 3) as usize {
        util::log(&format!("[colorbmp] 失败：文件太小 {} 字节", data.len()));
        return;
    }
    let row = ((w * 3 + 3) & !3) as usize;
    // 取最下面一行最左边一个像素（BMP 自下而上，所以是文件里第一行数据）
    let off = 54;
    let (pb, pg, pr) = (data[off], data[off + 1], data[off + 2]);
    let ok = pr == r && pg == g && pb == b;
    util::log(&format!(
        "[colorbmp] 期望 R={r} G={g} B={b} ｜ 读回 R={pr} G={pg} B={pb} ｜ 行宽对齐={row} ｜ {}",
        if ok { "PASS 通道顺序正确" } else { "FAIL 通道错位（粉→紫就是这种）" }
    ));
    if !ok {
        util::log(&format!(
            "[colorbmp] 诊断：R/B 互换={} ；头={:02x?}",
            pr == b && pb == r,
            &data[..18]
        ));
    }
}

/// `--bartest`：用和真实鼠标同一条路径（往 PiP 投 WM_LBUTTONDOWN）验证任务栏。
/// 判据取"和绘制同一份 layout 里第 k 个按钮的中心"，不由测试自己另算一套坐标。
fn bartest_thread() {
    use std::thread::sleep;
    use std::time::Duration;
    sleep(Duration::from_millis(2500));
    let pip = PIP.load(Ordering::SeqCst) as HWND;
    if pip.is_null() {
        util::log("[bartest] 拿不到 PiP 窗口");
        return;
    }
    let (cw_c, ch) = capture::client_size(pip);
    let crc = RECT { left: 0, top: 0, right: cw_c, bottom: ch };
    let by = ch - tab_h() / 2;
    util::log(&format!(
        "[bartest] 客户区 {0}x{1} 任务栏高={2} 按钮中心 y={by}",
        crc.width(),
        ch,
        tab_h()
    ));
    let mut pass = 0;
    let mut fail = 0;
    let tap = |x: i32, y: i32| {
        unsafe {
            PostMessageW(pip, WM_LBUTTONDOWN, 1, mk_lparam(x, y));
            PostMessageW(pip, WM_LBUTTONUP, 0, mk_lparam(x, y));
        }
    };
    let active = || with_app(|a| a.active).unwrap_or(99);
    let count = || with_app(|a| a.tasks.len()).unwrap_or(0);
    // 从真实布局里取第 k 个「窗口按钮」的 x 中心
    let btn_x = |k: usize| -> Option<i32> {
        let (items, a, _t) = bar_snapshot();
        let cells = taskbar::layout(&items, crc.width(), dpi_scale(), a);
        let ws: Vec<&taskbar::Cell> = cells
            .iter()
            .filter(|c| matches!(c.kind, taskbar::Kind::Win(_)))
            .collect();
        ws.get(k).map(|c| (c.rect.left + c.rect.right) / 2)
    };
    let plus_x = || -> Option<i32> {
        let (items, a, _t) = bar_snapshot();
        let cells = taskbar::layout(&items, crc.width(), dpi_scale(), a);
        cells
            .iter()
            .find(|c| matches!(c.kind, taskbar::Kind::Plus))
            .map(|c| (c.rect.left + c.rect.right) / 2)
    };

    // 1) 点最后一个窗口按钮（跨任务）→ 活动任务应当切过去
    let n0 = count();
    if n0 >= 2 {
        let (items, _a, _t) = bar_snapshot();
        let last = items.len().saturating_sub(1);
        if let Some(x) = btn_x(last) {
            let want = items[last].task;
            util::log(&format!(
                "[bartest] 布局共 {} 个窗口按钮；点最后一个 x={x}（任务 {}「{}」）",
                items.len(),
                want + 1,
                items[last].title
            ));
            tap(x, by);
            sleep(Duration::from_millis(800));
            let a = active();
            util::log(&format!("[bartest] → active={a}（期望 {want}）"));
            if a == want {
                pass += 1
            } else {
                fail += 1
            }
        } else {
            util::log("[bartest] 布局里没有窗口按钮");
            fail += 1;
        }
        // 2) 点第一个窗口按钮 → 回到第一个任务
        if let Some(x) = btn_x(0) {
            tap(x, by);
            sleep(Duration::from_millis(800));
            let a = active();
            util::log(&format!("[bartest] 点第一个（x={x}）→ active={a}（期望 0）"));
            if a == 0 {
                pass += 1
            } else {
                fail += 1
            }
        }
    } else {
        util::log(&format!("[bartest] 只有 {n0} 个任务，跳过切换用例"));
    }
    // 3) 点 ＋ → 任务数 +1（到上限时不建，也如实记）
    let n1 = count();
    if let Some(x) = plus_x() {
        tap(x, by);
        sleep(Duration::from_millis(1200));
        let n2 = count();
        util::log(&format!("[bartest] 点＋（x={x}）→ 任务数 {n1} → {n2}"));
        if n2 == n1 + 1 || (n1 >= 6 && n2 == 6) {
            pass += 1
        } else {
            fail += 1
        }
    } else {
        util::log("[bartest] 布局里没有 ＋ 按钮");
        fail += 1;
    }
    util::log(&format!(
        "[bartest] 结论={}（通过 {pass} 项，不通过 {fail} 项）",
        if fail == 0 {
            "通过：任务栏点击可用"
        } else {
            "不通过"
        }
    ));
}

fn new_task() {
    let id = with_app(|a| a.tasks.len()).unwrap_or(0);
    if id >= 6 {
        util::log("[main] 最多 6 个任务，忽略新建");
        return;
    }
    if spawn_task(id).is_some() {
        switch_task(id);
    }
}

/// 环境块自检：读每个任务里 cmd 吐出的环境，核对
///   1) LOCALAPPDATA / TEMP 各任务不同（写时复制层）；
///   2) SYSTEMROOT / SystemDrive 一致（同一份底座）。
fn envtest_thread() {
    use std::thread::sleep;
    use std::time::Duration;

    sleep(Duration::from_millis(3000));
    let n = with_app(|a| a.tasks.len()).unwrap_or(0);
    let mut locals: Vec<String> = Vec::new();
    let mut roots: Vec<String> = Vec::new();
    for id in 0..n {
        let f = task_root().join(format!("task{id}")).join("env.txt");
        match std::fs::read(&f) {
            Ok(bytes) => {
                // cmd 的 set 输出是 OEM 码页；键名是 ASCII，按行前缀取就够用
                let text = String::from_utf8_lossy(&bytes).to_string();
                let get = |k: &str| -> String {
                    text.lines()
                        .find(|l| l.to_ascii_uppercase().starts_with(&format!("{k}=")))
                        .map(|l| l.to_string())
                        .unwrap_or_default()
                };
                let local = get("LOCALAPPDATA");
                let tmp = get("TEMP");
                let root = get("SYSTEMROOT");
                util::log(&format!("[envtest] 任务{id} {local}"));
                util::log(&format!("[envtest] 任务{id} {tmp}"));
                util::log(&format!("[envtest] 任务{id} {root}"));
                locals.push(local);
                roots.push(root);
            }
            Err(e) => util::log(&format!("[envtest] 任务{id} 读 {} 失败: {e}", f.display())),
        }
    }
    let uniq_local: std::collections::HashSet<&String> = locals.iter().collect();
    let uniq_root: std::collections::HashSet<&String> = roots.iter().collect();
    util::log(&format!(
        "[envtest] 写时复制层：{n} 份环境，LOCALAPPDATA 去重 {} 份 → 每任务独立={}",
        uniq_local.len(),
        uniq_local.len() == locals.len() && !locals.is_empty()
    ));
    util::log(&format!(
        "[envtest] 共享底座：SYSTEMROOT 去重 {} 份 → 同一份系统={}",
        uniq_root.len(),
        uniq_root.len() == 1
    ));
}

/// 多任务自检：逐个任务打字，最后回读每个任务自己的文本，确认互不串台。
/// 探针：DWM 缩略图能不能把「隐藏桌面上的窗口」合成进 PiP。
/// 这一步决定抓帧能不能从 PrintWindow（整窗重画、单核 ~10%）换成 GPU 合成（CPU ≈ 0）。
/// 注册表层探针：每任务一份独立 hive（模板 → 复制 → 加载 → 写入 → 交叉核对）。
/// 模板缺失时会尝试生成一次（需要 SeBackupPrivilege，即安装期管理员），失败就明确报出来。
fn hivetest_thread(count: usize) {
    use std::thread::sleep;
    use std::time::Duration;
    sleep(Duration::from_millis(800));
    let template = util::dir().join("empty.hive");
    if !template.exists() {
        util::log(&format!(
            "[hive] 模板不存在，尝试生成一次：{}（需要 SeBackupPrivilege）",
            template.display()
        ));
        if !registry::seed_template(&template) {
            util::log(
                "[hive] 结论：本进程令牌缺 SeBackupPrivilege（admin deny-only），生成模板与 RegSaveKey 都不行（1314/1300）。\n\
                 [hive] 运行期 RegLoadAppKey 本身不需要特权 —— 先由安装器/一次提权生成 empty.hive，之后按任务复制即可。\n\
                 [hive] 目标程序自身的 HKCU 重定向仍需 minifilter，或每任务独立 Windows 账户。",
            );
            return;
        }
    }

    let mut hives = Vec::new();
    for id in 0..count {
        let dest = task_root().join(format!("task{id}")).join("ntuser.dat");
        match registry::load_from_template(&template, &dest) {
            Some(h) => {
                registry::set_str(h.key, r"Software\AgentDeskProbe", "task", &id.to_string());
                registry::override_demo(h.key, &format!("task{id}-override"));
                hives.push((id, h));
            }
            None => util::log(&format!("[hive] 任务{id} 加载失败，跳过")),
        }
    }
    if hives.is_empty() {
        util::log("[hive] 一份都没挂上，注册表层这条路在本机不可用");
        return;
    }

    let mut independent = true;
    let mut markers = Vec::new();
    for (id, h) in hives.iter() {
        let want = id.to_string();
        let own = registry::get_str(h.key, r"Software\AgentDeskProbe", "task");
        let via = registry::get_str(h.key, r"Software\AgentDeskProbe", "via_override");
        let ok = own.as_deref() == Some(want.as_str());
        let via_ok = via.as_deref() == Some(format!("task{id}-override").as_str());
        util::log(&format!(
            "[hive] 任务{id} 文件={} 自有标记={:?} 覆盖标记={:?} 一致={}",
            h.path.display(),
            own,
            via,
            ok && via_ok
        ));
        if !ok {
            independent = false;
        }
        markers.push(own.unwrap_or_default());
    }
    let mut dedup = markers.clone();
    dedup.sort();
    dedup.dedup();
    util::log(&format!(
        "[hive] 注册表层结论：{count} 个任务，hive 去重 {} 份 → 每任务独立={}",
        dedup.len(),
        independent && dedup.len() == count
    ));
    util::log("[hive] 边界：RegOverridePredefKey 只作用于本进程，目标程序 HKCU 仍需 minifilter 或独立用户账户");
    for (_, h) in hives {
        registry::close(h);
    }
}
/// 自检：全程盯 `GetForegroundWindow`，证明"显示窗口 / 注入驱动 / 提到 Z 序顶端 / 取证截图"
/// 这一串动作里，键盘前台一次都没有落到本进程窗口上。
/// 每个动作之后按 200/500/900/1400ms 连采四次 —— 抢前台往往是延迟发生的，
/// 只采一次会把归因推到下一个动作上（第一版就是这么误判过一次）。
/// 起点若已经是我们的窗口（用户手动点过），判"不确定"而不是假通过。
fn focus_test_thread() {
    use std::time::Duration;
    let pip = pip_hwnd();
    if pip.is_null() {
        util::log("[focustest] 拿不到 PiP 窗口，跳过");
        return;
    }
    std::thread::sleep(Duration::from_millis(1200));
    let mut base_fg = 0usize;
    let mut hits: Vec<String> = Vec::new();
    let (ccx, ccy) = {
        let mut rc = RECT::default();
        unsafe { GetClientRect(pip, &mut rc) };
        let th = tab_h();
        (rc.width() / 2, (rc.height() - th) / 2)
    };
    let steps: [(&str, u32); 6] = [
        ("起点", 1),
        ("move", 2),
        ("click", 3),
        ("type", 4),
        ("提Z序(不激活)", 5),
        ("自截图", 0),
    ];
    for (tag, next) in steps {
        let fg = unsafe { GetForegroundWindow() } as usize;
        if base_fg == 0 {
            base_fg = fg;
            if fg == pip as usize {
                util::log("[focustest] 起点前台就已经是本进程窗口（可能被手动点过）→ 判不确定");
            }
        }
        match next {
            1 => {
                let _ = ctl::dispatch("move 800 600");
            }
            2 => {
                let _ = ctl::dispatch(&format!("click {ccx} {ccy}"));
            }
            3 => {
                let _ = ctl::dispatch("type abc");
            }
            4 => unsafe {
                // 把窗口抬到普通层顶端，明确带 SWP_NOACTIVATE —— 这正是以前会抢焦点的那一步
                SetWindowPos(
                    pip,
                    HWND_TOP as HWND,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            },
            5 => {
                let _ = crate::ctl::snapshot_bmp("focustest");
            }
            _ => {}
        }
        // 动作后连采四次，谁第一次变成我们就记在谁头上
        let mut stolen_at = 0u64;
        for (i, d) in [200u64, 300, 400, 500].iter().enumerate() {
            std::thread::sleep(Duration::from_millis(*d));
            let now = unsafe { GetForegroundWindow() } as usize;
            if now == pip as usize && stolen_at == 0 {
                stolen_at = [200, 500, 900, 1400][i];
            }
        }
        if stolen_at != 0 {
            hits.push(format!("{tag}→+{stolen_at}ms"));
        }
        util::log(&format!(
            "[focustest] 做完「{tag}」后 1.4 秒内：前台{}（本进程=0x{:x}）",
            if stolen_at == 0 {
                "始终不是本进程".to_string()
            } else {
                format!("在 +{stolen_at}ms 变成了本进程 ← 被抢")
            },
            pip as usize
        ));
    }
    let same = base_fg != 0 && base_fg != pip as usize;
    let verdict = if !same {
        "不确定（起点就是本进程窗口）".to_string()
    } else if hits.is_empty() {
        "通过：全程没抢前台".to_string()
    } else {
        format!("不通过：{}", hits.join(", "))
    };
    util::log(&format!(
        "[focustest] 结论={verdict}（起点前台 0x{base_fg:x}，命中 {} 处）",
        hits.len()
    ));
}

/// 自检：验证"点下去的位置"和"画出来的位置"是同一份几何。
///
/// 做法是走**两条独立的代码路径**再对账：
///   A. 按画面分数 (fx,fy) 算出应点击的客户区像素 → `map_pointer` 映射成目标窗口坐标；
///   B. 把目标坐标交回绘制侧的同一套公式（`update_overlay` 用的就是 dst_rect + 同一比例），
///      算出光标精灵该落在哪个客户区像素；
/// A 与 B 相差 ≤1px 才算通过。差多了就是"看得见的地方点不准"。
fn geom_test_thread() {
    use std::time::Duration;
    std::thread::sleep(Duration::from_millis(2600));
    let pip = pip_hwnd();
    if pip.is_null() {
        util::log("[geomtest] 拿不到 PiP 窗口，跳过");
        return;
    }
    let mut rc = RECT::default();
    unsafe { GetClientRect(pip, &mut rc) };
    let (cw, ch_full) = (rc.width(), rc.height());
    let (sw, sh, sr) = match frame::active().and_then(|s| s.lock().ok().map(|g| (g.w as i32, g.h as i32, g.rect))) {
        Some((a, b, c)) => (a, b, c),
        None => {
            util::log("[geomtest] 还没有帧，跳过");
            return;
        }
    };
    let dst = thumb::dst_rect(cw, ch_full, sw, sh);
    let (rl, rt) = (sr.left, sr.top);
    util::log(&format!(
        "[geomtest] 客户区 {cw}x{ch_full} 任务栏(底部)={} 源 {sw}x{sh} @({rl},{rt}) → dst {}x{} @({},{})",
        tab_h(),
        dst.width(),
        dst.height(),
        dst.left,
        dst.top
    ));
    let mut bad = 0;
    for (fx, fy) in [(0.5, 0.5), (0.25, 0.25), (0.75, 0.75), (0.1, 0.9), (0.9, 0.1)] {
        let cx = dst.left + (fx * dst.width() as f64) as i32;
        let cy = dst.top + (fy * dst.height() as f64) as i32;
        let Some((dx, dy)) = map_pointer(pip, cx, cy) else {
            util::log(&format!("[geomtest] ({fx},{fy}) 落不进画面区（cx={cx},cy={cy}）→ 不通过"));
            bad += 1;
            continue;
        };
        // B：绘制侧公式（dst_rect + 相对目标窗口的分数），与 update_overlay 完全同源
        let bx = dst.left as f64 + ((dx - rl) as f64 / sw as f64) * dst.width() as f64;
        let by = dst.top as f64 + ((dy - rt) as f64 / sh as f64) * dst.height() as f64;
        let ex = (bx - cx as f64).abs();
        let ey = (by - cy as f64).abs();
        let ok = ex <= 1.0 && ey <= 1.0;
        if !ok {
            bad += 1;
        }
        util::log(&format!(
            "[geomtest] 分数({fx:.2},{fy:.2}) 点({cx},{cy}) → 目标({dx},{dy}) → 画回({bx:.1},{by:.1}) 误差({ex:.1},{ey:.1}) {}",
            if ok { "通过" } else { "不通过" }
        ));
    }
    util::log(&format!(
        "[geomtest] 结论={}（5 个采样点，失败 {bad} 个）",
        if bad == 0 { "通过：映射与绘制同源" } else { "不通过" }
    ));
}


fn cursor_test_thread() {
    use std::time::{Duration, Instant};
    std::thread::sleep(Duration::from_millis(2500));
    // 先验皮肤本身：A 段——解析 + 渲染 + 落盘，跟窗口/合成无关，坏了一眼能看出来
    let mut bad = 0;
    for skin in cursor::ALL_SKINS {
        match cursor::art(skin) {
            Some(art) => {
                let path = std::env::temp_dir().join("agentdesk").join(format!("cursor_{}.bmp", skin.name()));
                let (hit, weight) = cursor::dump_debug(art, 32, &path);
                let (w, h, hx, hy) = {
                    let a = art.first();
                    (a.w, a.h, a.hot_x, a.hot_y)
                };
                let anim = match art {
                    cursor::Art::Anim(a) => format!("动画 {}帧/{}步", a.frames.len(), a.steps.len()),
                    cursor::Art::Still(_) => "静态".to_string(),
                };
                util::log(&format!(
                    "[cursortest] 皮肤 {} {w}x{h} 热点=({hx},{hy}) {anim} 32px 覆盖={hit}/1024 平均alpha={weight:.1} → {}",
                    skin.name(),
                    path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
                ));
                if hit == 0 {
                    bad += 1;
                    util::log(&format!("[cursortest] 皮肤 {} 渲染全透明，检查 .cur/.ani 解析", skin.name()));
                }
            }
            None => {
                bad += 1;
                util::log(&format!("[cursortest] 皮肤 {} 解析失败（文件头/位深不支持）", skin.name()));
            }
        }
    }
    util::log(&format!(
        "[cursortest] 皮肤自检 {} 支：通过 {} 支，失败 {bad} 支",
        cursor::ALL_SKINS.len(),
        cursor::ALL_SKINS.len() - bad
    ));
    // C 段：动画皮肤的时间轴自检——不同时刻取到的帧必须真的不一样，否则就是"帧都解析成同一张"
    for skin in [cursor::Skin::Link, cursor::Skin::Busy, cursor::Skin::Help, cursor::Skin::Working] {
        let Some(art) = cursor::art(skin) else { continue };
        let cursor::Art::Anim(a) = art else { continue };
        let total: u32 = a.steps.iter().map(|s| s.1).sum();
        let base = art.frame_at(0).px.clone();
        let mut diff = 0;
        for k in 1..4u64 {
            let probe = art.frame_at(total as u64 * k / 4);
            if probe.px != base {
                diff += 1;
            }
        }
        util::log(&format!(
            "[cursortest] 动画 {}：总时长 {total}ms，t=0 之外 3 个采样点有 {diff} 个与之不同 → {}",
            skin.name(),
            if diff > 0 { "通过" } else { "不通过（帧重复，检查 seq/rate）" }
        ));
    }
    let Some(sp) = frame::active() else {
        util::log("[cursortest] 没有活动任务，跳过");
        return;
    };
    let (left, top, w, h) = {
        let Ok(s) = sp.lock() else {
            util::log("[cursortest] 取不到共享帧，跳过");
            return;
        };
        (s.rect.left, s.rect.top, s.rect.width(), s.rect.height())
    };
    if w < 100 || h < 100 {
        util::log(&format!("[cursortest] 目标窗口尺寸异常 {w}x{h}，跳过"));
        return;
    }
    let steps = 24i32;
    let (mut hit, mut lat_sum, mut lat_max) = (0u32, 0u128, 0u128);
    // 光看共享态还不够——用户看到的是那个 16x16 覆盖层小窗，所以这里连窗口矩形一起采样
    let mut ov_moves = 0u32;
    let mut miss_log = 0u32;
    let mut ov_last: (i32, i32) = (i32::MIN, i32::MIN);
    for i in 0..steps {
        let x = left + 50 + (w - 100) * i / (steps - 1);
        let y = top + 80 + (h - 160) * i / (steps - 1);
        send(Action::Move(x, y));
        let t0 = Instant::now();
        let mut got = false;
        while t0.elapsed().as_millis() < 500 {
            if let Ok(s) = sp.lock() {
                if s.cursor.x == x && s.cursor.y == y {
                    got = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if got {
            hit += 1;
            let ms = t0.elapsed().as_millis();
            lat_sum += ms;
            if ms > lat_max {
                lat_max = ms;
            }
        } else if miss_log < 4 {
            // 未命中必须留证据：是坐标被 clamp 了、还是共享态根本没动
            miss_log += 1;
            let cur = sp.lock().map(|s| (s.cursor.x, s.cursor.y)).unwrap_or((0, 0));
            util::log(&format!(
                "[cursortest] 未命中 #{i} 期望({x},{y}) 实际({},{})",
                cur.0, cur.1
            ));
        }
        // UI 线程处理 WM_OVERLAY 是异步的，给它一点时间，再看覆盖层小窗到底挪没挪
        std::thread::sleep(Duration::from_millis(20));
        let ov = OVERLAY.load(Ordering::SeqCst) as HWND;
        if !ov.is_null() {
            let mut r = RECT::default();
            if unsafe { GetWindowRect(ov, &mut r) } != 0 && (r.left, r.top) != ov_last {
                ov_last = (r.left, r.top);
                ov_moves += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    // "延迟" = send(Move) → 共享态里光标变成目标坐标。正常应该是 0~10ms（注入线程就地写回），
    // 以前要等抓帧循环（缩略图模式 400ms），这就是"光标一秒一帧"的量化证据。
    //
    // 判据分两件事，别混：① 共享态（=注入线程的实际目标）必须在 2ms 级跟手，
    // 到位率 >= 80%；② 覆盖层小窗必须真的在挪（>=3 次），否则就是"画面上看不见光标"。
    // 原来要求 ov_moves >= steps-3（21 次）是尺子写错：覆盖层是异步 SetWindowPos，
    // 24 步里实测只有 8~12 次，这条永远不可能满足。
    let rate = hit as f64 / steps as f64;
    let avg = if hit > 0 { lat_sum / hit as u128 } else { 0 };
    let ok = rate >= 0.8 && avg <= 10 && ov_moves >= 3;
    util::log(&format!(
        "[cursortest] {steps} 次移动：共享态到位 {hit} 次（{:.0}%，平均延迟 {avg} ms，最大 {lat_max} ms），覆盖层窗口实挪 {ov_moves} 次 → 结论={}",
        rate * 100.0,
        if ok { "通过" } else { "不通过" }
    ));
}

fn thumbtest_thread() {
    use std::thread::sleep;
    use std::time::Duration;
    sleep(Duration::from_millis(2500));
    let snap = with_app(|a| a.tasks.first().map(|t| (t.id, t.desk))).flatten();
    let Some((id, desk)) = snap else {
        util::log("[thumb] thumbtest：没有任务，退出探针");
        return;
    };
    let Some((h, _rc)) = desktop::top_window(desk) else {
        util::log("[thumb] thumbtest：桌面没有可见窗口，退出探针");
        return;
    };
    let title = desktop::window_title(h);
    util::log(&format!(
        "[thumb] thumbtest 任务{id} 目标 hwnd=0x{:x} 标题='{title}'",
        h as usize
    ));

    let pip = pip_hwnd();
    // 探针要读屏幕采样，PiP 得没被别的窗口盖住；但"提 Z 序"和"抢焦点"是两件事：
    // HWND_TOP + SWP_NOACTIVATE 只把窗口抬到普通层最上面，键盘前台仍然在用户那边。
    // （之前用 TOPMOST + SetForegroundWindow，跑一次探针就把用户的前台抢走了。）
    unsafe {
        SetWindowPos(
            pip,
            HWND_TOP as HWND,
            1500,
            120,
            940,
            660,
            SWP_SHOWWINDOW | SWP_NOACTIVATE,
        ); // thumbtest 探针专用尺寸
    }
    sleep(Duration::from_millis(600));
    let mut cr = RECT::default();
    let _ = unsafe { GetClientRect(pip, &mut cr) };
    let dst = RECT {
        left: 0,
        top: tab_h(),
        right: cr.right,
        bottom: cr.bottom,
    };
    util::log(&format!(
        "[thumb] PiP 客户区 {}x{}，缩略图目标区 y={}..{}",
        cr.right,
        cr.bottom,
        dst.top,
        dst.bottom
    ));

    let base = thumb::probe("baseline");
    let attached = thumb::attach(h, pip, dst);
    if attached.is_none() {
        util::log("[thumb] 注册失败，DWM 缩略图这条路在本机不可用");
        return;
    }
    sleep(Duration::from_millis(1800));
    let with = thumb::probe("with_thumb");
    drop(attached);
    sleep(Duration::from_millis(1200));
    let after = thumb::probe("after_unreg");

    let r = |x: Option<(usize, usize, f32, usize)>| x.map(|t| t.2).unwrap_or(-1.0);
    let (b, w2, a) = (r(base), r(with), r(after));
    let usable = w2 > b + 0.05 && a <= w2 - 0.05;
    util::log(&format!(
        "[thumb] 结论：基线非主色={:.1}% 注册后={:.1}% 注销后={:.1}% → 隐藏桌面窗口可被 DWM 合成={}",
        b * 100.0,
        w2 * 100.0,
        a * 100.0,
        usable
    ));
    sleep(Duration::from_millis(400));
    std::process::exit(0);
}
fn selftest_thread() {
    use std::sync::atomic::{AtomicUsize, Ordering as O};
    use std::thread::sleep;
    use std::time::Duration;

    // 自检必须有明确的成败计数与退出码：跑完不退出、只靠 grep 日志判断，
    // 等于没有可自动化的结论（Linux 侧同样的问题已经踩过一次）。
    static PASS: AtomicUsize = AtomicUsize::new(0);
    static FAIL: AtomicUsize = AtomicUsize::new(0);
    fn say(ok: bool, name: &str, detail: String) {
        if ok {
            PASS.fetch_add(1, O::Relaxed);
            println!("PASS {name}：{detail}");
        } else {
            FAIL.fetch_add(1, O::Relaxed);
            println!("FAIL {name}：{detail}");
        }
        util::log(&format!(
            "[selftest] {} {name}：{detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
    }

    let snap: Vec<(usize, usize, Sender<Action>)> =
        with_app(|a| {
            a.tasks
                .iter()
                .map(|t| (t.id, t.desk as usize, t.tx.clone()))
                .collect()
        })
        .unwrap_or_default();

    sleep(Duration::from_millis(2500));
    for (id, desk, tx) in snap.iter() {
        switch_task(*id);
        sleep(Duration::from_millis(1800));
        let Some((h, _)) = desktop::top_window(*desk as HDESK) else {
            say(false, &format!("任务{id} 窗口"), "桌面里找不到顶层窗口".into());
            continue;
        };
        say(
            true,
            &format!("任务{id} 目标窗口"),
            format!("0x{:x} title='{}'", h as usize, desktop::window_title(h)),
        );

        // 任务内窗口切换自检：列可视图窗口；若有两个（--extra-win 起的），切到第二个再确认抓帧跟着换
        let ws = desktop::window_list(*desk as HDESK);
        let titles: Vec<String> = ws.iter().map(|(_, t, _)| t.clone()).collect();
        util::log(&format!("[selftest] 任务{id} 可视图窗口 {} 个 {titles:?}", ws.len()));
        if ws.len() > 1 {
            let (th, ttitle, _) = ws[1].clone();
            with_app(|a| {
                if let Some(t) = a.tasks.iter().find(|t| t.id == *id) {
                    t.target.store(th, Ordering::Relaxed);
                }
            });
            sleep(Duration::from_millis(1500));
            let now = with_app(|a| {
                a.tasks
                    .iter()
                    .find(|t| t.id == *id)
                    .and_then(|t| t.shared.lock().ok().map(|g| g.title.clone()))
            })
            .flatten()
            .unwrap_or_default();
            say(
                now == ttitle,
                &format!("任务{id} 窗口切换"),
                format!("切到 0x{th:x} '{ttitle}' 后抓帧标题='{now}'"),
            );
        }
        let _ = tx.send(Action::Target(h as usize));
        let _ = tx.send(Action::Focus(h as usize));
        sleep(Duration::from_millis(400));
        let text = format!("task{id} ok");
        for ch in text.chars() {
            let vk = ch.to_ascii_uppercase() as u16;
            let _ = tx.send(Action::Key { vk, scan: 0, ext: false, up: false });
            let _ = tx.send(Action::Key { vk, scan: 0, ext: false, up: true });
            sleep(Duration::from_millis(50));
        }
        sleep(Duration::from_millis(900));

        // 鼠标自检：点进文本中段，再打一个字母，验证它插在中间（光标被点击挪走了）
        if let Some(eh) = desktop::children(h)
            .iter()
            .find(|(_, c, _)| c.contains("Edit") || c.contains("RICHEDIT"))
            .map(|(eh, _, _)| *eh)
        {
            let before = get_text(eh).unwrap_or_default();
            let mut pt = POINT { x: 40, y: 30 };
            let c2s = unsafe { ClientToScreen(eh as HWND, &mut pt) };
            // 探针：把"尺子"摆出来。跨桌面上 ClientToScreen 是否可信必须实测，
            // 不能假设 —— 这里同时打 Edit 的窗口矩形、客户区矩形、顶层窗口矩形。
            unsafe {
                let mut er = RECT::default();
                let mut ecr = RECT::default();
                let mut tr = RECT::default();
                GetWindowRect(eh as HWND, &mut er);
                GetClientRect(eh as HWND, &mut ecr);
                GetWindowRect(h, &mut tr);
                util::log(&format!(
                    "[selftest] 探针 Edit窗口=({},{},{},{}) Edit客户区={}x{} 顶层窗口=({},{},{},{}) ClientToScreen=(40,30)→({},{}) c2s={c2s}",
                    er.left, er.top, er.right, er.bottom,
                    ecr.width(), ecr.height(),
                    tr.left, tr.top, tr.right, tr.bottom,
                    pt.x, pt.y
                ));
            }
            // 点两次：隐藏桌面上的窗口可能还没"激活"，第一次点击会被拿来激活窗口
            // （WM_MOUSEACTIVATE），第二次才真正落成光标定位。
            for _ in 0..2 {
                let _ = tx.send(Action::Move(pt.x, pt.y));
                sleep(Duration::from_millis(120));
                let _ = tx.send(Action::Button { right: false, down: true });
                sleep(Duration::from_millis(80));
                let _ = tx.send(Action::Button { right: false, down: false });
                sleep(Duration::from_millis(350));
            }
            let _ = tx.send(Action::Key { vk: 'Z' as u16, scan: 0, ext: false, up: false });
            sleep(Duration::from_millis(600));
            let after = get_text(eh).unwrap_or_default();
            let mid = after.contains('z') && !after.ends_with('z') && after.len() == before.len() + 1;
            say(
                mid,
                &format!("任务{id} 鼠标点击"),
                format!("c2s={c2s} '{before}' → '{after}'"),
            );
        }
    }

    // 串台校验：每个任务的文本里只能有自己的那串
    for (id, desk, _) in snap.iter() {
        let Some((h, _)) = desktop::top_window(*desk as HDESK) else { continue };
        let Some(eh) = desktop::children(h)
            .iter()
            .find(|(_, c, _)| c.contains("Edit") || c.contains("RICHEDIT"))
            .map(|(eh, _, _)| *eh)
        else {
            continue;
        };
        let t = get_text(eh).unwrap_or_default();
        let expected = format!("task{id}");
        // 鼠标自检会插进一个 'z'，去掉它再比对开头
        let base = t.replacen('z', "", 1);
        let others: Vec<usize> = snap.iter().map(|(o, _, _)| *o).filter(|o| *o != *id).collect();
        let cross = others.iter().any(|o| t.contains(&format!("task{o}")));
        say(
            base.starts_with(&expected) && !cross,
            &format!("任务{id} 文本与串台"),
            format!("文本='{t}' 期望前缀'{expected}' 串台={cross}"),
        );
    }

    switch_task(0);
    frame::dump_bmp("selftest");
    let p = PASS.load(O::Relaxed);
    let f = FAIL.load(O::Relaxed);
    println!("---- selftest 结束：通过 {p} 项，失败 {f} 项 ----");
    util::log(&format!("[selftest] 结束：通过 {p}，失败 {f}"));
    // 自检是批处理入口，必须自己退出；留在消息循环里等外部 timeout 杀，
    // 拿到的退出码永远是超时码，脚本判不出真假。
    std::process::exit(if f == 0 { 0 } else { 1 });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // ---- 探针：谁在最小化/显示/激活这个窗口，必须先看清再改（只记日志，不改行为）----
    match msg {
        WM_SYSCOMMAND => {
            if w & 0xFFF0 == 0xF020 {
                util::log("[probe] 收到系统命令：最小化（SC_MINIMIZE）");
            }
        }
        WM_ACTIVATE => {
            util::log(&format!(
                "[probe] WM_ACTIVATE {} fg=0x{:x}",
                if w == 0 { "取消激活" } else { "被激活" },
                GetForegroundWindow() as usize
            ));
        }
        WM_SHOWWINDOW => {
            util::log(&format!(
                "[probe] WM_SHOWWINDOW show={} reason=0x{l:x}",
                w
            ));
        }
        WM_WINDOWPOSCHANGED => {
            let wps = &*(l as *const WINDOWPOS);
            if wps.flags & (SWP_HIDEWINDOW | SWP_SHOWWINDOW) != 0 {
                util::log(&format!(
                    "[probe] WM_WINDOWPOSCHANGED flags=0x{:x} ({} {}) pos=({},{}) {}x{}",
                    wps.flags,
                    if wps.flags & SWP_SHOWWINDOW != 0 { "SHOW" } else { "-" },
                    if wps.flags & SWP_HIDEWINDOW != 0 { "HIDE" } else { "-" },
                    wps.x,
                    wps.y,
                    wps.cx,
                    wps.cy
                ));
            }
        }
        WM_SIZE => {
            if w == 1 {
                util::log("[probe] WM_SIZE=SIZE_MINIMIZED（窗口被最小化）");
            }
        }
        _ => {}
    }

    match msg {
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_PRINT => {
            // PrintWindow(flag=0) 走这条：wParam 就是要画进去的 HDC。
            // 必须自己处理 —— DefWindowProc 对 WM_PRINT 只画背景/边框，不调 WM_PRINTCLIENT。
            paint_into(hwnd, w as HDC);
            0
        }
        WM_PRINTCLIENT => {
            // 外部要求"把你画到我的 DC 里"：截图工具、Alt-Tab/任务栏预览、PrintWindow 都走这里。
            // 不实现的话这些地方看到的是一块空白。
            paint_into(hwnd, w as HDC);
            0
        }
        WM_ERASEBKGND => 1,
        WM_OVERLAY => {
            // 抓帧线程只投消息，真正的 Win32 调用在这里（UI 线程）做
            sync_overlay(hwnd);
            0
        }
        frame::WM_FRAME => {
            // 只处理活动任务的帧；目标窗口变了就把注入目标同步过去
            let id = w;
            let active_id = with_app(|a| a.tasks.get(a.active).map(|t| t.id)).flatten();
            if Some(id) != active_id {
                return 0;
            }
            let h = frame::active()
                .and_then(|s| s.lock().ok().map(|g| g.hwnd))
                .unwrap_or(0);
            if h != 0 && h as isize != LAST_TARGET.swap(h as isize, Ordering::Relaxed) {
                send(Action::Target(h));
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_SETCURSOR => {
            // 以前这里无条件 `SetCursor(NULL)`，等于客户区处处隐藏系统光标 ——
            // 可"我们自己没画光标的地方"（标签栏、边框、画面外的留边）就变成什么都看不见，
            // 用户的原话是"有些内置光标走不到的地方系统光标依旧隐身，就很难使用"。
            // 现在只有落在**画面矩形**里才隐藏（那里有自绘的皮肤光标），其余地方交回系统箭头。
            let (sx, sy) = get_xy(l);
            let mut pt = POINT { x: sx, y: sy };
            unsafe { ScreenToClient(hwnd, &mut pt) };
            let over_canvas = {
                let mut rc = RECT::default();
                unsafe { GetClientRect(hwnd, &mut rc) };
                let mut hit = false;
                if let Some(sp) = frame::active() {
                    if let Ok(s) = sp.lock() {
                        if !s.views.is_empty() {
                            // 多窗口：任一窗口的投影矩形里都算"画面"
                            hit = s.views.iter().any(|v| {
                                pt.x >= v.dest.left
                                    && pt.x < v.dest.right
                                    && pt.y >= v.dest.top
                                    && pt.y < v.dest.bottom
                            });
                        } else if s.w > 0 && s.h > 0 {
                            let dst =
                                thumb::dst_rect(rc.width(), rc.height(), s.w as i32, s.h as i32);
                            hit = pt.x >= dst.left
                                && pt.x < dst.right
                                && pt.y >= dst.top
                                && pt.y < dst.bottom;
                        }
                    }
                }
                hit
            };
            if over_canvas {
                unsafe { SetCursor(std::ptr::null_mut()) };
                1
            } else {
                unsafe {
                    SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_ARROW as *const u16))
                };
                0
            }
        }
        WM_LBUTTONDOWN => {
            let (x, y) = get_xy(l);
            if taskbar_click(hwnd, x, y) {
                return 0;
            }
            SetCapture(hwnd);
            if let Some((dx, dy)) = map_pointer(hwnd, x, y) {
                send(Action::Move(dx, dy));
                send(Action::Button { right: false, down: true });
            }
            0
        }
        WM_RBUTTONDOWN => {
            SetCapture(hwnd);
            let (x, y) = get_xy(l);
            if let Some((dx, dy)) = map_pointer(hwnd, x, y) {
                send(Action::Move(dx, dy));
                send(Action::Button { right: true, down: true });
            }
            0
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            ReleaseCapture();
            send(Action::Button { right: msg == WM_RBUTTONUP, down: false });
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = get_xy(l);
            let mut crc = RECT::default();
            unsafe { GetClientRect(hwnd, &mut crc) };
            if y >= crc.height() - tab_h() {
                return 0; // 任务栏上不注入鼠标
            }
            if let Some((dx, dy)) = map_pointer(hwnd, x, y) {
                send(Action::Move(dx, dy));
            }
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
                    let target = frame::active()
                        .and_then(|s| s.lock().ok().map(|g| g.hwnd))
                        .unwrap_or(0);
                    send(Action::Focus(target));
                    return 0;
                }
                if vk == VK_F7 {
                    // 任务内窗口轮换：一个应用常常开好几个窗口，不能只认最上层
                    let ctx = with_app(|a| a.tasks.get(a.active).map(|t| (t.id, t.desk, t.target.clone()))).flatten();
                    match ctx {
                        Some((id, desk, target)) => {
                            let ws = desktop::window_list(desk);
                            if ws.is_empty() {
                                util::log(&format!("[task{id}] 按了 F7，但这块桌面上没有可选窗口"));
                            } else {
                                let cur = target.load(Ordering::Relaxed);
                                let idx = match ws.iter().position(|(h, _, _)| *h == cur) {
                                    Some(i) => (i + 1) % ws.len(),
                                    None => 0,
                                };
                                let (h, title, _) = &ws[idx];
                                target.store(*h, Ordering::Relaxed);
                                util::log(&format!(
                                    "[task{id}] 切换窗口 {}/{} hwnd=0x{h:x} 标题='{title}'",
                                    idx + 1,
                                    ws.len()
                                ));
                            }
                        }
                        None => util::log("[main] F7：还没有活动任务"),
                    }
                    return 0;
                }
                if vk == VK_F1 && unsafe { GetKeyState(VK_CONTROL as i32) } < 0 {
                    new_task();
                    return 0;
                }
                if (VK_F1..=VK_F6).contains(&vk) {
                    switch_task((vk - VK_F1) as usize);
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
                let target = frame::active()
                    .and_then(|s| s.lock().ok().map(|g| g.hwnd))
                    .unwrap_or(0);
                if target != 0 {
                    unsafe { PostMessageW(target as HWND, WM_CHAR, w, l) };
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

/// 客户端坐标 → Agent 桌面坐标（扣掉标签栏与 letterbox 黑边、按缩放反算），并记录虚拟光标位置。
///
/// 坐标空间只有一套：**完整客户区**（含标签栏高度）。
/// `dst_rect` 吃的是完整客户区高度，内部自己减 tab_h()；绘制侧 `update_overlay` 也是这么调的。
/// 这里曾经先把 cy 减掉 tab_h() 再和 dst.top 比，等于减了两次 ——
/// 250% 缩放下垂直偏 75 物理像素，正是"点击错位"的主要来源。
pub(crate) fn map_pointer(hwnd: HWND, cx: i32, cy: i32) -> Option<(i32, i32)> {
    let sp = match frame::active() {
        Some(s) => s,
        None => {
            util::log("[map] 拿不到活动任务的共享帧（还没有帧/没有活动任务）");
            return None;
        }
    };
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) };
    let (mut cw, mut ch_full) = (rc.width(), rc.height());
    // 首选"帧自己的几何"：`s.cw/s.ch` 是**抓这一帧时**记录的客户区尺寸，和画面像素严格同源。
    // 运行时 GetClientRect 可能已经变了（窗口刚被 resize / 已最小化成 0x0），两者一旦不一致，
    // 点下去就是错的。所以只要帧里有有效值，就以帧为准，实时值只做交叉校验。
    if let Some(sp) = frame::active() {
        if let Ok(s) = sp.lock() {
            if s.cw > 0 && s.ch > 0 {
                if s.cw != cw || s.ch != ch_full {
                    util::log(&format!(
                        "[map] 用帧几何 {}x{}（实时 {cw}x{ch_full}，可能已 resize 或最小化）",
                        s.cw, s.ch
                    ));
                }
                cw = s.cw;
                ch_full = s.ch;
            }
        }
    }
    let mut ch_area = (ch_full - tab_h()).max(1);
    if cw <= 0 || ch_full <= 0 {
        // PiP 最小化时 GetClientRect 返回 0x0 —— 这里必须退回抓帧时缓存的尺寸，
        // 否则"最小化就点不了"。缓存也没有才真的无解。
        let (cw_c, ch_c) = crate::capture::client_size(hwnd);
        util::log(&format!(
            "[map] 实时客户区 {cw}x{ch_full} 无效 → 用缓存 {cw_c}x{ch_c}"
        ));
        cw = cw_c;
        ch_full = ch_c;
        ch_area = (ch_full - tab_h()).max(1);
    }
    if cw <= 0 || ch_full <= 0 {
        util::log("[map] 实时与缓存客户区都无效，无法反算（PiP 是否已创建？）");
        return None;
    }
    // 底部任务栏那一带不是画面（现在是"底部扣"，画面从 y=0 开始），直接拒掉
    if cy >= ch_area {
        util::log(&format!("[map] y={cy} 落在底部任务栏带（画面高 {ch_area}）"));
        return None;
    }
    {
        // 多窗口：先按 dest 找"哪一扇窗被点到"，再在这扇窗自己内部做分数映射。
        // `views` 是 Z 序（最上面的在前），从前往后第一个命中的就是最上面那扇 ——
        // 和真实桌面"点哪儿就点到最上面那层"完全一致。
        //
        // 锁内只做纯计算（不跨进程调用、不拿 APP 锁），否则抓帧线程会被卡住。
        let pick: Option<(usize, POINT, bool)> = {
            let Ok(mut s) = sp.lock() else { return None };
            if s.w == 0 || s.h == 0 {
                return None;
            }
            let mut hit: Option<(usize, POINT, bool)> = None;
            if !s.views.is_empty() {
                for v in s.views.iter() {
                    if cx >= v.dest.left
                        && cx < v.dest.right
                        && cy >= v.dest.top
                        && cy < v.dest.bottom
                    {
                        let fx = (cx - v.dest.left) as f64 / v.dest.width().max(1) as f64;
                        let fy = (cy - v.dest.top) as f64 / v.dest.height().max(1) as f64;
                        let dx = v.rect.left + (fx * v.rect.width() as f64) as i32;
                        let dy = v.rect.top + (fy * v.rect.height() as f64) as i32;
                        hit = Some((v.hwnd, POINT { x: dx, y: dy }, s.hwnd != v.hwnd));
                        break;
                    }
                }
            } else {
                // 兼容：还没有视图列表时按单矩形（一个窗口）
                let dst = thumb::dst_rect(cw, ch_full, s.w as i32, s.h as i32);
                if cx >= dst.left && cx < dst.right && cy >= dst.top && cy < dst.bottom {
                    let fx = (cx - dst.left) as f64 / dst.width() as f64;
                    let fy = (cy - dst.top) as f64 / dst.height() as f64;
                    let dx = s.rect.left + (fx * s.w as f64) as i32;
                    let dy = s.rect.top + (fy * s.h as f64) as i32;
                    hit = Some((s.hwnd, POINT { x: dx, y: dy }, false));
                }
            }
            if let Some((h, p, sw)) = hit {
                s.cursor = p;
                if sw {
                    s.hwnd = h;
                }
                Some((h, p, sw))
            } else if cy < ch_area && !s.views.is_empty() {
                // 留边（letterbox 黑边）：画面只占 dest=(66,0 1949x1258)，客户区是 2080x1368，
                // 点左右留白/画面外沿原本直接"不命中"——用户体感就是"点了没反应"。
                // 这里把点**贴合到最近的视图边缘**再算，让"点在画面外侧一点点"仍然生效。
                // 注意任务栏带（cy >= ch_area）不贴合：那块是保留区，不能当成点击画面。
                let mut best: Option<(usize, i32)> = None;
                for (i, v) in s.views.iter().enumerate() {
                    let dx = (cx.clamp(v.dest.left, (v.dest.right - 1).max(v.dest.left)) - cx).abs();
                    let dy = (cy.clamp(v.dest.top, (v.dest.bottom - 1).max(v.dest.top)) - cy).abs();
                    let d = dx + dy;
                    if best.map_or(true, |(_, bd)| d < bd) {
                        best = Some((i, d));
                    }
                }
                let picked = best.map(|(i, _)| s.views[i].clone());
                if let Some(v) = picked {
                    let px = cx.clamp(v.dest.left, (v.dest.right - 1).max(v.dest.left));
                    let py = cy.clamp(v.dest.top, (v.dest.bottom - 1).max(v.dest.top));
                    let fx = (px - v.dest.left) as f64 / v.dest.width().max(1) as f64;
                    let fy = (py - v.dest.top) as f64 / v.dest.height().max(1) as f64;
                    let dx = v.rect.left + (fx * v.rect.width() as f64) as i32;
                    let dy = v.rect.top + (fy * v.rect.height() as f64) as i32;
                    util::log(&format!(
                        "[map] ({cx},{cy}) 在留边 → 贴合到 ({px},{py}) 再算 = 目标({dx},{dy})"
                    ));
                    s.cursor = POINT { x: dx, y: dy };
                    if s.hwnd != v.hwnd {
                        s.hwnd = v.hwnd;
                    }
                    Some((v.hwnd, POINT { x: dx, y: dy }, true))
                } else {
                    None
                }
            } else {
                // 关键诊断：点不中时把几何原样打出来，否则"最小化点不了"只能靠猜
                util::log(&format!(
                    "[map] ({cx},{cy}) 不命中：客户区 {cw}x{ch_full} 画面高 {ch_area} 视图={} {:?}",
                    s.views.len(),
                    s.views
                        .iter()
                        .map(|v| format!(
                            "hwnd=0x{:x} dest=({},{} {}x{})",
                            v.hwnd,
                            v.dest.left,
                            v.dest.top,
                            v.dest.width(),
                            v.dest.height()
                        ))
                        .collect::<Vec<_>>()
                ));
                None
            }
        };
        let Some((th, p, switched)) = pick else {
            return None;
        };
        if switched {
            // 点中的不是当前焦点那扇窗：把这个任务的焦点窗口换过去，
            // 键盘/字符注入才会跟着走（否则打字还是会打进最上层那扇）。
            with_app(|a| {
                if let Some(t) = a.tasks.get(a.active) {
                    t.target.store(th, Ordering::Relaxed);
                }
            });
            LAST_TARGET.store(th as isize, Ordering::Relaxed);
            send(Action::Target(th));
            util::log(&format!(
                "[input] 焦点窗口切到 hwnd=0x{th:x}「{}」",
                desktop::window_title(th as HWND)
            ));
        }
        // 立刻刷新覆盖层：跟着鼠标事件走（125Hz），不再等抓帧循环的 250ms
        request_overlay(hwnd);
        return Some((p.x, p.y));
    }
}

/// 缩略图模式下 GDI 画不到合成层上，所以光标单独开一个分层小窗。
///
/// 两版教训：
///   1. 早先是 `HWND_TOPMOST` 的独立弹窗 → 在任何程序上面都露脸，叠几个窗口还能看到那个点；
///   2. 改成 `WS_CHILD` 分层子窗 → `CreateWindowEx` 直接 `err=87`，这套参数组合不被接受。
/// 现在：**owned popup**（owner = PiP）+ 不用 TOPMOST。owned 窗口天然待在 owner 那一层，
/// PiP 在后面它也就在后面，而且不会盖到别的程序上；坐标按客户区换算成屏幕坐标。
static OVERLAY: AtomicIsize = AtomicIsize::new(0);

/// 覆盖层尺寸（光标图标的基准像素，实际会按画面缩放比缩小）
const OVL_PX: i32 = 32;

/// 基准像素；`AGENTDESK_OVL_PX` 可临时放大（自检/截图时看清皮肤细节）。
fn ovl_px() -> i32 {
    static V: OnceLock<i32> = OnceLock::new();
    *V.get_or_init(|| match std::env::var("AGENTDESK_OVL_PX").ok().and_then(|s| s.parse::<i32>().ok()) {
        Some(n) if (8..=128).contains(&n) => {
            util::log(&format!("[overlay] AGENTDESK_OVL_PX={n}（覆盖默认 {OVL_PX}，仅用于自检）"));
            n
        }
        Some(n) => {
            util::log(&format!("[overlay] AGENTDESK_OVL_PX={n} 越界（8..128），忽略"));
            OVL_PX
        }
        None => OVL_PX,
    })
}

fn ensure_overlay(pip: HWND) -> HWND {
    let h = OVERLAY.load(Ordering::SeqCst);
    if h != 0 {
        return h as HWND;
    }
    let cls = wide("Static");
    let ex = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
    let ov = unsafe {
        CreateWindowExW(
            ex,
            cls.as_ptr(),
            std::ptr::null(),
            WS_POPUP,
            0,
            0,
            OVL_PX,
            OVL_PX,
            pip, // owner：不再置顶，跟着 PiP 的层级走
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ov.is_null() {
        util::log(&format!("[overlay] 建分层窗口失败 err={}", unsafe { GetLastError() }));
        return std::ptr::null_mut();
    }
    OVERLAY.store(ov as isize, Ordering::SeqCst);
    util::log(&format!(
        "[overlay] 光标覆盖层就绪（owned popup {OVL_PX}x{OVL_PX}，按系统图标 alpha 合成，不置顶）"
    ));
    ov
}

/// 标准 IDC_* → 皮肤。窗口类上挂哪支光标，就用对应皮肤，这样"可拖拽边界/禁止/链接"这些都能对得上。
fn skin_from_idc(h: usize) -> Option<cursor::Skin> {
    Some(match h {
        x if x == IDC_ARROW => cursor::Skin::Arrow,
        x if x == IDC_IBEAM => cursor::Skin::IBeam,
        x if x == IDC_WAIT => cursor::Skin::Busy,
        x if x == IDC_APPSTARTING => cursor::Skin::Working,
        x if x == IDC_CROSS => cursor::Skin::Cross,
        x if x == IDC_UPARROW => cursor::Skin::Up,
        x if x == IDC_SIZEALL => cursor::Skin::Move,
        x if x == IDC_SIZENS => cursor::Skin::Vert,
        x if x == IDC_SIZEWE => cursor::Skin::Horiz,
        x if x == IDC_SIZENWSE => cursor::Skin::Diag1,
        x if x == IDC_SIZENESW => cursor::Skin::Diag2,
        x if x == IDC_HAND => cursor::Skin::Link,
        x if x == IDC_HELP => cursor::Skin::Help,
        x if x == IDC_NO => cursor::Skin::No,
        _ => return None,
    })
}

/// 指针下面该显示哪支皮肤：先按子控件类名（Edit/RichEdit → I 型），
/// 再看类光标 ID 映射到对应皮肤，最后兜底箭头。
/// `AGENTDESK_SKIN=<名字>` 可强制指定（自检/截图用），合法名字见 `cursor::Skin::from_name`。
fn resolve_skin(top: HWND, cx: i32, cy: i32) -> cursor::Skin {
    static FORCED: OnceLock<Option<cursor::Skin>> = OnceLock::new();
    if let Some(s) = FORCED.get_or_init(|| match std::env::var("AGENTDESK_SKIN") {
        Ok(v) => match cursor::Skin::from_name(&v) {
            Some(s) => {
                util::log(&format!("[overlay] AGENTDESK_SKIN={v} → 强制皮肤 {}", s.name()));
                Some(s)
            }
            None => {
                util::log(&format!("[overlay] AGENTDESK_SKIN={v} 不认识，忽略（用自动判定）"));
                None
            }
        },
        Err(_) => None,
    }) {
        return *s;
    }
    unsafe {
        if !top.is_null() {
            let mut hit = top;
            // 指针落在子控件上时，用子控件的类判（记事本正文是 Edit，工具栏/边框不是）
            let child = ChildWindowFromPointEx(top, POINT { x: cx, y: cy }, 0x1 | 0x2); // SKIPINVISIBLE|SKIPDISABLED
            if !child.is_null() {
                hit = child;
            }
            let mut buf = [0u16; 128];
            let n = GetClassNameW(hit, buf.as_mut_ptr(), buf.len() as i32);
            if n > 0 {
                let cls = String::from_utf16_lossy(&buf[..n as usize]).to_ascii_lowercase();
                if cls.contains("edit") || cls.contains("richedit") {
                    return cursor::Skin::IBeam;
                }
                if cls.contains("scrollbar") {
                    return cursor::Skin::Arrow; // 滚动条内部由自己的 WM_SETCURSOR 处理，这里先给箭头
                }
            }
            let h = GetClassLongPtrW(hit, GCLP_HCURSOR) as usize;
            if h != 0 {
                if let Some(s) = skin_from_idc(h) {
                    return s;
                }
            }
        }
    }
    cursor::Skin::Arrow
}

/// 系统 DPI 缩放比（96 = 100%）。本机 250% 下 =2.4：app 看到的"逻辑像素"比屏幕物理像素大一倍多，
/// 所以给 SetWindowPos 的尺寸要乘回这个比例，否则光标会被系统再缩一次，只剩几个物理像素。
pub(crate) fn dpi_scale() -> f64 {
    static V: OnceLock<f64> = OnceLock::new();
    *V.get_or_init(|| {
        let s = unsafe { GetDpiForSystem() };
        if s == 0 {
            util::log("[overlay] GetDpiForSystem 失败，按 96(100%) 处理");
            return 1.0;
        }
        let f = s as f64 / 96.0;
        util::log(&format!("[overlay] 系统 DPI={s}（缩放 {f:.2}x）"));
        f.max(1.0)
    })
}

/// 当前皮肤是不是动画（link/busy/help/working）：动画线程只看这个开关，没动画就空转 0 CPU。
static OVERLAY_ANIM: AtomicUsize = AtomicUsize::new(0);

/// 皮肤切换时刻（毫秒，相对进程启动），动画按"换皮肤后过了多久"取帧。
static SKIN_SWITCH_MS: AtomicU64 = AtomicU64::new(0);
static SKIN_CURRENT: AtomicUsize = AtomicUsize::new(usize::MAX);

fn now_ms() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let s = START.get_or_init(std::time::Instant::now);
    s.elapsed().as_millis() as u64
}

/// 换皮肤就重置动画计时（否则从链接光标切回箭头会"停在动画中途的某一帧"）。
fn skin_elapsed_ms(skin: cursor::Skin) -> u64 {
    let cur = skin as usize;
    if SKIN_CURRENT.swap(cur, Ordering::Relaxed) != cur {
        SKIN_SWITCH_MS.store(now_ms(), Ordering::Relaxed);
        OVERLAY_ANIM.store(0, Ordering::Relaxed);
    }
    now_ms().saturating_sub(SKIN_SWITCH_MS.load(Ordering::Relaxed))
}

/// 动画推进线程：只有当前皮肤是动画时才每 40ms 通知 UI 线程重画，别的一律不干活。
fn start_anim_tick(pip: HWND) {
    let addr = pip as usize;
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(40));
        if OVERLAY_ANIM.load(Ordering::Relaxed) == 1 {
            let hwnd = addr as HWND;
            if !hwnd.is_null() {
                request_overlay(hwnd);
            }
        }
    });
}


///
/// 像素来源是 `cursor.rs` 直接解出来的 .cur（真实 32bpp alpha，玻璃质感不缺层次）；
/// 解不出来才退回矢量箭头。之前那条 `DrawIconEx` 黑底/白底反推 alpha 的路子已废弃：
/// 本机实测 `DrawIconEx` 对 cursor 句柄返回 1 却一个像素都不画，所以像素必须自己解。
fn paint_overlay(ov: HWND, skin: cursor::Skin, size: i32) {
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return;
        }
        let memdc = CreateCompatibleDC(screen);
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = size;
        bmi.bmiHeader.biHeight = -size;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = 0; // BI_RGB
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(screen, &bmi, 0, &mut bits, std::ptr::null_mut(), 0);
        if dib.is_null() || bits.is_null() {
            util::log(&format!("[overlay] CreateDIBSection 失败 err={}", GetLastError()));
            DeleteDC(memdc);
            ReleaseDC(std::ptr::null_mut(), screen);
            return;
        }
        let old = SelectObject(memdc, dib as HANDLE);
        let n = (size * size * 4) as usize;
        let buf = std::slice::from_raw_parts_mut(bits as *mut u8, n);
        let elapsed = skin_elapsed_ms(skin);
        let mut mode = "皮肤";
        match cursor::art(skin) {
            Some(art) => {
                cursor::render_into(art.frame_at(elapsed), size, buf);
                if art.is_anim() {
                    // 动画皮肤（link/busy/help/working）要让动画线程继续推进
                    OVERLAY_ANIM.store(1, Ordering::Relaxed);
                    // 帧号变化才打日志：既证明动画真的在翻，也不会刷屏
                    static LAST_FRAME: AtomicUsize = AtomicUsize::new(usize::MAX);
                    static FRAME_LOGS: AtomicUsize = AtomicUsize::new(0);
                    let idx = art.index_at(elapsed);
                    if LAST_FRAME.swap(idx, Ordering::Relaxed) != idx
                        && FRAME_LOGS.fetch_add(1, Ordering::Relaxed) < 40
                    {
                        util::log(&format!("[overlay] 动画 {} 切到第 {idx} 帧（t={elapsed}ms）", skin.name()));
                    }
                }
            }
            None => {
                mode = "矢量兜底（皮肤解析失败）";
                draw_arrow(buf, size);
            }
        }
        static MODE_LOGGED: AtomicUsize = AtomicUsize::new(0);
        static LAST_SKIN: AtomicUsize = AtomicUsize::new(usize::MAX);
        let cur = skin as usize;
        if LAST_SKIN.swap(cur, Ordering::Relaxed) != cur || MODE_LOGGED.fetch_add(1, Ordering::Relaxed) == 0 {
            util::log(&format!(
                "[overlay] 光标绘制来源 = {mode} {}（{}px{}）",
                skin.name(),
                size,
                if OVERLAY_ANIM.load(Ordering::Relaxed) == 1 { "，动画中" } else { "" }
            ));
        }
        let pt_dst = POINT { x: 0, y: 0 };
        let sz = SIZE { cx: size, cy: size };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA,
        };
        // 目标位置由 SetWindowPos 控制，这里只提交像素
        let ok = UpdateLayeredWindow(
            ov,
            std::ptr::null_mut(),
            &pt_dst,
            &sz,
            memdc,
            &pt_src,
            0,
            &blend,
            ULW_ALPHA,
        );
        if ok == 0 {
            static WARN2: AtomicUsize = AtomicUsize::new(0);
            if WARN2.fetch_add(1, Ordering::Relaxed) < 3 {
                util::log(&format!("[overlay] UpdateLayeredWindow 失败 err={}", GetLastError()));
            }
        }
        SelectObject(memdc, old);
        DeleteObject(dib as HANDLE);
        DeleteDC(memdc);
        ReleaseDC(std::ptr::null_mut(), screen);
    }
}

/// 不依赖重绘：抓帧线程（缩略图模式）也会定时调它，保证光标不用等 WM_PAINT 才动
pub(crate) fn sync_overlay(pip: HWND) {
    // 覆盖层窗口属于**创建它的线程**。抓帧线程直接 SetWindowPos 会让系统给 UI 线程发 WM_WINDOWPOSCHANGING，
    // 而 UI 线程此时可能正拿着帧锁等这个调用 —— 两边互等就整程序假死（实测踩到）。
    // 所以：非 UI 线程一律只投一条消息，真正的 Win32 调用交给 UI 线程。
    let is_ui = MAIN_TID.load(Ordering::Relaxed) == unsafe { GetCurrentThreadId() } as usize;
    if !is_ui {
        request_overlay(pip);
        return;
    }
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(pip, &mut rc) };
    update_overlay(pip, rc.width(), rc.height());
}

/// 请求 UI 线程刷新一次光标覆盖层（线程安全，只投消息）
pub(crate) fn request_overlay(pip: HWND) {
    if pip.is_null() {
        return;
    }
    unsafe {
        PostMessageW(pip, WM_OVERLAY, 0, 0);
    }
}

/// 经典箭头（系统默认光标形状）的矢量兜底：白填充 + 黑描边，写进 32bpp 预乘缓冲。
/// 只在皮肤解析不出来时用。
fn draw_arrow(buf: &mut [u8], size: i32) {
    // 归一化多边形：箭头轮廓（原点在左上，尖端朝左上，和系统光标热点一致）
    const P: [(f32, f32); 7] = [
        (0.00, 0.00),
        (0.00, 0.78),
        (0.20, 0.58),
        (0.33, 0.88),
        (0.46, 0.82),
        (0.33, 0.53),
        (0.58, 0.53),
    ];
    let inside = |x: f32, y: f32| -> bool {
        let mut c = false;
        let n = P.len();
        let mut j = n - 1;
        for i in 0..n {
            let (xi, yi) = P[i];
            let (xj, yj) = P[j];
            if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
                c = !c;
            }
            j = i;
        }
        c
    };
    let s = size as f32;
    let mut mask = vec![false; (size * size) as usize];
    for py in 0..size {
        for px in 0..size {
            let x = (px as f32 + 0.5) / s;
            let y = (py as f32 + 0.5) / s;
            mask[(py * size + px) as usize] = inside(x, y);
        }
    }
    for py in 0..size {
        for px in 0..size {
            let i = (py * size + px) as usize;
            if !mask[i] {
                continue;
            }
            // 描边：紧邻"外部"的像素涂黑，其余留白 —— 1px 黑边让箭头在浅色背景上也看得清
            let mut edge = false;
            'outer: for dy in -1..=1 {
                for dx in -1..=1 {
                    let (nx, ny) = (px + dx, py + dy);
                    if nx < 0 || ny < 0 || nx >= size || ny >= size {
                        edge = true;
                        break 'outer;
                    }
                    if !mask[(ny * size + nx) as usize] {
                        edge = true;
                        break 'outer;
                    }
                }
            }
            let c = if edge { 0u8 } else { 255u8 };
            let o = i * 4;
            buf[o] = c; // B（预乘：alpha=255 时就是原色）
            buf[o + 1] = c;
            buf[o + 2] = c;
            buf[o + 3] = 255;
        }
    }
}

fn update_overlay(pip: HWND, cw: i32, ch: i32) {
    let Some(sp) = frame::active() else {
        return;
    };    // 只在锁内拷快照：后面全是 SetWindowPos 这类可能给别的线程发消息的调用，
    // 拿着帧锁做这些会把抓帧线程/UI 线程卡成互等。
    let (w, h, cursor, rect, top, hitv) = {
        let Ok(s) = sp.lock() else { return };
        if s.w == 0 || s.h == 0 {
            return;
        }
        // 光标落在哪扇窗里，就按那扇窗的 dest 缩放 —— 多窗口堆叠后
        // 每扇窗的缩放系数/偏移都不一样，不能再用一个全局矩形。
        let hv = s
            .views
            .iter()
            .find(|v| {
                s.cursor.x >= v.rect.left
                    && s.cursor.x < v.rect.right
                    && s.cursor.y >= v.rect.top
                    && s.cursor.y < v.rect.bottom
            })
            .cloned();
        let (w, h, rect) = match &hv {
            Some(v) => (v.rect.width(), v.rect.height(), v.rect),
            None => (s.w as i32, s.h as i32, s.rect),
        };
        (w, h, s.cursor, rect, s.hwnd as HWND, hv)
    };
    let ov = ensure_overlay(pip);
    if ov.is_null() {
        return;
    }
    // PiP 被最小化时，覆盖层是 owned popup —— 不主动隐藏的话，它会被 SWP_SHOWWINDOW
    // 强行拉起来，变成一个飘在别人窗口上的小光标（用户已经明确否过一次"置顶光标"）。
    unsafe {
        if IsIconic(pip) != 0 || IsWindowVisible(pip) == 0 {
            ShowWindow(ov, SW_HIDE);
            return;
        }
    }
    let dst = match &hitv {
        Some(v) => v.dest,
        None => thumb::dst_rect(cw, ch, w as i32, h as i32),
    };
    let fx = (cursor.x - rect.left) as f64 / w as f64;
    let fy = (cursor.y - rect.top) as f64 / h as f64;
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n < 5 {
        util::log(&format!(
            "[overlay] 第{n}次同步 cursor=({},{}) rect=({},{}) {}x{} dst=({},{}) {}x{} f=({fx:.3},{fy:.3})",
            cursor.x, cursor.y, rect.left, rect.top, w, h,
            dst.left, dst.top, dst.width(), dst.height()
        ));
    }
    if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
        if n < 5 {
            util::log(&format!("[overlay] 第{n}次同步：光标在窗口外，隐藏"));
        }
        unsafe { ShowWindow(ov, SW_HIDE) };
        return;
    }
    // 画面是等比缩放到 dst 里的，光标图标也要按同一个比例缩。
    // 基准是"32px 的 .cur（96dpi 设计尺寸）"× DPI 比例：250% 屏上系统光标本来就是 80 物理像素，
    // 不乘 DPI 会画成 1/2.5 大小。最后再给个物理下限，太小就失去"看得见"的意义。
    let scale = dst.width() as f64 / w as f64;
    let cap = ovl_px();
    let dpi = dpi_scale();
    const MIN_CURSOR_PHYS: f64 = 14.0;
    let size = ((cap as f64 * dpi * scale).max(MIN_CURSOR_PHYS)).round() as i32;
    let size = size.clamp(8, 128);
    let px = dst.left + (fx * dst.width() as f64) as i32;
    let py = dst.top + (fy * dst.height() as f64) as i32;
    let cx = cursor.x - rect.left;
    let cy = cursor.y - rect.top;
    // 皮肤按"指针下面是什么控件"选：Edit → I 型，类光标是 hand/size 等 → 对应皮肤，否则箭头
    let skin = resolve_skin(top, cx, cy);
    paint_overlay(ov, skin, size);
    // 图标左上角要按热点往左上退，尖端才落在真实坐标上
    let (hot_x, hot_y) = match cursor::art(skin) {
        Some(a) => cursor::scaled_hot(a.first(), size),
        None => ((size as f64 * 0.06) as i32, (size as f64 * 0.06) as i32),
    };
    unsafe {
        // owned popup：位置要换算成屏幕坐标；SWP_NOZORDER —— 不抬 z 序，只跟着 owner 的层级走
        let mut origin = POINT { x: 0, y: 0 };
        ClientToScreen(pip, &mut origin);
        SetWindowPos(
            ov,
            std::ptr::null_mut(),
            origin.x + px - hot_x,
            origin.y + py - hot_y,
            size,
            size,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOZORDER,
        );
    }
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
        paint_into(hwnd, hdc);
        EndPaint(hwnd, &ps);
    }
}

/// 真正的绘制体：`WM_PAINT`（自己重画）和 `WM_PRINTCLIENT`（别人让画进它的 DC）共用。
///
/// 必须处理 WM_PRINTCLIENT —— 否则 `PrintWindow` 只能拿到背景色（实测一片白），
/// 于是 Alt-Tab 预览、任务栏预览、外部截图工具看这个窗口全是空白。
unsafe fn paint_into(hwnd: HWND, hdc: HDC) {
    {
        // PiP 最小化后 GetClientRect 返回 0x0，任务栏就会被算成"可用 0、按钮全隐藏"
        // （日志里那串 `[ui] 任务栏放不下：… 可用 0` 就是这么来的）。统一走带缓存的尺寸。
        let (cw, ch) = capture::client_size(hwnd);

        // ---- 底部任务栏 ----
        // 照系统任务栏的样子：**每个窗口一个按钮**（程序图标 + 窗口标题），
        // 同任务的窗口相邻、任务之间一条竖线。这样才"认得出、一步切过去"。
        let th = tab_h();
        let bar = RECT { left: 0, top: ch - th, right: cw, bottom: ch };
        let bb = CreateSolidBrush(rgb(32, 32, 36));
        FillRect(hdc, &bar, bb);
        DeleteObject(bb as HANDLE);
        let line = RECT { left: 0, top: ch - th, right: cw, bottom: ch - th + 2 };
        let lb = CreateSolidBrush(rgb(70, 70, 80));
        FillRect(hdc, &line, lb);
        DeleteObject(lb as HANDLE);

        SetBkMode(hdc, TRANSPARENT as i32);
        let (items, active, target) = bar_snapshot();
        let cells = taskbar::layout(&items, cw, dpi_scale(), active);
        // 现场 DC 是整个客户区，bar 从 ch-th 开始 —— 必须把偏移传给 draw，
        // 否则按钮画在窗口顶部、随后被画面 FillRect 整块盖掉（P0，实测条带内只有 4 色）。
        taskbar::draw(hdc, &cells, &items, active, target, cw, th, dpi_scale(), ch - th);
        // ---- 画面 ----
        // 缩略图模式下画面是 DWM 合成的，GDI 这里不能盖（一画画就盖住缩略图）
        if thumb::mode() {
            let area = RECT { left: 0, top: 0, right: cw, bottom: ch - tab_h() };
            let bg = CreateSolidBrush(rgb(24, 24, 28));
            FillRect(hdc, &area, bg);
            DeleteObject(bg as HANDLE);
            // 缩略图是 DWM 合成层，GDI 画不上去 —— 光标用一个独立的置顶分层小窗叠上去
            sync_overlay(hwnd);
            return;
        }
        if let Some(sp) = frame::active() {
            if let Ok(s) = sp.lock() {
                if s.w > 0 && s.h > 0 && !s.data.is_empty() {
                    let area_h = (ch - tab_h()).max(1);
                    let scale = (cw as f64 / s.w as f64).min(area_h as f64 / s.h as f64);
                    let dw = (s.w as f64 * scale) as i32;
                    let dh = (s.h as f64 * scale) as i32;
                    let ox = (cw - dw) / 2;
                    let oy = (area_h - dh) / 2;

                    let mut bmi = BITMAPINFO::default();
                    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                    bmi.bmiHeader.biWidth = s.w as i32;
                    bmi.bmiHeader.biHeight = -(s.h as i32);
                    bmi.bmiHeader.biPlanes = 1;
                    bmi.bmiHeader.biBitCount = 32;
                    bmi.bmiHeader.biCompression = BI_RGB;

                    // 【2026-12-02 修】HALFTONE 在这个尺寸上是 61ms 量级，
                    // COLORONCOLOR 抓帧侧已默认（5-9ms）。UI 线程不该更慢。
                    // 要高清可设 AGENTDESK_HQ=1 换回 HALFTONE。
                    let hq = std::env::var("AGENTDESK_HQ").as_deref() == Ok("1");
                    SetStretchBltMode(hdc, if hq { HALFTONE } else { COLORONCOLOR });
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
        }
    }
}

/// 跨进程读控件文本：WM_GETTEXT / WM_GETTEXTLENGTH 是系统特批会做跨进程编组的两个消息，
/// 直接传本进程缓冲区即可（其它带指针的消息不行，必须 VirtualAllocEx）。
pub(crate) fn get_text(h: usize) -> Option<String> {
    if h == 0 {
        return None;
    }
    let mut buf = [0u16; 512];
    // 跨桌面/跨进程 SendMessage 在目标线程卡住时会无限等（实测 ctl 的 read 因此挂死），
    // 一律用带超时的版本，并要求"目标无响应就放弃"。
    let mut res: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            h as HWND,
            WM_GETTEXT,
            buf.len() - 1,
            buf.as_mut_ptr() as isize,
            SMTO_ABORTIFHUNG,
            300,
            &mut res,
        )
    };
    if ok == 0 {
        let e = unsafe { GetLastError() };
        util::log(&format!(
            "[read] 取文本超时/失败 hwnd=0x{h:x} err={e}（已放弃，不再阻塞）"
        ));
        return None;
    }
    let n = res as i32;
    if n <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..n as usize]))}
