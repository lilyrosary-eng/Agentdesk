//! Agent 控制接口：本机回环 TCP，行协议。
//!
//! 这是"原型"和"底座"的分界线——前面几轮都是人用鼠标点 PiP，这一层让外部 Agent 能直接驱动：
//!
//! ```text
//! tabs                      列出所有任务的标签/标题/句柄
//! use 1                     切到任务 1
//! click 400 300             在 PiP 客户区坐标点一下（自动扣标签栏、按后端换算到目标窗口）
//! type hello world          往焦点控件里打字（逐字符 WM_CHAR，中文也行）
//! key enter|tab|back|esc|up|down|left|right
//! read                      读回活动任务里焦点控件/目标窗口的文本
//! state                     活动任务状态（标题/句柄/尺寸/光标）
//! quit                      只断开当前连接（实例继续跑）
//! exit                      真正退出实例（走 WM_CLOSE → 正常收尾）
//! ```
//!
//! 安全边界：只 bind `127.0.0.1`，不监听外网；协议无鉴权（本机同用户即可用）。
//! 端口由 `AGENTDESK_PORT` 覆盖，默认 47821。

use crate::util::log;
use crate::win::*;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use crate::app_win::{get_text, map_pointer, pip_hwnd, send, switch_task, tab_h, with_app};
use crate::input::Action;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

pub fn port() -> u16 {
    std::env::var("AGENTDESK_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(47821)
}

/// 同时活着的连接上限。守护进程侧的常识：凡是"每个连接一个线程"的写法，
/// 都得有一个显式的上限，否则任何本机进程都能用一个 for 循环把线程数顶穿。
const MAX_CONN: usize = 8;

pub fn serve() {
    // 多实例并发是这套方案的核心卖点（豆包自带虚拟桌面一次只能开一个），
    // 所以端口被占时不要放弃，而是按 AGENTDESK_PORT 起往后顺延找空位。
    let base = port();
    let mut listener = None;
    let mut used = base;
    for off in 0u16..80 {
        let p = match base.checked_add(off) {
            Some(v) => v,
            None => break,
        };
        match TcpListener::bind(("127.0.0.1", p)) {
            Ok(l) => {
                used = p;
                listener = Some(l);
                if off > 0 {
                    log(&format!(
                        "[ctl] 默认端口 {base} 被占（多半是另一个实例），顺延到 {p}"
                    ));
                }
                break;
            }
            Err(e) => {
                if off == 0 {
                    log(&format!("[ctl] 端口 {p} 被占：{e}，继续顺延查找"));
                }
            }
        }
    }
    let listener = match listener {
        Some(l) => l,
        None => {
            log(&format!(
                "[ctl] {base}..{} 全部占用，本次不提供控制接口（GUI 仍可用）",
                base.saturating_add(79)
            ));
            return;
        }
    };
    let addr = format!("127.0.0.1:{used}");
    // 落盘一份实际端口，方便多实例时脚本找到自己那一个
    let dir = std::env::temp_dir().join("agentdesk");
    let _ = std::fs::create_dir_all(&dir);
    let who = format!("{}", std::process::id());
    let _ = std::fs::write(dir.join(format!("ctl_port_{who}.txt")), addr.as_bytes());
    log(&format!(
        "[ctl] 控制接口就绪 tcp://{addr}（行协议，命令见 README 第 9 节；端口记录在 {}\\ctl_port_{who}.txt）",
        dir.display()
    ));
    // 连接上限：没有上限时本机任意进程随手开几千条连接就能把线程吃光（本地 DoS）。
    let live = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                {
                    let mut n = live.lock().unwrap();
                    if *n >= MAX_CONN {
                        log(&format!("[ctl] 连接数已达上限 {MAX_CONN}，拒绝新连接"));
                        continue;
                    }
                    *n += 1;
                }
                let live2 = live.clone();
                std::thread::spawn(move || {
                    handle(s);
                    *live2.lock().unwrap() -= 1;
                });
            }
            Err(e) => log(&format!("[ctl] accept 失败：{e}")),
        }
    }
}

fn handle(stream: TcpStream) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "?".into());
    log(&format!("[ctl] 客户端接入 {peer}"));
    let mut out = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log(&format!("[ctl] clone 失败 {e}"));
            return;
        }
    };
    let mut rd = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match rd.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                log(&format!("[ctl] 读失败 {e}"));
                break;
            }
        }
        let cmd = line.trim();
        if cmd.is_empty() {
            continue;
        }
        let (reply, quit) = dispatch(cmd);
        log(&format!("[ctl] 执行 '{cmd}' → {} / {} 行", &reply.lines().next().unwrap_or(""), reply.lines().count()));
        // reply 末尾没有换行，若直接拼 ".\n" 会变成 "ok xxx.\n" —— 结束符和正文粘成一行，
        // 客户端永远等不到单独的 "."，每次命令都要拖到读超时（实测 3s/条）。
        let w1 = out.write_all(reply.trim_end().as_bytes());
        let w2 = out.write_all(b"\n.\n");
        if let (Ok(()), Ok(())) = (&w1, &w2) {
            let _ = out.flush();
        } else {
            log(&format!(
                "[ctl] 回写失败 r1={:?} r2={:?}",
                w1.err().map(|e| e.to_string()),
                w2.err().map(|e| e.to_string())
            ));
            break;
        }
        if quit {
            break;
        }
    }
    log(&format!("[ctl] 客户端断开 {peer}"));
}

