//! Linux 侧控制接口：和 Windows 侧**同一套行协议**（同样的命令名与返回形状）。
//!
//! 两端实现各写各的，但协议故意保持一致——agent 侧的上层脚本不该因为换了平台就得改代码。
//! 改动这里的命令语义时，必须同步改 `src/ctl.rs`（Windows）。
//!
//! ```
//! tabs / use N / click X Y / type TEXT / key NAME / read / state / windows / frame [tag] / quit
//! ```
//!
//! 一条纪律：**任何命令都不允许在持有 App 锁的情况下去做 X 往返**。
//! X 请求可能因为服务端慢而拖住几百毫秒，握着锁等它 = 整个进程失去响应
//! （Windows 侧同样的错，在 ctl.rs 里也是先取数据后发送）。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use super::a11y::El;
use super::{active_index, pip_client, set_active, App};
use crate::util::log;

/// 最近一次 snapshot 的结果。`@eN` 就是这个表里的下标 +1。
/// 和 agent-browser 一样：**引用只对那一次快照有效**，页面/界面变了要重新 snapshot。
static REFS: Mutex<Vec<El>> = Mutex::new(Vec::new());
/// 视觉网格：vshot 生成，vclick 用编号点格子中心。非浏览器应用的兜底通道。
static GRID: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());
/// 视觉格子也用 @eN 编号（从 1001 起），agent 只需认一套编号。
/// 值 = (x, y, 生成时的世代)。
static VGRID: std::sync::OnceLock<Mutex<std::collections::HashMap<usize, (i32, i32, u64)>>> =
    std::sync::OnceLock::new();
const VGRID_BASE: usize = 1001;
/// 任务世代：每次 `use` 递增。编号必须带上当前世代，否则跨任务点错元素。
static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static SNAP_EPOCH: Mutex<u64> = Mutex::new(0);
/// 上一次快照的正文（不含表头），用于 `snapshot diff`。
static LAST_SNAP: Mutex<String> = Mutex::new(String::new());
/// 危险动作策略：0=off 全放行，1=warn 拦下但可 `click!` 强制，2=block 一律拒绝。
static POLICY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
/// 3=readonly：只允许观察类命令。白名单为空表示不限制域名。
static ALLOW_HOSTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// 命令轨迹：agent 做了什么、工具回了什么。出问题能回放，而不是靠猜。
static TRACE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 同时活着的连接上限。没有上限时，本机任意进程随手开几千条连接就能把线程吃光。
const MAX_CONN: usize = 32;

/// 回执结束标记。客户端读到以它开头的行就知道这条命令回执完整了。
pub const END_MARK: &str = "<END:agentdesk>";

static ACTUAL_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// 实际绑定的端口。47821 被占时会顺延，报基础端口会误导调用方。
pub fn port() -> u16 {
    let a = ACTUAL_PORT.load(std::sync::atomic::Ordering::Relaxed);
    if a != 0 {
        return a;
    }
    std::env::var("AGENTDESK_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(47821)
}

pub fn serve(app: Arc<Mutex<App>>) {
    let base = port();
    let mut listener = None;
    let mut used = base;
    for off in 0u16..80 {
        let Some(p) = base.checked_add(off) else { break };
        match TcpListener::bind(("127.0.0.1", p)) {
            Ok(l) => {
                used = p;
                listener = Some(l);
                if off > 0 {
                    log(&format!("[ctl] 端口 {base} 已被占用，顺延到 {p}"));
                }
                break;
            }
            Err(_) if off == 0 => log(&format!("[ctl] 端口 {p} 被占，继续找")),
            Err(_) => {}
        }
    }
    let Some(listener) = listener else {
        log(&format!(
            "[ctl] {base}..{} 全部占用，本次不提供控制接口",
            base as u32 + 79
        ));
        return;
    };

    ACTUAL_PORT.store(used, std::sync::atomic::Ordering::Relaxed);
    let addr = format!("127.0.0.1:{used}");
    let dir = crate::util::dir();
    let who = std::process::id();
    let _ = std::fs::write(dir.join(format!("ctl_port_{who}.txt")), addr.as_bytes());

    // P0-3：ctl 才是真正驱动桌面的通道，不能裸着。
    // token 落盘给 agent 读取，同时打进日志（本机用户自己能看到）。
    let token = super::http::make_token();
    let token_file = dir.join(format!("ctl_token_{who}.txt"));
    let _ = std::fs::write(&token_file, token.as_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600));
    }
    // 固定入口：客户端不用按 mtime 猜实例，直接读这个文件
    let entry = serde_json::json!({
        "pid": who,
        "port": used,
        "token": token,
        "session": crate::util::session(),
        "dir": crate::util::session_dir().display().to_string(),
    });
    let entry_path = dir.join("current.json");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&entry_path)
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &entry_path,
                std::fs::Permissions::from_mode(0o600),
            );
        }
        use std::io::Write as _;
        let _ = write!(f, "{entry}");
    }
    log(&format!(
        "[ctl] 就绪 tcp://{addr}，首行需发 `auth {token}`（入口 {}，token 文件 {}，权限 600）",
        entry_path.display(),
        token_file.display()
    ));

    let live = Arc::new(Mutex::new(0usize));
    for stream in listener.incoming() {
        let Ok(s) = stream else {
            log("[ctl] accept 失败");
            continue;
        };
        {
            let mut n = live.lock().unwrap();
            if *n >= MAX_CONN {
                // 不能一声不吭把连接丢掉：客户端只会看到 BrokenPipe，
                // 查半天以为是网络问题。给一条带 END 的明确回执再关。
                log(&format!("[ctl] 连接数已达上限 {MAX_CONN}，拒绝新连接"));
                let mut s = s;
                use std::io::Write;
                let _ = write!(
                    s,
                    "err 连接数已达上限 {MAX_CONN}；请复用连接（with Desk() batch）或稍后重试\n{END_MARK}\n"
                );
                let _ = s.flush();
                continue;
            }
            *n += 1;
        }
        let app = app.clone();
        let live2 = live.clone();
        let tk = token.clone();
        std::thread::spawn(move || {
            handle(s, app, &tk);
            *live2.lock().unwrap() -= 1;
        });
    }
}

fn chrono_stamp() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let total = d.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        total / 3600 % 24,
        total / 60 % 60,
        total % 60,
        d.subsec_millis()
    )
}

fn handle(stream: TcpStream, app: Arc<Mutex<App>>, token: &str) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "?".into());
    log(&format!("[ctl] 接入 {peer}"));
    let mut out = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log(&format!("[ctl] clone 失败 {e}"));
            return;
        }
    };
    let mut rd = BufReader::new(stream);
    let mut line = String::new();

    // 鉴权握手：第一条必须是 `auth <token>`（或裸 token）。
    // 不放在每条命令里，是为了让现有脚本只加一行就能用。
    line.clear();
    match rd.read_line(&mut line) {
        Ok(0) => return,
        Ok(_) => {}
        Err(_) => return,
    }
    let first = line.trim();
    let supplied = first.strip_prefix("auth ").unwrap_or(first);
    if supplied != token {
        let _ = out.write_all("err 需要 auth <token>；token 在启动日志或 /tmp/agentdesk/ctl_token_<pid>.txt\n".as_bytes());
        let _ = write!(out, "{END_MARK}\n");
        let _ = out.flush();
        log(&format!("[ctl] 拒绝未授权连接 {peer}"));
        return;
    }
    let _ = out.write_all(b"ok authenticated\n");
    let _ = write!(out, "{END_MARK}\n");
    let _ = out.flush();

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
        let (resp, close) = dispatch(cmd, &app);
        let short = if resp.len() > 240 { &resp[..240] } else { &resp };
        let line = format!(
            "{} | {} | {}",
            chrono_stamp(),
            cmd,
            short.replace('\n', "⏎")
        );
        TRACE.lock().unwrap().push(line.clone());
        // 落盘，进程重启后还在
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(crate::util::session_dir().join(format!("ctl_trace_{}.log", std::process::id())))
        {
            let _ = writeln!(f, "{line}");
        }
        // 帧边界：每条回执末尾加结束标记。之前客户端靠"凑够两行换行"或等连接关闭
        // 判断读完，多行回执（snapshot/trace）反复读错。标记让客户端能精确截断。
        if writeln!(out, "{resp}").is_err()
            || write!(out, "{END_MARK}\n").is_err()
            || out.flush().is_err()
        {
            break;
        }
        if close {
            break;
        }
    }
    log(&format!("[ctl] 断开 {peer}"));
}

