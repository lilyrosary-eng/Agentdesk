//! 底部任务栏：**每个窗口一个按钮**（程序图标 + 窗口标题），同任务的窗口相邻、
//! 任务之间用一条竖线隔开。
//!
//! 为什么不是"任务 1 / 任务 2"那种色块：任务栏的用途只有两个 —— **认出来** 和
//! **一步切过去**。没有图标和标题就认不出，等于白占一条高度。
//!
//! 布局（`layout`）和命中（`hit`）都在这个文件里算，画的时候和点的时候用同一份
//! `RECT`。上一版把这两处分别手算，宽度一改就会"画在这儿、点在那儿"。

use std::collections::HashMap;
use std::sync::Mutex;

use crate::util;
use crate::win::*;

/// 一个任务栏按钮背后的窗口。
#[derive(Clone)]
pub struct Item {
    pub task: usize,
    pub hwnd: usize,
    /// 已经挑好的显示文字（标题 / exe 名 / 类名），绘制时直接用
    pub title: String,
    pub icon: usize,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// 索引到 `items`
    Win(usize),
    Plus,
    /// 任务分组之间的竖线，不可点
    Divider,
}

pub struct Cell {
    pub rect: RECT,
    pub kind: Kind,
}

/// 图标与 exe 名缓存：`WM_GETICON` 是**同步跨进程消息**，目标窗口一忙就会把我们卡住；
/// 所以只用非阻塞的 `GCLP_HICONSM`，并按 hwnd 缓存，避免每帧重复问。
static WIN_META: Mutex<Option<HashMap<usize, (usize, String)>>> = Mutex::new(None);

fn meta_of(h: HWND) -> (usize, String) {
    if let Ok(g) = WIN_META.lock() {
        if let Some(m) = g.as_ref() {
            if let Some(v) = m.get(&(h as usize)) {
                return v.clone();
            }
        }
    }
    let mut icon = unsafe { GetClassLongPtrW(h, GCLP_HICONSM) };
    if icon == 0 {
        // 少数程序只给大图标；这是兜底，仍然带超时保护（0x2 = SMTO_ABORTIFHUNG）
        let mut res: usize = 0;
        unsafe {
            SendMessageTimeoutW(h, WM_GETICON, ICON_SMALL2, 0, 0x2, 120, &mut res);
        }
        icon = res as usize;
    }
    let exe = exe_of(h);
    let v = (icon, exe);
    if let Ok(mut g) = WIN_META.lock() {
        g.get_or_insert_with(HashMap::new)
            .insert(h as usize, v.clone());
    }
    v
}

fn exe_of(h: HWND) -> String {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, &mut pid) };
    if pid == 0 {
        return String::new();
    }
    let hp = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if hp.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 512];
    let mut n = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(hp, 0, buf.as_mut_ptr(), &mut n) };
    unsafe { CloseHandle(hp) };
    if ok == 0 || n == 0 {
        return String::new();
    }
    let s = String::from_utf16_lossy(&buf[..n as usize]);
    s.rsplit('\\').next().unwrap_or("").to_string()
}

/// 收集所有任务桌面里的可见窗口。标题优先；没有标题的工具窗口退到 exe 名，
/// 再退到类名 —— 任务栏上必须有一句话能说明"这是什么"。
pub fn collect(desks: &[(usize, String)], target: usize, per_task: usize) -> Vec<Item> {
    let mut out = Vec::new();
    for (ti, (d, _label)) in desks.iter().enumerate() {
        let desk = *d as HDESK;
        if desk.is_null() {
            continue;
        }
        let ws = crate::desktop::window_list(desk);
        for (h, title, _rc) in ws.iter().take(per_task) {
            let (icon, exe) = meta_of(*h as HWND);
            let t = if !title.is_empty() {
                title.clone()
            } else if !exe.is_empty() {
                exe.clone()
            } else {
                crate::desktop::window_class(*h as HWND)
            };
            out.push(Item {
                task: ti,
                hwnd: *h,
                title: t,
                icon,
            });
        }
    }
    let _ = target;
    out
}

const DI_NORMAL: u32 = 0x0003;

/// 上次"放不下"的状态，用于日志去重
static LAYOUT_WARNED: std::sync::Mutex<Option<(usize, usize, i32, i32)>> =
    std::sync::Mutex::new(None);

