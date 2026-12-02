//! AgentDesk 入口：按平台分派。
//!
//! - **Windows**：`app_win`（CreateDesktop 隐藏桌面 + PrintWindow/DWM 缩略图 + 消息/设备注入）
//! - **Linux**：`linux`（Xvfb 独立 X 显示 + XGetImage 抓帧 + XTEST 注入）
//!
//! 两端的模块各自被 `cfg` 门控，编译期互不相见：改一端不会把另一端带坏，
//! 且 `cargo build` 在两边都是同一条命令，不需要额外 feature 开关。
//!
//! 共享的只有协议与数据布局层面的约定（ctl 行协议、帧缓冲格式、日志），
//! 具体实现一律各写各的——"同会话隐藏桌面"和"独立 X 显示"的约束根本不同，
//! 硬抽一个万能接口只会得到两边的并集，反而哪边都做不好。

#![allow(non_snake_case)]
// Windows 上不要控制台窗口（GUI 常驻，弹黑框既难看也多余）；其它平台忽略该属性。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

// ---------------- 两端共用 ----------------
mod util;

// ---------------- Windows 侧 ----------------
#[cfg(windows)]
mod app_win;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod conin;
#[cfg(windows)]
mod ctl;
#[cfg(windows)]
mod cursor;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod editwin;
#[cfg(windows)]
mod frame;
#[cfg(windows)]
pub(crate) mod input;
#[cfg(windows)]
mod registry;
#[cfg(windows)]
mod taskbar;
#[cfg(windows)]
mod thumb;
#[cfg(windows)]
pub(crate) mod uia;
#[cfg(windows)]
mod win;

// 子模块里有 `crate::pip_hwnd()` 这类写法（把 PiP 窗口过程里的几个查询/刷新入口
// 直接挂到 crate 根）。入口搬到 app_win 后，在根上重新导出一次，子模块一行都不用改。
#[cfg(windows)]
pub(crate) use app_win::{bar_snapshot, pip_hwnd, request_overlay, sync_overlay, tab_h};

// ---------------- Linux 侧 ----------------
#[cfg(target_os = "linux")]
mod linux;

#[cfg(windows)]
fn main() {
    app_win::run()
}

#[cfg(target_os = "linux")]
fn main() {
    linux::run()
}
