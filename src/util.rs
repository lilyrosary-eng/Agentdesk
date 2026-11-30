//! 日志：同时打到 stdout 和 `%TEMP%\agentdesk\agentdesk.log`。
//! 规矩：所有失败、降级、兜底都必须显式打出来，方便事后捞。

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();
static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn dir() -> PathBuf {
    let d = std::env::temp_dir().join("agentdesk");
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

pub fn log(msg: &str) {
    let ms = START.get().map(|s| s.elapsed().as_millis()).unwrap_or(0);
    // 不能用 println!：控制台注入通道会 FreeConsole，届时标准输出句柄失效，
    // println! 写失败会直接 panic，把整个进程带下去。这里改成可失败写入。
    // 另外：挂上目标控制台以后，标准输出指向的就是目标终端，再打日志等于往人家屏幕写字
    // → 只写文件。
    if !crate::conin::attached() {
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