/// 布局：先按"宽度均分"定按钮宽，再顺序排；换任务时插一条竖线。
/// 放不下时按最小宽度排，超出的窗口不画（并打日志），不做横向滚动 ——
/// 这条栏只是切换器，不是桌面。
pub fn layout(items: &[Item], cw: i32, sc: f64, active: usize) -> Vec<Cell> {
    let pad = (8.0 * sc) as i32;
    let gap = (4.0 * sc) as i32;
    let div_w = (2.0 * sc).max(2.0) as i32;
    let div_gap = (8.0 * sc) as i32;
    let plus_w = (56.0 * sc) as i32;
    let min_btn = (86.0 * sc) as i32;
    let max_btn = (200.0 * sc) as i32;

    let mut cells = Vec::new();
    let n = items.len().max(1) as i32;
    // 先把"固定开销"扣掉再均分：左边距×2、＋按钮、间距、任务分隔线。
    // 之前只扣了 plus_w 和一处 gap，4 个按钮时正好溢出，右边那个被隐藏 —— 点不到。
    let mut ndiv = 0i32;
    let mut prev = usize::MAX;
    for it in items {
        if it.task != prev {
            if prev != usize::MAX {
                ndiv += 1;
            }
            prev = it.task;
        }
    }
    let fixed = pad * 2 + plus_w + gap + (n - 1).max(0) * gap + ndiv * (div_w + div_gap);
    let per = ((cw - fixed) / n).clamp(min_btn, max_btn);

    let mut x = pad;
    let mut cur_task = usize::MAX;
    let mut hidden = 0;
    for (i, it) in items.iter().enumerate() {
        if it.task != cur_task {
            if cur_task != usize::MAX {
                cells.push(Cell {
                    rect: RECT {
                        left: x,
                        top: 0,
                        right: x + div_w,
                        bottom: 0,
                    },
                    kind: Kind::Divider,
                });
                x += div_w + div_gap;
            }
            cur_task = it.task;
        }
        if x + per > cw - pad - plus_w {
            hidden += 1;
            continue;
        }
        cells.push(Cell {
            rect: RECT {
                left: x,
                top: 0,
                right: x + per,
                bottom: 0,
            },
            kind: Kind::Win(i),
        });
        x += per + gap;
    }
    // 只在"状态变了"时打日志。这条布局每帧都跑，实测最小化时会每 150ms
    // 刷一行同样的字，把日志淹掉——报错要显式，但不是刷屏。
    if hidden > 0 {
        let state = (hidden, items.len(), per, cw);
        let mut g = LAYOUT_WARNED.lock().unwrap();
        if *g != Some(state) {
            util::log(&format!(
                "[ui] 任务栏放不下：隐藏 {hidden} 个窗口按钮（共 {} 个，按钮宽 {per}，可用 {cw}）",
                items.len()
            ));
            *g = Some(state);
        }
    } else if let Ok(mut g) = LAYOUT_WARNED.try_lock() {
        *g = None;
    }
    cells.push(Cell {
        rect: RECT {
            left: x,
            top: 0,
            right: x + plus_w,
            bottom: 0,
        },
        kind: Kind::Plus,
    });
    let _ = active;
    cells
}

/// 绘制。`y0` = 任务栏顶部在 hdc 里的 y 坐标：
/// - 现场 paint_into 传的是**整个客户区 DC**，bar 在 `ch-th`，所以 y0=ch-th；
/// - render_bmp 的内存位图原点就在 bar 上，y0=0（自检图因此一直是对的）。
/// 旧版没有 y0，top/bot 被当客户区绝对坐标 → 按钮画在窗口顶部、随后被画面盖掉，
/// 现场只剩底色（实测 2080 宽条带内只有 4 种颜色）。
pub fn draw(
    hdc: HDC,
    cells: &[Cell],
    items: &[Item],
    active: usize,
    target: usize,
    cw: i32,
    bar_h: i32,
    sc: f64,
    y0: i32,
) {
    // 整个绘制过程都是 Win32 GDI 调用，统一包在 unsafe 里
    unsafe {
    let pad = (8.0 * sc) as i32;
    let gap = (4.0 * sc) as i32;
    let top = y0 + (6.0 * sc) as i32;
    let bot = y0 + bar_h - (6.0 * sc) as i32;
    let isz = (bar_h - (14.0 * sc) as i32).min((44.0 * sc) as i32);

    for c in cells {
        let r = RECT {
            left: c.rect.left,
            top,
            right: c.rect.right,
            bottom: bot,
        };
        match c.kind {
            Kind::Divider => {
                let d = RECT {
                    left: r.left,
                    top: top + (6.0 * sc) as i32,
                    right: r.left + (2.0 * sc).max(2.0) as i32,
                    bottom: bot - (6.0 * sc) as i32,
                };
                let b = CreateSolidBrush(rgb(78, 78, 90));
                FillRect(hdc, &d, b);
                DeleteObject(b as HANDLE);
            }
            Kind::Plus => {
                let b = CreateSolidBrush(rgb(40, 40, 46));
                FillRect(hdc, &r, b);
                DeleteObject(b as HANDLE);
                let mut pr = r;
                SetTextColor(hdc, rgb(150, 150, 160));
                let s = wide("+");
                DrawTextW(hdc, s.as_ptr(), -1, &mut pr, DT_SINGLELINE | DT_CENTER | DT_VCENTER);
            }
            Kind::Win(i) => {
                let it = &items[i];
                let is_target = it.hwnd == target;
                let on_task = it.task == active;
                let bg = if is_target {
                    rgb(60, 100, 170)
                } else if on_task {
                    rgb(52, 52, 60)
                } else {
                    rgb(42, 42, 48)
                };
                let b = CreateSolidBrush(bg);
                FillRect(hdc, &r, b);
                DeleteObject(b as HANDLE);
                if is_target {
                    // 当前画面显示的就是这个窗口：底部一条亮线
                    let ind = RECT {
                        left: r.left,
                        top: r.bottom - 3,
                        right: r.right,
                        bottom: r.bottom,
                    };
                    let ib = CreateSolidBrush(rgb(120, 180, 255));
                    FillRect(hdc, &ind, ib);
                    DeleteObject(ib as HANDLE);
                }
                // 图标
                let ix = r.left + pad;
                let iy = r.top + (r.height() - isz) / 2;
                if it.icon != 0 {
                    DrawIconEx(
                        hdc,
                        ix,
                        iy,
                        it.icon as HANDLE,
                        isz,
                        isz,
                        0,
                        std::ptr::null_mut(),
                        DI_NORMAL,
                    );
                } else {
                    // 拿不到图标：画一个灰块占位，至少让人知道"这里有按钮"
                    let sq = RECT {
                        left: ix,
                        top: iy,
                        right: ix + isz,
                        bottom: iy + isz,
                    };
                    let sb = CreateSolidBrush(rgb(90, 90, 100));
                    FillRect(hdc, &sq, sb);
                    DeleteObject(sb as HANDLE);
                }
                // 标题（单行，尾部省略号）
                let mut tr = RECT {
                    left: ix + isz + gap * 2,
                    top: r.top,
                    right: r.right - gap * 2,
                    bottom: r.bottom,
                };
                SetTextColor(
                    hdc,
                    if is_target {
                        rgb(245, 245, 248)
                    } else {
                        rgb(196, 196, 204)
                    },
                );
                let w = wide(&it.title);
                DrawTextW(
                    hdc,
                    w.as_ptr(),
                    -1,
                    &mut tr,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                );
            }
        }
    }
    let _ = cw;
    }
}

