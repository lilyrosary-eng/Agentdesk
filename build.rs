//! 构建期注入版本号。
//!
//! 版本号 = **打包时的时间**（`AGENTDESK_BUILD`，形如 `20261202-1730`），
//! 由 `tools/pack.ps1` 设置。这样"哪个是新的"不需要猜：文件名、`--version`、
//! 启动日志首行三处永远是同一个字符串，比 mtime 更可靠（复制/解压都会改 mtime）。
//!
//! 普通 `cargo build`（没设这个环境变量）会得到 `dev`，明确表示"非发布构建"。

fn main() {
    println!("cargo:rerun-if-env-changed=AGENTDESK_BUILD");
    let ver = std::env::var("AGENTDESK_BUILD")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "dev".to_string());
    println!("cargo:rustc-env=AGENTDESK_BUILD={ver}");
}
