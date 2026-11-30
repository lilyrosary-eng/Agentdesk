//! 帧共享状态：抓帧线程写，UI 线程读。
//! 用 Mutex + Vec<u8>（BGRA、自上而下），原型阶段不做零拷贝，够用且好调试。

use std::sync::Mutex;

use crate::win::*;

/// 抓帧线程 → UI 线程的"有新帧"消息
pub const WM_FRAME: u32 = WM_APP + 1;

pub struct Shared {
    pub w: u32,
    pub h: u32,
    /// 被捕获窗口在 Agent 桌面上的屏幕矩形
    pub rect: RECT,
    pub hwnd: usize,
    pub title: String,
    pub data: Vec<u8>,
    pub seq: u64,
    /// 最近一次注入的桌面坐标（用于画虚拟光标）
    pub cursor: POINT,
    /// PrintWindow 是否成功（false 时画面上可能全黑）
    pub last_ok: bool,
}

pub static SHARED: Mutex<Shared> = Mutex::new(Shared {
    w: 0,
    h: 0,
    rect: RECT { left: 0, top: 0, right: 0, bottom: 0 },
    hwnd: 0,
    title: String::new(),
    data: Vec::new(),
    seq: 0,
    cursor: POINT { x: -1, y: -1 },
    last_ok: false,
});

/// 把当前帧落成 BMP（调试/验证用，不依赖任何编码库）。
pub fn dump_bmp(tag: &str) -> Option<std::path::PathBuf> {
    let s = SHARED.lock().ok()?;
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
