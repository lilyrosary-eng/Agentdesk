//! Linux 后端：每任务一块独立 Xvfb 显示，PiP 窗口显示在用户当前桌面上。
//!
//! 和 Windows 侧的结构对应关系：
//!
//! | Windows                    | Linux                          |
//! |----------------------------|--------------------------------|
//! | `CreateDesktop` 隐藏桌面   | 独立 Xvfb（`:9x`）             |
//! | `lpDesktop` 起进程         | `DISPLAY=:9x` 起进程           |
//! | PrintWindow / DWM 缩略图   | `XGetImage` 抓根窗口           |
//! | `SendInput`/`PostMessage`  | `XTEST` 伪设备事件             |
//! | `GetGUIThreadInfo` 找焦点  | 自己 `SetInputFocus`（无 WM）  |
//!
//! 两个重要差异：
//!
//! 1. **注入是设备级的**（XTEST 走服务器输入队列），所以 Windows 那条
//!    "Electron/XAML 不吃 PostMessage" 的死路在这里不存在；代价是没有"窗口消息"
//!    这条捷径，读文本/控件树要走 AT-SPI，v1 先不做。
//! 2. **没有窗口消息就没有免费的重绘通知**，画面变化只能靠轮询抓帧，
//!    于是"什么时候抓、抓了要不要发"必须自己算，否则 PiP 会变成一台抽水机。

pub mod a11y;
pub mod cdp;
pub mod bidi;
pub mod browser;
pub mod ctl;
pub mod http;
pub mod x11;
pub mod xvfb;

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use x11rb::protocol::xproto;

use crate::util::log;

type DeskRef = Arc<Mutex<x11::Desk>>;

pub struct Task {
    pub id: usize,
    pub label: String,
    /// headless 模式下没有 Xvfb/X11，这里是 None。CDP 命令照常工作。
    pub desk: Option<xvfb::Desk>,
    /// `Arc` 而不是裸 `Mutex`：ctl 线程要在**不持有 App 锁**的情况下抓帧/注入。
    /// 早先版本在持有 App 锁时做 X 往返，一次慢请求就能把整个进程锁死（实测过）。
    pub xs: Option<DeskRef>,
    pub child: Option<Child>,
    pub spawns: Vec<Child>,
    /// 最近一帧（ctl frame 直接落盘这个，不额外抓）
    pub last: Arc<Mutex<Option<x11::Shot>>>,
    /// 浏览器任务的 CDP 端口（`--browser` 模式才有）。有它时 snapshot/click/type 走页面语义。
    pub browser: Option<u16>,
    pub cdp: Arc<Mutex<Option<cdp::Cdp>>>,
    /// Firefox BiDi 任务：有值时页面语义走 bidi，不走 CDP
    pub bidi: Option<Arc<Mutex<bidi::Bidi>>>,
}

impl Task {
    /// 这块桌面上的进程 pid（目标程序 + --spawn 的同显示进程）。
    /// 语义快照靠它把"用户的应用"和"我们的应用"分开——无障碍总线是全用户共享的。
    pub fn pids(&self) -> Vec<u32> {
        let mut v = Vec::new();
        if let Some(c) = self.child.as_ref() {
            v.push(c.id());
        }
        for c in self.spawns.iter() {
            v.push(c.id());
        }
        v
    }

    pub fn size(&self) -> (u16, u16) {
        self.desk
            .as_ref()
            .map(|d| (d.size.0 as u16, d.size.1 as u16))
            .unwrap_or((DESK_W.load(Ordering::Relaxed) as u16, DESK_H.load(Ordering::Relaxed) as u16))
    }
}

pub struct App {
    pub tasks: Vec<Task>,
}

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static PW: AtomicUsize = AtomicUsize::new(1100);
static PH: AtomicUsize = AtomicUsize::new(760);
/// 每任务虚拟桌面的分辨率。固定它（不跟随物理屏幕）是刻意的：
/// 坐标映射、点击命中、字体尺度都要有稳定基准。
static DESK_W: AtomicUsize = AtomicUsize::new(1600);
static DESK_H: AtomicUsize = AtomicUsize::new(900);
static QUIT: AtomicBool = AtomicBool::new(false);
/// SIGTERM/SIGINT 置位。没有它的话被 pkill 掉时收尾逻辑不跑，
/// 会话的无障碍开关就会一直停在"开"的状态（实测踩过）。
static TERM: AtomicBool = AtomicBool::new(false);
/// ctl 请求显示/收起窗口：0 不动，1 召回，2 收起。主线程每轮消费一次。
static SHOW_REQ: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_term(_sig: i32) {
    TERM.store(true, Ordering::Relaxed);
}

unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

