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

#[allow(dead_code)]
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

/// 把无障碍打开。**只在显式要求时做**（`--a11y`），因为这是会话级全局开关：
/// 开了以后整个用户会话的所有应用都会接上 a11y 桥。
///
/// 血案：第一版顺手把 `ScreenReaderEnabled` 也设成 true，结果用户那边
/// 鼠标悬停什么都开始朗读（systemd 把 speech-dispatcher 拉起来了）。
/// 那个标志的语义是"有读屏软件在跑"，客户端据此决定要不要播报 ——
/// **绝对不能再碰它**，这条是硬约束。
pub fn ensure_enabled() {
    // 全局 D-Bus 属性只能有一个主人：两个会话各存一份"之前是 false"，
    // 其中一个退出就会把另一个还开着的开关关掉（实测这类竞态很难查）。
    let owner = crate::util::dir().join("a11y_owner");
    if let Ok(txt) = std::fs::read_to_string(&owner) {
        if let Ok(pid) = txt.trim().parse::<u32>() {
            let alive = std::path::Path::new(&format!("/proc/{pid}")).exists();
            if alive && pid != std::process::id() {
                log(&format!(
                    "[a11y] 会话 {} 已持有无障碍开关（pid {pid}），本会话跳过；                     关掉那个会话后才能用 --a11y",
                    crate::util::session()
                ));
                return;
            }
        }
    }
    let Ok(session) = std::env::var("DBUS_SESSION_BUS_ADDRESS") else {
        log("[a11y] 没有 DBUS_SESSION_BUS_ADDRESS，无法开启（应用不会有语义树）");
        return;
    };
    if status(&session, "IsEnabled").as_deref() == Some("true") {
        log("[a11y] IsEnabled 本来就是开的（不是我们改的），不动它");
        return;
    }
    // 先落一份"我们改过"的凭据：万一进程被强杀，下次启动能还原
    let guard = crate::util::session_dir().join("a11y_dirty");
    let _ = std::fs::write(&guard, "false");
    set_status(&session, "IsEnabled", "true");
    let _ = std::fs::write(&owner, std::process::id().to_string());
    log("[a11y] 已开启 IsEnabled（会话级；退出时会还原）");
}

/// 启动时调用：上次异常退出把开关留在打开状态的，先还原。
pub fn restore_if_dirty() {
    let guard = crate::util::session_dir().join("a11y_dirty");
    let Ok(prev) = std::fs::read_to_string(&guard) else {
        return;
    };
    // 别的会话还活着并持有开关时，绝不能把全局属性关掉——
    // 那等于用自己上次崩溃的凭据，去关掉别人正在用的功能。
    let owner = crate::util::dir().join("a11y_owner");
    let other_owner = std::fs::read_to_string(&owner)
        .ok()
        .and_then(|t| t.trim().parse::<u32>().ok())
        .filter(|pid| *pid != std::process::id())
        .filter(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists());
    if let Some(pid) = other_owner {
        log(&format!(
            "[a11y] 本会话有遗留凭据，但 pid {pid} 仍持有开关；跳过还原，避免关掉别人"
        ));
    } else if let Ok(session) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        set_status(&session, "IsEnabled", prev.trim());
        log(&format!(
            "[a11y] 上次异常退出留下了无障碍开关，已还原为 {}",
            prev.trim()
        ));
    }
    let _ = std::fs::remove_file(&guard);
    release_owner();
}

/// 正常退出时调用。
fn release_owner() {
    let owner = crate::util::dir().join("a11y_owner");
    if let Ok(txt) = std::fs::read_to_string(&owner) {
        if txt.trim().parse::<u32>().ok() == Some(std::process::id()) {
            let _ = std::fs::remove_file(&owner);
        }
    }
}

pub fn restore_on_exit() {
    let guard = crate::util::session_dir().join("a11y_dirty");
    let Ok(prev) = std::fs::read_to_string(&guard) else {
        return;
    };
    if let Ok(session) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        set_status(&session, "IsEnabled", prev.trim());
        log("[a11y] 已还原会话的无障碍开关");
    }
    let _ = std::fs::remove_file(&guard);
    release_owner();
}

fn status(session: &str, prop: &str) -> Option<String> {
    let raw = gdbus(
        session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.freedesktop.DBus.Properties.Get",
        &["org.a11y.Status", prop],
    )?;
    // (<true>,) → true
    let v = raw.trim();
    let v = v.strip_prefix("(<").or_else(|| v.strip_prefix('(')).unwrap_or(v);
    let v = v.split('>').next().unwrap_or(v);
    Some(v.trim_matches(|c: char| c == ',' || c == ')' || c == ' ').to_string())
}

