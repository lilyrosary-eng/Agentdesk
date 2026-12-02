//! 抓帧线程：在 Agent 桌面里挑最上层可见窗口，用 PrintWindow 抓，落进共享缓冲。//!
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

/// 画面空隙的底色（深灰），热重载式微调没必要，先写死
const COLORREF_BG: u32 = 0x0018_1C1C;

impl DeskPtr {
    // 注意：必须通过方法取值。Rust 2021 的闭包按字段精确捕获，
    // 直接写 `d.0` 会把裸指针捕获进闭包，编译期就报 `*mut c_void cannot be sent`。
    fn get(&self) -> HDESK {
        self.0
    }
}

/// 抓帧宽度上限：超过就等比缩小再取像素（4K 窗口下能省掉大半的内存拷贝）。
/// 1280 在 4K/250% 屏上太糊（并集常有 2854 宽），1920 是清晰度与拷贝量的折中；
/// AGENTDESK_CAP_W 可现场调。
const MAX_CAPTURE_W_DEFAULT: i32 = 1920;
/// 抓帧宽度上限（`AGENTDESK_CAP_W` 覆盖，8..4096）
fn max_capture_w() -> i32 {
    static V: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        // 优先级：--res 写进来的 AGENTDESK_RES > AGENTDESK_CAP_W > 默认
        // `AGENTDESK_RES=native` = 按主屏物理宽度 1:1 抓（豆包工作那种"模拟真实分辨率"），
        // 代价是帧缓冲涨到 4 倍、PrintWindow 更贵，所以默认仍是 1920。
        if let Ok(res) = std::env::var("AGENTDESK_RES") {
            let native = if res.eq_ignore_ascii_case("native") {
                Some(unsafe { GetSystemMetrics(SM_CXSCREEN) })
            } else {
                res.parse::<i32>().ok()
            };
            if let Some(n) = native {
                if n >= 320 {
                    let n = n.min(4096);
                    log(&format!(
                        "[capture] AGENTDESK_RES={res} → 抓帧宽 {n}（1:1 原始分辨率，帧缓冲更大）"
                    ));
                    return n;
                }
            }
            log(&format!("[capture] AGENTDESK_RES={res} 无法识别（native 或 320..4096），继续看 CAP_W"));
        }
        match std::env::var("AGENTDESK_CAP_W").ok().and_then(|s| s.parse::<i32>().ok()) {
            Some(n) if (320..=4096).contains(&n) => {
                log(&format!("[capture] AGENTDESK_CAP_W={n}（覆盖默认 {MAX_CAPTURE_W_DEFAULT}）"));
                n
            }
            Some(n) => {
                log(&format!("[capture] AGENTDESK_CAP_W={n} 越界（320..4096），用默认"));
                MAX_CAPTURE_W_DEFAULT
            }
            None => MAX_CAPTURE_W_DEFAULT,
        }
    })
}

/// 一块桌面最多同时参与合成/挂缩略图的窗口数（再多就看不清，也没必要）
const MAX_VIEWS: usize = 8;

/// 有人操作的时间窗（毫秒时间戳）：窗口内用快帧率，空闲时降到慢帧率。
/// 这是"多任务/长时间挂着也只占一点点"的关键——抓帧成本几乎全在 PrintWindow + GetDIBits。
static WAKE_UNTIL: AtomicU64 = AtomicU64::new(0);

/// UI 线程每次有输入/切换任务时调用，让抓帧线程快跑一会儿。
pub fn poke() {
    let now = unsafe { GetTickCount64() };
    WAKE_UNTIL.store(now.saturating_add(1500), Ordering::Relaxed);
    // 顺便标一次"要一帧"：即使窗口最小化、抓帧已休眠，也能立刻给出一帧新画面
    DEMAND.store(true, Ordering::Relaxed);
}

/// "有人要看帧了"：窗口最小化 + 没人操作时抓帧线程会整体休眠，这个标志把它叫醒一轮。
/// 只有 ctl `frame` / 输入 / 自截图会置它，避免"挂着也一直烧 CPU"。
static DEMAND: AtomicBool = AtomicBool::new(true);

pub fn demand() {
    DEMAND.store(true, Ordering::Relaxed);
}