/// 命中：只看 rect，和 draw 用的是同一份 cell。
pub fn hit(cells: &[Cell], x: i32, y: i32, bar_top: i32) -> Option<Kind> {
    if y < bar_top {
        return None;
    }
    for c in cells {
        if x >= c.rect.left && x < c.rect.right {
            return Some(c.kind);
        }
    }
    None
}

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把任务栏单独渲染成一张 BMP —— 画在**内存 DC**里，完全不读屏幕。
/// 这样验收观感时不依赖 PiP 有没有被别的窗口压住（DWM 缩略图内容只能读屏，
/// 但任务栏是我们自己 GDI 画的，可以直接渲）。
pub fn render_bmp(path: &std::path::Path, cw: i32, sc: f64) -> bool {
    let th = crate::tab_h();
    let (items, active, target) = crate::bar_snapshot();
    let cells = layout(&items, cw, sc, active);

    let screen = unsafe { GetDC(std::ptr::null_mut()) };
    if screen.is_null() {
        util::log("[barshot] GetDC 失败");
        return false;
    }
    let mem = unsafe { CreateCompatibleDC(screen) };
    let bmp = unsafe { CreateCompatibleBitmap(screen, cw, th) };
    let old = unsafe { SelectObject(mem, bmp as HANDLE) };
    unsafe {
        let bg = CreateSolidBrush(rgb(32, 32, 36));
        let r = RECT {
            left: 0,
            top: 0,
            right: cw,
            bottom: th,
        };
        FillRect(mem, &r, bg);
        DeleteObject(bg as HANDLE);
        let hl = RECT {
            left: 0,
            top: 0,
            right: cw,
            bottom: 2,
        };
        let lb = CreateSolidBrush(rgb(70, 70, 80));
        FillRect(mem, &hl, lb);
        DeleteObject(lb as HANDLE);
        SetBkMode(mem, TRANSPARENT as i32);
    }
    draw(mem, &cells, &items, active, target, cw, th, sc, 0);

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = cw;
    bmi.bmiHeader.biHeight = -th;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = 0;
    let mut buf = vec![0u8; (cw * th * 4) as usize];
    let lines = unsafe {
        GetDIBits(mem, bmp, 0, th as u32, buf.as_mut_ptr() as *mut _, &mut bmi, 0)
    };
    unsafe {
        SelectObject(mem, old);
        DeleteObject(bmp as HGDIOBJ);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
    }
    if lines == 0 {
        util::log(&format!(
            "[barshot] GetDIBits 失败 err={}",
            unsafe { GetLastError() }
        ));
        return false;
    }
    match crate::thumb::save_bmp(path, cw, th, &buf) {
        Ok(()) => {
            util::log(&format!(
                "[barshot] 已保存 {}（{cw}x{th}，{} 个按钮）",
                path.display(),
                items.len()
            ));
            true
        }
        Err(e) => {
            util::log(&format!("[barshot] 写文件失败 {}：{e}", path.display()));
            false
        }
    }
}