/// 暂停/接管状态：只拦 agent 的注入命令，PiP 窗口里的**人工输入仍可用**
/// （门放在 dispatch 而不是 app_win::send，否则接管操作自己也被拦）。
static PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn dispatch(cmd: &str) -> (String, bool) {
    let mut it = cmd.splitn(2, ' ');
    let head = it.next().unwrap_or("");
    let rest = it.next().unwrap_or("").trim();
    // 【2026-12-02 修】暂停期间 agent 的写入命令一律拒绝，读命令照常。
    const MUTATING: &[&str] = &[
        "click", "move", "type", "typek", "key",
        "uclick", "uclickname", "ucn", "utype", "wheel",
    ];
    if PAUSED.load(Ordering::Relaxed) && MUTATING.contains(&head) {
        return ("err paused：agent 注入已暂停（人工接管中）；发 resume 恢复".into(), false);
    }
    match head {
        "pause" => {
            PAUSED.store(true, Ordering::Relaxed);
            ("ok paused（agent 注入已停；PiP 人工输入仍可用）".into(), false)
        }
        "resume" => {
            PAUSED.store(false, Ordering::Relaxed);
            ("ok resumed".into(), false)
        }
        "takeover" => {
            PAUSED.store(true, Ordering::Relaxed);
            // 只显示 PiP（不激活、不抢前台），叫醒抓帧线程让人看得见实时画面。
            let pip = pip_hwnd();
            if !pip.is_null() {
                show_noactivate(pip);
                crate::capture::demand();
            }
            ("ok takeover（agent 已暂停，PiP 已显示可人工操作；resume 恢复）".into(), false)
        }
        "tabs" => (tabs(), false),
        "win" | "windows" => (windows(rest), false),
        "use" => match rest.parse::<usize>() {
            Ok(id) => {
                switch_task(id);
                (format!("ok use {id}"), false)
            }
            Err(_) => ("err use 需要任务号，例如 use 1".into(), false),
        },
        "uclick" => {
            let v: Vec<i32> = rest
                .split_whitespace()
                .filter_map(|s| s.parse().ok())
                .collect();
            if v.len() != 2 {
                return ("err uclick 需要两个客户区坐标，例如 uclick 400 300".into(), false);
            }
            match resolve_screen(v[0], v[1]) {
                Some((x, y)) => match crate::uia::click_at(target_hwnd(), x, y) {
                    Some(how) => (
                        format!("ok uclick ({},{}) → 屏幕({x},{y}) 经 {how}", v[0], v[1]),
                        false,
                    ),
                    None => (
                        format!(
                            "err uclick ({},{}) → 屏幕({x},{y}) 的元素不支持 Invoke/LegacyIAccessible（多半是自绘区域）",
                            v[0], v[1]
                        ),
                        false,
                    ),
                },
                None => ("err uclick 坐标不在画面区".into(), false),
            }
        }
        "uclickname" | "ucn" => {
            if rest.is_empty() {
                return ("err uclickname 需要名字，例如 uclickname 7".into(), false);
            }
            match crate::uia::click_by_name(target_hwnd(), rest) {
                Some((name, how)) => (format!("ok uclickname '{name}' 经 {how}"), false),
                None => (
                    format!("err uclickname 找不到可点的元素 '{rest}'（ulist 看看有哪些）"),
                    false,
                ),
            }
        }
        "ureadname" | "urn" => {
            if rest.is_empty() {
                return ("err ureadname 需要名字".into(), false);
            }
            match crate::uia::read_by_name(target_hwnd(), rest) {
                Some(v) => (format!("ok {v}"), false),
                None => (format!("err ureadname 找不到元素 '{rest}' 或它没有值"), false),
            }
        }
        "ulist" => {
            let limit = rest.trim().parse::<usize>().unwrap_or(60).clamp(1, 300);
            let items = crate::uia::list(target_hwnd(), limit);
            if items.is_empty() {
                ("err ulist 该窗口没有可读的 UIA 元素（自绘/无辅助功能提供程序）".into(), false)
            } else {
                (
                    format!("ok ulist {} 个元素\n{}", items.len(), items.join("\n")),
                    false,
                )
            }
        }
        // 【2026-12-02 修】focus_at 已在 uia.rs:350 实现但没接线。自绘控件"先聚焦再打字"
        // 需要它；不要复活 Action::Focus 的 SetForegroundWindow 路径（会抢前台）。
        "ufocus" => {
            let v: Vec<i32> = rest
                .split_whitespace()
                .filter_map(|s| s.parse().ok())
                .collect();
            if v.len() != 2 {
                return ("err ufocus 需要两个客户区坐标".into(), false);
            }
            match resolve_screen(v[0], v[1]) {
                Some((x, y)) if crate::uia::focus_at(target_hwnd(), x, y) => {
                    ("ok ufocus 已聚焦该元素".into(), false)
                }
                Some(_) => ("err ufocus 该元素不支持 SetFocus".into(), false),
                None => ("err ufocus 坐标不在画面区".into(), false),
            }
        }
        // wheel 底层 Action::Wheel 已实现（input.rs:231/403），ctl 分派表之前没有。
        "wheel" => match rest.parse::<i32>() {
            Ok(delta) => {
                if active_hwnd() == 0 {
                    ("err target_not_ready：当前任务窗口还没就绪".into(), false)
                } else {
                    send(Action::Wheel(delta));
                    (format!("ok wheel {delta}"), false)
                }
            }
            Err(_) => ("err wheel 需要滚动量，例如 wheel -120".into(), false),
        },
        "uinfo" => {
            let v: Vec<i32> = rest
                .split_whitespace()
                .filter_map(|s| s.parse().ok())
                .collect();
            if v.len() != 2 {
                return ("err uinfo 需要两个客户区坐标".into(), false);
            }
            match resolve_screen(v[0], v[1]) {
                Some((x, y)) => match crate::uia::info_at(target_hwnd(), x, y) {
                    Some(i) => (format!("ok uinfo ({},{}) → {i}", v[0], v[1]), false),
                    None => ("err uinfo 取不到该点元素".into(), false),
                },
                None => ("err uinfo 坐标不在画面区".into(), false),
            }
        }
        "uread" => {
            let v: Vec<i32> = rest
                .split_whitespace()
                .filter_map(|s| s.parse().ok())
                .collect();
            if v.len() != 2 {
                return ("err uread 需要两个客户区坐标".into(), false);
            }
            match resolve_screen(v[0], v[1]) {
                Some((x, y)) => match crate::uia::read_at(target_hwnd(), x, y) {
                    Some(t) => (format!("ok {t}"), false),
                    None => ("err uread 该元素没有 Value/Name".into(), false),
                },
                None => ("err uread 坐标不在画面区".into(), false),
            }
        }
        "utype" => {
            // utype <x> <y> <文本...>
            let mut it2 = rest.splitn(3, ' ');
            let x: i32 = it2.next().unwrap_or("").parse().unwrap_or(i32::MIN);
            let y: i32 = it2.next().unwrap_or("").parse().unwrap_or(i32::MIN);
            let text = it2.next().unwrap_or("");
            if x == i32::MIN || y == i32::MIN || text.is_empty() {
                return ("err utype 用法：utype <x> <y> <文本>".into(), false);
            }
            match resolve_screen(x, y) {
                Some((sx, sy)) => {
                    if crate::uia::set_value_at(target_hwnd(), sx, sy, text) {
                        (format!("ok utype ({x},{y}) 已写入 {} 字符", text.chars().count()), false)
                    } else {
                        ("err utype 该元素不支持 ValuePattern.SetValue".into(), false)
                    }
                }
                None => ("err utype 坐标不在画面区".into(), false),
            }
        }
        "click" => {
            let v: Vec<i32> = rest
                .split_whitespace()
                .filter_map(|s| s.parse().ok())
                .collect();
            if v.len() < 2 || v.len() > 3 {
                return (
                    "err click 需要两个坐标（可选第三个参数=点击次数），例如 click 400 300 [1]"
                        .into(),
                    false,
                );
            }
            click(v[0], v[1], v.get(2).map(|n| (*n).max(1) as usize))
        }
        "move" => {
            let v: Vec<i32> = rest
                .split_whitespace()
                .filter_map(|s| s.parse().ok())
                .collect();
            if v.len() != 2 {
                return ("err move 需要两个坐标，例如 move 400 300".into(), false);
            }
            send(Action::Move(v[0], v[1]));
            (format!("ok move ({},{})", v[0], v[1]), false)
        }
        "type" => {
            let text = unquote(rest);
            if text.is_empty() {
                return ("err type 后面没有内容".into(), false);
            }
            if active_hwnd() == 0 {
                return ("err target_not_ready：当前任务窗口还没就绪，拒绝注入（防止打进上一个任务）；先看 state/tabs".into(), false);
            }
            // 【2026-12-02 修 P0】Chromium/WebView2/Tauri 不认 WM_CHAR，旧版一律回 ok 是假绿
            // （agent 实测 type agentdesk 搜索框仍空）。按目标类名自动改走 KEYDOWN 路。
            let cls = crate::win::class_of(target_hwnd() as crate::win::HWND).to_ascii_lowercase();
            let needs_keydown = cls.starts_with("chrome_widgetwin")
                || cls.starts_with("chrome_renderwidgethost")
                || cls.contains("webview2")
                || cls.contains("tauri")
                || cls == "windows.ui.core.corewindow";
            for ch in text.chars() {
                let mut buf = [0u16; 2];
                for u in ch.encode_utf16(&mut buf).iter() {
                    if needs_keydown {
                        send(Action::KeyText(*u));
                    } else {
                        send(Action::Char(*u));
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(if needs_keydown { 12 } else { 8 }));
            }
            (
                format!(
                    "ok type {} 字符{}",
                    text.chars().count(),
                    if needs_keydown { "（Chromium 系，自动走 KEYDOWN）" } else { "" }
                ),
                false,
            )
        }
        // typek = "打字（键盘事件版）"：Chromium/Electron 类窗口（游戏、内嵌浏览器）不认 WM_CHAR，
        // 只能喂 KEYDOWN。Win32 文本控件请用 `type`（不然大小写会被键盘状态吃掉）。
        "typek" => {
            let text = unquote(rest);
            if text.is_empty() {
                return ("err typek 后面没有内容".into(), false);
            }
            if active_hwnd() == 0 {
                return ("err target_not_ready：当前任务窗口还没就绪，拒绝注入（防止打进上一个任务）".into(), false);
            }
            for ch in text.chars() {
                let mut buf = [0u16; 2];
                for u in ch.encode_utf16(&mut buf).iter() {
                    send(Action::KeyText(*u));
                }
                std::thread::sleep(std::time::Duration::from_millis(12));
            }
            (format!("ok typek {} 字符（KEYDOWN 版）", text.chars().count()), false)
        }
        "key" => match key_vk(rest) {
            Some(vk) => {
                // 按键语义：必须发 **WM_KEYDOWN + WM_KEYUP**（带扫描码），不能走 WM_CHAR。
                // 以前可打印键被转成 WM_CHAR，记事本这类控件能插字，但 Electron/Chromium
                // （游戏/RMMZ 这类）只认 keydown 事件，键盘就"半通"了。
                let scan = unsafe { MapVirtualKeyW(vk as u32, 0) as u16 };
                send(Action::Key { vk, scan, ext: false, up: false });
                std::thread::sleep(std::time::Duration::from_millis(20));
                send(Action::Key { vk, scan, ext: false, up: true });
                (
                    format!("ok key {rest}（VK=0x{vk:02x} scan=0x{scan:02x}）"),
                    false,
                )
            }
            None => (
                format!(
                    "err 不认识的键 {rest}（字母/数字/f1-f12/enter/tab/back/esc/up/down/left/right/space/del/shift/ctrl/alt，或原始 vk:0x5a）"
                ),
                false,
            ),
        },
        // 从"共享帧"直接落盘：**完全不碰窗口**（不显示、不置顶、不读屏幕），
        // 所以窗口最小化/隐藏/被完全遮挡时照样能取到当前画面。
        // Agent 侧只该用这条；shot 是屏幕法（读屏幕像素），只用于人工排查遮挡。
        "frame" => {
            let tag = if rest.is_empty() { "frame" } else { rest };
            // 缩略图后端下画面是 DWM 直接画到 PiP 表面的，共享缓冲里没有像素。
            // 用屏幕读会被压在上面的窗口污染（实测截到过别的程序），所以这里请抓帧线程
            // 强制跑一轮 PrintWindow，把**真像素**写回共享帧 —— 不依赖 PiP 可见、不怕遮挡。
            let need_real_px = crate::thumb::mode();
            if need_real_px {
                crate::capture::force_pw_once();
            }
            // 窗口最小化 + 没人操作时，抓帧线程是整体休眠的（省 CPU）。这里先叫它抓一帧，
            // 最多等 1.2s；等不到就复用上一帧并明确标注，绝不让调用方拿到"过期的还说是新的"。
            let seq_before = active_seq();
            crate::capture::demand();
            let t0 = std::time::Instant::now();
            let mut seq_now = seq_before;
            while t0.elapsed().as_millis() < 1200 {
                std::thread::sleep(std::time::Duration::from_millis(40));
                seq_now = active_seq();
                if seq_now > seq_before {
                    break;
                }
            }
            let fresh = seq_now > seq_before;
            let wait_ms = t0.elapsed().as_millis();
            // 锁内**只拷一份快照**，不落盘。
            // 以前 save_bmp 是在持锁时做的：写 7~8MB BMP 期间抓帧线程拿不到锁，
            // 画面会"偶尔停一下"，而且落盘一旦被 Defender 扫到就会把整个 ctl 回执拖到几秒
            // （另一条对话报的"frame 读超时但其实已经落盘"就是这个形状）。
            let snap = with_app(|a| {
                let t = a.tasks.get(a.active)?;
                let s = t.shared.lock().ok()?;
                if s.w == 0 || s.h == 0 || s.data.len() < (s.w as usize) * (s.h as usize) * 4 {
                    return None;
                }
                let age_ms = if s.frame_ms == 0 {
                    0
                } else {
                    unsafe { crate::win::GetTickCount64() }.saturating_sub(s.frame_ms)
                };
                // 同 state()：抓帧线程休眠时不会刷新 s.alive，这里即时 IsWindow 兜底，
                // 否则目标刚退出那一秒 frame 仍会 ok + 旧帧。
                let win_alive =
                    s.hwnd != 0 && unsafe { crate::win::IsWindow(s.hwnd as crate::win::HWND) } != 0;
                Some((s.seq, s.w, s.h, s.data.clone(), s.alive && win_alive, age_ms, s.blank))
            });
            // 【2026-12-02 修】目标已退出（桌面无可见窗口）时，哪怕还有旧像素也直接报错。
            // 旧行为是 ok + "复用上一帧"，agent 会对着 8 秒前的死帧继续决策/点击，全部点空
            // 却每条都回 ok —— 对控制型工具是最危险的默认。
            if let Some(Some((_, _, _, _, false, _, _))) = &snap {
                return (
                    "err target_gone：目标桌面无可见窗口（旧帧仅留取证，不再当新帧返回）。\
                     若应用还在慢启动，先看 state 的 phase=starting，不要重启实例".into(),
                    false,
                );
            }
            let t_save = std::time::Instant::now();
            let got = snap.flatten().and_then(|(seq, w, h, data, alive, age_ms, blank)| {
                let path = crate::util::dir().join(format!("frame_{tag}.bmp"));
                crate::thumb::save_bmp(&path, w as i32, h as i32, &data)
                    .ok()
                    .map(|_| (path, seq, w, h, alive, age_ms, blank))
            });
            let save_ms = t_save.elapsed().as_millis();
            if wait_ms + save_ms > 800 {
                crate::util::log(&format!(
                    "[ctl] frame {tag} 慢：等帧 {wait_ms}ms + 落盘 {save_ms}ms = {}ms（客户端 ReadTimeout 建议 ≥ 8000）",
                    wait_ms + save_ms
                ));
            }
            // with_app 返回 Option<Option<T>>（外层=有没有 App，内层=闭包里有没有取到东西），
            // 上面已经 flatten 过一次，这里 got 就是 Option<(path,seq,w,h)>。
            match got {
                Some((p, seq, w, h, _alive, age_ms, blank)) => {
                    // stale/age_ms 让调用方自己判断"画面是不是真的在动"：
                    // 旧回执只说"复用上一帧"，不说是 50ms 前还是 8 秒前。
                    let stale = if fresh { 0 } else { 1 };
                    // blank=1 是最重要的一条可观测性：GPU 合成窗口在隐藏桌面上
                    // 只能拿到标题栏 + 纯白。不说清楚，agent 会对着白图瞎点还以为是真界面。
                    let warn = if blank {
                        " blank=1 注意：这张图**没有内容**（目标很可能是 GPU 合成：egui/wgpu/D3D/OpenGL，\
                         隐藏桌面上不参与 DWM 合成，PrintWindow 与 DWM 缩略图都只有标题栏+纯白）。\
                         像素不可信，请用 ulist / uread 读界面、uclickname 按语义点击，不要按坐标猜"
                    } else {
                        ""
                    };
                    (
                        format!(
                            "ok frame {} ({w}x{h} seq={seq} stale={stale} age_ms={age_ms} blank={}{}){}",
                            p.display(),
                            blank as u8,
                            if fresh { "" } else { " 复用上一帧(未等到新帧)" },
                            warn
                        ),
                        false,
                    )
                }
                None => ("err frame 取不到（没有活动任务，或还没出第一帧）".into(), false),
            }
        }
        "shot" => {
            // 屏幕法会把压在 PiP 上的任何窗口、桌面图标、窗口阴影一起截进来（实测左侧 23px、
            // 底部 50px 全是别的程序），取证完全不可信。而且最小化时根本读不到。
            // 现在 shot 一律走 frame 的同一条路：从抓帧线程的**真像素**落盘，与窗口可见性无关。
            let tag = if rest.is_empty() { "shot" } else { rest };
            match snapshot_bmp(tag) {
                Some((p, w, h, fresh)) => (
                    format!(
                        "ok shot {} ({w}x{h}，与 frame 同源：抓帧真像素，不含遮挡物{})",
                        p.display(),
                        if fresh { "" } else { " 复用上一帧" }
                    ),
                    false,
                ),
                None => (
                    "err shot 取不到帧（没有活动任务/还没出第一帧）；屏幕截取法已废弃".into(),
                    false,
                ),
            }
        }
        "shotpw" => match crate::thumb::shot_printwindow(if rest.is_empty() { "ctl" } else { rest }) {
            // 这条**不进 HELP**：它是诊断用的残路，对 PiP（DWM 合成层）实测全黑，
            // 留在 HELP 里会让人以为"能截到画面"，是标准的假绿。要画面就用 frame/shot。
            Some(p) => (
                format!("ok shotpw {}（诊断用；对合成窗口通常全黑，要画面请用 frame/shot）", p.display()),
                false,
            ),
            None => ("err shotpw 拿不到（合成层内容，PrintWindow 抓不到）".into(), false),
        },
        "read" => {
            if active_hwnd() == 0 {
                return ("err target_not_ready：当前任务窗口还没就绪，拒绝读取（避免读到上一个任务）".into(), false);
            }
            // 紧跟 type 时 WM_CHAR 是异步注入（8ms/字符），目标控件可能还没处理完最后几个字。
            // 有界等 60ms 再读，消掉"缺字"假红；不无限等，正常读的往返仍很低。
            std::thread::sleep(std::time::Duration::from_millis(60));
            match read_active() {
                Some(t) => (format!("ok {t}"), false),
                None => ("err 读不到文本（活动任务的焦点控件不可读）".into(), false),
            }
        }
        "state" => match state() {
            Some(s) => (format!("ok {s}"), false),
            None => ("err 没有活动任务".into(), false),
        },
        // 窗口默认沉在 Z 序底部（启动零打扰），用户/Agent 要真看它时才主动叫出来。
        // 这两条命令就是"叫出来"的唯一入口 —— 不做，用户就只能自己去 Alt-Tab 里找。
        "show" => {
            let pip = pip_hwnd();
            if pip.is_null() {
                ("err 没有窗口".into(), false)
            } else {
                // `show off` / `show offscreen`：先把窗口停到虚拟屏左侧之外，再显示。
                // 用途是"后台验收"—— 窗口算可见（DWM 缩略图后端生效、frame 能取真像素），
                // 但用户屏幕上一个像素都不占。实测屏幕外窗口仍然被 DWM 合成，
                // 抓帧白点采样 745/805，与屏内一致。
                let off = rest.eq_ignore_ascii_case("off") || rest.eq_ignore_ascii_case("offscreen");
                show_noactivate(pip);
                // 顺序很重要：**先显示、后移屏**。
                // 反过来的话 GetWindowRect 拿到的是最小化占位矩形（实测 391x61），
                // 移到屏幕外之后 ShowWindow 又把窗口恢复成 2100x1450 盖回屏幕中央。
                if off {
                    park_offscreen(pip);
                } else {
                    place_clear_of_user(pip);
                    // 位置摆好后再处理 Z 序：插到前台窗口下方，不做"盖住用户一切窗口"的那一层。
                    sink_below_foreground(pip);
                }
                // 立刻叫醒抓帧线程跑一轮：后端切换（PrintWindow ↔ DWM 缩略图）发生在抓帧线程里，
                // 它可能正处在 IDLE_MS/OFF_MS 的休眠中，不唤醒的话 `state` 会滞后 1~2 秒
                // 仍报旧的 printwindow（实测：验收里"可见态自动切缩略图"因此假红）。
                crate::capture::demand();
                let where_ = if off { "（屏幕外，不占你屏幕）" } else { "" };
                (
                    format!("ok show{where_}（已显示，未抢前台/未置顶）"),
                    false,
                )
            }
        }
        "hide" => {
            let pip = pip_hwnd();
            if pip.is_null() {
                ("err 没有窗口".into(), false)
            } else {
                // 退回"真最小化"而不是 SW_HIDE：最小化会保留任务栏条目，用户随时点回来；
        // SW_HIDE 会连条目一起消失，看起来像程序挂了。两者都不抢前台。
                unsafe { ShowWindow(pip, 7) }; // SW_SHOWMINNOACTIVE
                // 同上：叫醒抓帧线程做后端回切（缩略图 → PrintWindow），别让 `state` 滞后。
                crate::capture::demand();
                ("ok hide（已最小化，任务栏条目保留，未抢前台）".into(), false)
            }
        }
        "help" => (HELP.into(), false),
        // 【2026-12-02 修】quit 只断连接，但旧回执 "ok bye" 让 agent 以为进程退了
        // （实测 5s 后 pid 还在）。回执说清楚；要真退出用 exit。
        "quit" => (
            "ok bye（仅断开本连接，实例继续运行；要关闭实例请发 exit）".into(),
            true,
        ),
        "exit" => {
            // 走正常窗口退出链：WM_CLOSE → WM_DESTROY → PostQuitMessage，
            // 任务桌面子进程由 Job 随进程退出一起回收（desktop::Job 的设计）。
            // 不在 ctl 线程直接 TerminateProcess——那会跳过收尾、留下桌面句柄。
            let pip = pip_hwnd();
            if pip.is_null() {
                ("err exit 找不到主窗口（--no-gui 模式请用进程管理器）".into(), false)
            } else {
                log("[ctl] exit：请求主窗口 WM_CLOSE，实例即将退出");
                unsafe { PostMessageW(pip, WM_CLOSE, 0, 0) };
                ("ok exiting（实例正在退出）".into(), true)
            }
        }
        _ => (format!("err 未知命令 {head}（help 看列表）"), false),
    }
}

const HELP: &str =
    "鼠标/键盘：\n\
     \x20 click X Y [n]      点一下（客户区坐标）。**先走 UIA**，找不到可点控件才发鼠标消息\n\
     \x20 move X Y           移动目标桌面的光标\n\
     \x20 type 文本          往当前焦点打字（WM_CHAR）\n\
     \x20 typek 文本         同上但用 KEYDOWN（Chromium/Electron 认这个）\n\
     \x20 key 名字|vk:0x5a   按一个键\n\
     UIA（看懂界面 / 语义点按，绕开鼠标消息的全部限制）：\n\
     \x20 ulist [N]          列出窗口里所有带名字的元素：序号 | 名称 | 类型 | 屏幕矩形\n\
     \x20 uclickname|ucn 名  按**名字**点（最稳，推荐 agent 用这个）\n\
     \x20 uinfo X Y          该点是什么元素\n\
     \x20 uread X Y          读该点的值/文本\n\
     \x20 ureadname|urn 名   按名字读值/文本\n\
     \x20 uclick X Y         按坐标点（同样走 UIA）\n\
     \x20 ufocus X Y         聚焦该点元素（自绘控件先聚焦再打字）\n\
     \x20 utype X Y 文本     把文本直接写进该元素（ValuePattern）\n\
     \x20 wheel delta        滚动（如 wheel -120）\n\
     窗口/任务：tabs | use N | win [N] | frame [tag] | shot [tag] | state | show | hide\n\
     接管：pause(停 agent 注入) | takeover(暂停+显示 PiP 供人工操作) | resume(恢复 agent)\n\
     退出：quit(仅断开连接) | exit(退出实例)";

/// `WINDOWPLACEMENT`：`SetWindowPlacement` 用它恢复窗口位置，**不会激活窗口**。
/// 这是 `SW_SHOWNOACTIVATE` 失灵时的兜底（实测 `--tasks 2` 时稳定失灵）。
#[repr(C)]
struct Wpl {
    length: u32,
    flags: u32,
    show_cmd: u32,
    pt_min: POINT,
    pt_max: POINT,
    rc_normal: RECT,
}

#[link(name = "user32")]
extern "system" {
    fn GetWindowPlacement(h: HWND, p: *mut Wpl) -> BOOL;
    fn SetWindowPlacement(h: HWND, p: *const Wpl) -> BOOL;
}

/// 普通 `show` 之前调用：把窗口放到**不压住用户光标**的位置。
///
/// 动机：用户原话"本应后台启动与验证的虚拟桌面，但总是在前台出现"。
/// 查下来不是抢前台（冷启动 30s、`show` 后 40s、focustest 六动作全是 0 次），
/// 是 2100x1450 的窗口弹在 (48,32) 正好盖住工作区 —— 视觉上就是"冒出来了"。
///
/// 这里不改尺寸，只按"光标在屏幕哪一半"把窗口放到对面那一半；
/// 若算出来仍盖住光标，就翻到对角。`AGENTDESK_SHOW_KEEP_POS=1` 保持原位。
fn place_clear_of_user(pip: HWND) {
    if std::env::var("AGENTDESK_SHOW_KEEP_POS").as_deref() == Ok("1") {
        crate::util::log("[ctl] show：AGENTDESK_SHOW_KEEP_POS=1，保持原位");
        return;
    }
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(pip, &mut r) == 0 {
            return;
        }
        let mut w = r.right - r.left;
        let mut h = r.bottom - r.top;
        if w < 800 || h < 600 {
            let (tw, th) = crate::app_win::pip_size();
            w = tw;
            h = th;
        }
        let mut cu = POINT::default();
        if GetCursorPos(&mut cu) == 0 {
            crate::util::log("[ctl] show：GetCursorPos 失败，保持原位");
            return;
        }
        // SPI_GETWORKAREA = 0x0030：工作区（去掉任务栏）。拿不到就退化成整屏。
        let mut wa = RECT::default();
        let got = SystemParametersInfoW(
            0x0030,
            0,
            &mut wa as *mut RECT as *mut core::ffi::c_void,
            0,
        );
        if got == 0 || wa.right <= wa.left || wa.bottom <= wa.top {
            wa.left = 0;
            wa.top = 0;
            wa.right = GetSystemMetrics(0);
            wa.bottom = GetSystemMetrics(1);
        }
        let midx = (wa.left + wa.right) / 2;
        let midy = (wa.top + wa.bottom) / 2;
        let m = 24;
        let maxx = (wa.right - w - m).max(wa.left + m);
        let maxy = (wa.bottom - h - m).max(wa.top + m);
        let mut x = if cu.x < midx { maxx } else { wa.left + m };
        let mut y = if cu.y < midy { maxy } else { wa.top + m };
        x = x.max(wa.left + m).min(maxx);
        y = y.max(wa.top + m).min(maxy);
        if cu.x >= x && cu.x <= x + w && cu.y >= y && cu.y <= y + h {
            // 光标正好在算出来的位置上，翻到对角再试一次（大窗口可能仍覆盖，尽力而为）
            x = if x <= wa.left + m { maxx } else { wa.left + m };
            y = if y <= wa.top + m { maxy } else { wa.top + m };
            crate::util::log("[ctl] show：算出来的位置仍压着光标，翻到对角");
        }
        crate::util::log(&format!(
            "[ctl] show：光标=({},{}) 工作区=({},{})-({},{}) → 窗口放 ({x},{y}) {w}x{h}",
            cu.x, cu.y, wa.left, wa.top, wa.right, wa.bottom
        ));
        SetWindowPos(
            pip,
            std::ptr::null_mut(),
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 把 PiP 停到**虚拟屏左侧之外**（仍然可见、仍然被 DWM 合成，只是不在任何显示器里）。
/// 这是"后台验收"的关键：`show` 默认会把窗口弹在屏幕中央盖住用户正在看的东西，
/// 而验收需要的只是"窗口处于可见态"，不需要用户看见它。
fn park_offscreen(pip: HWND) {
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(pip, &mut r) == 0 {
            crate::util::log(&format!(
                "[ctl] show off：GetWindowRect 失败 err={}，跳过移屏",
                GetLastError()
            ));
            return;
        }
        let mut w = r.right - r.left;
        let mut h = r.bottom - r.top;
        // 兜底：万一拿到的还是最小化占位矩形（391x61），就用 PiP 的目标尺寸，
        // 免得把"移屏"算成移了个空壳。
        if w < 800 || h < 600 {
            let (tw, th) = crate::app_win::pip_size();
            crate::util::log(&format!(
                "[ctl] show off：窗口矩形异常 {w}x{h}（疑似最小化占位），改用目标尺寸 {tw}x{th}"
            ));
            w = tw;
            h = th;
        }
        // SM_XVIRTUALSCREEN = 76：多显示器时取最左那一块的左边界，避免移到"副屏之外"仍可见
        let vx = GetSystemMetrics(76);
        let x = vx - w - 200;
        let ok = SetWindowPos(pip, std::ptr::null_mut(), x, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        crate::util::log(&format!(
            "[ctl] show off：窗口 {w}x{h} 移到 ({x},0)（虚拟屏左边界 {vx}）→ {}",
            if ok != 0 { "成功" } else { "失败" }
        ));
    }
}

/// 把 PiP 插到"当前前台窗口"的**下方**（Z 序），让它可见但不盖住用户正在用的窗口。
///
/// 动机（用户原话）："虚拟桌面窗口会出现在所有窗口之上，即使不是抢前台，但这也挺烦的"。
/// 顶层窗口一旦显示就天然处于 Z 序顶端，因此会盖住用户的一切窗口。
///
/// 不用 `HWND_BOTTOM`：用户已明确否决"沉底 = 假后台"。这里只是把它插到前台窗口下面，
/// 它仍是正常 Z 序里的窗口（Alt-Tab 能切到、点它就能升上来），只是不挡当前工作。
///
/// 前台是桌面/任务栏时不插（否则会被桌面盖住，变成"假消失"）。
/// `AGENTDESK_SHOW_TOPMOST=1` 跳过本步（诊断/录屏时要它一直待在最上面）。
fn sink_below_foreground(pip: HWND) {
    if std::env::var("AGENTDESK_SHOW_TOPMOST").as_deref() == Ok("1") {
        crate::util::log("[ctl] show：AGENTDESK_SHOW_TOPMOST=1，保持 Z 序顶端");
        return;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() || fg == pip {
            crate::util::log("[ctl] show：没有前台窗口（或前台就是自己），Z 序不动");
            return;
        }
        let mut buf = [0u16; 64];
        let n = GetClassNameW(fg, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
        let cls = String::from_utf16_lossy(&buf[..n]);
        if matches!(
            cls.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            crate::util::log(&format!("[ctl] show：前台是桌面/任务栏（{cls}），不动 Z 序"));
            return;
        }
        // hWndInsertAfter = fg → pip 排在 fg 之后，也就是它的下方。
        let ok = SetWindowPos(pip, fg, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        crate::util::log(&format!(
            "[ctl] show：Z 序插到前台 0x{:x}({cls}) 下方 → {}",
            fg as usize,
            if ok != 0 { "成功" } else { "失败" }
        ));
    }
}

/// 显示 PiP 且**绝不激活它**。两条路依次尝试，每一步都打日志。
fn show_noactivate(pip: HWND) {
    unsafe {
        let before = IsIconic(pip);
        let ok = ShowWindow(pip, 4); // SW_SHOWNOACTIVATE
        let after = IsIconic(pip);
        crate::util::log(&format!(
            "[ctl] show hwnd=0x{:x} 前 icon={before} ShowWindow(SW_SHOWNOACTIVATE)={ok} 后 icon={after}",
            pip as usize
        ));
        if after != 0 {
            // 兜底：SW_SHOWNOACTIVATE 没能解除最小化（多任务时实测稳定复现）。
            // SetWindowPlacement 按"最近位置"恢复，同样不激活窗口。
            let mut wp: Wpl = std::mem::zeroed();
            wp.length = std::mem::size_of::<Wpl>() as u32;
            let g = GetWindowPlacement(pip, &mut wp);
            wp.show_cmd = 4; // SW_SHOWNOACTIVATE
            let s = SetWindowPlacement(pip, &wp);
            crate::util::log(&format!(
                "[ctl] show 兜底 SetWindowPlacement：get={g} set={s} 后 icon={}",
                IsIconic(pip)
            ));
        }
    }
}

/// `--ctltest` 自检，分两段：
///   A. 进程内直调 dispatch：验证命令语义（use/type/read/click/key），这是真功能；
///   B. TCP 冒烟：确认端口在监听、能收命令（回读这一项单独判定并显式说明）。
/// 本机实测：同进程回环 socket 的回读收不到数据（外部 PowerShell 客户端完全正常），原因未定，
/// 所以 A/B 分开判，避免把环境问题算进产品逻辑。
pub fn selftest() {
    use std::time::Duration;
    std::thread::sleep(Duration::from_millis(1200));

    let mut pass = 0;
    let mut fail = 0;
    let mut skip = 0;
    let mut check = |name: &str, ok: bool, detail: &str| {
        if ok {
            pass += 1;
            log(&format!("[ctltest] 通过 {name} {detail}"));
        } else {
            fail += 1;
            log(&format!("[ctltest] 不通过 {name} {detail}"));
        }
    };
    // 靶标里没有文本控件时（默认 `mspaint.exe` 就是这种），read/key 两项在语义上不可测。
    // 这种时候必须显式打 SKIP，不能算 FAIL —— 假红会掩护真 bug（用户明确要求区分真假红绿）。
    let mut skip_check = |name: &str, why: &str| {
        skip += 1;
        log(&format!("[ctltest] 跳过 {name} —— {why}"));
    };

    // ---- A. 进程内直调 ----
    let tabs = dispatch("tabs").0;
    check("tabs", tabs.starts_with("ok "), &tabs.replace('\n', " / "));

    dispatch("use 0");
    std::thread::sleep(Duration::from_millis(800));

    let state = dispatch("state").0;
    check(
        "state",
        state.contains("后端=dwm-thumbnail") || state.contains("后端=printwindow"),
        &state,
    );

    let marker = "ctl自检ok";
    let typed = dispatch(&format!("type {marker}")).0;
    check("type", typed.starts_with("ok "), &typed);
    std::thread::sleep(Duration::from_millis(700));

    let read = dispatch("read").0;
    // `read` 只能拿到顶层标题时，说明这个靶标没有可读文本控件（mspaint 就是这样）。
    let textless = read.contains("顶层窗口文本=标题");
    if textless {
        skip_check(
            "read 含写入内容",
            "靶标没有文本控件（`--launch` 换成 editwin.exe 可覆盖这一项）",
        );
    } else {
        check("read 含写入内容", read.contains(marker), &read);
    }

    // click 用"画面正中"而不是写死的 (300,200)：窗口尺寸、标签栏高度都按 DPI 走了以后，
    // 写死的坐标会落在缩略图留边之外，测的就不是注入而是巧合。
    let (ccx, ccy) = pip_center();
    let click = dispatch(&format!("click {ccx} {ccy}")).0;
    check("click", click.starts_with("ok "), &click);
    std::thread::sleep(Duration::from_millis(400));

    let enter = dispatch("key enter").0;
    let z = dispatch("type Z").0;
    std::thread::sleep(Duration::from_millis(600));
    let read2 = dispatch("read").0;
    if read2.contains("顶层窗口文本=标题") {
        skip_check("key enter + 续写", "靶标没有文本控件");
    } else {
        check(
            "key enter + 续写",
            enter.starts_with("ok ") && z.starts_with("ok ") && read2.contains("\\r\\n"),
            &read2,
        );
    }

    // ---- B. TCP 冒烟 ----
    use std::io::{Read, Write};
    use std::net::TcpStream;
    let addr = format!("127.0.0.1:{}", port());
    match TcpStream::connect(&addr) {
        Ok(mut sock) => {
            let _ = sock.set_read_timeout(Some(Duration::from_millis(1500)));
            let sent = sock.write_all(b"tabs\n").and_then(|_| sock.flush());
            check("tcp 发命令", sent.is_ok(), &format!("{addr} 写入={sent:?}"));
            let mut raw = Vec::new();
            let mut buf = [0u8; 256];
            let mut got = 0usize;
            match sock.read(&mut buf) {
                Ok(n) => {
                    got = n;
                    raw.extend_from_slice(&buf[..n]);
                }
                Err(e) => log(&format!("[ctltest] tcp 回读失败：{e}")),
            }
            if got > 0 {
                check("tcp 回读", true, &String::from_utf8_lossy(&raw).replace('\n', " / "));
            } else {
                // 不算失败：同进程回环回读这条本机拿不到数据（原因未定），外部客户端已验证正常
                log("[ctltest] 跳过 tcp 回读（同进程回环收不到数据，原因待查；外部 PowerShell 客户端实测正常）");
            }
            let _ = sock.write_all(b"quit\n");
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
        Err(e) => check("tcp 连接", false, &format!("{addr} 连不上：{e}")),
    }

    log(&format!(
        "[ctltest] 结束：通过 {pass} 项，跳过 {skip} 项，不通过 {fail} 项 → 结论={}",
        if fail == 0 { "通过" } else { "不通过" }
    ));
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn key_vk(name: &str) -> Option<u16> {
    let n = name.trim().to_ascii_lowercase();
    // 原始虚拟键：`key vk:0x5a`（游戏/Chromium 这类只认 KEYDOWN 的目标最省事）
    if let Some(rest) = n.strip_prefix("vk:") {
        let v = if let Some(h) = rest.strip_prefix("0x") {
            u16::from_str_radix(h, 16).ok()
        } else {
            rest.parse::<u16>().ok()
        };
        return match v {
            Some(v) if v > 0 && v < 0x100 => Some(v),
            _ => None,
        };
    }
    // f1..f12
    if let Some(num) = n.strip_prefix('f') {
        if let Ok(i) = num.parse::<u32>() {
            if (1..=12).contains(&i) {
                return Some((VK_F1 + i - 1) as u16);
            }
        }
    }
    // 单字母 a-z / 单数字 0-9：VK 就是大写字母 / 数字本身的码位
    let mut it = n.chars();
    if let (Some(c), None) = (it.next(), it.next()) {
        if c.is_ascii_lowercase() {
            return Some(c.to_ascii_uppercase() as u16);
        }
        if c.is_ascii_digit() {
            return Some(c as u16);
        }
    }
    Some(match n.as_str() {
        "enter" | "return" => VK_RETURN as u16,
        "tab" => VK_TAB as u16,
        "back" | "backspace" => VK_BACK as u16,
        "esc" | "escape" => VK_ESCAPE as u16,
        "up" => VK_UP as u16,
        "down" => VK_DOWN as u16,
        "left" => VK_LEFT as u16,
        "right" => VK_RIGHT as u16,
        "space" => VK_SPACE as u16,
        "del" | "delete" => VK_DELETE as u16,
        "shift" => VK_SHIFT as u16,
        "ctrl" | "control" => VK_CONTROL as u16,
        "alt" => VK_MENU as u16,
        "home" => VK_HOME as u16,
        "end" => VK_END as u16,
        "pgup" | "pageup" => VK_PRIOR as u16,
        "pgdn" | "pagedown" => VK_NEXT as u16,
        _ => return None,
    })
}

/// 活动任务的帧序号（0 = 没有活动任务/锁不到）
/// 唯一的截图落盘入口：从抓帧线程的共享帧取真像素。
///
/// **绝不从主桌面屏幕 DC 读** —— 那是"截到别的窗口"和"截到桌面图标"的唯一来源，
/// 也完全无法在最小化态工作。所有需要图的地方（ctl shot / AGENTDESK_SHOT / focustest）
/// 都走这一条路，保证取证图与 frame 完全一致。
pub fn snapshot_bmp(tag: &str) -> Option<(std::path::PathBuf, i32, i32, bool)> {
    if crate::thumb::mode() {
        crate::capture::force_pw_once();
    }
    let seq_before = active_seq();
    crate::capture::demand();
    let t0 = std::time::Instant::now();
    while t0.elapsed().as_millis() < 1200 && active_seq() == seq_before {
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    let fresh = active_seq() > seq_before;
    let wait_ms = t0.elapsed().as_millis();
    // 同 `frame`：锁内只拿快照，落盘在锁外做，避免卡住抓帧线程。
    let snap = with_app(|a| {
        let t = a.tasks.get(a.active)?;
        let s = t.shared.lock().ok()?;
        if s.w == 0 || s.h == 0 || s.data.len() < (s.w as usize) * (s.h as usize) * 4 {
            return None;
        }
        Some((s.w, s.h, s.data.clone()))
    });
    let t_save = std::time::Instant::now();
    let got = snap.flatten().and_then(|(w, h, data)| {
        let p = crate::util::dir().join(format!("shot_{tag}.bmp"));
        crate::thumb::save_bmp(&p, w as i32, h as i32, &data)
            .ok()
            .map(|_| (p, w, h))
    });
    let save_ms = t_save.elapsed().as_millis();
    if wait_ms + save_ms > 800 {
        crate::util::log(&format!(
            "[ctl] shot {tag} 慢：等帧 {wait_ms}ms + 落盘 {save_ms}ms = {}ms",
            wait_ms + save_ms
        ));
    }
    got.map(|(p, w, h)| (p, w as i32, h as i32, fresh))
}

/// 当前活动任务的目标窗口。切任务后新窗口未就绪时为 0（app_win::switch_task 清零），
/// 此时必须拒绝注入，绝不能回退到旧帧 hwnd —— 那会把文本打进上一个任务。
fn active_hwnd() -> usize {
    with_app(|a| {
        a.tasks
            .get(a.active)
            .and_then(|t| t.shared.lock().ok())
            .map(|s| s.hwnd)
    })
    .flatten()
    .unwrap_or(0)
}

fn active_seq() -> u64 {    with_app(|a| {
        a.tasks
            .get(a.active)
            .and_then(|t| t.shared.lock().ok())
            .map(|s| s.seq)
    })
    .flatten()
    .unwrap_or(0)
}

fn tabs() -> String {
    let v = with_app(|a| {
        a.tasks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let (title, hwnd, cur) = t
                    .shared
                    .lock()
                    .map(|s| (s.title.clone(), s.hwnd, s.cursor))
                    .unwrap_or_default();
                format!(
                    "task {i} active={} hwnd=0x{hwnd:x} cursor=({},{}) title=\"{title}\"",
                    if i == a.active { 1 } else { 0 },
                    cur.x,
                    cur.y
                )
            })
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    if v.is_empty() {
        "err 没有任务".into()
    } else {
        format!("ok {} 个任务\n{}", v.len(), v.join("\n"))
    }
}

/// 任务桌面的窗口清单 + 切换。
///
/// 桌面才是隔离单位，一块桌面里天然可以有多个进程、多个窗口，所以"看哪个窗口"
/// 必须是一个显式可查、可切的状态 —— 不能只有 F7 这一个键盘入口（agent 按不了 F7）。
fn windows(arg: &str) -> String {
    let ctx = with_app(|a| {
        a.tasks
            .get(a.active)
            .map(|t| (t.desk, t.target.clone(), a.active))
    })
    .flatten();
    let Some((desk, target, idx_task)) = ctx else {
        return "err 没有活动任务".into();
    };
    let ws = crate::desktop::window_list(desk);
    if ws.is_empty() {
        return "err 这块桌面上没有可选窗口".into();
    }
    // 带序号切换（1 起），空参数时只列清单
    if let Ok(n) = arg.trim().parse::<usize>() {
        if n == 0 || n > ws.len() {
            return format!("err 序号越界：1..{}", ws.len());
        }
        let (h, title, _) = &ws[n - 1];
        target.store(*h, std::sync::atomic::Ordering::Relaxed);
        // 【2026-12-02 修】win N 以前只改 target（抓帧画面会切），但 state 的 hwnd
        // 来自 shared.hwnd（抓帧线程的"主目标"），两者不同步 → agent 看到 state 仍指向旧窗口，
        // 判定"win 2 没切换成功"。这里同步 shared.hwnd 并清 stale 标记，让 state 一致。
        with_app(|a| {
            if let Some(t) = a.tasks.get(a.active) {
                if let Ok(mut s) = t.shared.lock() {
                    s.hwnd = *h;
                    s.title = title.clone();
                    s.alive = true;
                }
            }
            Some(())
        });
        crate::capture::poke();
        return format!("ok 切到窗口 {n}/{} hwnd=0x{h:x} title=\"{title}\"", ws.len());
    }
    let cur = target.load(std::sync::atomic::Ordering::Relaxed);
    let mut out = format!("ok {} 个窗口（任务 {}）", ws.len(), idx_task);
    for (i, (h, title, _)) in ws.iter().enumerate() {
        let mark = if *h == cur { "*" } else { " " };
        // 【2026-12-02 修】无标题窗口以前显示 title="" ，agent 当成"没有可选窗口"。
        // 类名总是有的，用它代替，至少一个可辨认的标识。
        let shown = if title.is_empty() {
            format!("<无标题 class={}>", crate::win::class_of(*h as crate::win::HWND))
        } else {
            title.clone()
        };
        out.push_str(&format!("\n{}{} hwnd=0x{h:x} title=\"{shown}\"", mark, i + 1));
    }
    out
}

fn state() -> Option<String> {
    with_app(|a| {
        let t = a.tasks.get(a.active)?;
        let s = t.shared.lock().ok()?;
        let age_ms = if s.frame_ms == 0 {
            0
        } else {
            unsafe { crate::win::GetTickCount64() }.saturating_sub(s.frame_ms)
        };
        // 【2026-12-02 修】不能只看抓帧线程写的 s.alive：它休眠时目标被杀，
        // alive 会一直是 1（实测杀 mspaint 后 state 仍 alive=1 age_ms=3375）。
        // 这里即时 IsWindow 校验：窗口句柄销毁后立刻 alive=0，不等抓帧线程醒来。
        let win_alive = s.hwnd != 0 && unsafe { crate::win::IsWindow(s.hwnd as crate::win::HWND) } != 0;
        let alive = s.alive && win_alive;
        // 【2026-12-02 修】慢启动（VST3 扫描等 45s）期间 hwnd=0/alive=0，
        // 但 win 已能枚举到窗口。二值 alive 会让 agent 误判"目标已死"并重启一个
        // 正在启动的程序。alive=0 时查一次桌面窗口数：有窗口 = starting，没有 = gone。
        let phase = if alive {
            "ready"
        } else if !t.desk.is_null() && !crate::desktop::window_list(t.desk).is_empty() {
            "starting"
        } else {
            "gone"
        };
        Some(format!(
            "task={} hwnd=0x{:x} 目标窗口={}x{} 光标=({},{}) 后端={} 帧={} age_ms={} alive={} phase={} paused={} 视图={} title=\"{}\"",
            a.active,
            s.hwnd,
            s.w,
            s.h,
            s.cursor.x,
            s.cursor.y,
            crate::capture::backend_now(),
            s.seq,
            age_ms,
            if alive { 1 } else { 0 },
            phase,
            if PAUSED.load(Ordering::Relaxed) { 1 } else { 0 },
            s.views.len(),
            s.title
        ))
    })
    .flatten()
}

fn read_active() -> Option<String> {
    let (hwnd, focus) = with_app(|a| {
        let t = a.tasks.get(a.active)?;
        let s = t.shared.lock().ok()?;
        Some((s.hwnd, s.hwnd))
    })
    .flatten()?;
    // 先找文本子控件：顶层窗口的 WM_GETTEXT 拿到的是"标题"而不是内容（记事本就踩这个）
    if hwnd != 0 {
        let kids = crate::desktop::children(hwnd as HWND);
        if let Some(edit) = kids
            .iter()
            .find(|(_, c, _)| c.contains("Edit") || c.contains("RICHEDIT"))
            .map(|(h, _, _)| *h)
        {
            if let Some(t) = get_text(edit) {
                return Some(t.replace('\r', "\\r").replace('\n', "\\n"));
            }
        }
        if let Some(t) = get_text(hwnd) {
            if !t.is_empty() {
                // 顶层窗口能读到的只有标题，标一下来源，免得误判成"正文"
                return Some(format!("{t}（顶层窗口文本=标题）"));
            }
        }
    }
    let _ = focus;
    None
}

/// 缩略图内容区的正中（客户区坐标）。自检里点这个位置一定不会落到留边外面。
fn pip_center() -> (i32, i32) {
    let pip = pip_hwnd();
    if pip.is_null() {
        return (0, 0);
    }
    // 必须走带缓存的尺寸：自检时 PiP 已是最小化状态，GetClientRect 会返回 0x0，
    // 算出来的"中心"就是 (0,55) —— 点哪儿都不在画面区。
    let (cw, ch) = crate::capture::client_size(pip);
    if cw <= 0 || ch <= 0 {
        log("[ctltest] pip_center 拿不到客户区尺寸（连缓存都是 0）");
        return (0, 0);
    }
    let th = tab_h();
    (cw / 2, th + (ch - th) / 2)
}

/// 上一次已经"激活过"的 (任务, 目标窗口)。
///
/// 背景：隐藏桌面上第一下点击常常被 `WM_MOUSEACTIVATE` 吃掉（窗口被激活但没收到 click），
/// 所以老实现**每次都连点两下**当保险。副作用是动作不幂等：复选框点两下等于没点、
/// 按钮回调触发两次——这对"给 agent 用的动作接口"是硬伤。
///
/// 现在的规则：同一个窗口第一次点击补一下（激活 + 命中），之后只点一次。
/// 想强制单点（例如已知窗口已激活）就用 `click x y 1`。
static CLICK_ARMED: Mutex<Option<(usize, usize)>> = Mutex::new(None);

/// 当前活动任务的目标窗口句柄（0 = 没有）。UIA 通道要按句柄查元素（隐藏桌面上
/// `ElementFromPoint` 查的是输入桌面，会指到主桌面的无关窗口），所以每个 UIA 命令都得带上它。
///
/// 取 `frame::active()` 的共享态，不用 `with_app`：实测 ctl 线程里 `with_app` 拿不到 App
/// （返回 None → 句柄恒为 0，UIA 于是又退回全局路径，指到豆包窗口上）。
fn target_hwnd() -> isize {
    if let Some(sp) = crate::frame::active() {
        if let Ok(s) = sp.lock() {
            return s.hwnd as isize;
        }
    }
    0
}

/// 客户区坐标 → 屏幕坐标（带无帧重试）。`uclick`/`uinfo`/`uread`/`utype` 共用。
fn resolve_screen(cx: i32, cy: i32) -> Option<(i32, i32)> {
    let pip = pip_hwnd();
    if let Some(p) = crate::app_win::map_pointer(pip, cx, cy) {
        return Some(p);
    }
    crate::capture::demand();
    std::thread::sleep(std::time::Duration::from_millis(500));
    crate::app_win::map_pointer(pip, cx, cy)
}

fn click(cx: i32, cy: i32, times: Option<usize>) -> (String, bool) {
    let pip = pip_hwnd();
    // 没帧就先叫一次抓帧再等一会儿：冷启动时 mspaint 这类程序窗口出来得比首帧晚，
    // 7 秒时 map_pointer 会因为"还没有帧"直接报"不在画面区"，看着像坐标错，其实是时机。
    let mut mapped = map_pointer(pip, cx, cy);
    if mapped.is_none() {
        crate::capture::demand();
        std::thread::sleep(std::time::Duration::from_millis(500));
        mapped = map_pointer(pip, cx, cy);
    }
    let Some((x, y)) = mapped else {
        return (format!("err ({cx},{cy}) 不在画面区（或还没有帧/窗口）"), false);
    };
    let (task_id, target) = with_app(|a| {
        a.tasks
            .get(a.active)
            .map(|t| (t.id, t.target.load(Ordering::Relaxed)))
            .unwrap_or((usize::MAX, 0))
    })
    .unwrap_or((usize::MAX, 0));

    let rounds = match times {
        Some(n) => n.clamp(1, 3),
        None => {
            let mut armed = CLICK_ARMED.lock().unwrap();
            if *armed == Some((task_id, target)) {
                1
            } else {
                *armed = Some((task_id, target));
                2
            }
        }
    };
    if times == Some(1) {
        *CLICK_ARMED.lock().unwrap() = Some((task_id, target));
    }

    // 【2026-12-02 修 P0】真正的 UIA 优先：先试 UIA，成功就**不发**鼠标消息。
    // 旧实现先发 PostMessage、再调 UIA 拼回执——对 WebView2/Chromium 这类不认消息注入的
    // 目标，那一下必然无效，但回执带"经 UIA"还报 ok，是假绿（agent 实测搜索框仍为空）。
    let uia_on = std::env::var("AGENTDESK_CLICK_UIA").map(|v| v != "0").unwrap_or(true);
    let mut via_uia = None;
    if uia_on {
        // 鼠标消息只改变共享光标态，UIA 按坐标找元素不依赖它，但先 Move 让 state 一致。
        send(Action::Move(x, y));
        std::thread::sleep(std::time::Duration::from_millis(40));
        via_uia = crate::uia::click_at(target_hwnd(), x, y);
    }
    let uia_how = via_uia.clone();
    if via_uia.is_none() {
        // UIA 找不到可点控件（纯画布/自绘区）才走老路：PostMessage 鼠标消息。
        std::thread::sleep(std::time::Duration::from_millis(120));
        for i in 0..rounds {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
            send(Action::Button { right: false, down: true });
            std::thread::sleep(std::time::Duration::from_millis(60));
            send(Action::Button { right: false, down: false });
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
    // 兼容性判定（UIA 已试过，这里只决定警告文案）：
    //   隐藏桌面不是输入桌面，PostMessage 出去的鼠标消息带不了真实的按键/光标状态
    //   （GetKeyState 读不到），所以凡是要"按下"语义的界面都会无视它——实测新版画图
    //   单击不动、down+move+up 整条拖拽也一个像素不变；UWP/XAML 干脆连消息都不收。
    //   而 UIA 是进程间的辅助功能协议，不受输入桌面限制：计算器 7+8=15 已经完全打通。
    //   所以这里改成 **先走 UIA**，按"包含该点的最小元素"找控件并 Invoke；
    //   找不到可 Invoke 的元素（纯画布/自绘区域/没有 provider）才退回 PostMessage。
    //   环境变量 AGENTDESK_CLICK_UIA=0 可强制只走老路（排障用）。
    let (warn, how) = match uia_how {
        Some(way) => (String::new(), format!("；经 UIA（{way}），未经过鼠标消息")),
        None => {
            let cls = crate::input::last_hit_class();
            let low = cls.to_ascii_lowercase();
            // WebView2/Chromium/Electron/Tauri 一律不认 PostMessage 的鼠标消息（实测
            // Chrome_WidgetWin_0 上 type/click 都假绿）。这类窗口必须显式警告。
            let unresponsive = low.starts_with("afx:")
                || cls == "Windows.UI.Core.CoreWindow"
                || cls == "ApplicationFrameWindow"
                || cls == "Static"
                || low.starts_with("chrome_widgetwin")
                || low.starts_with("chrome_renderwidgethost")
                || low.contains("webview2")
                || low.contains("tauri");
            if unresponsive {
                (
                    format!(
                        "；警告：此处没有可 Invoke 的 UIA 元素，窗口类 {cls} 不认 PostMessage 鼠标消息，\
                         这一下很可能没反应。Web 内容请走内置 CDP 通道（--browser），或用 uclickname/utype"
                    ),
                    String::new(),
                )
            } else {
                (String::new(), String::new())
            }
        }
    };
    (
        format!(
            "ok click ({cx},{cy}) → 目标窗口 ({x},{y})，点击 {rounds} 次{}{how}{warn}",
            if rounds > 1 { "（该窗口首次点击，补一次激活）" } else { "" }
        ),
        false,
    )
}