pub fn run() {
    // --help 不该先写日志、更不该建桌面。放在 init 之前。
    let argv0: Vec<String> = std::env::args().skip(1).collect();
    // browser 子命令：浏览器发现/切换/启动/冒烟，纯 Rust 实现，先于 init 处理。
    if argv0.first().map(String::as_str) == Some("browser") {
        let code = browser::cmd(&argv0[1..]);
        std::process::exit(code);
    }
    if argv0.iter().any(|a| a == "--help" || a == "-h") {
        println!("AgentDesk 0.1.0 (Linux)\n\
  --session NAME        实例隔离（帧/轨迹/凭据分目录，端口顺延）\n\
  --tasks N             一块桌面里起 N 个任务（最多 6）\n\
  --launch EXE          目标程序（默认 xterm）\n\
  --browser URL         用 Edge 打开页面，启用 CDP 语义层\n\
  --no-gui              不建 PiP 窗口、不抓热键，纯后台 ctl 通道\n\
  --headless            不建 Xvfb/X11；浏览器用 --headless=new + 纯 CDP（需配 --browser）\n\
  --engine bidi         强制 BiDi 模式（可选：Gecko 内核已自动推断）\n\
  --serve PORT           HTTP 无窗口预览（MJPEG）\n\
  --selftest             端到端自检\n\
  --ctltest / --envtest  控制通道 / 环境隔离自检\n\
  --a11y                 会话级无障碍开关（同时只允一个实例）\n\
  --help                 本帮助\n\
控制端：python3 tools/agentdesk.py help（连上实例后看 26 条命令）");
        return;
    }
    crate::util::init();
    // 让 pkill 也能走正常收尾（还原无障碍开关、回收子进程）
    unsafe {
        signal(15, on_term); // SIGTERM
        signal(2, on_term);  // SIGINT
    }

    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut exe = String::from("xterm");
    let mut extra: Vec<String> = Vec::new();
    let mut spawns: Vec<String> = Vec::new();
    let mut task_count = 1usize;
    let mut selftest = false;
    let mut size: Option<(u32, u32)> = None;
    let mut no_gui = false;
    let mut headless = false;
    let mut bidi_engine = false;
    let mut front = false;
    let mut serve: Option<u16> = None;
    let mut a11y_on = std::env::var("AGENTDESK_A11Y").ok().as_deref() == Some("1");
    let mut browser_url: Option<String> = None;
    let mut session_name: Option<String> = None;
    let mut after_launch = false;

    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].clone();
        match a.as_str() {
            "--launch" => {
                if i + 1 < argv.len() {
                    exe = argv[i + 1].clone();
                    after_launch = true;
                    i += 2;
                    continue;
                }
            }
            "--spawn" => {
                if i + 1 < argv.len() {
                    spawns.push(argv[i + 1].clone());
                    i += 2;
                    continue;
                }
            }
            "--tasks" => {
                if let Some(v) = argv.get(i + 1).and_then(|s| s.parse::<usize>().ok()) {
                    task_count = v.clamp(1, 6);
                    i += 2;
                    continue;
                }
            }
            "--size" => {
                if let Some(v) = argv.get(i + 1) {
                    if let Some((w, h)) = v.split_once('x') {
                        if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                            size = Some((w, h));
                            i += 2;
                            continue;
                        }
                    }
                }
            }
            "--selftest" => selftest = true,
            // 语义层（AT-SPI）默认关闭：它会改动整个用户会话的无障碍开关
            "--a11y" => a11y_on = true,
            "--session" => {
                let next = argv.get(i + 1).cloned();
                match next {
                    Some(v) if !v.starts_with("--") => {
                        session_name = Some(v);
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            // 浏览器模式：把目标换成 Chromium 系浏览器并开 CDP，snapshot 走页面语义
            "--browser" => {
                let next = argv.get(i + 1).cloned();
                match next {
                    Some(u) if !u.starts_with("--") => {
                        browser_url = Some(u);
                        i += 2;
                        continue;
                    }
                    _ => browser_url = Some("about:blank".into()),
                }
            }
            "--no-gui" => no_gui = true,
            "--headless" => headless = true,
            "--engine" => {
                if argv.get(i + 1).map(|s| s.as_str()) == Some("bidi") {
                    bidi_engine = true;
                    i += 1;
                } else {
                    log("[main] --engine 只接受 bidi；忽略");
                }
                // 注：Gecko 内核现在自动推断，这个参数只是显式覆盖/向后兼容。
            }
            // 无窗口预览：主桌面上一个窗口都不出现，浏览器/手机打开看和操作
            "--serve" => {
                let next = argv.get(i + 1).and_then(|v| v.parse::<u16>().ok());
                match next {
                    Some(p) => {
                        serve = Some(p);
                        i += 2;
                        continue;
                    }
                    None => serve = Some(7788),
                }
            }
            // 默认"唤起即最小化"：不弹窗、不抢焦点。--front 是给你自己看的时候用的。
            "--front" => front = true,
            // 兼容 Windows 侧参数：Linux 上没有对应行为，收了别报错，也别透传
            "--thumb" | "--pw" => {}
            _ if after_launch && !a.starts_with("--") => extra.push(a.clone()),
            _ => log(&format!("[main] 忽略未知参数 {a}")),
        }
        i += 1;
    }

    if let Some((w, h)) = size {
        DESK_W.store(w as usize, Ordering::Relaxed);
        DESK_H.store(h as usize, Ordering::Relaxed);
    } else if let Ok(v) = std::env::var("AGENTDESK_DESK_SIZE") {
        if let Some((w, h)) = v.split_once('x') {
            if let (Ok(w), Ok(h)) = (w.parse::<usize>(), h.parse::<usize>()) {
                DESK_W.store(w, Ordering::Relaxed);
                DESK_H.store(h, Ordering::Relaxed);
            }
        }
    }

    if selftest {
        std::process::exit(selftest_run(&exe));
    }

    let (pw, ph) = pip_size();
    PW.store(pw as usize, Ordering::Relaxed);
    PH.store(ph as usize, Ordering::Relaxed);

    let mut gui = if no_gui {
        log("[main] --no-gui：不建 PiP 窗口，只提供 ctl 通道");
        None
    } else {
        match x11::Gui::open(pw as u16, ph as u16, "AgentDesk", !front) {
            Ok(g) => Some(g),
            Err(e) => {
                log(&format!("[main] PiP 建不出来（{e}）——降级为无窗口模式，ctl 仍可用"));
                None
            }
        }
    };

    // 全局热键：默认 Ctrl+Alt+D 召回/收起。抓不到（被别的程序占了）就降级为
    // "只能通过 ctl show/hide 或窗口管理器切换"，并明确写进日志。
    let (hk_mods, hk_code) = if let Some(g) = gui.as_ref() {
        let (mods, key) = parse_hotkey(
            &std::env::var("AGENTDESK_HOTKEY").unwrap_or_else(|_| "ctrl+alt+d".into()),
        );
        match g.keycode_of(&key) {
            Some(code) => {
                g.grab_hotkey(mods, &key);
                (Some(mods), Some(code))
            }
            None => {
                log(&format!("[gui] 热键键名 {key} 在本机键盘映射里找不到"));
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    let hotkey = match (hk_mods, hk_code) {
        (Some(m), Some(c)) => Some((m, c)),
        _ => None,
    };

    // 参数解析完才能定会话名（必须在任何模块写文件之前）
    let sn = session_name.clone().unwrap_or_else(|| {
        std::env::var("AGENTDESK_SESSION").unwrap_or_else(|_| format!("pid{}", std::process::id()))
    });
    std::env::set_var("AGENTDESK_SESSION", &sn);
    crate::util::set_session(&sn);
    log(&format!(
        "[main] 会话 {} 私有目录 {}",
        crate::util::session(),
        crate::util::session_dir().display()
    ));

    // 上次被强杀留下的开关先还原，避免把人家的会话一直挂在无障碍模式上
    a11y::restore_if_dirty();
    // 必须在 spawn 之前：GTK 在启动时才决定要不要接 AT-SPI（晚一步就得重启应用）
    if a11y_on {
        a11y::ensure_enabled();
    }

    let mut tasks = Vec::new();
    for id in 0..task_count {
        match spawn_task(id, &exe, &extra, &spawns, browser_url.as_deref(), headless, bidi_engine) {
            Some(t) => tasks.push(t),
            None => log(&format!("[task{id}] 起不来，跳过")),
        }
    }
    if tasks.is_empty() {
        log("[main] 一个任务都没起来，退出");
        return;
    }
    let app = Arc::new(Mutex::new(App { tasks }));

    let app_ctl = app.clone();
    std::thread::spawn(move || ctl::serve(app_ctl));

    if let Some(port) = serve {
        let app_http = app.clone();
        let token = http::make_token();
        std::thread::spawn(move || http::serve(app_http, port, token));
    }

    let trace = std::env::var("AGENTDESK_TRACE").ok().as_deref() == Some("1");
    let mut last_grab = Instant::now() - Duration::from_secs(1);
    let mut last_capture = Instant::now() - Duration::from_secs(1);
    let mut last_active = usize::MAX;
    let mut title = String::new();
    let mut last_sent: Option<(u16, u16, Vec<u8>)> = None;
    let mut sent_frames: u64 = 0;
    let mut skipped_frames: u64 = 0;

    while !QUIT.load(Ordering::Relaxed) && !TERM.load(Ordering::Relaxed) {
        // 事件优先：先把输入处理完再抓帧，点击手感才跟得上
        if let Some(g) = gui.as_mut() {
            let mut events = Vec::new();
            while let Some(ev) = g.poll() {
                events.push(ev);
            }
            for ev in events {
                handle_event(&app, g, ev, hotkey);
            }
            // ctl 发来的显示/收起请求
            match SHOW_REQ.swap(0, Ordering::Relaxed) {
                1 => g.activate(),
                2 => {
                    let _ = g.iconify();
                }
                _ => {}
            }
            if g.closed {
                log("[main] PiP 窗口被关闭，退出");
                break;
            }
            PW.store(g.w as usize, Ordering::Relaxed);
            PH.store(g.h as usize, Ordering::Relaxed);
        }

        let active = {
            let a = app.lock().unwrap();
            ACTIVE.load(Ordering::Relaxed).min(a.tasks.len().saturating_sub(1))
        };

        if active != last_active {
            if let Some(g) = gui.as_ref() {
                let label = app.lock().unwrap().tasks.get(active).map(|t| t.label.clone());
                if let Some(label) = label {
                    let t_title = format!("AgentDesk · 任务{} · {}", active + 1, label);
                    if t_title != title {
                        g.set_title(&t_title);
                        title = t_title;
                    }
                }
            }
            last_active = active;
            last_grab = Instant::now() - Duration::from_secs(1);
            last_sent = None;
        }

        // 抓帧：只抓活动任务，限速。锁的粒度是"取到 Arc 就放"，
        // X 往返全程不持有 App 锁。
        if last_grab.elapsed() >= Duration::from_millis(100) {
            last_grab = Instant::now();
            let t = {
                let a = app.lock().unwrap();
                a.tasks.get(active).map(|t| (t.xs.clone(), t.last.clone()))
            };
            if let Some((Some(xs), last_cell)) = t {
                let force = last_capture.elapsed() >= Duration::from_secs(1);
                let grabbed = xs.lock().ok().and_then(|mut d| {
                    // XDamage：没变化就别做 5.7MB 的 XGetImage。
                    // 每秒强制抓一次兜底（光标是我们自己画的，不产生 XDamage）。
                    let dirty = d.poll_damage();
                    if !dirty && !force {
                        return None;
                    }
                    let mut s = d.grab().ok()?;
                    let (cx, cy) = d.pointer();
                    x11::draw_cursor(&mut s.data, s.w, s.h, cx, cy);
                    d.clear_damage();
                    last_capture = Instant::now();
                    Some(s)
                });
                if let Some(shot) = grabbed {
                    // 真有变化才发给显示端：X11 没有 DWM 缩略图那种零成本合成，
                    // 每帧都是一次 1MB 级的 PutImage，静止画面反复发等于白烧带宽
                    // （实测这种无节制的发法会把主线程堵在发送上，整个进程失去响应）。
                    let changed = match &last_sent {
                        Some((w, h, data)) => {
                            *w as usize != shot.w || *h as usize != shot.h || data != &shot.data
                        }
                        None => true,
                    };
                    if changed {
                        if let Some(g) = gui.as_ref() {
                            // 最小化时不贴图：抓帧必须继续（ctl frame / agent 观察都靠它），
                            // 但往一个不可见的窗口上发 1MB 级 PutImage 纯属浪费。
                            // 召回时 Expose 会拿 last 重画，不会缺帧。
                            if g.viewable {
                                let dst = x11::fit_rect(g.w, g.h, shot.w as u16, shot.h as u16);
                                g.blit(shot.w, shot.h, &shot.data, dst);
                            }
                        }
                        last_sent = Some((shot.w as u16, shot.h as u16, shot.data.clone()));
                        sent_frames += 1;
                    } else {
                        skipped_frames += 1;
                    }
                    if let Ok(mut l) = last_cell.lock() {
                        *l = Some(shot);
                    }
                }
            }
            let total = sent_frames + skipped_frames;
            if trace && total > 0 && total % 20 == 0 {
                log(&format!(
                    "[trace] 已发送 {sent_frames} 帧，跳过 {skipped_frames} 帧（内容未变）"
                ));
            }
        }

        std::thread::sleep(Duration::from_millis(15));
    }

    log(&format!(
        "[main] 退出，共发送 {sent_frames} 帧、跳过 {skipped_frames} 帧；回收任务"
    ));
    let mut a = app.lock().unwrap();
    for t in a.tasks.iter_mut() {
        if let Some(mut c) = t.child.take() {
            // 先整组 TERM（让浏览器有机会自己收尾），再兜底 KILL 组长
            xvfb::kill_group(c.id(), 15);
            std::thread::sleep(std::time::Duration::from_millis(150));
            xvfb::kill_group(c.id(), 9);
            let _ = c.kill();
            let _ = c.wait();
        }
        for c in t.spawns.iter_mut() {
            xvfb::kill_group(c.id(), 9);
            let _ = c.kill();
            let _ = c.wait();
        }
    }
    a.tasks.clear();
    drop(a);
    if a11y_on {
        a11y::restore_on_exit();
    }
    log("[main] 已退出");
}

fn handle_event(
    app: &Arc<Mutex<App>>,
    gui: &mut x11::Gui,
    ev: x11rb::protocol::Event,
    hotkey: Option<(xproto::ModMask, u8)>,
) {
    use x11rb::protocol::Event;
    match ev {
        Event::MapNotify(_) => gui.viewable = true,
        // 用户从任务栏/Alt-Tab 点回来时，把 1x1 透明的"收起态"还原成正常窗口。
        // 没有这一条，从任务栏召回会得到一个看不见的窗口。
        Event::FocusIn(_) => {
            if gui.is_parked() {
                gui.activate();
            }
        }
        Event::UnmapNotify(_) => gui.viewable = false,
        Event::Error(e) => {
            // 抓热键被占用之类会以 X 错误的形式回来，别静默吞掉
            log(&format!(
                "[gui] X 错误：code={} major={} minor={}",
                e.error_code, e.major_opcode, e.minor_opcode
            ));
        }
        Event::Expose(e) => {
            if e.count == 0 {
                // 重画：把缓存最后一帧再贴一次。必须**先取数据、后贴**，
                // 不能一边握着锁一边走 X 往返。
                let shot = {
                    let a = app.lock().unwrap();
                    let idx = ACTIVE.load(Ordering::Relaxed).min(a.tasks.len().saturating_sub(1));
                    a.tasks
                        .get(idx)
                        .and_then(|t| t.last.lock().ok().and_then(|g| g.clone()))
                };
                if let Some(s) = shot {
                    let dst = x11::fit_rect(gui.w, gui.h, s.w as u16, s.h as u16);
                    gui.blit(s.w, s.h, &s.data, dst);
                }
            }
        }
        Event::ConfigureNotify(e) => {
            // 收起态下窗口是 1x1，这时候的尺寸不能当客户区用，否则还原时会还原成 2x2
            if !gui.is_parked() {
                gui.w = e.width;
                gui.h = e.height;
            }
        }
        Event::KeyPress(e) => {
            // 全局热键：抓在 root 上，事件里的 window 是 root，和窗口内的按键区分开
            if let Some((mods, code)) = hotkey {
                let mods_u16: u16 = mods.into();
                if e.detail == code && (e.state.bits() & 0x0f) == mods_u16 {
                    gui.toggle();
                    return;
                }
            }
            forward_key(app, gui, e.detail, e.state.bits(), true)
        }
        Event::KeyRelease(e) => forward_key(app, gui, e.detail, e.state.bits(), false),
        Event::ButtonPress(e) => {
            let (x, y) = (e.event_x as i32, e.event_y as i32);
            // 先定位再按下：X 里"指针位置"和"按键"是两件独立的事，
            // 不先 FakeMotion 的话，点击会落在上一次的位置上。
            let Some((dx, dy)) = map_point_for_active(app, gui, x, y) else {
                return;
            };
            with_desk(app, |d| {
                d.move_to(dx, dy);
                d.button(button_of(e.detail), true);
            });
        }
        Event::ButtonRelease(e) => {
            with_desk(app, |d| d.button(button_of(e.detail), false));
        }
        _ => {}
    }
}

fn button_of(detail: u8) -> u8 {
    match detail {
        2 => 2,
        3 => 3,
        _ => 1,
    }
}

/// 取到活动任务的桌面连接再动手。**闭包里不要再锁 App**——
/// 上一版就是 `with_desk` 持锁 + 闭包里调 `map()` 又锁一次，直接自锁死。
fn with_desk<F: FnOnce(&x11::Desk)>(app: &Arc<Mutex<App>>, f: F) {
    let xs = {
        let a = app.lock().unwrap();
        let idx = ACTIVE.load(Ordering::Relaxed).min(a.tasks.len().saturating_sub(1));
        a.tasks.get(idx).map(|t| t.xs.clone())
    };
    if let Some(Some(xs)) = xs {
        if let Ok(d) = xs.lock() {
            f(&d);
        }
    }
}

fn map_point_for_active(app: &Arc<Mutex<App>>, gui: &x11::Gui, x: i32, y: i32) -> Option<(i32, i32)> {
    let (w, h) = {
        let a = app.lock().unwrap();
        let idx = ACTIVE.load(Ordering::Relaxed).min(a.tasks.len().saturating_sub(1));
        a.tasks.get(idx).map(|t| t.size())?
    };
    x11::map_point(gui.w, gui.h, w, h, x, y)
}

fn forward_key(app: &Arc<Mutex<App>>, gui: &x11::Gui, code: u8, state: u16, down: bool) {
    let shift = state & 0x1 != 0;
    let Some(ks) = gui.keysym_of(code, shift) else {
        log(&format!("[input] keycode {code} 翻译不出 keysym，丢弃"));
        return;
    };
    with_desk(app, |d| {
        if !d.key_sym(ks, down) {
            log(&format!("[input] 桌面键盘映射里没有 keysym 0x{ks:x}"));
        }
    });
}

/// 非 Chromium 内核：不写 DevToolsActivePort，CDP 客户端接不上。
fn is_non_chromium(exe: &str) -> bool {
    let n = exe.to_ascii_lowercase();
    ["firefox", "librewolf", "waterfox", "safari", "webkit"].iter().any(|k| n.contains(k))
}

/// 浏览器候选/发现统一在 browser.rs；这里只把发现结果转成 (路径, 是否显式)。
/// 两份实现曾经漂移过（Python 侧修了 wrapper 误判、Rust 侧没有），现在只有一份。
fn browser_candidates() -> Vec<(String, bool)> {
    let explicit = std::env::var("AGENTDESK_BROWSER")
        .map(|v| !v.trim().is_empty()).unwrap_or(false);
    browser::discover()
        .into_iter()
        .map(|b| (b.real.to_string_lossy().into_owned(), explicit))
        .collect()
}

/// 起 Firefox 的 WebDriver BiDi remote agent，返回 (进程, BiDi 端口)。
fn spawn_firefox_bidi(id: usize, exe: &str, url: &str, headless: bool) -> Option<(Child, u16)> {
    let tag = format!("agentdesk_bidi_{}_{}", std::process::id(), id);
    let profile = std::env::temp_dir().join(&tag);
    let _ = std::fs::create_dir_all(&profile);
    let log_path = std::env::temp_dir().join(format!("{tag}.log"));
    let log_file = std::fs::File::create(&log_path).ok()?;
    let log_err = log_file.try_clone().ok()?;
    let mut cmd = std::process::Command::new(exe);
    xvfb::die_with_parent(&mut cmd);
    if headless { cmd.env_remove("DISPLAY").env("MOZ_HEADLESS", "1"); }
    let mut child = cmd.arg("--headless").arg("--no-remote")
        .arg("--remote-debugging-port=0").arg("--remote-allow-origins=*")
        .arg(format!("--profile={}", profile.display())).arg(url)
        .stdout(Stdio::from(log_file)).stderr(Stdio::from(log_err))
        .spawn().ok()?;
    let t0 = std::time::Instant::now();
    while t0.elapsed() < std::time::Duration::from_secs(15) {
        if let Ok(txt) = std::fs::read_to_string(&log_path) {
            if let Some(port) = parse_bidi_port(&txt) {
                log(&format!("[task{id}] Firefox BiDi 端口 {port}（Gecko/WebDriver BiDi，非 CDP）"));
                return Some((child, port));
            }
        }
        if child.try_wait().ok().flatten().is_some() { break; }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    let _ = child.kill(); let _ = child.wait();
    None
}

/// 从 Firefox 日志解析 BiDi 端口。
fn parse_bidi_port(txt: &str) -> Option<u16> {
    for line in txt.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(pos) = lower.find("webdriver bidi listening on") {
            let rest = &line[pos + "webdriver bidi listening on".len()..];
            if let Some(p) = rest.rsplit(':').next() {
                if let Ok(port) = p.trim().trim_end_matches('/').parse::<u16>() {
                    return Some(port);
                }
            }
        }
    }
    None
}

/// 起一个 Chromium 系浏览器并等它就绪，返回 (进程, CDP 端口)。
/// `display` 为空是**显式**的 headless 请求（--headless），不是忘了传。
///
/// 双向探测：
/// - 正向：逐个候选启动，以"写出 DevToolsActivePort"为内核判据（不看名字）
/// - 反向：命中非 Chromium 内核（firefox 等）时明确报协议不兼容 + 给出可操作建议
/// - 兜底：全部失败时列清探测过的路径与失败原因，不静默
fn spawn_browser(id: usize, url: &str, size: (u32, u32), display: &str, bidi_engine: bool) -> Option<(Child, u16, bool)> {
    let headless = display.is_empty();
    if headless {
        log(&format!("[task{id}] headless 浏览器：不设 DISPLAY，用 --headless=new + CDP"));
    }
    let candidates = browser_candidates();
    if candidates.is_empty() {
        log(&format!(
            "[task{id}] 没找到任何浏览器候选。设 AGENTDESK_BROWSER=/path/to/browser 显式指定，\
             或安装 chromium/edge。注意：Firefox 是 Gecko 内核，不提供 CDP，本版不支持。"
        ));
        return None;
    }

    let base = std::env::temp_dir().join(format!(
        "agentdesk_browser_{}_{}_{}",
        crate::util::session(), std::process::id(), id
    ));
    let mut tried: Vec<String> = Vec::new();

    for (idx, (exe, explicit)) in candidates.iter().enumerate() {
        let profile = base.join(format!("candidate{idx}"));
        let _ = std::fs::create_dir_all(&profile);

        // 反向探测：非 Chromium 内核直接判死，不浪费 15 秒等一个永远不会来的端口
        if is_non_chromium(&exe.to_ascii_lowercase()) {
            // Firefox 有独立协议（WebDriver BiDi），走另一条路，不走 CDP 端口探测。
            if browser::is_gecko(&exe.to_ascii_lowercase()) {
                // 自动推断：Gecko 内核必然走 BiDi，不需要用户记 --engine bidi
                if let Some((c, port)) = spawn_firefox_bidi(id, exe, url, headless) {
                    return Some((c, port, true));
                }
                tried.push(format!("{exe}: BiDi remote agent 没起来"));
                if *explicit { break; }
                continue;
            }
            let reason = format!(
                "{} 是 Gecko/WebKit 内核，不写 DevToolsActivePort；CDP 客户端接不上。\
                 加 --engine bidi 走 WebDriver BiDi（Firefox 支持），或换 Chromium 系浏览器。",
                exe
            );
            log(&format!("[task{id}] 内核不兼容：{reason}"));
            tried.push(format!("{exe}: 内核不兼容（非 Chromium，未启用 --engine bidi）"));
            if *explicit {
                log(&format!("[task{id}] 用户显式指定的浏览器不兼容，硬失败（不跳到下一个）"));
                break;
            }
            continue;
        }

        let mut cmd = std::process::Command::new(exe);
        xvfb::die_with_parent(&mut cmd);
        if headless {
            cmd.env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("XDG_SESSION_TYPE")
                .arg("--headless=new")
                .arg("--no-sandbox");
        } else {
            cmd.env("DISPLAY", display)
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("XDG_SESSION_TYPE");
        }
        let mut child = match cmd
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-gpu")
            .arg("--disable-dev-shm-usage")
            .arg(format!("--window-size={},{}", size.0, size.1))
            .arg(url)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                tried.push(format!("{exe}: 启动失败 err={e}"));
                log(&format!("[task{id}] 启动 {exe} 失败 err={e}"));
                if *explicit { break; }
                continue;
            }
        };

        // 正向探测：端口文件出现 = Chromium 内核认了这套参数
        let f = profile.join("DevToolsActivePort");
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(12) {
            if let Ok(txt) = std::fs::read_to_string(&f) {
                if let Some(p) = txt.lines().next().and_then(|l| l.trim().parse::<u16>().ok()) {
                    log(&format!("[task{id}] 浏览器 CDP 端口 {p}（{exe}，内核探测通过）"));
                    return Some((child, p, false));
                }
            }
            // 进程提前退出就不用等满 12 秒
            if child.try_wait().ok().flatten().is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
        tried.push(format!("{exe}: 12s 内没写出 DevToolsActivePort（非 Chromium 内核或启动参数被拒）"));
        log(&format!("[task{id}] {exe} 内核探测失败，试下一个"));
        // 这个候选的进程可能还活着（只是没开调试端口），收掉再试下一个
        let _ = child.kill();
        let _ = child.wait();
        if *explicit { break; }
    }

    // 兜底：把探测过什么、为什么失败全列出来
    let explicit_failed = candidates.first().map(|(_, e)| *e).unwrap_or(false);
    log(&format!(
        "[task{id}] {}。探测记录：{}。\
         兜底：设 AGENTDESK_BROWSER=<chromium 系绝对路径> 指定一个 Chromium 内核浏览器；\
         或检查该浏览器是否禁用了 --remote-debugging-port。",
        if explicit_failed { "用户显式指定的浏览器探测失败，不降级到别的候选" } else { "所有浏览器候选都失败" },
        tried.join(" | ")
    ));
    None
}

/// headless 任务：不建 Xvfb、不建 X 连接，只起一个 `--headless=new` 浏览器。
/// 所有页面语义命令（snapshot/click/type/net/har/fctx…）走 CDP，与 X 无关；
/// 依赖 X 的命令（state/read/key/vshot/frame…）在 ctl 层明确拒绝。
fn spawn_task_headless(id: usize, url: &str, w: u32, h: u32, bidi_engine: bool) -> Option<Task> {
    let (mut child, port, bidi_detected) = spawn_browser(id, url, (w, h), "", bidi_engine)?;
    if port == 0 {
        log(&format!("[task{id}] headless 浏览器调试端口没就绪"));
        return None;
    }
    let bidi = if bidi_detected {
        match bidi::Bidi::connect(port) {
            Ok(b) => {
                log(&format!("[task{id}] BiDi 客户端就绪（WebDriver BiDi，非 CDP）"));
                Some(Arc::new(Mutex::new(b)))
            }
            Err(e) => {
                log(&format!("[task{id}] BiDi 客户端连不上：{e}"));
                let _ = child.kill();
                return None;
            }
        }
    } else {
        None
    };
    log(&format!(
        "[task{id}] headless 就绪：{} 端口 {port}，无 Xvfb / 无 X11 连接",
        if bidi_detected { "BiDi" } else { "CDP" }
    ));
    Some(Task {
        id,
        label: format!("headless-{id}"),
        desk: None,
        xs: None,
        child: Some(child),
        spawns: Vec::new(),
        last: Arc::new(Mutex::new(None)),
        browser: Some(port),
        cdp: Arc::new(Mutex::new(None)),
        bidi,
    })
}

fn spawn_task(
    id: usize,
    exe: &str,
    extra: &[String],
    spawns: &[String],
    browser_url_for_task: Option<&str>,
    headless: bool,
    bidi_engine: bool,
) -> Option<Task> {
    let (w, h) = desk_size();
    // AGENTDESK_BROWSER 指向 Gecko 时自动视为 headless+BiDi：
    // Firefox 不需要 Xvfb，也不该被 Xvfb 缺失挡住（实测事故）。
    let gecko_selected = std::env::var("AGENTDESK_BROWSER")
        .map(|p| browser::is_gecko(&p.to_ascii_lowercase())).unwrap_or(false);
    let auto_bidi = gecko_selected || bidi_engine;
    if (headless || auto_bidi) && browser_url_for_task.is_none() {
        log(&format!("[task{id}] headless/BiDi 模式需要 --browser；没有 X 桌面时窗口程序起不来"));
        return None;
    }
    if headless || auto_bidi {
        return spawn_task_headless(id, browser_url_for_task.unwrap(), w, h, auto_bidi);
    }
    let desk = match xvfb::Desk::start(w, h) {
        Ok(d) => d,
        Err(e) => {
            log(&format!("[task{id}] {e}"));
            return None;
        }
    };
    let xs = match x11::Desk::open(&desk.name) {
        Ok(d) => d,
        Err(e) => {
            log(&format!("[task{id}] {e}"));
            return None;
        }
    };
    let label = std::path::Path::new(exe)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| exe.to_string());

    // 裸 Xvfb 上没有窗口管理器，也没有发行版预置的 X 资源；xterm 走核心字体时
    // 会"窗口在、内容全黑"（实测：不加 -fa 抓到的是纯黑 2 色图）。
    // 默认目标补一份 Xft 字体参数；用户显式给了参数就完全尊重用户。
    let args: Vec<String> = if extra.is_empty() && exe.ends_with("xterm") {
        ["-fa", "DejaVu Sans Mono", "-fs", "12"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        extra.to_vec()
    };

    let mut browser_port: Option<u16> = None;
    let child = if let Some(url) = browser_url_for_task {
        // 浏览器模式：进程换成 Chromium 系，并开 CDP
        match spawn_browser(id, url, (w, h), &desk.name, bidi_engine) {
            Some((c, port, _bidi)) => {
                browser_port = if port > 0 { Some(port) } else { None };
                Some(c)
            }
            None => {
                log(&format!(
                    "[task{id}] 找不到 Chromium 系浏览器（edge/chrome/chromium）"
                ));
                None
            }
        }
    } else {
        let mut cmd = Command::new(exe);
        xvfb::die_with_parent(&mut cmd);
        match cmd
            .args(&args)
            .env("DISPLAY", &desk.name)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_SESSION_TYPE")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => {
                log(&format!(
                    "[task{id}] 已启动 {exe} pid={} on {}",
                    c.id(),
                    desk.name
                ));
                Some(c)
            }
            Err(e) => {
                log(&format!("[task{id}] 启动 {exe} 失败：{e}"));
                None
            }
        }
    };

    let mut sp = Vec::new();
    for s in spawns {
        let mut c2 = Command::new(s);
        xvfb::die_with_parent(&mut c2);
        match c2
            .env("DISPLAY", &desk.name)
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => {
                log(&format!("[task{id}] 同显示进程 {s} pid={}", c.id()));
                sp.push(c);
            }
            Err(e) => log(&format!("[task{id}] 同显示进程 {s} 失败：{e}")),
        }
    }

    // 没有窗口管理器 ⇒ 没人替你设焦点，不显式设的话应用窗口在、字打不进去。
    let _ = xs.focus_any(4000);

    Some(Task {
        id,
        label,
        desk: Some(desk),
        xs: Some(Arc::new(Mutex::new(xs))),
        child,
        spawns: sp,
        last: Arc::new(Mutex::new(None)),
        browser: browser_port,
        cdp: Arc::new(Mutex::new(None)),
        bidi: None,
    })
}