fn dispatch(cmd: &str, app: &Arc<Mutex<App>>) -> (String, bool) {
    let mut it = cmd.splitn(2, ' ');
    let head = it.next().unwrap_or("");
    let arg = it.next().unwrap_or("").trim();

    // readonly 是"整条通道只读"，必须在 dispatch 最外层拦，
    // 否则每加一条新命令都得记得自己检查一下——一定会漏。
    if POLICY.load(std::sync::atomic::Ordering::Relaxed) == 3 {
        const OBSERVE: &[&str] = &[
            "tabs", "state", "session", "snapshot", "url", "net", "har",
            "trace", "frame", "vshot", "policy", "allow", "quit", "help",
        ];
        if !OBSERVE.contains(&head) {
            return (format!("err readonly 模式下不允许 `{head}`（policy warn 恢复）"), false);
        }
    }
    match head {
        "tabs" => (tabs(app), false),
        "use" => match arg.parse::<usize>() {
            Ok(n) => {
                let a = app.lock().unwrap();
                if n >= 1 && n <= a.tasks.len() {
                    let label = a.tasks[n - 1].label.clone();
                    drop(a);
                    set_active(n - 1);
                    // 任务一换，所有 @eN/@gN/diff 基线立刻作废。不清就会静默点到别的任务。
                    let e = EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    REFS.lock().unwrap().clear();
                    GRID.lock().unwrap().clear();
                    vgrid().lock().unwrap().clear();
                    *LAST_SNAP.lock().unwrap() = String::new();
                    (format!("ok use {n}（{label}），编号已失效，请重新 snapshot（世代 {e}）"), false)
                } else {
                    (format!("err 任务号越界：{n}（共 {} 个）", a.tasks.len()), false)
                }
            }
            Err(_) => ("err 用法：use <任务号>".into(), false),
        },
        "click" => (click(arg, false, app), false),
        "click!" => (click(arg, true, app), false),
        // 动作 + 自动验证：点完等 150ms 再 diff，省掉 agent 自己发一条
        "clickv" => (
            format!("{}\n{}", click(arg, false, app), snap_diff(app)),
            false,
        ),
        "typev" => (
            format!("{}\n{}", type_text(arg, app), snap_diff(app)),
            false,
        ),
        "fill" => (fill(arg, app), false),
        "trace" => (trace_lines(arg), false),
        "net" => (net_log(arg, app), false),
        "netclear" => (net_clear(app), false),
        "har" => (har_export(arg, app), false),
        "session" => (session_info(app), false),
        "help" => (help(arg), false),
        "allow" => (allow_hosts(arg), false),
        "replay" => (replay(arg, app), false),
        "type" => (type_text(arg, app), false),
        "key" => (key(arg, app), false),
        "windows" => (windows(app), false),
        "read" => (read(app), false),
        "state" => (state(app), false),
        "frame" => (frame(arg, app), false),
        // 视觉回退：没有语义树时用网格编号点，任何 X11 应用都能操作
        "vshot" => (vshot(arg, app), false),
        "vclick" => (vclick(arg, app), false),
        "snapshot" => {
            let mode = arg.split_whitespace().next().unwrap_or("");
            match mode {
                "full" => (snapshot(true, true, app), false),
                "diff" => (snap_diff(app), false),
                "ax" => (snap_ax(app), false),
                "wait" => (snap_wait(app), false),
                _ => (snapshot(true, false, app), false),
            }
        }
        // 手工钉一个坐标："pin 120 340 登录按钮" → 拿到一个 @eN，之后照编号点
        "pin" => (pin(arg, app), false),
        "policy" => (set_policy(arg), false),
        // 等到某个名字出现再点：把 wait→diff→click 合成一步，编号不会过期
        "click_when" => (click_when(arg, app), false),
        // 浏览器专属：打开页面 / 看当前地址
        "goto" => (goto(arg, app), false),
        "url" => (page_info(app), false),
        // frame 上下文：fctx <N|reset> 让后续 snapshot 只看某个 frame
        "fctx" => (set_frame_context(arg, app), false),
        "focus" => (focus_el(arg, app), false),
        // 窗口的显示/收起。启动默认是收起的（不打扰用户），要用的时候才召回。
        "show" => {
            super::request_show(true);
            ("ok show（召回 PiP 窗口）".into(), false)
        }
        "hide" => {
            super::request_show(false);
            ("ok hide（收起 PiP 窗口；抓帧与注入照旧）".into(), false)
        }
        // 【2026-12-02 修】与 Windows 对齐：quit 只断连接，exit 才真退出。
        // 旧版 help 写"quit 退出并还原会话"，但 QUIT 从未被 store，语义是假的。
        "quit" => (
            "ok bye（仅断开本连接，实例继续运行；要退出请发 exit）".into(),
            true,
        ),
        "exit" => {
            super::QUIT.store(true, std::sync::atomic::Ordering::Relaxed);
            ("ok exiting（实例正在退出，会还原 a11y/会话）".into(), true)
        }
        _ => (format!("err 未知命令：{head}"), false),
    }
}

/// 浏览器任务的 CDP 连接（懒建，失败返回错误文本）。
fn cdp_of(app: &Arc<Mutex<App>>) -> Result<Arc<Mutex<Option<super::cdp::Cdp>>>, String> {
    let a = app.lock().unwrap();
    if a.tasks.is_empty() {
        return Err("没有任务".into());
    }
    let idx = active_index().min(a.tasks.len() - 1);
    let t = &a.tasks[idx];
    match t.browser {
        Some(_) => Ok(t.cdp.clone()),
        None => Err("这个任务不是浏览器（用 --browser 启动才有页面语义）".into()),
    }
}

fn cdp_eval(app: &Arc<Mutex<App>>, expr: &str) -> Result<String, String> {
    // Firefox BiDi 任务：同一个 JS_BOOT，走 script.evaluate，不碰 CDP。
    // 放在这里做透明分流，16 个调用点一行都不用改。
    let bidi = {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        a.tasks.get(idx).and_then(|t| t.bidi.clone())
    };
    if let Some(cell) = bidi {
        let mut g = cell.lock().map_err(|_| "BiDi 连接锁住了".to_string())?;
        return g.evaluate(expr);
    }
    let port = {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        a.tasks.get(idx).and_then(|t| t.browser).ok_or("不是浏览器任务")?
    };
    let cell = cdp_of(app)?;
    let mut guard = cell.lock().unwrap();
    if guard.is_none() {
        *guard = Some(super::cdp::Cdp::connect(port)?);
    }
    let c = guard.as_mut().unwrap();
    c.eval(expr)
}

/// 取活动任务的桌面连接与尺寸，**取完立刻放锁**。
fn active_of(app: &Arc<Mutex<App>>) -> Option<(Arc<Mutex<super::x11::Desk>>, (u16, u16), usize)> {
    let a = app.lock().unwrap();
    if a.tasks.is_empty() {
        return None;
    }
    let idx = active_index().min(a.tasks.len() - 1);
    let t = &a.tasks[idx];
    t.xs.clone().map(|xs| (xs, t.size(), idx))
}

/// 依赖 X11 的命令在 headless 模式下给明确提示，而不是误导性的"没有任务"。
fn headless_hint(app: &Arc<Mutex<App>>, cmd: &str) -> Option<String> {
    let a = app.lock().unwrap();
    if a.tasks.is_empty() { return None; }
    let idx = active_index().min(a.tasks.len() - 1);
    if a.tasks[idx].xs.is_none() {
        return Some(format!(
            "err {cmd} 需要 X11 桌面；headless 模式请用 CDP 命令（snapshot/click/type/net/har/goto/fctx）"
        ));
    }
    None
}