/// 判断"这块画布里几乎没有内容"——用来识别 GPU 合成窗口。
///
/// egui/wgpu、D3D、OpenGL 的内容在交换链里、不经 GDI，`PrintWindow(目标)` 会
/// **返回成功但只画出标题栏、客户区纯白**。光看返回值 `ok` 是判不出来的，必须看像素。
///
/// 判据是**颜色多样性**，不是"白像素比例"：
/// 第一版按"采样点里非白点 > 2 就算有内容"，结果画布四周的未绘制区域是纯黑，
/// 被算成"有内容"，于是这种"黑框 + 白客户区"的白图直接漏判（实测 am-ui 复现）。
/// 现在只数**出现了几种不同的颜色**：真界面是渐变的灰、图标、文字，颜色五花八门；
/// 白图只有"纯黑边框 + 纯白客户区"那一两种。
///
/// 阈值故意偏激进（≤3 种就判空）：误判的代价是多抓一次 PiP（约 30ms、分辨率略低），
/// 漏判的代价是 agent 对着一张白图瞎点 —— 两者不对等。
unsafe fn looks_blank(dc: HDC, w: i32, h: i32) -> bool {
    if w <= 0 || h <= 0 {
        return true;
    }
    let mut seen = std::collections::HashSet::with_capacity(16);
    for i in 0..7 {
        for j in 0..7 {
            let x = (w * (2 * i + 1)) / 14;
            let y = (h * (2 * j + 1)) / 14;
            let v = GetPixel(dc, x, y);
            if v == CLR_INVALID {
                continue;
            }
            seen.insert(v);
            if seen.len() > 3 {
                return false;
            }
        }
    }
    true
}

/// "请用 PrintWindow 真实抓一帧"：缩略图后端下共享缓冲里没有像素（画面是 DWM 合成的），
/// 而屏幕读会被任何压在 PiP 上的窗口污染（实测截到过别的程序）。所以 ctl `frame` 走这条：
/// 让抓帧线程无视当前后端，临时跑一轮 PrintWindow，把真像素写回共享帧。
static FORCE_PW: AtomicBool = AtomicBool::new(false);

pub fn force_pw_once() {
    FORCE_PW.store(true, Ordering::Relaxed);
    DEMAND.store(true, Ordering::Relaxed);
}

/// 启动即锁定缩略图后端（`--thumb`，探针用），不参与自动切换
static THUMB_LOCKED: AtomicBool = AtomicBool::new(false);
/// 可见态是否自动切缩略图（`AGENTDESK_VIS_THUMB=0` 关）
static VIS_THUMB: AtomicBool = AtomicBool::new(true);

/// 当前"会走哪个后端"的**实时**判定。
/// 不能用抓帧线程写进共享态的字段：最小化后抓帧线程整体休眠，那个字段会停在旧值，
/// `state` 就会报出过期的后端（验收里踩过一次）。
pub fn backend_now() -> &'static str {
    if THUMB_LOCKED.load(Ordering::Relaxed) {
        return "dwm-thumbnail";
    }
    let pip = crate::pip_hwnd();
    let live = !pip.is_null()
        && unsafe { IsIconic(pip) } == 0
        && unsafe { IsWindowVisible(pip) } != 0;
    if live && VIS_THUMB.load(Ordering::Relaxed) {
        "dwm-thumbnail"
    } else {
        "printwindow"
    }
}

/// PiP 客户区尺寸，带缓存。
/// PiP 最小化后 `GetClientRect` 返回 **0x0**，任何依赖它反算坐标的路径都会整条失效
/// （"最小化时 click 完全不可用"就是这么来的）。所以拿不到就把上次的有效值记下来复用。
static CLIENT_SIZE: std::sync::Mutex<(i32, i32)> = std::sync::Mutex::new((0, 0));