fn desk_size() -> (u32, u32) {
    (
        DESK_W.load(Ordering::Relaxed) as u32,
        DESK_H.load(Ordering::Relaxed) as u32,
    )
}

fn pip_size() -> (i32, i32) {
    if let Ok(v) = std::env::var("AGENTDESK_WIN") {
        if let Some((w, h)) = v.split_once('x') {
            if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                return (w, h);
            }
        }
    }
    (1100, 760)
}

pub fn active_index() -> usize {
    ACTIVE.load(Ordering::Relaxed)
}

pub fn set_active(i: usize) {
    ACTIVE.store(i, Ordering::Relaxed);
}

/// 解析 "ctrl+alt+d" 这种写法。认的修饰键：ctrl/control、alt/meta、shift、super/win。
pub fn parse_hotkey(spec: &str) -> (xproto::ModMask, String) {
    let mut mods = xproto::ModMask::default();
    let mut key = String::from("d");
    for tok in spec.split('+') {
        let t = tok.trim().to_ascii_lowercase();
        match t.as_str() {
            "" => {}
            "ctrl" | "control" => mods |= xproto::ModMask::CONTROL,
            "alt" | "meta" => mods |= xproto::ModMask::M1,
            "shift" => mods |= xproto::ModMask::SHIFT,
            "super" | "win" | "mod4" => mods |= xproto::ModMask::M4,
            other => key = other.to_string(),
        }
    }
    (mods, key)
}