fn tabs(app: &Arc<Mutex<App>>) -> String {
    // 先在锁内把需要的东西抄出来（label / 桌面连接），出锁再问 X。
    let items: Vec<(usize, String, String, Option<Arc<Mutex<super::x11::Desk>>>)> = {
        let a = app.lock().unwrap();
        a.tasks
            .iter()
            .map(|t| {
                let d = t.desk.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "headless".into());
                (t.id, t.label.clone(), d, t.xs.clone())
            })
            .collect()
    };
    let act = active_index();
    let mut s = format!("共 {} 个任务（* = 当前）", items.len());
    for (i, (id, label, name, xs)) in items.iter().enumerate() {
        let title = xs
            .as_ref()
            .and_then(|x| x.lock().ok())
            .and_then(|d| d.windows().into_iter().next())
            .map(|(_, n, _)| n)
            .unwrap_or_else(|| label.clone());
        s.push_str(&format!(
            "\n{} {}. {} · 窗口「{}」 · 显示 {}",
            if i == act { "*" } else { " " },
            i + 1,
            label,
            title,
            name
        ));
        let _ = id;
    }
    s
}

/// 语义快照：把桌面读成"带编号的可点元素"。
/// 输出刻意紧凑——每行一条，agent 直接照编号下手，不用猜坐标、不用看像素。
fn snapshot(record: bool, full: bool, app: &Arc<Mutex<App>>) -> String {
    // 浏览器任务优先走 CDP：DOM 保证树是完整的，比 AT-SPI 靠谱得多
    if cdp_of(app).is_ok() {
        let _ = cdp_eval(app, super::cdp::JS_BOOT);
        let expr = if full {
            "window.__adCollect(true)"
        } else {
            "window.__adCollect(false)"
        };
        match cdp_eval(app, expr) {
            Ok(txt) => {
                if record {
                    *LAST_SNAP.lock().unwrap() = txt.clone();
                    *SNAP_EPOCH.lock().unwrap() = EPOCH.load(std::sync::atomic::Ordering::Relaxed);
                }
                return format!("[页面语义] @eN 跨快照稳定；[fN] 是 frame 号（0=主文档）\n{txt}");
            }
            Err(e) => return format!("err CDP 取页面失败：{e}"),
        }
    }
    let pids = {
        let a = app.lock().unwrap();
        if a.tasks.is_empty() {
            return "err 没有任务".into();
        }
        let idx = active_index().min(a.tasks.len() - 1);
        a.tasks[idx].pids()
    };
    match super::a11y::snapshot(&pids, 120) {
        Ok(list) => {
            let mut s = format!(
                "共 {} 个元素（@eN 只对这次快照有效；界面变了要重新 snapshot）\n",
                list.len()
            );
            for el in &list {
                let (x, y, w, h) = el.rect;
                let pad = "  ".repeat(el.depth.min(6));
                let act = if el.actions.is_empty() {
                    String::new()
                } else {
                    format!(" {{{}}}", el.actions.join(","))
                };
                // 坐标拿不到就别写成 (0,0 0x0)——那会让 agent 以为元素在左上角
                let geo = if w > 0 && h > 0 {
                    format!("({x},{y} {w}x{h})")
                } else {
                    "(无坐标)".to_string()
                };
                s.push_str(&format!(
                    "@e{} {pad}{} \"{}\" {geo}{act}\n",
                    el.idx, el.role, el.name
                ));
            }
            *REFS.lock().unwrap() = list;
            s.trim_end().to_string()
        }
        Err(e) => format!("err {e}"),
    }
}

fn pin(arg: &str, app: &Arc<Mutex<App>>) -> String {
    let v: Vec<&str> = arg.split_whitespace().collect();
    if v.len() < 2 {
        return "err 用法：pin <x> <y> [标签]（坐标是页面内的 client 坐标）".into();
    }
    let (Ok(x), Ok(y)) = (v[0].parse::<i32>(), v[1].parse::<i32>()) else {
        return "err 坐标必须是整数".into();
    };
    let label = v.get(2..).map(|s| s.join(" ")).unwrap_or_else(|| "手工坐标".into());
    if cdp_of(app).is_err() {
        return "err pin 只对浏览器任务有效".into();
    }
    let _ = cdp_eval(app, super::cdp::JS_BOOT);
    let expr = format!(
        "window.__adPin({x},{y},{})",
        super::cdp::json_str(&label)
    );
    match cdp_eval(app, &expr) {
        Ok(t) => t,
        Err(e) => format!("err {e}"),
    }
}

/// 切 frame 上下文。`frame` 命令已被"存帧图片"占用，所以叫 fctx。
fn set_frame_context(arg: &str, app: &Arc<Mutex<App>>) -> String {
    let a = arg.trim();
    if a.is_empty() {
        return "err 用法：fctx <frame号|reset>（先 snapshot 看 [fN]）".into();
    }
    if cdp_of(app).is_err() {
        return "err fctx 只对浏览器任务有效".into();
    }
    let _ = cdp_eval(app, super::cdp::JS_BOOT);
    let expr = if a == "reset" {
        "window.__adSetFrame(null)".to_string()
    } else if a.parse::<u32>().is_ok() {
        format!("window.__adSetFrame({a})")
    } else {
        return "err frame 号必须是整数或 reset".into();
    };
    match cdp_eval(app, &expr) {
        Ok(t) => format!("{t}（下次 snapshot 生效）"),
        Err(e) => format!("err {e}"),
    }
}

/// URL 白名单：默认空=不限制。一旦设了，goto 只能去这些 host。
fn allow_hosts(arg: &str) -> String {
    let mut a = ALLOW_HOSTS.lock().unwrap();
    if arg.trim().is_empty() {
        return if a.is_empty() {
            "白名单为空（所有域名都允许）".into()
        } else {
            format!("白名单：{}", a.join(", "))
        };
    }
    if arg.trim() == "reset" {
        a.clear();
        return "ok 白名单已清空".into();
    }
    let hosts: Vec<String> = arg
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    *a = hosts.clone();
    format!("ok 白名单设为 {}", hosts.join(", "))
}

fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn goto(arg: &str, app: &Arc<Mutex<App>>) -> String {
    let url = unquote(arg);
    if url.is_empty() {
        return "err 用法：goto <url>".into();
    }
    {
        let allow = ALLOW_HOSTS.lock().unwrap();
        if !allow.is_empty() {
            let host = url_host(&url).unwrap_or_default();
            if !allow.iter().any(|h| h == &host || h == &format!("*.{host}") || host.ends_with(&format!(".{h}"))) {
                return format!("err 域名 {host} 不在白名单里（allow 查看当前设置）");
            }
        }
    }
    // Firefox BiDi 任务：browsingContext.navigate 直接走，不碰 CDP
    {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        if let Some(b) = a.tasks.get(idx).and_then(|t| t.bidi.clone()) {
            drop(a);
            let mut g = b.lock().unwrap();
            if let Err(e) = g.goto(&url) { return format!("err {e}"); }
            return format!("ok goto {url}（BiDi）");
        }
    }
    let port = {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        match a.tasks.get(idx).and_then(|t| t.browser) {
            Some(p) => p,
            None => return "err 这个任务不是浏览器".into(),
        }
    };
    let cell = match cdp_of(app) {
        Ok(c) => c,
        Err(e) => return format!("err {e}"),
    };
    let mut guard = cell.lock().unwrap();
    if guard.is_none() {
        match super::cdp::Cdp::connect(port) {
            Ok(c) => *guard = Some(c),
            Err(e) => return format!("err {e}"),
        }
    }
    let c = guard.as_mut().unwrap();
    let params = format!("{{\"url\":{}}}", super::cdp::json_str(&url));
    if let Err(e) = c.call("Page.navigate", &params) {
        return format!("err {e}");
    }
    drop(guard);
    // 等页面真的加载完再返回：不然 agent 拿着上一页的 @eN 就动手了
    let t0 = std::time::Instant::now();
    loop {
        match cdp_eval(app, "document.readyState") {
            Ok(st) if st.contains("complete") => break,
            _ => {}
        }
        if t0.elapsed() > std::time::Duration::from_secs(12) {
            return format!("ok goto {url}（12s 内没等到 complete，可能一直在加载）");
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    // 换页 = 整个 DOM 换掉，旧 @eN 全部失效。不递增世代时 agent 拿旧编号点，
    // 收到的是页面 JS 的底层 err，而不是明确的"请重新 snapshot"。
    let e = EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    REFS.lock().unwrap().clear();
    vgrid().lock().unwrap().clear();
    *LAST_SNAP.lock().unwrap() = String::new();
    let title = cdp_eval(app, "document.title").unwrap_or_default();
    format!("ok goto {url} · {title}（编号已失效，请重新 snapshot，世代 {e}）")
}

fn page_info(app: &Arc<Mutex<App>>) -> String {
    match cdp_eval(app, "location.href + ' | ' + document.title") {
        Ok(t) => t,
        Err(e) => format!("err {e}"),
    }
}

/// AX 语义快照：走 CDP Accessibility 域，拿计算后的可访问名字。
fn snap_ax(app: &Arc<Mutex<App>>) -> String {
    let port = {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        match a.tasks.get(idx).and_then(|t| t.browser) {
            Some(p) => p,
            None => return "err ax 只对浏览器任务有效".into(),
        }
    };
    let cell = match cdp_of(app) {
        Ok(c) => c,
        Err(e) => return format!("err {e}"),
    };
    if cdp_eval(app, super::cdp::JS_BOOT).is_err() {
        return "err 注入页面脚本失败".into();
    }
    let mut guard = cell.lock().unwrap();
    if guard.is_none() {
        match super::cdp::Cdp::connect(port) {
            Ok(c) => *guard = Some(c),
            Err(e) => return format!("err {e}"),
        }
    }
    match guard.as_mut().unwrap().ax_snapshot() {
        Ok(t) => t,
        Err(e) => format!("err AX 快照失败：{e}"),
    }
}

/// 一行快照拆成"身份"和"状态"两部分。
/// 身份 = 标签 + 名字 + 位置大小；状态 = disabled/val=/focus 这些。
/// 这样输入框里多打一个字，只报"变化"，不会被当成"删掉旧的又新增一个"。
fn snap_line(line: &str) -> Option<(String, String, String)> {
    // DOM 快照现在带 [fN] frame 前缀，先剥掉再解析
    let line = line.trim_start();
    // 只剥 [fN] 前缀；不能见 ] 就切，否则 input[text] 会被切掉
    let line = if line.starts_with("[f") {
        line.split_once("] ").map(|(_, r)| r.trim_start()).unwrap_or(line)
    } else {
        line
    };
    let t = line.strip_prefix('@')?;
    let (idx, rest) = t.split_once(' ')?;
    let (left, after) = rest.split_once('"')?;
    let (name, tail) = after.split_once('"')?;
    let tokens: Vec<&str> = tail.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }
    // 位置按 8px 分桶：focus/scrollIntoView 会让元素挪 1–2px，
    // 用原始像素当身份会把"值变了"误报成"一删一增"。
    let bucket = |v: i32| v / 8;
    let xy: Vec<i32> = tokens[0]
        .split(',')
        .filter_map(|x| x.trim().parse::<i32>().ok())
        .collect();
    let wh: Vec<i32> = tokens[1]
        .split('x')
        .filter_map(|x| x.trim().parse::<i32>().ok())
        .collect();
    let geo = if xy.len() >= 2 && wh.len() >= 2 {
        format!("{}:{}:{}:{}", bucket(xy[0]), bucket(xy[1]), bucket(wh[0]), bucket(wh[1]))
    } else {
        format!("{}:{}", tokens[0], tokens[1])
    };
    let id = format!("{}|{}|{}", left.trim(), name, geo);
    Some((idx.to_string(), id, tokens[2..].join(" ")))
}

fn collect_now(app: &Arc<Mutex<App>>) -> Result<String, String> {
    if cdp_of(app).is_err() {
        return Err("diff 目前只对浏览器任务有效".into());
    }
    let _ = cdp_eval(app, super::cdp::JS_BOOT);
    cdp_eval(app, "window.__adCollect(false)")
}

/// 只输出两次快照之间的增量：agent 循环里高频观察用，token 从整页的 1300 降到几十。
fn snap_diff(app: &Arc<Mutex<App>>) -> String {
    let now = match collect_now(app) {
        Ok(t) => t,
        Err(e) => return format!("err {e}"),
    };
    let prev = LAST_SNAP.lock().unwrap().clone();
    *LAST_SNAP.lock().unwrap() = now.clone();
    if prev.is_empty() {
        return format!("基线已记录（{} 行）。下一次 diff 才有增量。", now.lines().count());
    }
    let mut old: std::collections::HashMap<String, (String, String)> = std::collections::HashMap::new();
    for l in prev.lines() {
        if let Some((idx, id, st)) = snap_line(l) {
            old.insert(id, (idx, st));
        }
    }
    let mut new: std::collections::HashMap<String, (String, String)> = std::collections::HashMap::new();
    for l in now.lines() {
        if let Some((idx, id, st)) = snap_line(l) {
            new.insert(id, (idx, st));
        }
    }
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    for l in now.lines() {
        let Some((idx, id, st)) = snap_line(l) else { continue };
        match old.get(&id) {
            None => added.push(l.to_string()),
            Some((_, oldst)) if oldst != &st => {
                changed.push(format!("{l}   ← 之前 [{oldst}]"));
            }
            Some(_) => {}
        }
        let _ = idx;
    }
    for l in prev.lines() {
        let Some((_, id, _)) = snap_line(l) else { continue };
        if !new.contains_key(&id) {
            removed.push(l.to_string());
        }
    }
    let mut out = format!(
        "差异：新增 {} / 消失 {} / 变化 {}（@eN 是本次快照的编号）",
        added.len(),
        removed.len(),
        changed.len()
    );
    for l in added {
        out.push_str(&format!("\n+ {l}"));
    }
    for l in removed {
        out.push_str(&format!("\n- {l}"));
    }
    for l in changed {
        out.push_str(&format!("\n~ {l}"));
    }
    out
}

/// 等到页面出现增量（最多 8 秒）再返回 diff。给 agent 循环用。
fn snap_wait(app: &Arc<Mutex<App>>) -> String {
    let t0 = std::time::Instant::now();
    let mut n = 0usize;
    while t0.elapsed() < std::time::Duration::from_secs(8) {
        let r = snap_diff(app);
        if !r.starts_with("差异：新增 0 / 消失 0 / 变化 0") {
            return r;
        }
        n += 1;
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    format!("8s 内没有变化（比较了 {n} 次）")
}

/// 等到出现名字包含 `needle` 的元素，立刻点它。
///
/// 为什么需要它：`snapshot wait` → `snapshot diff` → `click @eN` 这三步之间，
/// 页面可能又变了，`@eN` 就过期了。合在一条命令里，编号从采集到点击不能过期。
fn click_when(needle: &str, app: &Arc<Mutex<App>>) -> String {
    let needle = needle.trim();
    if needle.is_empty() {
        return "err 用法：click_when <元素名字的一部分>".into();
    }
    let t0 = std::time::Instant::now();
    let mut tries = 0usize;
    while t0.elapsed() < std::time::Duration::from_secs(8) {
        tries += 1;
        let txt = match collect_now(app) {
            Ok(t) => t,
            Err(e) => return format!("err {e}"),
        };
        for line in txt.lines() {
            if !line.contains(needle) {
                continue;
            }
            let n = line
                .strip_prefix('@')
                .and_then(|t| t.split_whitespace().next())
                .and_then(|x| x.strip_prefix('e'))
                .and_then(|x| x.parse::<usize>().ok());
            if let Some(n) = n {
                if let Some(reason) = guard(app, n, false) {
                    return reason;
                }
                return match cdp_eval(app, &format!("window.__adClick({n})")) {
                    Ok(r) => {
                        if r.starts_with("err ") {
                            r
                        } else {
                            format!(
                                "{r}（等了 {}ms，试了 {tries} 次）{}",
                                t0.elapsed().as_millis(),
                                click_feedback(app)
                            )
                        }
                    },
                    Err(e) => format!("err 点到但失败：{e}"),
                };
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    format!("8s 内没出现「{needle}」（比较了 {tries} 次）")
}

/// 批量填表：`fill @e1 张三 | @e2 13800000000 | @e3 备注内容`
/// 分隔符是 `|`，因为文本里常有空格。
fn fill(arg: &str, app: &Arc<Mutex<App>>) -> String {
    let mut out = Vec::new();
    for part in arg.split('|') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((head, text)) = part.split_once(' ') else {
            out.push(format!("err 格式不对：{part}"));
            continue;
        };
        if !head.starts_with('@') {
            out.push(format!("err 需要 @eN：{part}"));
            continue;
        }
        out.push(type_text(&format!("{} {}", head, unquote(text.trim())), app));
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    if out.is_empty() {
        return "err 用法：fill @e1 值 | @e2 值".into();
    }
    out.join("\n")
}

fn trace_lines(arg: &str) -> String {
    let n: usize = arg.trim().parse().unwrap_or(30).min(200);
    let t = TRACE.lock().unwrap();
    if t.is_empty() {
        return "（还没有轨迹）".into();
    }
    let from = t.len().saturating_sub(n);
    format!("共 {} 条，最近 {} 条：\n{}", t.len(), t.len() - from, t[from..].join("\n"))
}

/// 从文件重放一串命令（每行一条）。重放仍走 dispatch，所以危险动作策略照样生效。
fn replay(arg: &str, app: &Arc<Mutex<App>>) -> String {
    let path = arg.trim();
    if path.is_empty() {
        return "err 用法：replay <命令文件>".into();
    }
    let txt = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return format!("err 读 {path} 失败：{e}"),
    };
    let mut done = 0usize;
    let mut results = Vec::new();
    for line in txt.lines() {
        let c = line.trim();
        if c.is_empty() || c.starts_with('#') {
            continue;
        }
        let (resp, close) = dispatch(c, app);
        results.push(format!("{c} -> {}", resp.lines().next().unwrap_or("")));
        done += 1;
        std::thread::sleep(std::time::Duration::from_millis(120));
        if close {
            break;
        }
    }
    format!("重放 {done} 条：\n{}", results.join("\n"))
}

/// CDP 网络日志：请求发出去没有、状态码多少、失败原因。
fn with_cdp<F, T>(app: &Arc<Mutex<App>>, f: F) -> T
where
    F: FnOnce(&mut super::cdp::Cdp) -> T,
    T: Default,
{
    let port = {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        match a.tasks.get(idx).and_then(|t| t.browser) {
            Some(p) => p,
            None => return T::default(),
        }
    };
    let cell = match cdp_of(app) {
        Ok(c) => c,
        Err(_) => return T::default(),
    };
    let mut guard = cell.lock().unwrap();
    if guard.is_none() {
        match super::cdp::Cdp::connect(port) {
            Ok(c) => *guard = Some(c),
            Err(_) => return T::default(),
        }
    }
    f(guard.as_mut().unwrap())
}

fn net_log(arg: &str, app: &Arc<Mutex<App>>) -> String {
    if cdp_of(app).is_err() {
        return "err net 只对浏览器任务有效".into();
    }
    let n: usize = arg.trim().parse().unwrap_or(30).min(100);
    // 事件是异步推过来的：先给它一点时间，再用一次往返把队列里的响应/失败事件吃掉。
    // 不做这一步会看到 `-> …`（请求发出去了但状态还没读进来），要再问一次才准。
    std::thread::sleep(std::time::Duration::from_millis(120));
    let _ = cdp_eval(app, "1");
    // Firefox BiDi：网络事件从 Bidi.net 读，格式与 CDP 相同
    {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        if let Some(b) = a.tasks.get(idx).and_then(|t| t.bidi.clone()) {
            return b.lock().unwrap().net_log(n);
        }
    }
    let r = with_cdp(app, |c| c.net_log(n));
    if r.is_empty() {
        "err 读不到网络日志".into()
    } else {
        r
    }
}

/// 导出 HAR 1.2 到文件：网络证据不再只活在下一条 net 命令里。
fn har_export(arg: &str, app: &Arc<Mutex<App>>) -> String {
    let path = arg.trim();
    if path.is_empty() {
        return "err 用法：har <输出路径>".into();
    }
    if cdp_of(app).is_err() {
        return "err har 只对浏览器任务有效".into();
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    let _ = cdp_eval(app, "1");
    {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        if let Some(b) = a.tasks.get(idx).and_then(|t| t.bidi.clone()) {
            let json = b.lock().unwrap().har_json();
            return match std::fs::write(path, json) {
                Ok(_) => format!("ok HAR 已写入 {path}（BiDi）"),
                Err(e) => format!("err 写 HAR 失败：{e}"),
            };
        }
    }
    let json = with_cdp(app, |c| c.har_json());
    match std::fs::write(path, json) {
        Ok(_) => format!("ok HAR 已写入 {path}"),
        Err(e) => format!("err 写 HAR 失败：{e}"),
    }
}

fn net_clear(app: &Arc<Mutex<App>>) -> String {
    if cdp_of(app).is_err() {
        return "err netclear 只对浏览器任务有效".into();
    }
    {
        let a = app.lock().unwrap();
        let idx = active_index().min(a.tasks.len().saturating_sub(1));
        if let Some(b) = a.tasks.get(idx).and_then(|t| t.bidi.clone()) {
            b.lock().unwrap().net_clear();
            return "ok 网络日志已清空（BiDi）".into();
        }
    }
    with_cdp(app, |c| {
        c.net_clear();
        "ok 网络日志已清空".to_string()
    })
}

fn session_info(app: &Arc<Mutex<App>>) -> String {
    let n = app.lock().unwrap().tasks.len();
    format!(
        "会话 {} | ctl 端口 {} | 任务 {} | 私有目录 {}",
        crate::util::session(),
        port(),
        n,
        crate::util::session_dir().display()
    )
}

/// 自描述：工具内就能查命令，不用去翻 README/schema。
fn help(arg: &str) -> String {
    const CMDS: &[(&str, &str, &str)] = &[
        ("tabs", "", "列出任务（* = 当前）"),
        ("use", "<N>", "切到第 N 个任务；切换后所有 @eN 失效"),
        ("state", "", "任务、显示号、PiP 尺寸、光标"),
        ("session", "", "会话名、实际端口、私有目录"),
        ("snapshot", "[full|diff|wait|ax]", "可交互树；@eN 跨快照稳定"),
        ("click", "@eN", "点元素；危险动作会被拦"),
        ("click!", "@eN", "强制点危险动作（记日志）"),
        ("click_when", "名字片段", "等到元素出现再点，编号不过期"),
        ("type", "@eN 文本", "填入输入框（支持中文）"),
        ("clickv / typev", "@eN ...", "动作后自动 diff"),
        ("fill", "@e1 值 | @e2 值", "批量填表"),
        ("pin", "x y [标签]", "把页面内坐标钉成 @eN"),
        ("goto", "url", "导航并等加载完（受 allow 白名单约束）"),
        ("url", "", "当前地址 | 标题"),
        ("net / netclear", "[条数]", "网络请求与状态；netclear 清空"),
        ("har", "路径", "导出 HAR 1.2"),
        ("trace", "[条数]", "命令与回执轨迹"),
        ("replay", "命令文件", "逐行重放（仍走策略）"),
        ("policy", "[off|warn|block|readonly]", "危险动作策略，默认 warn"),
        ("allow", "[域名...|reset]", "goto 白名单，空=不限制"),
        ("vshot", "[列 行]", "视觉网格；给有内容的格子编号 @gN"),
        ("vclick", "@gN", "点视觉网格格子中心"),
        ("fctx", "<frame号|reset>", "只看某个 frame 的快照"),
        ("frame", "[标签]", "存帧图片到会话目录"),
        ("show / hide", "", "显示/收起 PiP"),
        ("quit", "", "仅断开本连接（实例继续跑）"),
        ("exit", "", "退出实例并还原 a11y/会话"),
        ("help", "[命令]", "本帮助"),
    ];
    let q = arg.trim().to_ascii_lowercase();
    if q.is_empty() {
        let mut out = String::from("命令表（help <命令> 看参数）：");
        for (n, a, d) in CMDS {
            out.push_str(&format!("\n{n:<20} {a:<28} {d}"));
        }
        return out;
    }
    for (n, a, d) in CMDS {
        if n.split('/').any(|x| x.trim() == q) {
            return format!("{n} {a}\n  {d}");
        }
    }
    format!("err 没有命令 `{arg}`（help 看全部）")
}

fn vgrid() -> &'static Mutex<std::collections::HashMap<usize, (i32, i32, u64)>> {
    VGRID.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn ref_of(arg: &str) -> Option<usize> {
    let t = arg.trim();
    let t = t.strip_prefix('@').unwrap_or(t);
    let n = t.strip_prefix('e').unwrap_or(t);
    n.parse::<usize>().ok().filter(|v| *v >= 1)
}

fn focus_el(arg: &str, _app: &Arc<Mutex<App>>) -> String {
    let Some(n) = ref_of(arg) else {
        return "err 用法：focus @e3".into();
    };
    let el = {
        let r = REFS.lock().unwrap();
        r.iter().find(|e| e.idx == n).cloned()
    };
    let Some(el) = el else {
        return format!("err 没有 @e{n}（先 snapshot）");
    };
    if super::a11y::grab_focus(&el) {
        format!("ok 已聚焦 {}「{}」", el.role, el.name)
    } else {
        format!("err 聚焦失败：{}「{}」", el.role, el.name)
    }
}

/// 危险动作检查。返回 Some(拒绝原因) 表示不该执行。
/// 策略管家在 ctl 进程里，判定交给页面（它有真实文本），两边不重复实现关键词表。
fn guard(app: &Arc<Mutex<App>>, n: usize, force: bool) -> Option<String> {
    let mode = POLICY.load(std::sync::atomic::Ordering::Relaxed);
    if mode == 0 {
        return None;
    }
    if cdp_of(app).is_err() {
        return None;
    }
    let _ = cdp_eval(app, super::cdp::JS_BOOT);
    let r = cdp_eval(app, &format!("window.__adGuard({n})")).unwrap_or_default();
    if !r.starts_with("危险:") {
        return None;
    }
    if mode == 2 {
        return Some(format!("err 危险动作已被策略拒绝：{r}（policy block）"));
    }
    if force {
        log(&format!("[policy] 用户强制放行危险动作 @e{n}：{r}"));
        return None;
    }
    Some(format!(
        "err 危险动作被拦截：{r}。确认要继续就用 click! @e{n}，或 policy off"
    ))
}

/// 编号是否属于上一个任务。返回 Some(错误) 表示必须先重新 snapshot。
fn stale_ref_error() -> Option<String> {
    let cur = EPOCH.load(std::sync::atomic::Ordering::Relaxed);
    let snap = *SNAP_EPOCH.lock().unwrap();
    if snap == cur {
        None
    } else if snap == 0 {
        Some("err 还没有 snapshot，@eN 不可用；先 snapshot".into())
    } else {
        Some(format!(
            "err @eN 已过期（快照世代 {snap}，当前 {cur}；可能是切任务或换页）；请重新 snapshot"
        ))
    }
}

/// 点击之后告诉 agent 发生了什么。之前只回"ok 点了 button"，
/// 页面有没有反应、有没有报错全靠 agent 自己再发一条命令查。
fn click_feedback(app: &Arc<Mutex<App>>) -> String {
    if cdp_of(app).is_err() {
        return String::new();
    }
    std::thread::sleep(std::time::Duration::from_millis(80));
    let mut out = String::new();
    let state = cdp_eval(app, "[location.href,document.title].join('\\u0001')")
        .unwrap_or_default();
    let parts: Vec<&str> = state.split('\u{1}').collect();
    if parts.len() >= 2 {
        out.push_str(&format!("\n  → url={} | title={}", parts[0], parts[1]));
    }
    // 异常事件是异步推的，再走一次往返排空
    let _ = cdp_eval(app, "1");
    if let Ok(cell) = cdp_of(app) {
        let mut g = cell.lock().unwrap();
        if let Some(c) = g.as_mut() {
            for e in c.take_exceptions() {
                out.push_str(&format!("\n  ! JS 异常: {}", e.lines().next().unwrap_or("")));
            }
        }
    }
    out
}

fn set_policy(arg: &str) -> String {
    let m = match arg.trim() {
        "" => {
            let v = POLICY.load(std::sync::atomic::Ordering::Relaxed);
            return format!("当前策略 {}（off=放行 / warn=拦下可强制 / block=一律拒绝 / readonly=只读）", ["off", "warn", "block", "readonly"][v]);
        }
        "off" => 0,
        "warn" => 1,
        "block" => 2,
        "readonly" => 3,
        _ => return "err 用法：policy [off|warn|block|readonly]".into(),
    };
    POLICY.store(m, std::sync::atomic::Ordering::Relaxed);
    log(&format!("[policy] 危险动作策略改为 {}", ["off", "warn", "block", "readonly"][m]));
    format!("ok policy {}", ["off", "warn", "block", "readonly"][m])
}

fn click(arg: &str, force: bool, app: &Arc<Mutex<App>>) -> String {
    // 统一编号：@e1001+ 是视觉格子，@e1..1000 是语义元素。agent 只认 @eN。
    if let Some(n) = ref_of(arg) {
        if n >= VGRID_BASE {
            let g = vgrid().lock().unwrap();
            if let Some(&(x, y, gen)) = g.get(&n) {
                let cur = EPOCH.load(std::sync::atomic::Ordering::Relaxed);
                if gen != cur {
                    return format!("err @e{n} 属于上一个任务；请重新 vshot");
                }
                drop(g);
                return click_xy(x, y, app, format!("视觉格子 @e{n}"));
            }
        }
    }
    // 语义点击：click @e3 —— 按元素身份下手，不碰坐标
    if arg.trim().starts_with('@') {
        if let Some(e) = stale_ref_error() {
            return e;
        }
        let Some(n) = ref_of(arg) else {
            return "err 用法：click @e3".into();
        };
        // 浏览器任务：@eN 是页面里 __ad.refs 的下标，直接让页面自己点，
        // 不查 REFS（那是 a11y 的表，两套编号别混）
        if cdp_of(app).is_ok() {
            if let Some(reason) = guard(app, n, force) {
                return reason;
            }
            let _ = cdp_eval(app, super::cdp::JS_BOOT);
            return match cdp_eval(app, &format!("window.__adClick({n})")) {
                Ok(t) => {
                    if t.starts_with("err ") {
                        t
                    } else {
                        format!("{t}{}", click_feedback(app))
                    }
                }
                Err(e) => format!("err CDP 点击失败：{e}"),
            };
        }
        let el = {
            let r = REFS.lock().unwrap();
            r.iter().find(|e| e.idx == n).cloned()
        };
        let Some(el) = el else {
            return format!("err 没有 @e{n}（先 snapshot）");
        };
        if super::a11y::do_action(&el) {
            return format!("ok 触发 {}「{}」的动作", el.role, el.name);
        }
        // 没有可执行动作就退到"点几何中心"——两条都失败才算真失败
        let rect = if el.rect.2 > 0 && el.rect.3 > 0 {
            Some(el.rect)
        } else {
            super::a11y::extents(&el)
        };
        let Some(rect) = rect else {
            return format!(
                "err {}「{}」既没有动作也取不到位置（可能没实现 Component 接口）",
                el.role, el.name
            );
        };
        let (x, y) = (rect.0 + rect.2 / 2, rect.1 + rect.3 / 2);
        return click_xy(x, y, app, format!("{}「{}」中心", el.role, el.name));
    }
    let nums: Vec<i32> = arg
        .split_whitespace()
        .filter_map(|v| v.parse::<i32>().ok())
        .collect();
    if nums.len() < 2 {
        return "err 用法：click <x> <y>（PiP 客户区坐标）".into();
    }
    let (cx, cy) = (nums[0], nums[1]);
    let Some((xs, (dw, dh), _)) = active_of(app) else {
        return "err 没有任务".into();
    };
    let (pw, ph) = pip_client();
    let Some((x, y)) = super::x11::map_point(pw, ph, dw, dh, cx, cy) else {
        return format!("err ({cx},{cy}) 不在画面区（黑边上或还没帧）");
    };
    let Ok(d) = xs.lock() else {
        return "err 桌面连接锁住了".into();
    };
    d.move_to(x, y);
    // 隐藏显示上不存在 Windows 那个"首击被 WM_MOUSEACTIVATE 吃掉"的问题
    // （XTEST 是设备级事件），所以老老实实点一次——点两次会把复选框点回原样。
    d.button(1, true);
    std::thread::sleep(std::time::Duration::from_millis(20));
    d.button(1, false);
    format!("ok click ({cx},{cy}) → 桌面 ({x},{y})")
}

/// 桌面坐标直点（语义点击的兜底路径）。
fn click_xy(x: i32, y: i32, app: &Arc<Mutex<App>>, what: String) -> String {
    let Some((xs, _, _)) = active_of(app) else {
        return "err 没有任务".into();
    };
    let Ok(d) = xs.lock() else {
        return "err 桌面连接锁住了".into();
    };
    d.move_to(x, y);
    d.button(1, true);
    std::thread::sleep(std::time::Duration::from_millis(20));
    d.button(1, false);
    format!("ok 点中 {what} ({x},{y})")
}

fn type_text(arg: &str, app: &Arc<Mutex<App>>) -> String {
    // 浏览器走 CDP（不依赖 X），headless 下照常可用；只有非浏览器才需要 X 桌面。
    let is_browser = {
        let a = app.lock().unwrap();
        a.tasks.get(active_index()).and_then(|t| t.browser).is_some()
    };
    if !is_browser {
        if let Some(h) = headless_hint(app, "type") { return h; }
    }
    // 浏览器任务：type @e3 文字 —— 让页面自己填
    if let Some((head, rest)) = arg.split_once(' ') {
        if head.starts_with('@') && cdp_of(app).is_ok() {
            if let Some(n) = ref_of(head) {
                let _ = cdp_eval(app, super::cdp::JS_BOOT);
                let expr = format!(
                    "window.__adType({n}, {})",
                    super::cdp::json_str(&unquote(rest))
                );
                return match cdp_eval(app, &expr) {
                    Ok(t) => t,
                    Err(e) => format!("err CDP 输入失败：{e}"),
                };
            }
        }
    }
    // type @e3 hello —— 先聚焦那个控件再打字
    let (arg, focus) = match arg.split_once(' ') {
        Some((head, rest)) if head.starts_with('@') => (rest, ref_of(head)),
        _ => (arg, None),
    };
    if let Some(n) = focus {
        let el = {
            let r = REFS.lock().unwrap();
            r.iter().find(|e| e.idx == n).cloned()
        };
        match el {
            Some(el) => {
                if !super::a11y::grab_focus(&el) {
                    return format!("err 聚焦 @e{n} 失败");
                }
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
            None => return format!("err 没有 @e{n}（先 snapshot）"),
        }
    }
    let s = unquote(arg);
    let Some((xs, _, _)) = active_of(app) else {
        return "err 没有任务".into();
    };
    let Ok(d) = xs.lock() else {
        return "err 桌面连接锁住了".into();
    };
    match d.type_text(&s) {
        Ok((ok, skipped)) if skipped == 0 => format!("ok type {ok} 字符"),
        Ok((ok, skipped)) => format!(
            "ok type {ok} 字符，跳过 {skipped} 个（非 ASCII：X11 没有字符注入通道，\
             下一步走剪贴板或临时改键映射）"
        ),
        Err(e) => format!("err {e}"),
    }
}

fn key(arg: &str, app: &Arc<Mutex<App>>) -> String {
    if let Some(h) = headless_hint(app, "key") { return h; }
    let name = arg.trim();
    if name.is_empty() {
        return "err 用法：key <enter|tab|esc|back|up|down|left|right|f1..>".into();
    }
    let Some((xs, _, _)) = active_of(app) else {
        return "err 没有任务".into();
    };
    let Ok(d) = xs.lock() else {
        return "err 桌面连接锁住了".into();
    };
    match d.key_name(name, true).and_then(|_| d.key_name(name, false)) {
        Ok(_) => format!("ok key {name}"),
        Err(e) => format!("err {e}"),
    }
}

fn windows(app: &Arc<Mutex<App>>) -> String {
    let Some((xs, _, _)) = active_of(app) else {
        return "err 没有任务".into();
    };
    let Ok(d) = xs.lock() else {
        return "err 桌面连接锁住了".into();
    };
    let ws = d.windows();
    if ws.is_empty() {
        return "（桌面里还没有可见窗口）".into();
    }
    let mut s = String::new();
    for (w, name, (x, y, cw, ch)) in ws {
        s.push_str(&format!("0x{w:x} 「{name}」 {cw}x{ch}+{x}+{y}\n"));
    }
    s.trim_end().to_string()
}

fn read(app: &Arc<Mutex<App>>) -> String {
    if let Some(h) = headless_hint(app, "read") { return h; }
    let Some((xs, _, _)) = active_of(app) else {
        return "err 没有任务".into();
    };
    let Ok(d) = xs.lock() else {
        return "err 桌面连接锁住了".into();
    };
    match d
        .windows()
        .into_iter()
        .max_by_key(|(_, _, g)| g.2 as u64 * g.3 as u64)
    {
        Some((_, title, _)) => format!(
            "窗口标题：{title}\n（X11 没有 Windows 那种 WM_GETTEXT；读控件文本要走 AT-SPI，本版未接）"
        ),
        None => "err 桌面里没有可见窗口".into(),
    }
}

fn state(app: &Arc<Mutex<App>>) -> String {
    if let Some(h) = headless_hint(app, "state") { return h; }
    let total = app.lock().unwrap().tasks.len();
    let Some((xs, (dw, dh), idx)) = active_of(app) else {
        return "err 没有任务".into();
    };
    let label = {
        let a = app.lock().unwrap();
        a.tasks.get(idx).map(|t| t.label.clone()).unwrap_or_default()
    };
    let name = {
        let a = app.lock().unwrap();
        a.tasks.get(idx)
            .map(|t| t.desk.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "headless".into()))
            .unwrap_or_default()
    };
    let (pw, ph) = pip_client();
    let ptr = xs.lock().map(|d| d.pointer()).unwrap_or((0, 0));
    format!(
        "任务 {}/{}\n程序 {}\n显示 {} ({}x{})\nPiP 客户区 {}x{}\n桌面光标 ({},{})",
        idx + 1,
        total,
        label,
        name,
        dw,
        dh,
        pw,
        ph,
        ptr.0,
        ptr.1
    )
}

fn frame(tag: &str, app: &Arc<Mutex<App>>) -> String {
    if let Some(h) = headless_hint(app, "frame") { return h; }
    let tag = if tag.is_empty() { "live" } else { tag };
    let (last, idx) = {
        let a = app.lock().unwrap();
        if a.tasks.is_empty() {
            return "err 没有任务".into();
        }
        let idx = active_index().min(a.tasks.len() - 1);
        (a.tasks[idx].last.clone(), idx)
    };
    let guard = last.lock().unwrap();
    let Some(s) = guard.as_ref() else {
        return format!("err 任务 {} 还没有帧", idx + 1);
    };
    match dump_bmp(tag, s) {
        Ok(p) => format!("ok frame {} ({}x{})", p.display(), s.w, s.h),
        Err(e) => format!("err {e}"),
    }
}

/// 视觉快照：把当前帧切成网格，只给"有内容"的格子编号。
///
/// 非浏览器应用没有 DOM/AX 树，AT-SPI 又经常只有容器层。网格是最后的兜底：
/// agent 看一眼快照就知道该点哪个格子，不用在文本里传像素坐标。
/// 纯色格子（背景）不编号，省 token 也避免误点。
fn vshot(arg: &str, app: &Arc<Mutex<App>>) -> String {
    if let Some(h) = headless_hint(app, "vshot") { return h; }
    let parts: Vec<&str> = arg.split_whitespace().collect();
    let cols: usize = parts.first().and_then(|x| x.parse().ok()).unwrap_or(8).clamp(2, 24);
    let rows: usize = parts.get(1).and_then(|x| x.parse().ok()).unwrap_or(6).clamp(2, 18);

    let last = {
        let a = app.lock().unwrap();
        if a.tasks.is_empty() {
            return "err 没有任务".into();
        }
        let idx = active_index().min(a.tasks.len() - 1);
        a.tasks[idx].last.clone()
    };
    let guard = last.lock().unwrap();
    let Some(shot) = guard.as_ref() else {
        return "err 还没有帧".into();
    };
    let (w, h, data) = (shot.w, shot.h, &shot.data);
    let cw = w / cols;
    let ch = h / rows;
    let mut centers = Vec::new();
    let mut lines = Vec::new();
    for r in 0..rows {
        for c in 0..cols {
            let x0 = c * cw;
            let y0 = r * ch;
            let mut lo = [255u8; 3];
            let mut hi = [0u8; 3];
            let mut n = 0usize;
            for y in (y0..y0 + ch).step_by(8) {
                for x in (x0..x0 + cw).step_by(8) {
                    let i = (y * w + x) * 4;
                    if i + 2 >= data.len() {
                        continue;
                    }
                    for k in 0..3 {
                        lo[k] = lo[k].min(data[i + k]);
                        hi[k] = hi[k].max(data[i + k]);
                    }
                    n += 1;
                }
            }
            if n == 0 || hi.iter().zip(lo.iter()).all(|(a, b)| a - b < 12) {
                continue;
            }
            let cx = (x0 + cw / 2) as i32;
            let cy = (y0 + ch / 2) as i32;
            let idx = centers.len() + 1;
            centers.push((cx, cy));
            lines.push(format!("@e{} {cx},{cy} {cw}x{ch}", VGRID_BASE + idx - 1));
        }
    }
    *GRID.lock().unwrap() = centers.clone();
    let gen = EPOCH.load(std::sync::atomic::Ordering::Relaxed);
    let mut vg = vgrid().lock().unwrap();
    vg.clear();
    for (i, &(x, y)) in centers.iter().enumerate() {
        vg.insert(VGRID_BASE + i, (x, y, gen));
    }
    if lines.is_empty() {
        return format!("视觉网格 {cols}x{rows}：画面是纯色，没有可点的格子");
    }
    format!(
        "视觉网格 {cols}x{rows}：{} 个有内容的格子（@eN 只对本次 vshot 有效）\n{}",
        lines.len(),
        lines.join("\n")
    )
}

fn vclick(arg: &str, app: &Arc<Mutex<App>>) -> String {
    if let Some(h) = headless_hint(app, "vclick") { return h; }
    let a = arg.trim();
    let n = if let Some(x) = a.strip_prefix("@g").and_then(|x| x.parse::<usize>().ok()) {
        x
    } else if let Some(x) = ref_of(a) {
        if x >= VGRID_BASE { x - VGRID_BASE + 1 } else { return "err vclick 需要网格编号 @e1001+".into() }
    } else {
        return "err 用法：vclick @e1001（或老的 @g1）".into();
    };
    let g = GRID.lock().unwrap();
    let Some(&(x, y)) = g.get(n.saturating_sub(1)) else {
        return format!("err 没有网格 {n}（先 vshot）");
    };
    drop(g);
    click_xy(x, y, app, format!("视觉格子 {n}"))
}

/// BMP 字节流。`dump_bmp` 与 HTTP 预览共用这份格式，避免两条路画出来的东西不一样。
/// 无压缩 32bpp：任何工具都能直接打开，代价是一帧 1600x900 就 5.7MB。
pub fn bmp_bytes(w: usize, h: usize, data: &[u8]) -> Vec<u8> {
    let row = w * 4;
    let image_size = row * h;
    let mut out = Vec::with_capacity(54 + image_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + image_size) as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    // 负高度 = 自上而下，正好和我们的缓冲同序，不用翻转
    out.extend_from_slice(&(-(h as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&data[..image_size.min(data.len())]);
    out
}

pub fn dump_bmp(tag: &str, s: &super::x11::Shot) -> Result<std::path::PathBuf, String> {
    if s.data.len() < s.w * s.h * 4 {
        return Err(format!("帧数据不完整（{} 字节）", s.data.len()));
    }
    let out = bmp_bytes(s.w, s.h, &s.data);
    let path = crate::util::session_dir().join(format!("frame_{tag}.bmp"));
    std::fs::write(&path, &out).map_err(|e| format!("写 {} 失败：{e}", path.display()))?;
    Ok(path)
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 钉死 BMP 通道顺序：Windows 侧曾把 R 写进 B 位（粉色变紫），
    /// Linux 侧必须保证 BGRA 缓冲按原字节落盘、不被交换。
    #[test]
    fn bmp_bytes_preserves_bgra_channel_order() {
        // 已知色 rgb(255,128,64) → 内存 BGRA = [64,128,255,255]
        let (w, h) = (2usize, 1usize);
        let data = vec![64u8, 128, 255, 255, 64, 128, 255, 255];
        let bmp = bmp_bytes(w, h, &data);
        assert_eq!(&bmp[..2], b"BM");
        let off = u32::from_le_bytes(bmp[10..14].try_into().unwrap()) as usize;
        // BMP 存 B,G,R,A；第一个像素必须是 64,128,255（不是 255,128,64）
        assert_eq!(&bmp[off..off + 4], &[64, 128, 255, 255]);
        // 全尺寸写回，不留半截
        assert_eq!(bmp.len(), 54 + w * h * 4);
    }

    /// 负高度 = 自上而下，检查元数据没被误改（改了会导致画面上下翻转）
    #[test]
    fn bmp_bytes_uses_top_down_height() {
        let bmp = bmp_bytes(1, 1, &[0, 0, 0, 255]);
        let height = i32::from_le_bytes(bmp[22..26].try_into().unwrap());
        assert_eq!(height, -1, "高度必须是负数（自上而下），否则画面会上下颠倒");
    }

    #[test]
    fn snap_line_tolerates_1px_jitter() {
        // focus 会让元素位移 1-2px；身份按 8px 分桶后应视为同一个元素
        let a = snap_line("@e1 input[text] \"搜索框\" 8,11 185x21 focus val=hello").unwrap();
        let b = snap_line("@e1 input[text] \"搜索框\" 9,12 185x21").unwrap();
        assert_eq!(a.1, b.1, "1px 位移不该被当成不同元素");
        assert_ne!(a.2, b.2, "状态不同应该被识别");
    }

    #[test]
    fn snap_line_different_name_is_different_element() {
        let a = snap_line("@e1 button \"保存\" 8,11 80x20").unwrap();
        let b = snap_line("@e2 button \"删除\" 8,11 80x20").unwrap();
        assert_ne!(a.1, b.1);
    }

    #[test]
    fn ref_of_rejects_zero_and_garbage() {
        assert_eq!(ref_of("@e3"), Some(3));
        assert_eq!(ref_of("e12"), Some(12));
        assert_eq!(ref_of("@e0"), None); // AX 桥接失败时曾输出 @e0，必须拒绝
        assert_eq!(ref_of("abc"), None);
    }

    #[test]
    fn unquote_strips_both_quote_styles() {
        assert_eq!(unquote("\"hello\""), "hello");
        assert_eq!(unquote("'hello'"), "hello");
        assert_eq!(unquote("hello"), "hello");
    }
}
