//! 语义层：把桌面读成"一棵可点的树"，用编号指挥，而不是猜坐标。
//!
//! 这一层是照 agent-browser 的思路做的（snapshot → `@e3` → 动作 → 再 snapshot），
//! Linux 上的对应物是 **AT-SPI2**（无障碍总线）。和 Windows 的 UIA 是同一个位置的东西：
//! 应用自己把控件树、角色、名字、动作、屏幕坐标报出来，我们只管读。
//!
//! 为什么先走 `gdbus` 子进程而不是直接实现 D-Bus 客户端：
//! D-Bus 线协议手搓不现实，引 zbus 会把 tokio 一起拉进来。先用子进程把**语义**跑通、
//! 把接口形状定下来，等确认这条路是主线，再换原生客户端（换的时候只动这一个文件）。
//! 代价是每次调用 ~15ms，一棵 30 节点的树要 1-2 秒——对"看一眼再动手"的节奏够用，
//! 但别指望它当高频探针。

use std::process::Command;

use crate::util::log;

#[derive(Clone, Debug)]
pub struct El {
    pub idx: usize,
    pub depth: usize,
    pub role: String,
    pub name: String,
    pub bus: String,
    pub path: String,
    pub rect: (i32, i32, i32, i32),
    pub actions: Vec<String>,
    /// 是否值得让 agent 看到（有名字/有动作/是个控件）
    pub actionable: bool,
}

impl El {
    pub fn center(&self) -> (i32, i32) {
        let (x, y, w, h) = self.rect;
        (x + w / 2, y + h / 2)
    }
}

