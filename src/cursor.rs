//! 光标外观：直接解析 .cur / .ani 文件的像素，渲染成"预乘 BGRA"交给分层窗口。
//!
//! 为什么不走 `DrawIconEx`：本机上（真 Windows 10 24H2）`DrawIconEx` 对 cursor 句柄返回 1，
//! 但一个像素都不画；而且系统的 IDC_ARROW 画出来是 Windows 经典箭头，不是用户要的皮肤。
//! .cur 的格式很简单（`ICONDIR` + `BITMAPINFOHEADER` + XOR 位图 + AND 掩码），
//! .ani 则是 RIFF/ACON 里塞若干帧 .cur/.ico —— 自己解一遍就能拿到真实 alpha 和逐帧，
//! 玻璃/半透明皮肤的层次也不会丢。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// 一支光标：尺寸、热点、预乘 BGRA 像素（自上而下，行不补齐）。
pub struct Asset {
    pub w: i32,
    pub h: i32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub px: Vec<u8>,
}

/// 动画光标：帧 + 步骤表（每步用哪一帧、停多久）。
pub struct Anim {
    pub frames: Vec<Asset>,
    pub steps: Vec<(usize, u32)>,
}

pub enum Art {
    Still(Asset),
    Anim(Anim),
}

impl Art {
    /// 第一帧（静态光标就是自己）
    pub fn first(&self) -> &Asset {
        match self {
            Art::Still(a) => a,
            Art::Anim(a) => &a.frames[0],
        }
    }

    pub fn is_anim(&self) -> bool {
        matches!(self, Art::Anim(a) if a.steps.len() > 1)
    }

    /// 按已过时间取该显示哪一帧的下标（同时用于日志，知道动画真的在翻）
    pub fn index_at(&self, elapsed_ms: u64) -> usize {
        match self {
            Art::Still(_) => 0,
            Art::Anim(a) => {
                let total: u64 = a.steps.iter().map(|s| s.1 as u64).sum();
                if total == 0 {
                    return 0;
                }
                let mut t = elapsed_ms % total;
                for (f, d) in &a.steps {
                    if t < *d as u64 {
                        return *f;
                    }
                    t -= *d as u64;
                }
                0
            }
        }
    }

    /// 按已过时间取该显示哪一帧（循环播放）
    pub fn frame_at(&self, elapsed_ms: u64) -> &Asset {
        match self {
            Art::Still(a) => a,
            Art::Anim(a) => {
                let total: u64 = a.steps.iter().map(|s| s.1 as u64).sum();
                if total == 0 {
                    return &a.frames[0];
                }
                let mut t = elapsed_ms % total;
                for (f, d) in &a.steps {
                    if t < *d as u64 {
                        return a.frames.get(*f).unwrap_or(&a.frames[0]);
                    }
                    t -= *d as u64;
                }
                &a.frames[0]
            }
        }
    }
}

/// 皮肤种类。编号进注册表，也用于 `AGENTDESK_SKIN` 强制指定。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Skin {
    Arrow,
    IBeam,
    Link,
    Busy,
    Working,
    Help,
    Cross,
    Pen,
    Move,
    Horiz,
    Vert,
    Diag1,
    Diag2,
    Up,
    No,
}

impl Skin {
    pub fn name(self) -> &'static str {
        match self {
            Skin::Arrow => "arrow",
            Skin::IBeam => "ibeam",
            Skin::Link => "link",
            Skin::Busy => "busy",
            Skin::Working => "working",
            Skin::Help => "help",
            Skin::Cross => "cross",
            Skin::Pen => "pen",
            Skin::Move => "move",
            Skin::Horiz => "horiz",
            Skin::Vert => "vert",
            Skin::Diag1 => "diag1",
            Skin::Diag2 => "diag2",
            Skin::Up => "up",
            Skin::No => "no",
        }
    }

    pub fn from_name(s: &str) -> Option<Skin> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "arrow" => Skin::Arrow,
            "ibeam" | "text" => Skin::IBeam,
            "link" | "hand" => Skin::Link,
            "busy" | "wait" => Skin::Busy,
            "working" | "appstarting" => Skin::Working,
            "help" => Skin::Help,
            "cross" | "precision" => Skin::Cross,
            "pen" | "handwriting" => Skin::Pen,
            "move" | "sizeall" => Skin::Move,
            "horiz" | "sizewe" => Skin::Horiz,
            "vert" | "sizens" => Skin::Vert,
            "diag1" | "sizenwse" => Skin::Diag1,
            "diag2" | "sizenesw" => Skin::Diag2,
            "up" | "uparrow" | "alternate" => Skin::Up,
            "no" | "unavailable" => Skin::No,
            _ => return None,
        })
    }

    fn bytes(self) -> Option<&'static [u8]> {
        Some(match self {
            Skin::Arrow => include_bytes!("../assets/normal.cur"),
            Skin::IBeam => include_bytes!("../assets/text.cur"),
            Skin::Link => include_bytes!("../assets/link.ani"),
            Skin::Busy => include_bytes!("../assets/busy.ani"),
            Skin::Working => include_bytes!("../assets/working.ani"),
            Skin::Help => include_bytes!("../assets/help.ani"),
            Skin::Cross => include_bytes!("../assets/cross.cur"),
            Skin::Pen => include_bytes!("../assets/pen.cur"),
            Skin::Move => include_bytes!("../assets/move.cur"),
            Skin::Horiz => include_bytes!("../assets/horizontal.cur"),
            Skin::Vert => include_bytes!("../assets/vertical.cur"),
            Skin::Diag1 => include_bytes!("../assets/diagonal1.cur"),
            Skin::Diag2 => include_bytes!("../assets/diagonal2.cur"),
            Skin::Up => include_bytes!("../assets/up.cur"),
            Skin::No => include_bytes!("../assets/no.cur"),
        })
    }
}

