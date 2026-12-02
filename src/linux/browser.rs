//! 浏览器一键切换（Rust 核心实现）。
//!
//! 为什么在 Rust 里而不是 Python 脚本：
//! 浏览器发现/内核判定/wrapper 解析/启动，本来就是核心逻辑。
//! 放脚本里会变成第二份实现，与 `mod.rs` 的 BROWSER_CANDIDATES 漂移
//! （实测已经漂移过一次：Python 修了 /dev/null 误判，Rust 侧没有）。
//! 这里做成唯一的发现入口，`mod.rs` 的 spawn_browser 复用这里的函数。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// 候选名 → 显示名。顺序即优先级。
pub const CANDIDATES: &[(&str, &str)] = &[
    ("microsoft-edge", "Edge"),
    ("microsoft-edge-stable", "Edge Stable"),
    ("google-chrome", "Chrome"),
    ("google-chrome-stable", "Chrome Stable"),
    ("chrome", "Chrome"),
    ("chrome-headless-shell", "Chrome Headless Shell"),
    ("chromium", "Chromium"),
    ("chromium-browser", "Chromium"),
    ("firefox", "Firefox"),
    ("firefox-esr", "Firefox ESR"),
    ("360se", "360 安全浏览器"),
    ("360chrome", "360 极速浏览器"),
    ("360browser", "360 浏览器"),
    ("sogouexplorer", "搜狗浏览器"),
    ("sgbrowser", "搜狗浏览器"),
    ("QQBrowser", "QQ 浏览器"),
    ("qqbrowser", "QQ 浏览器"),
    ("maxthon", "傲游浏览器"),
    ("mxbrowser", "傲游浏览器"),
    ("liebao", "猎豹浏览器"),
    ("2345explorer", "2345 浏览器"),
    ("brave-browser", "Brave"),
    ("vivaldi", "Vivaldi"),
    ("opera", "Opera"),
    ("opera-stable", "Opera"),
    ("librewolf", "LibreWolf"),
    ("waterfox", "Waterfox"),
    ("safari", "Safari"),
];

#[derive(Clone, Debug)]
pub struct Browser {
    pub key: String,
    pub name: String,
    pub path: PathBuf,
    pub real: PathBuf,
    pub gecko: bool,
    pub wrapper: bool,
}

impl Browser {
    pub fn kernel(&self) -> &'static str {
        if self.gecko { "gecko" } else { "chromium" }
    }
}

pub fn is_gecko(path: &str) -> bool {
    let n = path.to_ascii_lowercase();
    ["firefox", "librewolf", "waterfox"].iter().any(|k| n.contains(k))
}

/// 解析 wrapper 脚本到真实二进制。
/// 关键：exec 一行里可能有 `/dev/null` 重定向，那不是浏览器。
fn resolve_wrapper(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(meta) = fs::metadata(&canonical) else { return canonical.clone() };
    // ELF 可执行文件不是 wrapper——符号链接解到真实二进制后就该停
    let Ok(head) = fs::read(&canonical) else { return canonical };
    if head.starts_with(b"\x7fELF") { return canonical; }
    if meta.len() > 8192 || !meta.is_file() { return canonical; }
    let Ok(text) = fs::read_to_string(&canonical) else { return canonical };
    if !text.starts_with("#!") { return canonical; }
    let p = canonical;
    for line in text.lines() {
        let line = line.trim();
        let rest = match line.strip_prefix("exec ") {
            Some(r) => r,
            None => continue,
        };
        for token in rest.split_whitespace() {
            if !token.starts_with('/') { continue; }
            let q = Path::new(token);
            if !q.is_file() || q.starts_with("/dev") { continue; }
            use std::os::unix::fs::PermissionsExt;
            if q.metadata().ok().and_then(|m| m.permissions().mode().checked_add(0))
                .map(|m| m & 0o111 != 0).unwrap_or(false)
            {
                return q.to_path_buf();
            }
        }
    }
    p
}

fn which(name: &str) -> Option<PathBuf> {
    let out = Command::new("which").arg(name).output().ok()?;
    if !out.status.success() { return None; }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}

/// 唯一的浏览器发现入口。Rust 核心与 CLI 子命令共用。
pub fn discover() -> Vec<Browser> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if let Ok(env) = std::env::var("AGENTDESK_BROWSER") {
        let p = PathBuf::from(env.trim());
        if p.exists() {
            let real = resolve_wrapper(&p);
            seen.insert(real.clone());
            out.insert(0, Browser {
                key: p.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                name: p.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                gecko: is_gecko(&p.to_string_lossy()),
                wrapper: real != p,
                real,
                path: p,
            });
        }
    }

    for (key, label) in CANDIDATES {
        let Some(p) = which(key) else { continue };
        let real = resolve_wrapper(&p);
        if !seen.insert(real.clone()) { continue; }
        out.push(Browser {
            key: (*key).to_string(),
            name: (*label).to_string(),
            gecko: is_gecko(key),
            wrapper: real != p,
            real,
            path: p,
        });
    }
    out
}