pub fn request_show(show: bool) {
    SHOW_REQ.store(if show { 1 } else { 2 }, Ordering::Relaxed);
}

pub fn pip_client() -> (u16, u16) {
    (
        PW.load(Ordering::Relaxed) as u16,
        PH.load(Ordering::Relaxed) as u16,
    )
}

/// 自检：起一块桌面 → 起目标程序 → 等首帧 → 打字 → 再抓帧比对 → 点击。
/// 这不是"跑通了"的自证，是"链路每一段都真的动了"的证明：
/// 抓帧不变 = 注入没生效或抓错窗口；帧全黑 = 抓帧路径坏了。
fn selftest_run(exe: &str) -> i32 {
    let mut fail = 0;
    let mut say = |ok: bool, who: &str, detail: String| {
        println!("{} {who}：{detail}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            fail += 1;
        }
    };

    let desk = match xvfb::Desk::start(1024, 640) {
        Ok(d) => d,
        Err(e) => {
            println!("FAIL 起桌面：{e}");
            return 1;
        }
    };
    say(true, "起桌面", format!("{} 1024x640", desk.name));

    let xs = match x11::Desk::open(&desk.name) {
        Ok(d) => d,
        Err(e) => {
            println!("FAIL 连桌面：{e}");
            return 1;
        }
    };

    let st_args: Vec<String> = if exe.ends_with("xterm") {
        ["-fa", "DejaVu Sans Mono", "-fs", "12"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        Vec::new()
    };
    let mut child = match Command::new(exe)
        .args(&st_args)
        .env("DISPLAY", &desk.name)
        .env_remove("WAYLAND_DISPLAY")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            println!("FAIL 启动 {exe}：{e}");
            return 1;
        }
    };
    say(true, "启动目标", format!("{exe} pid={}", child.id()));

    let win = xs.focus_any(5000);
    say(win.is_some(), "窗口与焦点", format!("{:?}", win));
    if win.is_none() {
        let _ = child.kill();
        return 1;
    }

    // 等首帧：从 map 到真的画出内容有时间差（字体加载、首帧重绘）。
    // 固定 sleep 会变成 flaky 测试；按"画面不再是纯色"来等才可靠。
    let (a, colors) = match grab_when_painted(&xs, 5000) {
        Some(v) => v,
        None => {
            println!("FAIL 抓帧：5s 内画面始终是纯色（没画出来，或抓错了 drawable）");
            let _ = child.kill();
            return 1;
        }
    };
    say(colors > 3, "抓帧", format!("{}x{}，{} 种颜色", a.w, a.h, colors));

    let _ = xs.type_text("echo AGENTDESK_OK");
    let _ = xs.key_name("enter", true);
    let _ = xs.key_name("enter", false);
    std::thread::sleep(Duration::from_millis(700));

    let b = match xs.grab() {
        Ok(s) => s,
        Err(e) => {
            println!("FAIL 二次抓帧：{e}");
            let _ = child.kill();
            return 1;
        }
    };
    let diff = diff_ratio(&a, &b);
    say(diff > 0.001, "键入生效", format!("画面变化 {:.2}%", diff * 100.0));

    xs.move_to(200, 200);
    xs.button(1, true);
    xs.button(1, false);
    let ptr = xs.pointer();
    say(ptr == (200, 200), "点击/指针", format!("指针停在 {ptr:?}"));

    // 非 ASCII：要么真的注进去了（画面必须变），要么显式报"跳过"。
    // 不允许"声称成功了但画面没动"——那是 silent lie，比丢字更坏。
    let before = xs.grab().ok();
    match xs.type_text("中文") {
        Ok((ok, skipped)) => {
            std::thread::sleep(Duration::from_millis(500));
            let changed = match (&before, xs.grab().ok()) {
                (Some(a), Some(b)) => diff_ratio(a, &b) > 0.0002,
                _ => false,
            };
            let good = if ok > 0 { changed } else { skipped == 2 };
            say(
                good,
                "非 ASCII 注入",
                format!("ok={ok} skipped={skipped} 画面变化={changed}"),
            );
        }
        Err(e) => say(false, "非 ASCII 注入", e),
    }

    let _ = child.kill();
    let _ = child.wait();
    println!("---- selftest 结束，失败 {fail} 项 ----");
    if fail == 0 {
        0
    } else {
        1
    }
}