/// 全部皮肤（枚举顺序就是日志/自检顺序）
pub const ALL_SKINS: [Skin; 15] = [
    Skin::Arrow,
    Skin::IBeam,
    Skin::Link,
    Skin::Busy,
    Skin::Working,
    Skin::Help,
    Skin::Cross,
    Skin::Pen,
    Skin::Move,
    Skin::Horiz,
    Skin::Vert,
    Skin::Diag1,
    Skin::Diag2,
    Skin::Up,
    Skin::No,
];

// ---------------------------------------------------------------- 解析

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn i32le(b: &[u8], o: usize) -> i32 {
    u32le(b, o) as i32
}

/// 解析一个 .cur/.ico 图像（第一个条目）。只支持 32/24/8bpp 的 DIB 型，PNG 压缩条目跳过。
/// `is_cur=false`（.ico）时没有热点，按 (0,0) 处理。
pub fn parse_icon(data: &[u8]) -> Option<Asset> {
    if data.len() < 6 + 16 {
        return None;
    }
    let kind = u16le(data, 2);
    if (kind != 1 && kind != 2) || u16le(data, 4) == 0 {
        return None;
    }
    let e = 6; // 第 0 个 ICONDIRENTRY
    let (hot_x, hot_y) = if kind == 2 {
        (u16le(data, e + 4) as i32, u16le(data, e + 6) as i32)
    } else {
        (0, 0)
    };
    let img_off = i32le(data, e + 12);
    if img_off <= 0 || (img_off as usize) + 40 > data.len() {
        return None;
    }
    let o = img_off as usize;
    let bi_size = i32le(data, o) as usize;
    if bi_size < 40 {
        return None; // PNG 压缩条目（Vista 之后合法，本主题没有）
    }
    let w = i32le(data, o + 4);
    let h2 = i32le(data, o + 8);
    let bpp = u16le(data, o + 14) as i32;
    if w <= 0 || h2 <= 0 || (bpp != 32 && bpp != 24 && bpp != 8) {
        return None;
    }
    // .cur/.ico 的 DIB 高度是 XOR 位图 + AND 掩码两段叠起来的，所以要除以 2
    let h = h2 / 2;
    let pal = if bpp == 8 { 256usize * 4 } else { 0 };
    let xor_off = o + bi_size + pal;
    let xor_stride = ((w * bpp + 31) / 32 * 4) as usize;
    let and_stride = ((w + 31) / 32 * 4) as usize;
    let and_off = xor_off + xor_stride * h as usize;
    if and_off + and_stride * h as usize > data.len() {
        return None;
    }
    let mut px = vec![0u8; (w * h * 4) as usize];
    let mut any_alpha = false;
    let mut pal_buf = [[0u8; 4]; 256];
    if bpp == 8 {
        for (i, slot) in pal_buf.iter_mut().enumerate() {
            let p = o + bi_size + i * 4;
            *slot = [data[p], data[p + 1], data[p + 2], 0];
        }
    }
    for y in 0..h {
        let src_row = (h - 1 - y) as usize; // DIB 自下而上
        let srow = xor_off + src_row * xor_stride;
        let arow = and_off + src_row * and_stride;
        for x in 0..w {
            let (b, g, r, a) = match bpp {
                32 => {
                    let p = srow + x as usize * 4;
                    (data[p], data[p + 1], data[p + 2], data[p + 3])
                }
                24 => {
                    let p = srow + x as usize * 3;
                    (data[p], data[p + 1], data[p + 2], 255)
                }
                _ => {
                    let idx = data[srow + x as usize] as usize;
                    let c = pal_buf[idx];
                    (c[0], c[1], c[2], 255)
                }
            };
            // AND 掩码：1 = 透明（老格式没 alpha 通道时靠它）
            let bit = (data[arow + (x as usize) / 8] >> (7 - (x % 8))) & 1;
            let a = if bpp == 32 {
                if a > 0 {
                    any_alpha = true;
                }
                if a == 0 && bit == 0 { 255 } else { a }
            } else if bit == 1 {
                0
            } else {
                255
            };
            let i = ((y * w + x) * 4) as usize;
            // 预乘（UpdateLayeredWindow 的 AC_SRC_ALPHA 要求预乘）
            px[i] = (b as u32 * a as u32 / 255) as u8;
            px[i + 1] = (g as u32 * a as u32 / 255) as u8;
            px[i + 2] = (r as u32 * a as u32 / 255) as u8;
            px[i + 3] = a;
        }
    }
    if bpp == 32 && !any_alpha {
        crate::util::log("[cursor] 警告：32bpp 光标 alpha 全 0，已按 AND 掩码兜底");
    }
    Some(Asset { w, h, hot_x, hot_y, px })
}

