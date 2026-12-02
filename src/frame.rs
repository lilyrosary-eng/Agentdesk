//! 帧共享状态：抓帧线程写，UI 线程读。
//!
//! 多任务版：每个任务一份 `Shared`（Arc<Mutex<Shared>>），`ACTIVE` 指向"当前正在看的那一份"。
//! 只有活动任务在抓帧（非活动任务停抓），所以 3 个任务也不会比 1 个任务多耗 CPU。

use std::sync::{Arc, Mutex};

use crate::win::*;

/// 抓帧线程 → UI 线程的"有新帧"消息；wParam = 任务编号
pub const WM_FRAME: u32 = WM_APP + 1;

/// 一个窗口在 PiP 里的"投影"：源矩形（屏幕坐标）+ 目标矩形（PiP 客户区坐标）。
///
/// 一个任务桌面里可以有多个窗口，它们各自一张缩略图、按桌面里的相对位置缩放排布 ——
/// 这就是"窗口能堆叠"的实现基础。以前只有一个 `rect`，等于桌面里只显示一个窗口。
#[derive(Clone)]
pub struct View {
    pub hwnd: usize,
    /// 窗口可见矩形（**屏幕坐标**，和注入用的是同一套）
    pub rect: RECT,
    /// 该窗口在 PiP 客户区里的矩形（绘制、命中、光标都用它）
    pub dest: RECT,
}

pub struct Shared {
    pub w: u32,
    pub h: u32,
    /// 被捕获窗口在 Agent 桌面上的屏幕矩形
    pub rect: RECT,
    pub hwnd: usize,
    pub title: String,
    pub data: Vec<u8>,
    pub seq: u64,
    /// 最近一帧写入时的 GetTickCount64()（ms）。用于 frame 回执里的 age_ms：
    /// 没有这个字段，agent 看到 seq=6 无法区分"50ms 前的帧"和"8 秒前的死帧"。
    pub frame_ms: u64,
    /// 抓帧线程最近一次看到的"桌面上还有可见窗口"是否成立。
    /// 目标进程退出后窗口消失，但共享帧还留着旧像素；没有这个字段 frame 只会 ok + 旧帧。
    pub alive: bool,
    /// 最近一次注入的桌面坐标（用于画虚拟光标）
    pub cursor: POINT,
    /// PrintWindow 是否成功（false 时画面上可能全黑）
    pub last_ok: bool,
    /// **这一帧是不是"明知拿不到内容"的空图**（GPU 合成窗口）。
    ///
    /// egui/wgpu、D3D、OpenGL 的目标窗口在隐藏桌面上不参与 DWM 合成，
    /// `PrintWindow(目标)` 和 `PrintWindow(PiP 的 DWM 缩略图)` **都只能拿到标题栏 + 纯白**。
    /// 实测 AboutMusic(egui) 两条路都是白图，帧哈希完全相同。
    ///
    /// 没有这个标记，`frame` 会回一句 `ok`，agent 以为"我看见界面了"，
    /// 然后对着白图瞎点 —— 这比报错更糟。置 true 时 ctl 必须明确告诉 agent
    /// "像素不可信，请用 ulist/uread 验证"。
    pub blank: bool,
    /// 这块桌面上的全部可见窗口（**按 Z 序，最上面的在前**）。
    /// 空 = 还没采到 / 只有 PrintWindow 单窗口模式。
    pub views: Vec<View>,
    /// 布局时 PiP 的客户区尺寸。
    /// 必须缓存：PiP 最小化后 `GetClientRect` 返回 **0x0**，点击反算会因几何失效而全部拒掉
    /// —— 这正是"最小化时 click 完全不可用"的根因。
    pub cw: i32,
    pub ch: i32,
}

impl Default for Shared {
    fn default() -> Self {
        Shared {
            w: 0,
            h: 0,
            rect: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            hwnd: 0,
            title: String::new(),
            data: Vec::new(),
            seq: 0,
            frame_ms: 0,
            alive: false,
            cursor: POINT { x: -1, y: -1 },
            last_ok: false,
            blank: false,
            views: Vec::new(),
            cw: 0,
            ch: 0,
        }
    }
}

/// 当前正在显示的那一份帧
pub static ACTIVE: Mutex<Option<Arc<Mutex<Shared>>>> = Mutex::new(None);

pub fn new_shared() -> Arc<Mutex<Shared>> {
    Arc::new(Mutex::new(Shared::default()))
}

pub fn set_active(s: Arc<Mutex<Shared>>) {
    if let Ok(mut g) = ACTIVE.lock() {
        *g = Some(s);
    }
}

pub fn active() -> Option<Arc<Mutex<Shared>>> {
    ACTIVE.lock().ok().and_then(|g| g.clone())
}

/// 把当前（活动任务的）帧落成 BMP（调试/验证用，不依赖任何编码库）。
pub fn dump_bmp(tag: &str) -> Option<std::path::PathBuf> {
    let frame = active()?;
    let s = frame.lock().ok()?;
    if s.w == 0 || s.h == 0 || s.data.len() < (s.w * s.h * 4) as usize {
        crate::util::log(&format!("[frame] 无帧可存 tag={tag}"));
        return None;
    }
    let (w, h) = (s.w as usize, s.h as usize);
    let row = w * 4;
    let image_size = row * h;
    let file_size = 54 + image_size;

    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // BMP 是自下而上，我们的缓冲是自上而下 → 反序写
    for y in (0..h).rev() {
        let start = y * row;
        out.extend_from_slice(&s.data[start..start + row]);
    }
    let path = crate::util::dir().join(format!("frame_{tag}.bmp"));
    match std::fs::write(&path, &out) {
        Ok(_) => {
            crate::util::log(&format!("[frame] 已存帧 {} ({}x{})", path.display(), w, h));
            Some(path)
        }
        Err(e) => {
            crate::util::log(&format!("[frame] 存帧失败 {:?}: {e}", path));
            None
        }
    }
}
