//! DWM 缩略图后端探针。
//!
//! 为什么试这个：当前抓帧成本几乎全在 `PrintWindow`（DWM 重定向表面整窗重画），
//! 空闲也要占单核 ~10%。`DwmRegisterThumbnail` 是让 DWM 自己把源窗口合成到目标窗口上，
//! 客户端 CPU 近似为 0——如果源窗口在**非活动桌面**上也能被合成，这就是最省的那条路。
//!
//! 关键坑：缩略图是 DWM 合成的，`BitBlt(自身窗口 DC)` 读不到它（读到的是 GDI 表面），
//! 必须从**屏幕 DC** 读 PiP 的屏幕矩形，才可能看到真实合成结果。

use crate::util::{log, dir};
use crate::win::*;

static MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 全局开关：true = 用 DWM 缩略图看（CPU≈0），false = PrintWindow 抓帧
pub fn set_mode(on: bool) {
    MODE.store(on, std::sync::atomic::Ordering::SeqCst);
}

pub fn mode() -> bool {
    MODE.load(std::sync::atomic::Ordering::SeqCst)
}

pub struct Thumb {
    handle: isize,
}

pub fn attach(src: HWND, dst: HWND, rc: RECT) -> Option<Thumb> {
    let mut h: isize = 0;
    let hr = unsafe { DwmRegisterThumbnail(dst, src, &mut h) };
    if hr != 0 {
        log(&format!("[thumb] DwmRegisterThumbnail 失败 hr=0x{hr:08x}（src=0x{:x}）", src as usize));
        return None;
    }
    let t = Thumb { handle: h };
    t.set(rc, true);
    log(&format!(
        "[thumb] 已注册缩略图 handle=0x{h:x} src=0x{:x} dest={}x{}",
        src as usize,
        rc.width(),
        rc.height()
    ));
    Some(t)
}

impl Thumb {
    pub fn set(&self, rc: RECT, visible: bool) {
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: rc,
            rcSource: RECT::default(),
            opacity: 255,
            fVisible: if visible { 1 } else { 0 },
            fSourceClientAreaOnly: 0,
        };
        let hr = unsafe { DwmUpdateThumbnailProperties(self.handle, &props) };
        if hr != 0 {
            log(&format!("[thumb] DwmUpdateThumbnailProperties 失败 hr=0x{hr:08x}"));
        }
    }


}

impl Drop for Thumb {
    fn drop(&mut self) {
        let hr = unsafe { DwmUnregisterThumbnail(self.handle) };
        log(&format!("[thumb] 已注销缩略图 hr=0x{hr:08x}"));
    }
}

/// 从屏幕 DC 读 PiP 的客户区，统计"有多少像素不是同一个颜色"，用来判断缩略图到底画没画出来。
/// 整窗屏幕截图（自己按物理坐标读，避免外部脚本的 DPI 缩放误差）
pub fn shot_window(tag: &str) -> Option<std::path::PathBuf> {
    let hwnd = crate::pip_hwnd();
    if hwnd.is_null() {
        return None;
    }
    let mut rc = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rc) };
    let (mut l, mut t) = (rc.left, rc.top);
    let (mut w, mut h) = (rc.width(), rc.height());
    if w <= 0 || h <= 0 {
        log(&format!("[shot] 窗口尺寸异常 {w}x{h}"));
        return None;
    }
    // DPI 坑：本机（Wine）窗口坐标走的是"逻辑像素"（物理被系统按 1/dpi 缩过），
    // 而 BitBlt 用的是物理像素。两者不换一次，截出来的就是"窗口缩在小角落里 + 旁边一堆桌面"。
    // 真·DPI 感知的机器上窗口矩阵已经是物理值，用 AGENTDESK_SHOT_RAW=1 关掉换算。
    if std::env::var("AGENTDESK_SHOT_RAW").is_err() {
        let dpi = crate::dpi_scale();
        if dpi > 1.0 {
            l = (l as f64 / dpi).round() as i32;
            t = (t as f64 / dpi).round() as i32;
            w = (w as f64 / dpi).round() as i32;
            h = (h as f64 / dpi).round() as i32;
            log(&format!("[shot] DPI={dpi:.2}：窗口逻辑 {}x{} → 截物理 {}x{} @({l},{t})", rc.width(), rc.height(), w, h));
        }
    }
    let (buf, ok) = read_screen(l, t, w, h)?;
    if !ok {
        return None;
    }
    let path = dir().join(format!("shot_{tag}.bmp"));
    match save_bmp(&path, w, h, &buf) {
        Ok(_) => {
            log(&format!("[shot] 已存 {} ({w}x{h})", path.display()));
            Some(path)
        }
        Err(e) => {
            log(&format!("[shot] 存图失败 {e}"));
            None
        }
    }
}