/// 解析 .ani（RIFF/ACON）：取 `anih` 的帧数、`rate` 的每步时长、`seq ` 的帧顺序，逐帧 parse。
/// `iDispRate` 为 0 时按 Windows 默认 6 jiffies（≈100ms）。
pub fn parse_ani(data: &[u8]) -> Option<Anim> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"ACON" {
        return None;
    }
    let mut icons: Vec<Vec<u8>> = Vec::new();
    let mut anih: Option<(usize, usize, u32)> = None; // (nFrames, nSteps, dispRate)
    let mut rate: Vec<u32> = Vec::new();
    let mut seq: Vec<u32> = Vec::new();
    walk(data, 12, data.len() - 8, &mut |id, payload| match id {
        b"anih" if payload.len() >= 36 => {
            anih = Some((u32le(payload, 4) as usize, u32le(payload, 8) as usize, u32le(payload, 28)));
        }
        b"rate" => {
            rate.clear();
            for i in 0..payload.len() / 4 {
                rate.push(u32le(payload, i * 4));
            }
        }
        b"seq " => {
            seq.clear();
            for i in 0..payload.len() / 4 {
                seq.push(u32le(payload, i * 4));
            }
        }
        b"icon" => icons.push(payload.to_vec()),
        _ => {}
    });
    if icons.is_empty() {
        return None;
    }
    let (n_frames, n_steps, disp_rate) = anih.unwrap_or((icons.len(), icons.len(), 0));
    let mut frames = Vec::with_capacity(n_frames.min(icons.len()));
    for (i, raw) in icons.iter().enumerate() {
        if i >= n_frames.max(1) {
            break;
        }
        match parse_icon(raw) {
            Some(a) => frames.push(a),
            None => crate::util::log(&format!("[cursor] .ani 第 {i} 帧解析失败，跳过（共 {} 帧）", icons.len())),
        }
    }
    if frames.is_empty() {
        return None;
    }
    let jiffy_ms = |j: u32| -> u32 {
        let j = if j == 0 { 6 } else { j };
        (j * 1000 / 60).max(16)
    };
    let steps_n = n_steps.max(1).min(seq.len().max(rate.len()).max(frames.len()).max(1));
    let mut steps = Vec::with_capacity(steps_n);
    for i in 0..steps_n {
        let frame = seq.get(i).map(|v| *v as usize).unwrap_or(i) % frames.len();
        let d = rate.get(i).map(|v| *v).unwrap_or(disp_rate);
        steps.push((frame, jiffy_ms(d)));
    }
    Some(Anim { frames, steps })
}

/// 走一层的 RIFF 块；遇到 `LIST` 继续往里走（INFO / fram 都一样）。
fn walk(data: &[u8], start: usize, end: usize, f: &mut impl FnMut(&[u8; 4], &[u8])) {
    let mut p = start;
    while p + 8 <= end.min(data.len()) {
        let mut id = [0u8; 4];
        id.copy_from_slice(&data[p..p + 4]);
        let size = u32le(data, p + 4) as usize;
        let body = p + 8;
        let body_end = (body + size).min(data.len());
        if &id == b"LIST" && body_end >= body + 4 {
            walk(data, body + 4, body_end, f);
        } else if body_end > body {
            f(&id, &data[body..body_end]);
        }
        // 块按偶数字节对齐
        p = body + size + (size & 1);
    }
}