fn set_status(session: &str, prop: &str, val: &str) {
    let _ = gdbus(
        session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.freedesktop.DBus.Properties.Set",
        &["org.a11y.Status", prop, &format!("<{val}>")],
    );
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
#[allow(dead_code)]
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
    // 真 gdbus 输出用单引号；(<"x">,) 这种双引号形式也顺手兼容，免得以后踩
    let s = s.strip_prefix('<').unwrap_or(s);
    let s = s.strip_prefix('\'').or_else(|| s.strip_prefix('"')).unwrap_or(s);
    let s = s.split(|c| c == '\'' || c == '"').next().unwrap_or(s);
    s.to_string()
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

/// 一个节点（从 Cache.GetItems 里解析出来的原始信息）
#[derive(Debug)]
struct Raw {
    path: String,
    parent: String,
    #[allow(dead_code)]
    index: i32,
    ifaces: Vec<String>,
    name: String,
    role_num: u32,
}

/// 解析 `org.a11y.atspi.Cache.GetItems` 的返回。
///
/// 一次调用拿到整棵树，比递归 GetChildren 快一个数量级（递归是每节点 4 次调用）。
/// 输出是 GVariant 文本，一个节点长这样（注意每个节点三元组的后两项才是父路径）：
/// ```text
/// (('bus', '/org/.../a11y/AA'),   ← 自己
///  ('bus', '/org/a11y/atspi/accessible/root'),  ← 所属应用
///  ('bus', '/org/.../a11y/BB'),   ← 父节点
///  0, 3,                          ← 在父里的序号、子节点数
///  ['org.a11y.atspi.Accessible', ...],
///  '名字', <role>, '描述', [states])
/// ```
fn parse_cache(raw: &str) -> Vec<Raw> {
    let mut out = Vec::new();
    for chunk in raw.split("(('").skip(1) {
        // 1) 扫引号串。注意 split("(('") 把第一个值的**开引号**吃掉了，
        //    所以第一个引号是闭合引号——补一个引号让它重新成对，否则后面全部错位。
        let chunk = format!("'{}", chunk);
        let mut paths: Vec<String> = Vec::new();
        let mut name = String::new();
        let mut rest: &str = &chunk;
        while let Some(i) = rest.find('\'') {
            let before = &rest[..i];
            let after = &rest[i + 1..];
            let Some(j) = after.find('\'') else { break };
            let val = &after[..j];
            if before.ends_with("], ") {
                // 接口列表之后紧跟的就是名字
                if name.is_empty() {
                    name = val.to_string();
                }
            } else if val.starts_with('/') && !val.contains(' ') {
                paths.push(val.to_string());
            }
            rest = &after[j + 1..];
        }
        let Some(path) = paths.first().cloned() else { continue };
        let parent = paths.get(2).cloned().unwrap_or_else(|| "/".into());

        // 2) 接口列表
        let ifaces: Vec<String> = chunk
            .split_once('[')
            .and_then(|(_, r)| r.split_once(']'))
            .map(|(inside, _)| {
                inside
                    .split('\'')
                    .filter(|s| s.starts_with("org.a11y.atspi."))
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default();

        // 3) 数字域：先抹掉引号串和 "uint32" 这个词，剩下的数就是
        //    [在父里的序号, 子节点数, role, ...states]
        let stripped: String = strip_quoted(&chunk).replace("uint32", " ");
        let nums: Vec<i64> = stripped
            .split(|c: char| !(c.is_ascii_digit() || c == '-'))
            .filter(|t| !t.is_empty() && *t != "-")
            .filter_map(|t| t.parse::<i64>().ok())
            .collect();
        let index = nums.first().copied().unwrap_or(0) as i32;
        let role_num = nums.get(2).copied().unwrap_or(0) as u32;

        out.push(Raw { path, parent, index, ifaces, name, role_num });
    }
    out
}

/// 把 'xxx' 换成 ''（连同内容），方便后面只按数字切。
fn strip_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut inside = false;
    for c in s.chars() {
        if c == '\'' {
            inside = !inside;
            out.push(' ');
            continue;
        }
        if !inside {
            out.push(c);
        }
    }
    out
}

/// 抓一棵树。`pids` 是这块桌面自己的进程，只有它们的节点会进结果。
pub fn snapshot(pids: &[u32], max_nodes: usize) -> Result<Vec<El>, String> {
    let addr = a11y_addr().ok_or_else(|| {
        "没有无障碍总线（AT-SPI）。确认用 --a11y 启动，且目标程序实现了无障碍。".to_string()
    })?;

    let mut out: Vec<El> = Vec::new();
    let mut idx = 0usize;
    let mut role_names: std::collections::HashMap<u32, String> = std::collections::HashMap::new();

    for bus in list_buses(&addr) {
        let Some(pid) = app_pid(&addr, &bus) else { continue };
        if !pids.is_empty() && !pids.contains(&pid) {
            continue;
        }
        let Some(raw) = gdbus(
            &addr,
            &bus,
            "/org/a11y/atspi/cache",
            "org.a11y.atspi.Cache.GetItems",
            &[],
        ) else {
            continue;
        };
        let nodes = parse_cache(&raw);
        if std::env::var("AGENTDESK_TRACE").is_ok() {
            log(&format!("[a11y] pid={pid} cache 节点 {}", nodes.len()));
        }
        // 父路径 → 用于算深度
        let by_path: std::collections::HashMap<String, &Raw> =
            nodes.iter().map(|n| (n.path.clone(), n)).collect();
        for n in &nodes {
            let depth = {
                let mut d = 0usize;
                let mut cur = n.parent.clone();
                while let Some(p) = by_path.get(&cur) {
                    d += 1;
                    if p.path == p.parent || d > 12 {
                        break;
                    }
                    cur = p.parent.clone();
                }
                d.saturating_sub(1)
            };
            let clickable = n.ifaces.iter().any(|i| i == "org.a11y.atspi.Action");
            if !clickable && n.name.trim().is_empty() {
                continue;
            }
            // 角色号 → 名字：按号缓存，通常只有几种，省掉每节点一次调用
            let role = match role_names.get(&n.role_num) {
                Some(r) => r.clone(),
                None => {
                    let r = gdbus(
                        &addr,
                        &bus,
                        &n.path,
                        "org.a11y.atspi.Accessible.GetRoleName",
                        &[],
                    )
                    .map(|s| str_prop(&s))
                    .unwrap_or_else(|| format!("role{}", n.role_num));
                    role_names.insert(n.role_num, r.clone());
                    r
                }
            };
            idx += 1;
            out.push(El {
                idx,
                depth,
                role,
                name: n.name.clone(),
                bus: bus.clone(),
                path: n.path.clone(),
                rect: (0, 0, 0, 0),
                actions: if clickable { vec!["click".into()] } else { Vec::new() },
                actionable: clickable,
            });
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
             确认两点：用 --a11y 启动；程序实现了 AT-SPI（xterm 没有）。"
        ));
    }

    // 补几何：缓存里没有坐标，只能逐个问 Component.GetExtents。
    // 只给"能点"的补，且设上限——每个节点一次 D-Bus 往返（~15ms），
    // 无上限的话一棵大树能把快照拖到几秒。
    let mut budget = 40usize;
    for el in out.iter_mut() {
        if !el.actionable || budget == 0 {
            continue;
        }
        if let Some(r) = extents(el) {
            el.rect = r;
            budget -= 1;
        }
    }
    log(&format!("[a11y] snapshot 得到 {} 个节点", out.len()));
    Ok(out)
}

/// 取元素的屏幕矩形。缓存里没有几何，点的时候才问一次——快照不做无用功。
pub fn extents(el: &El) -> Option<(i32, i32, i32, i32)> {
    let raw = gdbus(
        &a11y_addr()?,
        &el.bus,
        &el.path,
        "org.a11y.atspi.Component.GetExtents",
        &["0"],
    )?;
    let v = nums(&raw);
    if v.len() >= 4 && v[2] > 0 && v[3] > 0 {
        Some((v[0], v[1], v[2], v[3]))
    } else {
        None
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


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn str_prop_handles_variant_wrapper() {
        assert_eq!(str_prop("('文字',)"), "文字");
        assert_eq!(str_prop("(<\"主文件夹\">,)"), "主文件夹");
        // 上面那条用的是双引号形式，真实 gdbus 输出是 (<'主文件夹'>,)
        assert_eq!(str_prop("(<'主文件夹'>,)"), "主文件夹");
        assert_eq!(str_prop("('',)"), "");
    }

    #[test]
    fn last_u32_ignores_type_name_digits() {
        // 血案：扫数字会把 "uint32" 里的 32 当成值，所有应用都变成 pid=32
        assert_eq!(last_u32("(<uint32 1234>,)"), Some(1234));
        assert_eq!(last_u32("(uint32 42,)"), Some(42));
        assert_eq!(last_u32("()"), None);
    }

    #[test]
    fn parse_children_takes_default_bus() {
        let raw = "([(':1.2', objectpath '/x'), (':1.2', '/y')],)";
        assert_eq!(parse_children(raw, ":1.9"), vec![
            (":1.2".into(), "/x".into()),
            (":1.2".into(), "/y".into()),
        ]);
    }

    #[test]
    fn parse_cache_real_gdbus_sample() {
        // 从本机 gnome-calculator 的 Cache.GetItems 原样取的一段
        let raw = "([((':1.2', objectpath '/org/a11y/atspi/accessible/root'), (':1.2', objectpath '/org/a11y/atspi/accessible/root'), ('', objectpath '/org/a11y/atspi/null'), -1, 0, ['org.a11y.atspi.Accessible', 'org.a11y.atspi.Application'], 'gnome-calculator', uint32 75, 'gnome-calculator', [uint32 0, 0])],)";
        let out = parse_cache(raw);
        assert_eq!(out.len(), 1, "解析出 {:?}", out);
        assert_eq!(out[0].path, "/org/a11y/atspi/accessible/root");
        assert_eq!(out[0].name, "gnome-calculator");
        assert_eq!(out[0].role_num, 75);
        assert!(out[0].ifaces.iter().any(|x| x == "org.a11y.atspi.Application"));
    }
}