fn gdbus(addr: &str, dest: &str, path: &str, method: &str, args: &[&str]) -> Option<String> {
    let mut c = Command::new("gdbus");
    c.arg("call").arg("--address").arg(addr).arg("--dest").arg(dest);
    c.arg("--object-path").arg(path).arg("--method").arg(method);
    for a in args {
        c.arg(a);
    }
    // gdbus 在方法不存在时会往 stderr 打一坨，别让它污染日志
    let out = c.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

/// 把无障碍打开。GTK 系应用是**在启动时**决定要不要接 AT-SPI 的，
/// 所以必须在 spawn 目标程序之前调，晚了就得重启应用才生效。
pub fn ensure_enabled() {
    let Ok(session) = std::env::var("DBUS_SESSION_BUS_ADDRESS") else {
        log("[a11y] 没有 DBUS_SESSION_BUS_ADDRESS，跳过（应用不会有语义树）");
        return;
    };
    for (prop, val) in [("IsEnabled", "<true>"), ("ScreenReaderEnabled", "<true>")] {
        let _ = gdbus(
            &session,
            "org.a11y.Bus",
            "/org/a11y/bus",
            "org.freedesktop.DBus.Properties.Set",
            &["org.a11y.Status", prop, val],
        );
    }
    log("[a11y] 已请求开启无障碍（org.a11y.Status.IsEnabled=true）");
}

/// 拿无障碍总线的地址。找不到就说明这台机器没跑 at-spi（或没开无障碍）。
fn a11y_addr() -> Option<String> {
    let session = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok()?;
    let raw = gdbus(
        &session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.a11y.Bus.GetAddress",
        &[],
    )?;
    // 形如 ('unix:path=/run/user/1000/at-spi/bus_0,guid=xxx',)
    let s = raw.trim();
    let s = s.strip_prefix("('").unwrap_or(s);
    let s = s.split("',").next().unwrap_or(s);
    if s.starts_with("unix:") {
        Some(s.to_string())
    } else {
        None
    }
}

fn list_buses(addr: &str) -> Vec<String> {
    let Some(raw) = gdbus(
        addr,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus.ListNames",
        &[],
    ) else {
        return Vec::new();
    };
    raw.split('\'')
        .filter(|s| s.starts_with(":1."))
        .map(|s| s.to_string())
        .collect()
}

/// 解析 `([(':1.2', objectpath '/x'), (':1.2', '/y')],)` 这种返回。
fn parse_children(raw: &str, default_bus: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for chunk in raw.split("), (").collect::<Vec<_>>() {
        let bus = chunk
            .split('\'')
            .find(|s| s.starts_with(":1."))
            .unwrap_or(default_bus)
            .to_string();
        if let Some(p) = chunk.split('\'').find(|s| s.starts_with('/')) {
            out.push((bus, p.to_string()));
        }
    }
    out
}

/// 取字符串值。gdbus 会给出几种外形：
///   ('文字',)          → 文字
///   (<'文字'>,)        → 文字（variant 包装）
fn str_prop(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix("(<").or_else(|| s.strip_prefix("(")).unwrap_or(s);
    let s = s.strip_prefix('\'').unwrap_or(s);
    // 到第一个引号为止就是值本身（不再依赖 "'," 这种组合，否则 (<'x'>,) 会只剩半截）
    let s = s.split('\'').next().unwrap_or(s);
    s.trim_start_matches('<').to_string()
}

fn nums(raw: &str) -> Vec<i32> {
    // ((0, 0, 880, 540),) → [0,0,880,540]
    raw.split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .filter(|s| !s.is_empty() && *s != "-")
        .filter_map(|s| s.parse::<i32>().ok())
        .collect()
}

/// 这个应用属于我们这块桌面吗？
///
/// **必须过滤**：无障碍总线是"每个用户一条"，用户的真实应用也挂在上面。
/// 不过滤的话，snapshot 会把用户正在用的窗口也列进来，agent 一点就点到人家头上了。
/// 用 pid 判定：AT-SPI 的 Application.Id 就是进程号，和我们 spawn 出来的对得上才算。
fn app_pid(addr: &str, bus: &str) -> Option<u32> {
    // 别用 org.a11y.atspi.Application.Id：实测多数工具包填的不是 pid。
    // 直接问总线"这个连接是哪个进程开的"，这是内核视角的事实。
    let raw = gdbus(
        addr,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus.GetConnectionUnixProcessID",
        &[bus],
    )?;
    last_u32(&raw)
}

/// gdbus 打印 variant 时会带上类型名：`(<uint32 1234>,)`。
/// 直接扫数字会把 "uint32" 里的 32 当成值（实测所有应用都"pid=32"）。
/// 所以取**最后一个**能解析成整数的词。
fn last_u32(raw: &str) -> Option<u32> {
    raw.split_whitespace()
        .filter_map(|tok| {
            let digits: String = tok.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() || digits != tok.trim_matches(|c: char| !c.is_ascii_digit()) {
                // 词里混了字母（uint32 这种）就不要
                if tok.chars().any(|c| c.is_ascii_alphabetic()) {
                    return None;
                }
            }
            digits.parse::<u32>().ok()
        })
        .last()
}

/// 抓一棵树。`pids` 是这块桌面自己的进程（Xvfb 目标程序及其 `--spawn` 的），
/// 只有它们的节点会进结果。
pub fn snapshot(pids: &[u32], max_nodes: usize) -> Result<Vec<El>, String> {
    let addr = a11y_addr().ok_or_else(|| {
        "没有无障碍总线（AT-SPI）。装 at-spi2-core 并确认会话里有 dbus；\
         或者这个应用压根没实现无障碍。"
            .to_string()
    })?;

    let buses = list_buses(&addr);
    if std::env::var("AGENTDESK_TRACE").is_ok() {
        log(&format!("[a11y] 总线 {addr} 上有 {} 个连接", buses.len()));
    }

    let mut out: Vec<El> = Vec::new();
    let mut idx = 0usize;
    // 每个应用的 root 会在每个连接的 GetChildren 里重复出现，必须去重，
    // 否则同一棵 nautilus 树会被走很多遍（实测重复了几十次）。
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut seen_pid: std::collections::HashSet<u32> = std::collections::HashSet::new();

    for bus in buses {
        let Some(root_raw) = gdbus(
            &addr,
            &bus,
            "/org/a11y/atspi/accessible/root",
            "org.a11y.atspi.Accessible.GetChildren",
            &[],
        ) else {
            continue;
        };
        for (app_bus, app_path) in parse_children(&root_raw, &bus) {
            if !seen.insert((app_bus.clone(), app_path.clone())) {
                continue;
            }
            // root 的子节点是"应用"这一层
            let pid = app_pid(&addr, &app_bus);
            // 同一个进程可能开两条连接（实测 nautilus 就有两棵一模一样的树），
            // 按 pid 只走一次，否则快照里每个元素都出现两遍。
            if let Some(p) = pid {
                if !seen_pid.insert(p) {
                    continue;
                }
            }
            let hit = pid.map(|p| pids.contains(&p)).unwrap_or(false);
            if std::env::var("AGENTDESK_TRACE").is_ok() {
                log(&format!(
                    "[a11y] 候选 bus={app_bus} path={app_path} pid={pid:?} 命中={hit}"
                ));
            }
            if !pids.is_empty() && !hit {
                continue;
            }
            walk(&addr, &app_bus, &app_path, 0, &mut out, &mut idx, max_nodes);
            if out.len() >= max_nodes {
                break;
            }
        }
        if out.len() >= max_nodes {
            break;
        }
    }

    if out.is_empty() {
        return Err(format!(
            "无障碍树里没找到本桌面的应用（目标程序 pid={pids:?}）。\
             多半是这个程序没实现 AT-SPI（xterm 就没有），换个 GTK/Qt 的程序试试。"
        ));
    }
    log(&format!("[a11y] snapshot 得到 {} 个节点", out.len()));
    Ok(out)
}

fn walk(
    addr: &str,
    bus: &str,
    path: &str,
    depth: usize,
    out: &mut Vec<El>,
    idx: &mut usize,
    max_nodes: usize,
) {
    if out.len() >= max_nodes || depth > 8 {
        return;
    }
    let role = gdbus(
        addr,
        bus,
        path,
        "org.a11y.atspi.Accessible.GetRoleName",
        &[],
    )
    .map(|s| str_prop(&s))
    .unwrap_or_default();
    let name = gdbus(
        addr,
        bus,
        path,
        "org.freedesktop.DBus.Properties.Get",
        &["org.a11y.atspi.Accessible", "Name"],
    )
    .map(|s| str_prop(&s))
    .unwrap_or_default();
    let rect = gdbus(
        addr,
        bus,
        path,
        "org.a11y.atspi.Component.GetExtents",
        &["0"],
    )
    .map(|s| {
        let v = nums(&s);
        if v.len() >= 4 {
            (v[0], v[1], v[2], v[3])
        } else {
            (0, 0, 0, 0)
        }
    })
    .unwrap_or((0, 0, 0, 0));
    let actions = gdbus(addr, bus, path, "org.a11y.atspi.Action.GetActions", &[])
        .map(|raw| {
            raw.split('\'')
                .filter(|s| {
                    !s.is_empty()
                        && !s.contains(',')
                        && !s.starts_with("a(sss")
                        && s.chars().all(|c| c.is_alphanumeric() || c == ' ' || c == '_')
                })
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let actionable = !actions.is_empty()
        || matches!(
            role.as_str(),
            "push button"
                | "toggle button"
                | "entry"
                | "text"
                | "link"
                | "check box"
                | "radio button"
                | "combo box"
                | "menu item"
                | "page tab"
                | "list item"
                | "slider"
                | "spin button"
        );

    // 只有"能看/能点"的节点给编号，容器节点只作为缩进层级出现
    if actionable || (!name.is_empty() && name.chars().any(|c| !c.is_whitespace())) {
        *idx += 1;
        out.push(El {
            idx: *idx,
            depth,
            role,
            name,
            bus: bus.to_string(),
            path: path.to_string(),
            rect,
            actions,
            actionable,
        });
    }

    if let Some(raw) = gdbus(
        addr,
        bus,
        path,
        "org.a11y.atspi.Accessible.GetChildren",
        &[],
    ) {
        for (b, child) in parse_children(&raw, bus) {
            walk(addr, &b, &child, depth + 1, out, idx, max_nodes);
        }
    }
}

/// 执行元素上的第一个动作（press/click 之类）。返回是否成功。
pub fn do_action(el: &El) -> bool {
    if el.actions.is_empty() {
        return false;
    }
    gdbus(
        &a11y_addr().unwrap_or_default(),
        &el.bus,
        &el.path,
        "org.a11y.atspi.Action.DoAction",
        &["0"],
    )
    .is_some()
}

pub fn grab_focus(el: &El) -> bool {
    gdbus(
        &a11y_addr().unwrap_or_default(),
        &el.bus,
        &el.path,
        "org.a11y.atspi.Component.GrabFocus",
        &[],
    )
    .is_some()
}