pub fn probe(tag: &str) -> Option<(usize, usize, f32, usize)> {
    let hwnd = crate::pip_hwnd();
    if hwnd.is_null() {
        log(&format!("[thumb] probe 拿不到 PiP 窗口 tag={tag}"));
        return None;
    }
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) };
    let mut pt = POINT {
        x: 0,
        y: crate::TAB_H as i32,
    };
    unsafe { ClientToScreen(hwnd, &mut pt) };
    let w = rc.width();
    let h = (rc.height() - crate::TAB_H as i32).max(1);
    if w <= 0 || h <= 0 {
        log(&format!("[thumb] probe 尺寸异常 {w}x{h} tag={tag}"));
        return None;
    }

    let (buf, ok) = read_screen(pt.x, pt.y, w, h)?;
    if !ok {
        log(&format!("[thumb] probe 读屏失败 tag={tag}"));
        return None;
    }

    // 统计：像素总数、出现最多的颜色、与主色不同的像素比例、粗略颜色种类数
    let mut hist: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    let total = (w * h) as usize;
    for i in 0..total {
        let o = i * 4;
        let c = (buf[o] as u32) | ((buf[o + 1] as u32) << 8) | ((buf[o + 2] as u32) << 16);
        *hist.entry(c).or_insert(0) += 1;
    }
    let top = hist.values().copied().max().unwrap_or(0);
    let ratio = 1.0 - (top as f32 / total as f32);
    let kinds = hist.len();
    log(&format!(
        "[thumb] probe tag={tag} {w}x{h} 像素={total} 主色占比={:.1}% 非主色={:.1}% 颜色种类={kinds}",
        100.0 * top as f32 / total as f32,
        ratio * 100.0
    ));

    let path = dir().join(format!("thumb_{tag}.bmp"));
    if let Err(e) = save_bmp(&path, w, h, &buf) {
        log(&format!("[thumb] 存图失败 {e} path={}", path.display()));
    } else {
        log(&format!("[thumb] 已存图 {}", path.display()));
    }
    Some((w as usize, h as usize, ratio, kinds))
}

/// BGRA（自上而下）→ 24 位 BMP（自下而上）
fn save_bmp(path: &std::path::Path, w: i32, h: i32, bgra: &[u8]) -> std::io::Result<()> {
    let row = (w * 3 + 3) & !3;
    let size = (row * h) as u32;
    let mut out = Vec::with_capacity((54 + size) as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(54 + size).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let mut pad = vec![0u8; (row - w * 3) as usize];
    for y in (0..h).rev() {
        let o = (y * w * 4) as usize;
        for x in 0..w as usize {
            let p = o + x * 4;
            out.push(bgra[p + 2]);
            out.push(bgra[p + 1]);
            out.push(bgra[p]);
        }
        out.extend_from_slice(&pad);
    }
    pad.clear();
    std::fs::write(path, out)
}

/// 缩略图目标矩形：在客户区（标签栏以下）里按源窗口宽高比居中留边，避免变形。
/// 两个地方要用同一份计算——挂缩略图时，和鼠标坐标反算时。
pub fn dst_rect(cw: i32, ch: i32, src_w: i32, src_h: i32) -> RECT {
    let area_h = (ch - crate::TAB_H).max(1);
    if src_w <= 0 || src_h <= 0 || cw <= 0 {
        return RECT { left: 0, top: crate::TAB_H, right: cw, bottom: ch };
    }
    let scale = (cw as f64 / src_w as f64).min(area_h as f64 / src_h as f64);
    let dw = (src_w as f64 * scale) as i32;
    let dh = (src_h as f64 * scale) as i32;
    let ox = (cw - dw) / 2;
    let oy = crate::TAB_H + (area_h - dh) / 2;
    RECT { left: ox, top: oy, right: ox + dw.max(1), bottom: oy + dh.max(1) }
}
/// 从屏幕 DC 读一块矩形（物理像素），返回 BGRA（自上而下）与是否成功。
/// CAPTUREBLT 才能读到分层窗口/合成内容。
fn read_screen(x: i32, y: i32, w: i32, h: i32) -> Option<(Vec<u8>, bool)> {
    let screen = unsafe { GetDC(std::ptr::null_mut()) };
    let mem = unsafe { CreateCompatibleDC(screen) };
    let bmp = unsafe { CreateCompatibleBitmap(screen, w, h) };
    let old = unsafe { SelectObject(mem, bmp as HANDLE) };
    let ok = unsafe { BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT) };
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = 0;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let lines = unsafe {
        GetDIBits(mem, bmp, 0, h as u32, buf.as_mut_ptr() as *mut _, &mut bmi, 0)
    };
    unsafe {
        SelectObject(mem, old);
        DeleteObject(bmp as HGDIOBJ);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
    }
    if ok == 0 || lines == 0 {
        log(&format!("[read_screen] BitBlt={ok} lines={lines} ({x},{y} {w}x{h})"));
        return Some((buf, false));
    }
    Some((buf, true))
}
