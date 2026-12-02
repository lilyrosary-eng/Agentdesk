//! 日志：同时打到 stdout 和 `%TEMP%\agentdesk\agentdesk.log`。
//! 规矩：所有失败、降级、兜底都必须显式打出来，方便事后捞。

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();
static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// 构建版本号 = 打包时间（`yyyyMMdd-HHmm`），由 `tools/pack.ps1` 通过
/// `AGENTDESK_BUILD` 注入、`build.rs` 编译进 exe。非发布构建是 `dev`。
///
/// 存在的意义只有一个：**让"哪个是新的"不用猜**。文件名、`--version`、
/// 启动日志首行三处是同一个字符串，而且复制/解压不会改它（mtime 会）。
pub const BUILD: &str = match option_env!("AGENTDESK_BUILD") {
    Some(v) => v,
    None => "dev",
};


pub fn dir() -> PathBuf {
    let d = std::env::temp_dir().join("agentdesk");
    let _ = std::fs::create_dir_all(&d);
    d
}

static SESSION: OnceLock<String> = OnceLock::new();

/// 会话名（--session 指定）。多实例并存时，帧、轨迹、无障碍凭据按会话分开，
/// 不然后写的人会直接覆盖前一个人的状态。
pub fn set_session(name: &str) {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let name = if safe.is_empty() {
        format!("pid{}", std::process::id())
    } else {
        safe
    };
    let _ = SESSION.set(name);
}

pub fn session() -> &'static str {
    SESSION.get().map(|s| s.as_str()).unwrap_or("default")
}

/// 本会话私有目录
pub fn session_dir() -> PathBuf {
    let d = dir().join("sessions").join(session());
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn init() {
    START.get_or_init(Instant::now);
    // 多实例并发是这套方案的核心用途，日志必须按实例分开写，否则两个进程
    // 交叉追加会把排查信息搅成一团。默认 `agentdesk_<pid>.log`；
    // `AGENTDESK_LOG` 可显式指定（自检/回归时固定路径用）。
    let path = match std::env::var("AGENTDESK_LOG") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => dir().join(format!("agentdesk_{}.log", std::process::id())),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => {
            *LOG.lock().unwrap() = Some(f);
            log(&format!(
                "==== 启动 pid={} rust={} log={}",
                std::process::id(),
                env!("CARGO_PKG_VERSION"),
                path.display()
            ));
        }
        Err(e) => eprintln!("[util] 打不开日志文件 {:?}: {e}", path),
    }
}

/// 本进程是否挂到了目标程序的控制台上（只有 Windows 的 conin 通道会做这件事）。
/// 挂上去以后 stdout 指向的是别人的终端，再打日志等于往人家屏幕上写字。
#[cfg(windows)]
fn attached_to_target_console() -> bool {
    crate::conin::attached()
}

#[cfg(not(windows))]
fn attached_to_target_console() -> bool {
    false
}

pub fn log(msg: &str) {
    let ms = START.get().map(|s| s.elapsed().as_millis()).unwrap_or(0);
    // 不能用 println!：控制台注入通道会 FreeConsole，届时标准输出句柄失效，
    // println! 写失败会直接 panic，把整个进程带下去。这里改成可失败写入。
    // 另外：挂上目标控制台以后，标准输出指向的就是目标终端，再打日志等于往人家屏幕写字
    // → 只写文件。这条只对 Windows 的控制台注入通道成立，其它平台恒定为"没挂"。
    if !attached_to_target_console() {
        use std::io::Write;
        let out = std::io::stdout();
        let mut g = out.lock();
        let _ = writeln!(g, "[{:>7}ms] {}", ms, msg);
    }
    if let Ok(mut g) = LOG.lock() {
        if let Some(f) = g.as_mut() {
            use std::io::Write;
            let _ = writeln!(f, "[{:>7}ms] {}", ms, msg);
        }
    }
}
