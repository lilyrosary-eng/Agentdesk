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
    let path = dir().join("agentdesk.log");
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
    println!("[{:>7}ms] {}", ms, msg);
    if let Ok(mut g) = LOG.lock() {
        if let Some(f) = g.as_mut() {
            use std::io::Write;
            let _ = writeln!(f, "[{:>7}ms] {}", ms, msg);
        }
    }
}