fn config_path() -> PathBuf {
    if let Ok(p) = std::env::var("AGENTDESK_BROWSER_CONFIG") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    Path::new(&home).join(".config/agentdesk/browser.json")
}

pub fn selected() -> Option<Browser> {
    let cfg = fs::read_to_string(config_path()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&cfg).ok()?;
    let key = v.get("key")?.as_str()?;
    discover().into_iter().find(|b| b.key == key)
}

fn save_selected(b: &Browser) -> Result<(), String> {
    let p = config_path();
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("建配置目录失败：{e}"))?;
    }
    let json = serde_json::json!({
        "key": b.key, "name": b.name, "path": b.real.to_string_lossy(),
        "kernel": b.kernel(), "wrapper": b.wrapper,
    });
    fs::write(&p, serde_json::to_string_pretty(&json).unwrap_or_default() + "\n")
        .map_err(|e| format!("写配置失败：{e}"))
}

/// 默认 headless：浏览器控制不该碰用户桌面、不该依赖 Xvfb。
pub fn default_headless(b: &Browser) -> bool {
    if b.gecko { return false; }
    std::env::var("AGENTDESK_HEADLESS").as_deref() != Ok("0")
}

// ---------------- CLI 子命令 ----------------

pub fn cmd(args: &[String]) -> i32 {
    if args.is_empty() { return help(); }
    match args[0].as_str() {
        "list" => cmd_list(),
        "use" => args.get(1).map(|k| cmd_use(k)).unwrap_or(2),
        "current" => cmd_current(),
        "start" => cmd_start(args.get(1).map(String::as_str).unwrap_or("about:blank"), &args[2..]),
        "doctor" => cmd_doctor(),
        _ => help(),
    }
}

fn help() -> i32 {
    println!("AgentDesk 浏览器一键切换\n\n\
        agentdesk browser list                  发现浏览器 + 标内核/wrapper\n\
        agentdesk browser use <名字>            记住选择（edge/firefox/chrome…）\n\
        agentdesk browser current               当前选择\n\
        agentdesk browser start [URL]           一键启动（协议/headless 自动）\n\
        agentdesk browser doctor                冒烟自检：起→snapshot→click→关");
    2
}

fn cmd_list() -> i32 {
    let bs = discover();
    if bs.is_empty() {
        println!("本机没找到浏览器候选。装一个，或设 AGENTDESK_BROWSER=/path/to/browser");
        return 1;
    }
    let cur = selected().map(|b| b.key).unwrap_or_default();
    println!("{:<4} {:<16} {:<10} {}", "选择", "显示名", "内核", "路径");
    for b in &bs {
        let mark = if b.key == cur { "*" } else { " " };
        let flag = if b.wrapper { " [wrapper→真实路径]" } else { "" };
        println!("{:<4} {:<16} {:<10} {}{}", mark, b.name, b.kernel(), b.real.display(), flag);
    }
    println!("\n* = 当前选择（agentdesk browser use <名字> 切换）");
    if bs.iter().any(|b| b.wrapper) {
        println!("注意：wrapper 会强制 -profile 抢你的浏览器 profile；start 自动用真实路径绕过。");
    }
    0
}

fn cmd_use(key: &str) -> i32 {
    let Some(b) = discover().into_iter().find(|b| {
        b.key.eq_ignore_ascii_case(key) || b.name.eq_ignore_ascii_case(key)
    }) else {
        println!("没找到浏览器：{key}。先跑 agentdesk browser list");
        return 1;
    };
    match save_selected(&b) {
        Ok(()) => {
            println!("已选 {}（{}，{}）", b.name, b.kernel(), b.real.display());
            if b.wrapper { println!("已自动绕过 wrapper {}", b.path.display()); }
            0
        }
        Err(e) => { println!("err {e}"); 1 }
    }
}

fn cmd_current() -> i32 {
    match selected() {
        Some(b) => {
            println!("{}（{}）→ {}", b.name, b.kernel(), b.real.display());
            0
        }
        None => {
            println!("还没选浏览器。跑 agentdesk browser use <名字>");
            1
        }
    }
}

