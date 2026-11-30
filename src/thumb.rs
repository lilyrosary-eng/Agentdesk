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

/// 窗口**可见**表面矩形。失败就退回 `GetWindowRect`，但一定打日志说明用的是哪个，
/// 免得以后又出现"画面和映射不同源、错了还查不出来"。
pub fn visible_rect(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rc) };
    let mut vr = RECT::default();
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut vr as *mut RECT as *mut std::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if hr == 0 && vr.width() > 0 && vr.height() > 0 {
        // 这条以前每 250ms 刷一次（抓帧循环每轮都调），日志被冲得没法看。
        // 只在"窗口矩形真的变了"时打一次，够诊断又安静。
        if vr != rc {
            static LAST: std::sync::Mutex<Option<RECT>> = std::sync::Mutex::new(None);
            let changed = match LAST.lock() {
                Ok(g) => *g != Some(vr),
                Err(_) => true,
            };
            if changed {
                if let Ok(mut g) = LAST.lock() {
                    *g = Some(vr);
                }
                log(&format!(
                    "[geom] 可见矩形 {}x{} @({},{}) ≠ GetWindowRect {}x{} @({},{})，差 (l{},t{},r{},b{}) → 用可见矩形",
                    vr.width(),
                    vr.height(),
                    vr.left,
                    vr.top,
                    rc.width(),
                    rc.height(),
                    rc.left,
                    rc.top,
                    vr.left - rc.left,
                    vr.top - rc.top,
                    rc.right - vr.right,
                    rc.bottom - vr.bottom
                ));
            }
        }
        return vr;
    }
    log(&format!("[geom] DwmGetWindowAttribute 失败 hr=0x{hr:08x}，退回 GetWindowRect"));
    rc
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
    // 把"源到底多大"量出来，这是映射几何唯一可信的锚点
    let mut sz = SIZE::default();
    let q = unsafe { DwmQueryThumbnailSourceSize(h, &mut sz) };
    let win = visible_rect(src);
    log(&format!(
        "[thumb] 已注册缩略图 handle=0x{h:x} src=0x{:x} dest={}x{}",
        src as usize,
        rc.width(),
        rc.height()
    ));
    let same = q == 0 && sz.cx == win.width() && sz.cy == win.height();
    log(&format!(
        "[geom] 源尺寸(QueryThumbnailSourceSize) hr=0x{q:08x} {}x{} ｜ 可见矩形 {}x{} ｜ 差异 ({},{}) → {}",
        sz.cx,
        sz.cy,
        win.width(),
        win.height(),
        sz.cx - win.width(),
        sz.cy - win.height(),
        if same {
            "一致（映射用可见矩形即精确）"
        } else {
            "不一致（映射按可见矩形缩放，会有轻微比例差，已记录）"
        }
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

/// 取证前的临时置顶。
///
/// `shot_window` 是从**屏幕 DC** 读自己窗口（缩略图是合成层内容，GDI 抓不到，
/// PrintWindow 这条路在缩略图模式下是黑的），所以被别的窗口盖住就会截到遮挡物。
/// 解法不是抢前台，而是临时 `HWND_TOPMOST + SWP_NOACTIVATE`：盖住别人的窗口一小会儿，
/// **焦点和前台一概不碰**，读完立刻 `HWND_NOTOPMOST` 复原。
/// 默认不开（正常运行时不该动 Z 序），`AGENTDESK_SHOT_TOP=1` 才开。
fn raise_temporarily(pip: HWND) -> bool {
    if std::env::var("AGENTDESK_SHOT_TOP").as_deref() != Ok("1") {
        return false;
    }
    unsafe {
        let ok = SetWindowPos(
            pip,
            HWND_TOPMOST as HWND,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        log(&format!(
            "[shot] 临时置顶 ok={ok}（TOPMOST + NOACTIVATE，不抢焦点），截图后复原"
        ));
    }
    // 给 DWM 一点时间重新合成，否则读到的还是遮挡时的画面
    std::thread::sleep(std::time::Duration::from_millis(320));
    true
}

fn restore_after_shot(pip: HWND, raised: bool) {
    if !raised {
        return;
    }
    unsafe {
        SetWindowPos(
            pip,
            HWND_NOTOPMOST as HWND,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    log("[shot] 已取消临时置顶");
}

/// 缩略图后端下把 PiP 的**画面区**（客户区去掉底部任务栏）从屏幕读成 `frame_<tag>.bmp`。
/// 为什么必须读屏幕：缩略图是 DWM 合成层内容，GDI 表面里没有，PrintWindow 也不保证带得出来。
pub fn capture_pip_to(tag: &str) -> Option<std::path::PathBuf> {
    let hwnd = crate::pip_hwnd();
    if hwnd.is_null() {
        log("[frame] 缩略图层取帧：PiP 句柄为空");
        return None;
    }
    let mut cr = RECT::default();
    unsafe { GetClientRect(hwnd, &mut cr) };
    let w = cr.width();
    let h = (cr.height() - crate::tab_h()).max(1);
    if w <= 0 || h <= 0 {
        log(&format!("[frame] 缩略图层取帧：画面区异常 {w}x{h}"));
        return None;
    }
    let mut pt = POINT { x: 0, y: 0 };
    unsafe { ClientToScreen(hwnd, &mut pt) };
    let (buf, ok) = read_screen(pt.x, pt.y, w, h)?;
    if !ok {
        log("[frame] 缩略图层取帧：read_screen 失败");
        return None;
    }
    let path = dir().join(format!("frame_{tag}.bmp"));
    match save_bmp(&path, w, h, &buf) {
        Ok(_) => {
            log(&format!("[frame] 缩略图层取帧 → {} ({w}x{h})", path.display()));
            Some(path)
        }
        Err(e) => {
            log(&format!("[frame] 缩略图层取帧存盘失败 {e}"));
            None
        }
    }
}

/// 用 `PrintWindow(PW_RENDERFULLCONTENT)` 抓 PiP 自己 —— 不经屏幕，所以不被任何窗口遮挡。
///
/// 这条通道是给取证兜底的：屏幕 BitBlt 那套（`shot_window`）在有别的窗口压在上面时
/// 会把遮挡物一起截进来（TOPMOST 也压不过同样是 TOPMOST 的程序）。
/// 缩略图是合成层内容，`PrintWindow` 有时能带出来、有时是黑的，**取决于目标窗口是否
/// 支持重定向重绘**，所以这里抓完统计一下"非黑像素占比"，黑帧就明确打日志，不假装成功。
pub fn shot_printwindow(tag: &str) -> Option<std::path::PathBuf> {
    let hwnd = crate::pip_hwnd();
    if hwnd.is_null() {
        return None;
    }
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) };
    let (cw, ch) = (rc.width(), rc.height());
    if cw <= 0 || ch <= 0 {
        log(&format!("[shotpw] 客户区异常 {cw}x{ch}"));
        return None;
    }
    let mem = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
    let bmp = unsafe { CreateCompatibleBitmap(mem, cw, ch) };
    let old = unsafe { SelectObject(mem, bmp as HANDLE) };
    // 先用 flag=0：它会走 WM_PRINT / WM_PRINTCLIENT，落到本窗口自己的绘制代码上
    // （我们实现了 WM_PRINTCLIENT），所以自绘的画面能原样拿到。
    // PW_RENDERFULLCONTENT(0x2) 走的是 DWM 重定向表面，对"GDI 自绘"反而可能拿不到，
    // 只在前者失败时兜底。
    let mut ok = unsafe { PrintWindow(hwnd, mem, 0) };
    if ok == 0 {
        log("[shotpw] flag=0 失败，改用 PW_RENDERFULLCONTENT 兜底");
        ok = unsafe { PrintWindow(hwnd, mem, 0x0000_0002) };
    }
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = cw;
    bmi.bmiHeader.biHeight = -ch;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = 0;
    let mut buf = vec![0u8; (cw * ch * 4) as usize];
    let lines = unsafe {
        GetDIBits(mem, bmp, 0, ch as u32, buf.as_mut_ptr() as *mut _, &mut bmi, 0)
    };
    unsafe {
        SelectObject(mem, old);
        DeleteObject(bmp as HGDIOBJ);
        DeleteDC(mem);
    }
    let total = (cw * ch) as f64;
    let mut nonblack = 0u32;
    for i in 0..(cw * ch) as usize {
        let o = i * 4;
        if buf[o] as u32 + buf[o + 1] as u32 + buf[o + 2] as u32 > 12 {
            nonblack += 1;
        }
    }
    let ratio = nonblack as f64 / total;
    log(&format!(
        "[shotpw] PrintWindow(0x2)={ok} lines={lines} {cw}x{ch} 非黑占比={:.1}%",
        ratio * 100.0
    ));
    if ratio < 0.02 {
        // 兜底：直接读窗口自己的 DC（GDI 表面，包含本进程自绘的全部内容）。
        // 这条路不看屏幕、不看遮挡、也不需要 PrintWindow 配合 —— 是本程序自己的画面。
        log("[shotpw] PrintWindow 拿不到内容 → 改读窗口 DC（GetDC + BitBlt）");
        let wdc = unsafe { GetDC(hwnd) };
        if !wdc.is_null() {
            let mem2 = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
            let bmp2 = unsafe { CreateCompatibleBitmap(mem2, cw, ch) };
            let old2 = unsafe { SelectObject(mem2, bmp2 as HANDLE) };
            let b = unsafe { BitBlt(mem2, 0, 0, cw, ch, wdc, 0, 0, SRCCOPY) };
            unsafe { ReleaseDC(hwnd, wdc) };
            let lines2 = unsafe {
                GetDIBits(mem2, bmp2, 0, ch as u32, buf.as_mut_ptr() as *mut _, &mut bmi, 0)
            };
            unsafe {
                SelectObject(mem2, old2);
                DeleteObject(bmp2 as HGDIOBJ);
                DeleteDC(mem2);
            }
            let mut nb = 0u32;
            for i in 0..(cw * ch) as usize {
                let o = i * 4;
                if buf[o] as u32 + buf[o + 1] as u32 + buf[o + 2] as u32 > 12 {
                    nb += 1;
                }
            }
            let r2 = nb as f64 / total;
            log(&format!(
                "[shotpw] 窗口DC BitBlt={b} lines={lines2} 非黑占比={:.1}%",
                r2 * 100.0
            ));
            if r2 >= 0.02 {
                let path = dir().join(format!("shotpw_{tag}.bmp"));
                match save_bmp(&path, cw, ch, &buf) {
                    Ok(_) => {
                        log(&format!("[shotpw] 已存 {} ({cw}x{ch}, 窗口DC)", path.display()));
                        return Some(path);
                    }
                    Err(e) => log(&format!("[shotpw] 存图失败 {e}")),
                }
            }
        }
        log("[shotpw] 两条通道都没拿到内容（ctl `shot` 屏幕法可作最后兜底）");
        return None;
    }
    let path = dir().join(format!("shotpw_{tag}.bmp"));
    match save_bmp(&path, cw, ch, &buf) {
        Ok(_) => {
            log(&format!("[shotpw] 已存 {} ({cw}x{ch})", path.display()));
            Some(path)
        }
        Err(e) => {
            log(&format!("[shotpw] 存图失败 {e}"));
            None
        }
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
    let (l, t) = (rc.left, rc.top);
    let (w, h) = (rc.width(), rc.height());
    if w <= 0 || h <= 0 {
        log(&format!("[shot] 窗口尺寸异常 {w}x{h}"));
        return None;
    }
    // 本进程是 PerMonitorV2 感知的，GetWindowRect 给的就是物理像素，BitBlt 也吃物理像素，
    // 两者同域、不用换算。（之前误当成了"逻辑像素"按 DPI 除了一次，截出来的图整体错位。）
    log(&format!("[shot] 窗口物理矩形 {w}x{h} @({l},{t})"));
    let raised = raise_temporarily(hwnd);
    let (buf, ok) = read_screen(l, t, w, h)?;
    restore_after_shot(hwnd, raised);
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
    let mut pt = POINT { x: 0, y: 0 };
    unsafe { ClientToScreen(hwnd, &mut pt) };
    let w = rc.width();
    let h = (rc.height() - crate::tab_h()).max(1);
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
pub(crate) fn save_bmp(path: &std::path::Path, w: i32, h: i32, bgra: &[u8]) -> std::io::Result<()> {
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

/// 缩略图目标矩形：在客户区里按源窗口宽高比居中留边，避免变形。
///
/// 坐标空间约定（改过一版，别再混）：**画面从 y=0 开始，底部 `tab_h()` 让给任务栏**。
/// 以前标签条在顶部，画面从 `tab_h()` 开始；现在任务栏在底部，顶部不再扣。
/// 两个地方要用同一份计算——挂缩略图时，和鼠标坐标反算时。
/// 多窗口堆叠：把"所有窗口的并集矩形"整体等比缩进画面区，再按每个窗口在并集里的
/// 相对位置算出它自己的 dest。这样两个窗口的遮挡关系和真实桌面一致。
///
/// 返回 (scale, 并集在客户区里的左上角, 每个窗口的 dest)。
/// 只用并集做取景，窗口不会被裁掉；代价是窗口越分散、单个越小（真实桌面也是这样）。
pub fn layout_views(
    wins: &[(usize, RECT)],
    union: RECT,
    cw: i32,
    ch: i32,
) -> (f64, i32, i32, Vec<RECT>) {
    let area_h = (ch - crate::tab_h()).max(1);
    let uw = union.width().max(1);
    let uh = union.height().max(1);
    let scale = (cw as f64 / uw as f64).min(area_h as f64 / uh as f64);
    let ox = (cw - (uw as f64 * scale) as i32) / 2;
    let oy = (area_h - (uh as f64 * scale) as i32) / 2;
    let mut out = Vec::with_capacity(wins.len());
    for (_, r) in wins {
        let l = ox + ((r.left - union.left) as f64 * scale).round() as i32;
        let t = oy + ((r.top - union.top) as f64 * scale).round() as i32;
        let w = ((r.width() as f64 * scale).round() as i32).max(1);
        let h = ((r.height() as f64 * scale).round() as i32).max(1);
        out.push(RECT { left: l, top: t, right: l + w, bottom: t + h });
    }
    (scale, ox, oy, out)
}

/// 取一组矩形的并集。空返回 None。
pub fn union_of(rs: &[RECT]) -> Option<RECT> {
    let mut it = rs.iter();
    let first = it.next()?;
    let mut u = *first;
    for r in it {
        u.left = u.left.min(r.left);
        u.top = u.top.min(r.top);
        u.right = u.right.max(r.right);
        u.bottom = u.bottom.max(r.bottom);
    }
    Some(u)
}

pub fn dst_rect(cw: i32, ch: i32, src_w: i32, src_h: i32) -> RECT {
    let area_h = (ch - crate::tab_h()).max(1);
    if src_w <= 0 || src_h <= 0 || cw <= 0 {
        return RECT { left: 0, top: 0, right: cw, bottom: ch - crate::tab_h() };
    }
    let scale = (cw as f64 / src_w as f64).min(area_h as f64 / src_h as f64);
    let dw = (src_w as f64 * scale) as i32;
    let dh = (src_h as f64 * scale) as i32;
    let ox = (cw - dw) / 2;
    let oy = (area_h - dh) / 2;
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