// ---------------------------------------------------------------- 注册表

static REG: OnceLock<Mutex<HashMap<Skin, &'static Art>>> = OnceLock::new();

/// 取一支皮肤的渲染数据；解析失败返回 None（调用方退矢量箭头）。
pub fn art(skin: Skin) -> Option<&'static Art> {
    let reg = REG.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = match reg.lock() {
        Ok(g) => g,
        Err(_) => return None,
    };
    if let Some(a) = g.get(&skin) {
        return Some(a);
    }
    let bytes = skin.bytes()?;
    let parsed = if bytes.starts_with(b"RIFF") {
        parse_ani(bytes).map(Art::Anim)
    } else {
        parse_icon(bytes).map(Art::Still)
    };
    match parsed {
        Some(a) => {
            let leaked: &'static Art = Box::leak(Box::new(a));
            g.insert(skin, leaked);
            Some(leaked)
        }
        None => {
            crate::util::log(&format!("[cursor] 皮肤 {} 解析失败（文件头或位深不支持）", skin.name()));
            None
        }
    }
}

// ---------------------------------------------------------------- 渲染

/// 用双线性把光标缩放到 `size`×`size`，写进 32bpp 预乘缓冲（自上而下）。
pub fn render_into(a: &Asset, size: i32, buf: &mut [u8]) {
    let n = (size * size * 4) as usize;
    if buf.len() < n || a.w <= 0 || a.h <= 0 {
        return;
    }
    buf[..n].fill(0);
    let sx = a.w as f32 / size as f32;
    let sy = a.h as f32 / size as f32;
    let sample = |fx: f32, fy: i32| -> usize {
        let x = fx.clamp(0.0, (a.w - 1) as f32) as usize;
        let y = fy.clamp(0, a.h - 1) as usize;
        (y * a.w as usize + x) * 4
    };
    for oy in 0..size {
        let fy = (oy as f32 + 0.5) * sy - 0.5;
        let y0 = fy.floor();
        let ty = fy - y0;
        for ox in 0..size {
            let fx = (ox as f32 + 0.5) * sx - 0.5;
            let x0 = fx.floor();
            let tx = fx - x0;
            let p00 = sample(x0, y0 as i32);
            let p10 = sample(x0 + 1.0, y0 as i32);
            let p01 = sample(x0, y0 as i32 + 1);
            let p11 = sample(x0 + 1.0, y0 as i32 + 1);
            let i = ((oy * size + ox) * 4) as usize;
            for c in 0..4 {
                let top = a.px[p00 + c] as f32 * (1.0 - tx) + a.px[p10 + c] as f32 * tx;
                let bot = a.px[p01 + c] as f32 * (1.0 - tx) + a.px[p11 + c] as f32 * tx;
                buf[i + c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// 热点按渲染尺寸等比缩放：图标左上角要往左上挪这么多，尖端才对得上真实落点。
pub fn scaled_hot(a: &Asset, size: i32) -> (i32, i32) {
    (
        (a.hot_x as f32 * size as f32 / a.w as f32).round() as i32,
        (a.hot_y as f32 * size as f32 / a.h as f32).round() as i32,
    )
}

/// 自检：把一支皮肤按 `size` 渲染一遍（动画取第一帧），统计覆盖度并写成 BMP 落盘。
/// 覆盖度 = alpha>16 的像素占比；权重 = 平均 alpha。两个都为 0 就说明解析/缩放坏了。
pub fn dump_debug(art: &Art, size: i32, path: &std::path::Path) -> (usize, f64) {
    let a = art.first();
    let n = (size * size * 4) as usize;
    let mut buf = vec![0u8; n];
    render_into(a, size, &mut buf);
    let mut hit = 0usize;
    let mut asum = 0u64;
    for p in buf.chunks(4) {
        if p[3] > 16 {
            hit += 1;
        }
        asum += p[3] as u64;
    }
    let weight = asum as f64 / (size * size) as f64;
    // 32bpp 自上而下 BI_RGB 的 BMP：header 14 + info 40，像素 BGRA（alpha 不丢，方便看层次）
    let mut out = Vec::with_capacity(n + 54);
    let filesize = (n + 54) as u32;
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&filesize.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&(-size).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&buf);
    if let Err(e) = std::fs::write(path, &out) {
        crate::util::log(&format!("[cursor] 写 {} 失败：{e}", path.display()));
    }
    (hit, weight)
}