fn cmd_start(url: &str, extra: &[String]) -> i32 {
    let b = selected().or_else(|| discover().into_iter().next());
    let Some(b) = b else {
        println!("没找到浏览器。跑 agentdesk browser list");
        return 1;
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agentdesk"));
    let mut cmd = Command::new(&exe);
    let session = std::env::var("AGENTDESK_SESSION")
        .unwrap_or_else(|_| format!("browser_{}", b.key));
    cmd.arg("--session").arg(&session)
        .arg("--browser").arg(url)
        .arg("--no-gui")
        .env("AGENTDESK_BROWSER", &b.real);
    if b.gecko {
        cmd.env("AGENTDESK_ENGINE", "bidi");
    } else {
        cmd.env_remove("AGENTDESK_ENGINE");
    }
    if default_headless(&b) {
        cmd.arg("--headless");
        println!("  本机默认 headless（不碰用户桌面、不依赖 Xvfb）");
    }
    cmd.args(extra);
    println!("启动 {}（{}）→ {url}", b.name, b.kernel());
    println!("  真实二进制：{}", b.real.display());
    if b.wrapper { println!("  已绕过 wrapper：{}", b.path.display()); }
    match cmd.status() {
        Ok(s) => s.code().unwrap_or(0),
        Err(e) => { println!("err 启动失败：{e}"); 1 }
    }
}

fn cmd_doctor() -> i32 {
    let b = selected().or_else(|| discover().into_iter().next());
    let Some(b) = b else { println!("没找到浏览器"); return 1; };

    let page = std::env::temp_dir().join("agentdesk_browser_doctor.html");
    if fs::write(&page,
        "<!doctype html><meta charset=utf-8><title>doctor</title>\
         <input id=q placeholder=搜索><button onclick=\"document.title='OK'\">搜索</button>"
    ).is_err() {
        println!("err 写测试页面失败");
        return 1;
    }
    let url = format!("file://{}", page.display());
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agentdesk"));
    let session = format!("doctor_{}", b.key);
    let log_path = std::env::temp_dir().join(format!("agentdesk_doctor_{}.log", b.key));
    let log = fs::File::create(&log_path).ok();
    let mut cmd = Command::new(&exe);
    cmd.arg("--session").arg(&session)
        .arg("--browser").arg(&url)
        .arg("--no-gui")
        .env("AGENTDESK_BROWSER", &b.real);
    if b.gecko { cmd.env("AGENTDESK_ENGINE", "bidi"); }
    if default_headless(&b) { cmd.arg("--headless"); }
    if let Some(l) = log {
        cmd.stdout(Stdio::from(l.try_clone().ok().unwrap()))
            .stderr(Stdio::from(l));
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => { println!("err 启动失败：{e}"); return 1; }
    };
    std::thread::sleep(std::time::Duration::from_millis(800));

    // 用 Rust 直接发 ctl 命令（auth + snapshot + click + url），不依赖 Python
    let result = doctor_probe(&session);
    let _ = child.kill();
    let _ = child.wait();
    match result {
        Ok(()) => {
            println!("PASS {}（{}）：snapshot → click → title=OK", b.name, b.kernel());
            0
        }
        Err(e) => {
            println!("FAIL {}：{e}。日志：{}", b.name, log_path.display());
            1
        }
    }
}

/// 读 session 的 ctl 端口/token，发三条命令验证闭环。
fn doctor_probe(session: &str) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let dir = Path::new(&home).join(".local/share/agentdesk/sessions");
    // 兼容实际 session 目录：优先 /tmp/agentdesk/sessions/<name>
    let dirs = [dir, PathBuf::from("/tmp/agentdesk/sessions")];
    // ctl 就绪后写 /tmp/agentdesk/current.json（含本实例的 port/token）。
    // 轮询等它出现——起进程到 ctl 就绪有几百 ms 延迟。
    let mut endpoint: Option<(u16, String)> = None;
    for _ in 0..40 {
        if let Ok(txt) = fs::read_to_string("/tmp/agentdesk/current.json") {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                if v.get("session").and_then(|x| x.as_str()) == Some(session) {
                    if let (Some(p), Some(t)) = (
                        v.get("port").and_then(|x| x.as_u64()),
                        v.get("token").and_then(|x| x.as_str()),
                    ) {
                        endpoint = Some((p as u16, t.to_string()));
                        break;
                    }
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    let (port, token) = endpoint.ok_or("找不到本实例的 ctl 端口/token")?;

    let mut s = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("连 ctl：{e}"))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3))).ok();
    let mut buf = Vec::new();
    let read_until_end = |s: &mut TcpStream, buf: &mut Vec<u8>| -> String {
        loop {
            if let Some(pos) = buf.windows(13).position(|w| w == b"<END:agentdesk>") {
                let out = String::from_utf8_lossy(&buf[..pos]).to_string();
                buf.drain(..pos + 13);
                return out;
            }
            let mut b = [0u8; 4096];
            match s.read(&mut b) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&b[..n]),
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(buf).to_string()
    };
    s.write_all(format!("auth {token}\n").as_bytes()).map_err(|e| e.to_string())?;
    read_until_end(&mut s, &mut buf);
    for c in ["snapshot", "click @e2", "url"] {
        s.write_all(format!("{c}\n").as_bytes()).map_err(|e| e.to_string())?;
        let r = read_until_end(&mut s, &mut buf);
        if c == "snapshot" && !r.contains("@e2") { return Err("snapshot 里没有 @e2".into()); }
        if c == "url" && !r.contains("OK") { return Err("点击后 title 不是 OK".into()); }
    }
    Ok(())
}