pub fn client_size(pip: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    unsafe { GetClientRect(pip, &mut rc) };
    let (w, h) = (rc.width(), rc.height());
    if w > 0 && h > 0 {
        if let Ok(mut g) = CLIENT_SIZE.lock() {
            *g = (w, h);
        }
        return (w, h);
    }
    let cached = CLIENT_SIZE.lock().map(|g| *g).unwrap_or((0, 0));
    // 只在"第一次发现拿不到"时打一条：这里每帧都会被调到，一直打会把日志冲爆
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        log(&format!(
            "[geom] PiP 客户区读到 {w}x{h}（最小化），改用缓存 {}x{}；后续不再重复提示",
            cached.0, cached.1
        ));
    }
    cached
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
    // 最小化 + 无人看时的休眠间隔：默认 1.5s 叫醒一次看有没有需求（成本≈0）
    let off_ms: u32 = std::env::var("AGENTDESK_OFF_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1500);
    // 调试/基准用：无视"最小化+没人看"的休眠，按忙帧率一直抓（用来量单帧成本与可见态 CPU）
    let always = std::env::var("AGENTDESK_ALWAYS").ok().as_deref() == Some("1");
    let prof_on = std::env::var("AGENTDESK_PROF").ok().as_deref() == Some("1");
    let hq_scale = std::env::var("AGENTDESK_HQ").ok().as_deref() == Some("1");
    // --thumb 启动即锁定缩略图后端（探针用）；否则按 PiP 可见性自动切换
    let thumb_locked = crate::thumb::mode();
    let vis_thumb_on = std::env::var("AGENTDESK_VIS_THUMB").ok().as_deref() != Some("0");
    THUMB_LOCKED.store(thumb_locked, Ordering::Relaxed);
    VIS_THUMB.store(vis_thumb_on, Ordering::Relaxed);
    log(&format!(
        "[capture#{task_id}] 双后端：{}，可见态自动切缩略图={}",
        if thumb_locked { "锁定 --thumb" } else { "自动" },
        if vis_thumb_on { "开" } else { "关" }
    ));
    if always {
        log("[capture] AGENTDESK_ALWAYS=1：忽略最小化休眠，持续按忙帧率抓（仅基准用）");
    }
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
        // 缩略图模式下每个任务持有**一组**缩略图（每个可见窗口一张）
        let mut thumbs: Vec<(usize, crate::thumb::Thumb)> = Vec::new();
        let mut bmp: HBITMAP = std::ptr::null_mut();
        let mut sdc: HDC = std::ptr::null_mut();
        let mut sbmp: HBITMAP = std::ptr::null_mut();
        // PrintWindow 多窗口合成：一张活页（并集尺寸）+ 一张单窗口临时位图
        let mut pdc: HDC = std::ptr::null_mut();
        let mut pbmp: HBITMAP = std::ptr::null_mut();
        let mut pw_w = 0i32;
        let mut pw_h = 0i32;
        let mut scaled_w = 0i32;
        let mut scaled_h = 0i32;
        let mut cur_w = 0i32;
        let mut cur_h = 0i32;
        let mut buf: Vec<u8> = Vec::new();
        let mut n: u64 = 0;
        let mut empty_streak = 0u32;
        let mut fail_streak = 0u32;
        let mut prof_frames = 0u32;
        let mut prof_total_ms = 0u64;
        let mut pw_ms = 0u64;
        let mut scale_ms = 0u64;
        let mut dib_ms = 0u64;

        loop {
            n += 1;
            let t_round = std::time::Instant::now();
            // 非活动任务不抓帧：这就是"多任务仍然像只开了一个"的主要来源
            if !active.load(Ordering::Relaxed) {
                // 切走的任务必须注销自己的缩略图，否则几张缩略图会叠在同一个 PiP 上
                if !thumbs.is_empty() {
                    thumbs.clear();
                    log(&format!("[capture#{task_id}] 切走，注销全部缩略图"));
                }
                if n % 400 == 1 {
                    log(&format!("[capture#{task_id}] 非活动，暂停抓帧"));
                }
                Sleep(120);
                continue;
            }

            // ---- 按需抓帧（极致省电）：窗口最小化 + 没人操作 + 没人要看帧 → 整轮跳过 ----
            // 之前这里一直按 idle_ms 硬抓，挂后台也有 ~7fps，单核吃掉 20%+。
            // 现在只有三种情况会抓：有人操作（WAKE_UNTIL 内）、窗口可见（用户在看）、
            // 或者外部显式要帧（ctl frame / 自截图 / F9）。其余时间 CPU 趋近 0。
            let now = GetTickCount64();
            let live_vis = IsIconic(pip) == 0 && IsWindowVisible(pip) != 0;
            // ---- 双后端自动切换（放在休眠判断之前，休眠唤醒后一进来就对齐）----
            // 实测单帧成本：PrintWindow 90ms + 合成缩放 9ms ≈ 100ms（可见时最多 ~10fps）。
            // 而 DWM 缩略图由系统合成，本进程只更新元数据 → 单帧 ≈ 0ms，画面还能吃到 DWM 的 60Hz。
            // 代价是缩略图只在 PiP 可见时才渲染，所以**可见走缩略图、最小化走 PrintWindow**。
            // AGENTDESK_VIS_THUMB=0 可关掉自动切换。
            if !thumb_locked {
                let want = vis_thumb_on && live_vis;
                if want != crate::thumb::mode() {
                    crate::thumb::set_mode(want);
                    if !want && !thumbs.is_empty() {
                        // 切回 PrintWindow：必须先撤掉缩略图，否则它还会叠在我们自绘的画面上
                        thumbs.clear();
                    }
                    log(&format!(
                        "[capture#{task_id}] 后端切换 → {}（PiP {}）",
                        if want { "DWM 缩略图" } else { "PrintWindow" },
                        if want { "可见" } else { "最小化" }
                    ));
                }
            }
            let hot = now < WAKE_UNTIL.load(Ordering::Relaxed);
            let visible = live_vis || always;
            let wanted = DEMAND.swap(false, Ordering::Relaxed);
            let force_pw = FORCE_PW.swap(false, Ordering::Relaxed);
            if !hot && !visible && !wanted && !force_pw {
                // 不能用一次 Sleep(off_ms)：那样"外部突然要一帧"要等到整段睡完（实测 1.2s+）。
                // 改成 50ms 粒度的小睡，随时检查需求，醒了立刻上去抓 —— 空闲仍几乎不耗 CPU。
                let mut slept = 0u32;
                while slept < off_ms {
                    Sleep(50);
                    slept += 50;
                    if DEMAND.load(Ordering::Relaxed)
                        || FORCE_PW.load(Ordering::Relaxed)
                        || WAKE_UNTIL.load(Ordering::Relaxed) > GetTickCount64()
                        || IsIconic(pip) == 0
                    {
                        break;
                    }
                }
                continue;
            }
            if wanted || force_pw {
                log(&format!(
                    "[capture#{task_id}] 按需抓帧（外部请求了一帧{}）",
                    if force_pw { "，强制 PrintWindow" } else { "" }
                ));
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

            let Some((hwnd, _rc)) = slot else {
                empty_streak += 1;
                // 【2026-12-02 修】目标退出后必须让上层知道，否则 frame 一直 ok + 旧帧，
                // agent 会对着死帧继续点击。共享帧像素保留（便于取证），但 alive 置 0。
                if let Ok(mut s) = shared.lock() {
                    if s.alive {
                        log(&format!(
                            "[capture] 目标桌面暂无可见窗口（第 {empty_streak} 次）→ alive=0，\
                             frame 将回 err target_gone（旧帧仅留取证）"
                        ));
                    }
                    s.alive = false;
                }
                if empty_streak % 20 == 1 {
                    log(&format!("[capture] 目标桌面暂无可见窗口（第 {empty_streak} 次）"));
                }
                Sleep(50);
                continue;
            };
            empty_streak = 0;

            // ---- 缩略图模式：画面交给 DWM 合成，本进程一次 PrintWindow 都不做 ----
            // `force_pw` 例外：外部要真像素（ctl frame）时，本轮临时改走 PrintWindow。
            if crate::thumb::mode() && !force_pw {
                // 帧内容和映射必须同源：DWM 合成的是**可见表面**，而 GetWindowRect 带着
                // Win10 起那圈不可见缩放边框（250% 下 16~20 物理像素），拿它做映射就是
                // "点哪儿都偏一点、越靠边越偏"。这里统一改成可见矩形。
                //
                // 多窗口：一块桌面里的**每个可见窗口**各挂一张缩略图，按它们在桌面上的
                // 相对位置缩进画面区 —— 这就是"窗口能堆叠"。以前只挂一个，等于桌面里
                // 只显示一个窗口，第二个程序白开。
                let wins = crate::desktop::window_rects(desk);
                let mut items: Vec<(usize, RECT)> = Vec::new();
                for (h, _r) in wins.iter().take(MAX_VIEWS) {
                    let vr = crate::thumb::visible_rect(*h as HWND);
                    if vr.width() >= 120 && vr.height() >= 80 {
                        items.push((*h, vr));
                    }
                }
                if items.is_empty() {
                    // 没有可用窗口：把旧缩略图全部撤掉，别留残影
                    thumbs.clear();
                    empty_streak += 1;
                    if empty_streak % 20 == 1 {
                        log(&format!(
                            "[capture#{task_id}] 桌面有窗口但都被过滤（太小），等下一轮"
                        ));
                    }
                    Sleep(120);
                    continue;
                }
                let union = match crate::thumb::union_of(&items.iter().map(|(_, r)| *r).collect::<Vec<_>>()) {
                    Some(u) => u,
                    None => continue,
                };
                let (cw_c, ch_c) = client_size(pip);
                let (scale, _ox, _oy, dests) =
                    crate::thumb::layout_views(&items, union, cw_c, ch_c);
                sync_thumbs(&mut thumbs, pip, &items, &dests, task_id, scale);

                // 标题必须在锁外取：window_title 是跨进程 GetWindowTextW，目标线程一忙就把锁拖住，
                // 而 UI 线程拿着 APP 锁等这把锁 → 整个程序假死（实测踩到过一次）。
                let title = crate::desktop::window_title(hwnd);
                let views: Vec<crate::frame::View> = items
                    .iter()
                    .zip(dests.iter())
                    .map(|((h, r), d)| crate::frame::View {
                        hwnd: *h,
                        rect: *r,
                        dest: *d,
                    })
                    .collect();
                if let Ok(mut s) = shared.lock() {
                    s.hwnd = hwnd as usize;
                    s.rect = union;
                    s.title = title;
                    s.w = union.width().max(1) as u32;
                    s.h = union.height().max(1) as u32;
                    s.views = views;
                                        s.cw = cw_c;
                                        s.ch = ch_c;
                    s.data.clear();
                    // 只在"光标还不知道在哪儿"时给个初值；之后一律交给 cursor_track 线程，
                    // 否则每 250ms 就把真光标位置覆盖成窗口中心，看起来就是"光标一秒动一次"。
                    if s.cursor.x < 0 || s.cursor.y < 0 {
                        s.cursor = POINT {
                            x: union.left + union.width() / 2,
                            y: union.top + union.height() / 2,
                        };
                    }
                }
                crate::sync_overlay(pip);
                Sleep(250);
                continue;
            }

            // ---- PrintWindow 模式：把多个窗口自己合成到一张画布 ----
            // 这是"不抢前台、最小化也照样看得到"的关键：画面来自本进程内存位图，
            // 与 PiP 是否可见/最小化/被遮挡完全无关。DWM 缩略图必须"目的窗口可见"才渲染，
            // 所以缩略图模式天生做不到这一点（它只在 PiP 露出来的时候才刷新）。
            let wins = crate::desktop::window_rects(desk);
            let mut items: Vec<(usize, RECT, POINT)> = Vec::new();
            for (h, _r) in wins.iter().take(MAX_VIEWS) {
                let vr = crate::thumb::visible_rect(*h as HWND);
                if vr.width() >= 120 && vr.height() >= 80 {
                    let mut gr = RECT::default();
                    if GetWindowRect(*h as HWND, &mut gr) == 0 {
                        gr = vr;
                    }
                    let off = POINT {
                        x: vr.left - gr.left,
                        y: vr.top - gr.top,
                    };
                    items.push((*h, vr, off));
                }
            }
            // 兜底：枚举结果为空但当前目标还在，就用它自己，别让画面直接黑
            if items.is_empty() {
                let vr = crate::thumb::visible_rect(hwnd);
                if vr.width() >= 8 && vr.height() >= 8 {
                    items.push((hwnd as usize, vr, POINT { x: 0, y: 0 }));
                }
            }
            let union = match crate::thumb::union_of(&items.iter().map(|(_, r, _)| *r).collect::<Vec<_>>()) {
                Some(u) => u,
                None => {
                    empty_streak += 1;
                    Sleep(50);
                    continue;
                }
            };

            let w = union.width().clamp(1, 4096);
            let h = union.height().clamp(1, 4096);
            // 抓帧后再缩一档（并集比 cap_w 宽就缩到 cap_w）。
            // PrintWindow 必须按原尺寸画，但 GetDIBits 的内存拷贝和后续绘制都按缩小后的尺寸走，
            // 4K 屏上这一项能省掉大半的拷贝量。
            let cap_w = max_capture_w().min(w).max(1);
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
                log(&format!("[capture] 重建合成画布 {w}x{h}"));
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
                log(&format!("[capture] 合成画布 {w}x{h} → 缩到 {tw}x{th}"));
            }
            buf.resize((tw * th * 4) as usize, 0);

            // 画布先铺底色：窗口之间的空隙不能留上一帧残影
            {
                let bg = CreateSolidBrush(COLORREF_BG);
                let full = RECT { left: 0, top: 0, right: w, bottom: h };
                FillRect(memdc, &full, bg);
                DeleteObject(bg as HANDLE);
            }
            if pdc.is_null() {
                pdc = CreateCompatibleDC(screen);
            }

            // 逐窗口抓 → 贴到画布上它自己的位置（位置差 = 可见矩形相对并集）
            let mut any_ok = false;
            for (wh, vr, off) in items.iter() {
                let gw = (vr.width() + off.x * 2).clamp(1, 4096);
                let gh = (vr.height() + off.y * 2).clamp(1, 4096);
                if gw > pw_w || gh > pw_h {
                    let nw = pw_w.max(gw);
                    let nh = pw_h.max(gh);
                    if !pbmp.is_null() {
                        DeleteObject(pbmp as HANDLE);
                    }
                    pbmp = CreateCompatibleBitmap(screen, nw, nh);
                    SelectObject(pdc, pbmp as HANDLE);
                    pw_w = nw;
                    pw_h = nh;
                    log(&format!("[capture] 重建单窗位图 {nw}x{nh}"));
                }
                // PW_RENDERFULLCONTENT 会走 DWM 重定向表面，抓到得全但贵；
                // 普通 PrintWindow 走 WM_PRINT，便宜但部分程序画不全。
                // AGENTDESK_PW_FULL=0 可以先试便宜的那条（失败再退回 FULL）。
                let t_pw = std::time::Instant::now();
                let mut ok = if pw_full {
                    PrintWindow(*wh as HWND, pdc, PW_RENDERFULLCONTENT)
                } else {
                    PrintWindow(*wh as HWND, pdc, 0)
                };
                if prof_on {
                    pw_ms += t_pw.elapsed().as_millis() as u64;
                }
                if ok == 0 {
                    ok = if pw_full {
                        PrintWindow(*wh as HWND, pdc, 0)
                    } else {
                        PrintWindow(*wh as HWND, pdc, PW_RENDERFULLCONTENT)
                    };
                }
                if ok == 0 {
                    fail_streak += 1;
                    if fail_streak % 20 == 1 {
                        log(&format!(
                            "[capture] PrintWindow(0x{wh:x}) 连续失败 {fail_streak} 次 err={}（可能不支持 WM_PRINT）",
                            GetLastError()
                        ));
                    }
                    continue;
                }
                fail_streak = 0;
                any_ok = true;
                SetStretchBltMode(memdc, COLORONCOLOR);
                SetStretchBltMode(pdc, COLORONCOLOR);
                // 源取"可见矩形在整窗里的偏移"，避免 Win10 起那圈不可见缩放边框被画进画面
                StretchBlt(
                    memdc,
                    vr.left - union.left,
                    vr.top - union.top,
                    vr.width(),
                    vr.height(),
                    pdc,
                    off.x,
                    off.y,
                    vr.width(),
                    vr.height(),
                    SRCCOPY,
                );
            }

            let (cw_c, ch_c) = client_size(pip);
            let vr_items: Vec<(usize, RECT)> = items.iter().map(|(h, r, _)| (*h, *r)).collect();
            let (scale, _ox, _oy, dests) =
                crate::thumb::layout_views(&vr_items, union, cw_c, ch_c);
            let _ = scale;

            // ================= GPU 合成窗口兜底：改抓 PiP 自己 =================
            //
            // 实测（2026-12-02，agent 报 P0）：egui/wgpu、D3D、OpenGL 的目标窗口，
            // `PrintWindow(目标)` **返回成功但只画出标题栏、客户区纯白** —— 因为内容在
            // GPU 交换链里，从来不经过 GDI。所有现代渲染栈（浏览器 / Electron / Qt / 游戏）
            // 都是这条路，等于"agent 看不见像素"。
            //
            // 但 PiP 窗口上的画面是 **DWM 缩略图合成**出来的，走的是 DWM 的合成表面，
            // `PrintWindow(PiP, PW_RENDERFULLCONTENT)` 能完整拿到（实测 845x582 全画面，
            // 计算器的按钮、菜单、数字都清晰可辨）。
            //
            // 判据两条，任一成立就走兜底：
            //   1. 所有窗口 PrintWindow 都失败（any_ok == false）；
            //   2. PrintWindow 成功但整块画面采样近乎全白（looks_blank）—— 就是上面那种。
            let mut need_pip_fallback = !any_ok;
            let mut still_blank = false;
            if !need_pip_fallback {
                if unsafe { looks_blank(pdc, w, h) } {
                    need_pip_fallback = true;
                    // 【2026-12-02 修】这里漏置会让"目标白图 + PiP 不可见/兜底失败"
                    // 变成 s.blank=false → ctl frame 不打警告 → agent 对白图瞎点。
                    // 既然检测到白图，无论兜底走不走得通，这一帧都是"没内容"。
                    still_blank = true;
                }
            } else {
                still_blank = true;
            }
            if need_pip_fallback
                && !pip.is_null()
                && unsafe { IsWindowVisible(pip) } != 0
                && unsafe { IsIconic(pip) } == 0
            {
                let mut wr = RECT::default();
                unsafe { GetWindowRect(pip, &mut wr) };
                let pw = wr.width().max(1);
                let ph = wr.height().max(1);
                let pipdc = unsafe { CreateCompatibleDC(screen) };
                let pipbmp = unsafe { CreateCompatibleBitmap(screen, pw, ph) };
                let old = unsafe { SelectObject(pipdc, pipbmp as HANDLE) };
                let ok2 = unsafe { PrintWindow(pip, pipdc, PW_RENDERFULLCONTENT) };
                if ok2 != 0 {
                    // 客户区左上角在窗口位图里的偏移（边框 + 标题栏）。
                    // `dest` 是**客户区坐标**，直接拿去当窗口坐标会整体偏一个标题栏高度。
                    let mut p0 = POINT { x: 0, y: 0 };
                    unsafe { ClientToScreen(pip, &mut p0) };
                    let bx = p0.x - wr.left;
                    let by = p0.y - wr.top;
                    for ((_, vr, _), d) in items.iter().zip(dests.iter()) {
                        let sw = d.width().max(1);
                        let sh = d.height().max(1);
                        unsafe {
                            SetStretchBltMode(memdc, COLORONCOLOR);
                            SetStretchBltMode(pipdc, COLORONCOLOR);
                            StretchBlt(
                                memdc,
                                vr.left - union.left,
                                vr.top - union.top,
                                vr.width(),
                                vr.height(),
                                pipdc,
                                bx + d.left,
                                by + d.top,
                                sw,
                                sh,
                                SRCCOPY,
                            );
                        }
                    }
                    any_ok = true;
                    // 兜底也要验收：如果 PiP 那边同样是白图（隐藏桌面上的 GPU 窗口
                    // 压根不参与 DWM 合成，实测 egui 就是），这一帧依然是"看不见"。
                    still_blank = unsafe { looks_blank(memdc, w, h) };
                    log(&format!(
                        "[capture] 目标窗口没有 GDI 内容（GPU 合成）→ 改抓 PiP 的 DWM 画面 {pw}x{ph}，偏移=({bx},{by})，兜底后仍空白={still_blank}"
                    ));
                } else {
                    // 兜底也失败 = 确定没内容，保持 still_blank=true，不能回到 false。
                    still_blank = true;
                    log(&format!(
                        "[capture] GPU 兜底失败：PrintWindow(PiP) err={}（PiP 不可见时这条路不成立）；\
                         本帧标记 blank=1，agent 不应按坐标点击",
                        unsafe { GetLastError() }
                    ));
                }
                unsafe {
                    SelectObject(pipdc, old);
                    DeleteObject(pipbmp as HANDLE);
                    DeleteDC(pipdc);
                }
            }
            // ===================================================================

            let (src_dc, src_bmp) = if need_scale {
                let t_scale = std::time::Instant::now();
                // HALFTONE 缩小最清晰但极贵（2854→1920 实测 61ms/帧）；
                // COLORONCOLOR 走 GDI 快速缩放（约 5ms），文字略有锯齿。
                // 默认快速，需要画质时 AGENTDESK_HQ=1 切回 HALFTONE。
                if hq_scale {
                    SetStretchBltMode(sdc, HALFTONE);
                    SetBrushOrgEx(sdc, 0, 0, std::ptr::null_mut());
                } else {
                    SetStretchBltMode(sdc, COLORONCOLOR);
                }
                let s = StretchBlt(sdc, 0, 0, tw, th, memdc, 0, 0, w, h, SRCCOPY);
                if s == 0 {
                    log(&format!("[capture] StretchBlt 缩放失败 err={}", GetLastError()));
                }
                if prof_on {
                    scale_ms += t_scale.elapsed().as_millis() as u64;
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
            let t_dib = std::time::Instant::now();
            let lines = GetDIBits(
                src_dc,
                src_bmp,
                0,
                th as u32,
                buf.as_mut_ptr() as *mut c_void,
                &mut bmi,
                DIB_RGB_COLORS,
            );
            if prof_on {
                dib_ms += t_dib.elapsed().as_millis() as u64;
            }
            if lines == 0 {
                log(&format!("[capture] GetDIBits 失败 err={}", GetLastError()));
                Sleep(50);
                continue;
            }

            let title = crate::desktop::window_title(hwnd);
            // 布局（views/dests）在抓取阶段就算过了（GPU 兜底要用），这里只装配
            let views: Vec<crate::frame::View> = vr_items
                .iter()
                .zip(dests.iter())
                .map(|((h, r), d)| crate::frame::View {
                    hwnd: *h,
                    rect: *r,
                    dest: *d,
                })
                .collect();
            {
                let mut s = shared.lock().unwrap();
                s.w = tw as u32;
                s.h = th as u32;
                s.rect = union;
                s.hwnd = hwnd as usize;
                s.title = title.clone();
                s.seq += 1;
                s.frame_ms = GetTickCount64();
                s.alive = true;
                s.last_ok = any_ok;
                s.blank = still_blank;
                s.views = views;
                                        s.cw = cw_c;
                                        s.ch = ch_c;
                s.data.clear();
                s.data.extend_from_slice(&buf);
            }
            PostMessageW(pip, frame::WM_FRAME, task_id, 0);

            // 单帧耗时画像（AGENTDESK_PROF=1 时每 50 帧一行）：先量再优化，不靠感觉。
            if prof_on {
                prof_frames += 1;
                prof_total_ms += t_round.elapsed().as_millis() as u64;
                if prof_frames >= 20 {
                    let avg = prof_total_ms as f64 / prof_frames as f64;
                    let n = prof_frames as f64;
                    log(&format!(
                        "[prof#{task_id}] 20 帧：平均 {:.1} ms/帧 | PrintWindow {:.1} | 缩放 {:.1} | GetDIBits {:.1} | 其他 {:.1} | 最慢 {} ms",
                        avg,
                        pw_ms as f64 / n,
                        scale_ms as f64 / n,
                        dib_ms as f64 / n,
                        (prof_total_ms.saturating_sub(pw_ms + scale_ms + dib_ms)) as f64 / n,
                        t_round.elapsed().as_millis()
                    ));
                    prof_frames = 0;
                    prof_total_ms = 0;
                    pw_ms = 0;
                    scale_ms = 0;
                    dib_ms = 0;
                }
            }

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
            // 【2026-12-02 修】旧代码只警告继续：留在主桌面的话，下面 16ms 一轮的
            // GetCursorPos 读的是**用户真实光标**，会把用户鼠标位置写进共享态、驱动
            // PiP 覆盖层乱动。与 input.rs 的硬停同口径，直接退出跟踪线程。
            log(&format!(
                "[cursor#{task_id}] 致命：SetThreadDesktop 失败 err={e}，光标跟踪拒绝启动\
                 （防止把主桌面光标同步给 PiP）；光标位置改由输入线程 Move 写回 + PiP 鼠标事件维护"
            ));
            return;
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

/// 把一组缩略图同步到目标状态：新窗口挂上、消失的注销、位置的更新 dest。
///
/// **注册顺序 = Z 序的逆序**（最底下的先注册），因为 DWM 里后注册的缩略图压在先注册的
/// 上面；而 `EnumDesktopWindows` 是从上往下给的，反过来注册才能让"最上面的窗口真的
/// 显示在最上面"。
fn sync_thumbs(
    slots: &mut Vec<(usize, crate::thumb::Thumb)>,
    pip: HWND,
    wins: &[(usize, RECT)],
    dests: &[RECT],
    task_id: usize,
    scale: f64,
) {
    // 先判断"要不要重建"：窗口集合变了 / Z 序最上面的那扇变了 / 第一次
    let same_set = slots.len() == wins.len()
        && wins
            .iter()
            .all(|(h, _)| slots.iter().any(|(s, _)| *s == *h));
    // slots 是**逆序**注册的，所以最后一个 push 的就是"压在最上面"的那张
    let order_same = slots.last().map(|(h, _)| *h) == wins.first().map(|(h, _)| *h);
    if !same_set || !order_same {
        slots.clear();
        for (i, (h, _)) in wins.iter().enumerate().rev() {
            match crate::thumb::attach(*h as HWND, pip, dests[i]) {
                Some(t) => slots.push((*h, t)),
                None => {
                    log(&format!(
                        "[capture#{task_id}] 挂缩略图失败 hwnd=0x{h:x}，回退 PrintWindow"
                    ));
                    crate::thumb::set_mode(false);
                    slots.clear();
                    return;
                }
            }
        }
        log(&format!(
            "[capture#{task_id}] 缩略图 {} 个窗口已挂（scale={scale:.3}）",
            slots.len()
        ));
        return;
    }
    // 集合与 Z 序都没变：只更新各自的目标矩形（窗口移动/缩放时）
    for ((h, _), d) in wins.iter().zip(dests.iter()) {
        if let Some(slot) = slots.iter_mut().find(|(s, _)| *s == *h) {
            slot.1.set(*d, true);
        }
    }
}

/// 旧版单窗口挂载（PrintWindow 回退路径之外不再使用，保留给 --thumbtest 探针）
#[allow(dead_code)]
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