fn grab_when_painted(xs: &x11::Desk, timeout_ms: u64) -> Option<(x11::Shot, usize)> {
    let t0 = Instant::now();
    loop {
        if let Ok(s) = xs.grab() {
            let n = distinct_colors(&s);
            if n > 3 {
                return Some((s, n));
            }
        }
        if t0.elapsed().as_millis() as u64 > timeout_ms {
            return None;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn distinct_colors(s: &x11::Shot) -> usize {
    let mut set = std::collections::HashSet::new();
    for px in s.data.chunks_exact(4).step_by(37) {
        set.insert([px[0], px[1], px[2]]);
        if set.len() > 64 {
            break;
        }
    }
    set.len()
}

fn diff_ratio(a: &x11::Shot, b: &x11::Shot) -> f64 {
    if a.w != b.w || a.h != b.h {
        return 1.0;
    }
    let mut changed = 0usize;
    let mut total = 0usize;
    for (pa, pb) in a.data.chunks_exact(4).zip(b.data.chunks_exact(4)) {
        total += 1;
        if (pa[0] as i32 - pb[0] as i32).abs() > 8
            || (pa[1] as i32 - pb[1] as i32).abs() > 8
            || (pa[2] as i32 - pb[2] as i32).abs() > 8
        {
            changed += 1;
        }
    }
    changed as f64 / total.max(1) as f64
}
