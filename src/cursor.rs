//! 光标外观：直接解析 .cur 文件的像素，渲染成"预乘 BGRA"交给分层窗口。
//!
//! 为什么不走 `DrawIconEx`：本机（Wine）上 `DrawIconEx` 对 cursor 句柄返回 1，
//! 但一个像素都不画；而且系统的 IDC_ARROW 画出来是 Windows 经典箭头，不是用户要的皮肤。
//! .cur 的格式很简单（`ICONDIR` + `BITMAPINFOHEADER` + XOR 位图 + AND 掩码），
//! 自己解一遍就能拿到真实 alpha，玻璃/半透明皮肤的层次也不会丢。

use std::sync::OnceLock;

/// 一支光标：尺寸、热点、预乘 BGRA 像素（自上而下，行不补齐）。
pub struct Asset {
    pub w: i32,
    pub h: i32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub px: Vec<u8>,
}

static ARROW_CUR: &[u8] = include_bytes!("../assets/normal.cur");
static TEXT_CUR: &[u8] = include_bytes!("../assets/text.cur");

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn i32le(b: &[u8], o: usize) -> i32 {
    i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// 解析第一个图像条目。只支持 32/24/8bpp 的 DIB 型 .cur（本主题就是 32bpp）。
pub fn parse(data: &[u8]) -> Option<Asset> {
    if data.len() < 6 + 16 {
        return None;
    }
    let count = u16le(data, 4) as usize;
    if u16le(data, 2) != 2 || count == 0 {
        return None;
    }
    let e = 6; // 第 0 个 ICONDIRENTRY
    let hot_x = u16le(data, e + 4) as i32;
    let hot_y = u16le(data, e + 6) as i32;
    let img_off = i32le(data, e + 12);
    if img_off <= 0 || (img_off as usize) + 40 > data.len() {
        return None;
    }
    let o = img_off as usize;
    let bi_size = i32le(data, o) as usize;
    if bi_size < 40 {
        return None; // 不吃 PNG 压缩的条目（本主题没有）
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
        // 全 0 alpha 的坏文件：当作 AND 掩码来算（这里已经按掩码修过一次，兜底不再改）
        crate::util::log("[cursor] 警告：32bpp 光标 alpha 全 0，已按 AND 掩码兜底");
    }
    Some(Asset { w, h, hot_x, hot_y, px })
}

fn arrow() -> &'static Option<Asset> {
    static A: OnceLock<Option<Asset>> = OnceLock::new();
    A.get_or_init(|| parse(ARROW_CUR))
}

fn text() -> &'static Option<Asset> {
    static A: OnceLock<Option<Asset>> = OnceLock::new();
    A.get_or_init(|| parse(TEXT_CUR))
}

/// 取一支光标；皮肤解析失败时返回 None，由调用方走矢量兜底。
pub fn asset(is_text: bool) -> Option<&'static Asset> {
    if is_text {
        if let Some(a) = text().as_ref() {
            return Some(a);
        }
    }
    arrow().as_ref()
}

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

/// 自检：把资产按 `size` 渲染一遍，统计覆盖度并写成 BMP 落到磁盘，方便肉眼确认皮肤真的解出来了。
/// 覆盖度 = alpha>16 的像素占比；权重 = 平均 alpha。两个都为 0 就说明解析/缩放出了问题。
pub fn dump_debug(a: &Asset, size: i32, path: &std::path::Path) -> (usize, f64) {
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
    match std::fs::write(path, &out) {
        Ok(()) => {}
        Err(e) => crate::util::log(&format!("[cursor] 写 {} 失败：{e}", path.display())),
    }
    (hit, weight)
}
