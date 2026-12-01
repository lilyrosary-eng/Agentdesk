//! X11 薄封装：两条连接，用途完全不同。
//!
//! 1. **Gui**：连用户的 `$DISPLAY`，只负责画 PiP 窗口 + 收窗口事件。
//!    在 Wayland 桌面上这会落到 XWayland，表现和普通 X11 顶层窗口一致。
//! 2. **Desk**：连本任务的 `:9x`（Xvfb），负责抓帧 + 注入。
//!
//! 两条连接互不相干，这正是隔离的来源：往 Desk 连接上调 `XTEST`，
//! 事件只进那块显示器的输入队列，用户的指针一动不动。
//!
//! 这里刻意薄：只包我们真正用到的调用，不追求"通用 X11 绑定"。

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::{COPY_FROM_PARENT, CURRENT_TIME};

use crate::util::log;

pub type Conn = x11rb::rust_connection::RustConnection;

/// 抓回来的一帧：BGRA（内存序 B,G,R,A），自上而下。
/// 和 Windows 侧 DIB 的顺序一致，两边可以共用同一套缩放/合成代码的语义。
#[derive(Clone)]
pub struct Shot {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

fn open(name: Option<&str>) -> Result<(Conn, usize), String> {
    x11rb::connect(name).map_err(|e| match name {
        Some(n) => format!("连不上 X 显示 {n}：{e}"),
        None => format!(
            "连不上 $DISPLAY（{}）：{e}。如果没有图形会话，可先 `export DISPLAY=:0`，\
             或用 `xvfb-run` 跑；纯 headless 场景下 PiP 窗口没法显示，但 ctl 通道仍可用。",
            std::env::var("DISPLAY").unwrap_or_else(|_| "<未设置>".into())
        ),
    })
}

// ============================ 桌面侧（任务） ============================

#[allow(dead_code)]
pub struct Desk {
    pub conn: Conn,
    pub screen: usize,
    pub root: xproto::Window,
    pub w: u16,
    pub h: u16,
    /// (keysym, keycode, 需不需要 Shift)
    keymap: Vec<(u32, u8, bool)>,
}

impl Desk {
    pub fn open(name: &str) -> Result<Desk, String> {
        let (conn, screen) = open(Some(name))?;
        let s = &conn.setup().roots[screen];
        let (w, h) = (s.width_in_pixels, s.height_in_pixels);
        let root = s.root;
        let mut d = Desk { conn, screen, root, w, h, keymap: Vec::new() };
        d.keymap = d.build_keymap();
        log(&format!(
            "[x11] 桌面 {name} 已连接，{w}x{h}，键盘映射 {} 条",
            d.keymap.len()
        ));
        Ok(d)
    }

    fn build_keymap(&self) -> Vec<(u32, u8, bool)> {
        build_keymap(&self.conn)
    }

    fn lookup(&self, keysym: u32) -> Option<(u8, bool)> {
        self.keymap
            .iter()
            .find(|(k, _, shift)| *k == keysym && !*shift)
            .map(|(_, c, _)| (*c, false))
            .or_else(|| {
                self.keymap
                    .iter()
                    .find(|(k, _, _)| *k == keysym)
                    .map(|(_, c, s)| (*c, *s))
            })
    }

    /// 抓整块桌面。
    ///
    /// 注意：这里拿的是**根窗口内容**，不含光标（X 的抓图不合成光标），
    /// 所以 PiP 里那颗光标是我们自己画上去的——和 Windows 侧的处理一致。
    pub fn grab(&self) -> Result<Shot, String> {
        let reply = self
            .conn
            .get_image(
                xproto::ImageFormat::Z_PIXMAP,
                self.root,
                0,
                0,
                self.w,
                self.h,
                !0u32,
            )
            .map_err(|e| format!("get_image 请求失败：{e}"))?
            .reply()
            .map_err(|e| format!("get_image 回复失败：{e}"))?;
        let (w, h) = (self.w as usize, self.h as usize);
        let data = reply.data;
        // 24/32 位色典型布局是 4 字节/像素；万一不是（很少见），直接拒绝，
        // 免得把错位的画面当成"抓到了"。
        if data.len() < w * h * 4 {
            return Err(format!(
                "抓帧尺寸不符：期望 {} 字节，实得 {}（depth={}）",
                w * h * 4,
                data.len(),
                reply.depth
            ));
        }
        let mut out = Vec::with_capacity(w * h * 4);
        for px in data.chunks_exact(4).take(w * h) {
            out.extend_from_slice(&[px[0], px[1], px[2], 0xff]);
        }
        Ok(Shot { w, h, data: out })
    }

    pub fn pointer(&self) -> (i32, i32) {
        match self.conn.query_pointer(self.root).ok().and_then(|c| c.reply().ok()) {
            Some(r) => (r.root_x as i32, r.root_y as i32),
            None => (0, 0),
        }
    }

    pub fn move_to(&self, x: i32, y: i32) {
        let _ = self.conn.xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            CURRENT_TIME,
            self.root,
            x as i16,
            y as i16,
            0,
        );
        let _ = self.conn.flush();
    }

    pub fn button(&self, btn: u8, down: bool) {
        let ty = if down {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        let _ = self.conn.xtest_fake_input(ty, btn, CURRENT_TIME, self.root, 0, 0, 0);
        let _ = self.conn.flush();
    }

    fn keycode_press(&self, code: u8, down: bool) {
        let ty = if down {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        let _ = self.conn.xtest_fake_input(ty, code, CURRENT_TIME, self.root, 0, 0, 0);
    }

    /// 按名字发一个键（enter/tab/esc/方向键/F1..）。返回是否认得出这个名字。
    pub fn key_name(&self, name: &str, down: bool) -> Result<(), String> {
        let ks = keysym_of(name).ok_or_else(|| format!("不认识的键名：{name}"))?;
        let (code, shift) = self.lookup(ks).ok_or_else(|| format!("键盘映射里没有 {name}"))?;
        self.emit(code, shift, down);
        let _ = self.conn.flush();
        Ok(())
    }

    /// 按 keysym 发键（宿主侧转发过来的就是 keysym）。
    /// 返回 false 表示这块桌面的键盘映射里没有这个符号。
    pub fn key_sym(&self, ks: u32, down: bool) -> bool {
        match self.lookup(ks) {
            Some((code, shift)) => {
                self.emit(code, shift, down);
                let _ = self.conn.flush();
                true
            }
            None => false,
        }
    }

    fn emit(&self, code: u8, shift: bool, down: bool) {
        // Shift 要自己按下去：XTEST 只发扫描码级别的按键，不替你做修饰键推导。
        if let Some((sc, _)) = self.lookup(0xffe1) {
            if shift {
                self.keycode_press(sc, down);
            }
        }
        self.keycode_press(code, down);
        if let Some((sc, _)) = self.lookup(0xffe1) {
            if shift {
                self.keycode_press(sc, !down);
            }
        }
    }

    /// 打字。ASCII/拉丁字符走 keysym 映射（含大写与符号的 Shift 推导）。
    ///
    /// 非 ASCII（中文等）**打不进去**：X 的键码表里没有这些字符，XTEST 只能按下
    /// 物理键。Windows 侧是靠 WM_CHAR 直投绕过去的，X11 没有对应通道。
    /// 正确解法是「剪贴板 + Ctrl+V」或临时改键映射（xdotool 的做法），
    /// 这两条都留到下一步，当前版本显式报出来，不静默丢字。
    pub fn type_text(&self, s: &str) -> Result<(usize, usize), String> {
        let mut ok = 0usize;
        let mut skipped = 0usize;
        for ch in s.chars() {
            if ch == '\n' {
                self.key_name("enter", true)?;
                self.key_name("enter", false)?;
                ok += 1;
                continue;
            }
            let Some(ks) = keysym_for_char(ch) else {
                skipped += 1;
                continue;
            };
            let Some((code, shift)) = self.lookup(ks) else {
                skipped += 1;
                continue;
            };
            self.emit(code, shift, true);
            self.emit(code, shift, false);
            ok += 1;
        }
        let _ = self.conn.flush();
        Ok((ok, skipped))
    }

    /// 枚举可见顶层窗口（无窗口管理器时它们直接是 root 的子窗口）。
    pub fn windows(&self) -> Vec<(u32, String, (i16, i16, u16, u16))> {
        let mut out = Vec::new();
        let Some(tree) = self.conn.query_tree(self.root).ok().and_then(|c| c.reply().ok()) else {
            return out;
        };
        for w in tree.children {
            let Some(attr) = self.conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok())
            else {
                continue;
            };
            if attr.map_state != xproto::MapState::VIEWABLE {
                continue;
            }
            let Some(g) = self.conn.get_geometry(w).ok().and_then(|c| c.reply().ok()) else {
                continue;
            };
            if g.width < 50 || g.height < 50 {
                continue;
            }
            out.push((w, self.title_of(w), (g.x, g.y, g.width, g.height)));
        }
        out
    }

    pub fn title_of(&self, w: xproto::Window) -> String {
        // 先看 _NET_WM_NAME（UTF-8），再退回 WM_NAME（latin1）。
        if let Some(a) = self
            .conn
            .intern_atom(false, b"_NET_WM_NAME")
            .ok()
            .and_then(|c| c.reply().ok())
        {
            if let Some(r) = self
                .conn
                .get_property(false, w, a.atom, 0u32, 0, 1024)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                let s = String::from_utf8_lossy(&r.value).trim_end_matches('\0').to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
        if let Some(r) = self
            .conn
            .get_property(
                false,
                w,
                xproto::AtomEnum::WM_NAME,
                xproto::AtomEnum::ANY,
                0,
                1024,
            )
            .ok()
            .and_then(|c| c.reply().ok())
        {
            if r.format == 8 {
                let s = String::from_utf8_lossy(&r.value).trim_end_matches('\0').to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
        "<无标题>".into()
    }

    /// 把输入焦点给某个窗口。
    /// Xvfb 里没有窗口管理器，所以**没人替你设焦点**——不显式设的话，
    /// 应用收到了窗口却打不进字。这是无 WM 环境最容易踩的坑。
    pub fn focus(&self, w: xproto::Window) {
        let _ = self
            .conn
            .set_input_focus(xproto::InputFocus::PARENT, w, CURRENT_TIME);
        let _ = self.conn.flush();
    }

    /// 等第一个"像样"的窗口出现并聚焦。启动后立刻抓帧往往是空的，
    /// 所以调用方要给它一点时间。
    pub fn focus_any(&self, deadline_ms: u64) -> Option<xproto::Window> {
        let t0 = std::time::Instant::now();
        loop {
            if let Some((w, _, _)) = self.windows().into_iter().max_by_key(|(_, _, g)| {
                g.2 as u64 * g.3 as u64
            }) {
                self.focus(w);
                return Some(w);
            }
            if t0.elapsed().as_millis() as u64 > deadline_ms {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(60));
        }
    }
}

/// 建一张 keysym → (keycode, shift) 表。两条连接都要用：
/// 宿主侧把"用户按了哪个物理键"翻译成 keysym，桌面侧再翻译回自己的 keycode。
/// 直接转发 keycode 是不行的——两边的键盘映射可能不同（布局、keymap 编译选项）。
fn build_keymap(conn: &Conn) -> Vec<(u32, u8, bool)> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let count = setup.max_keycode - min + 1;
    let Some(reply) = conn
        .get_keyboard_mapping(min, count)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return Vec::new();
    };
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
        for (level, &ks) in chunk.iter().enumerate() {
            if ks == 0 || level > 1 {
                continue;
            }
            out.push((ks, min + i as u8, level == 1));
        }
    }
    out
}

fn keysym_for_char(ch: char) -> Option<u32> {
    let c = ch as u32;
    // Latin-1 的 keysym 就是码位本身（0x20..0xff），这是 X11 的老约定。
    if (0x20..=0xff).contains(&c) {
        return Some(c);
    }
    None
}

fn keysym_of(name: &str) -> Option<u32> {
    Some(match name {
        "enter" | "return" => 0xff0d,
        "tab" => 0xff09,
        "back" | "backspace" => 0xff08,
        "esc" | "escape" => 0xff1b,
        "space" => 0x0020,
        "delete" | "del" => 0xffff,
        "up" => 0xff52,
        "down" => 0xff54,
        "left" => 0xff51,
        "right" => 0xff53,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "prior" => 0xff55,
        "pagedown" | "next" => 0xff56,
        "shift" => 0xffe1,
        "ctrl" | "control" => 0xffe3,
        "alt" => 0xffe9,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        _ => return None,
    })
}

// ============================ 宿主侧（PiP） ============================

#[allow(dead_code)]
pub struct Gui {
    pub conn: Conn,
    pub screen: usize,
    pub root: xproto::Window,
    pub depth: u8,
    pub win: xproto::Window,
    gc: xproto::Gcontext,
    pub w: u16,
    pub h: u16,
    wm_delete: xproto::Atom,
    net_wm_name: xproto::Atom,
    pub closed: bool,
    keymap: Vec<(u32, u8, bool)>,
}

impl Gui {
    pub fn open(w: u16, h: u16, title: &str) -> Result<Gui, String> {
        let (conn, screen) = open(None)?;
        let s = &conn.setup().roots[screen];
        let (root, depth, visual) = (s.root, s.root_depth, s.root_visual);
        let win = conn.generate_id().map_err(|e| format!("generate_id 失败：{e}"))?;
        let gc = conn.generate_id().map_err(|e| format!("generate_id 失败：{e}"))?;

        let aux = xproto::CreateWindowAux::new()
            .background_pixel(0x0018_1a20)
            .event_mask(
                xproto::EventMask::EXPOSURE
                    | xproto::EventMask::STRUCTURE_NOTIFY
                    | xproto::EventMask::KEY_PRESS
                    | xproto::EventMask::KEY_RELEASE
                    | xproto::EventMask::BUTTON_PRESS
                    | xproto::EventMask::BUTTON_RELEASE
                    | xproto::EventMask::POINTER_MOTION,
            );
        conn.create_window(
            depth,
            win,
            root,
            0,
            0,
            w,
            h,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            visual,
            &aux,
        )
        .map_err(|e| format!("create_window 失败：{e}"))?;
        conn.create_gc(gc, win, &xproto::CreateGCAux::new())
            .map_err(|e| format!("create_gc 失败：{e}"))?;

        let wm_protocols = conn
            .intern_atom(false, b"WM_PROTOCOLS")
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or_else(|| "intern_atom 失败".to_string())?
            .atom;
        let wm_delete = conn
            .intern_atom(false, b"WM_DELETE_WINDOW")
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or_else(|| "intern_atom 失败".to_string())?
            .atom;
        let net_wm_name = conn
            .intern_atom(false, b"_NET_WM_NAME")
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or_else(|| "intern_atom 失败".to_string())?
            .atom;
        let utf8 = conn
            .intern_atom(false, b"UTF8_STRING")
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or_else(|| "intern_atom 失败".to_string())?
            .atom;

        // 关窗走 WM_DELETE_WINDOW 这条正常路径，别让窗口管理器直接销毁它
        conn.change_property32(
            xproto::PropMode::REPLACE,
            win,
            wm_protocols,
            xproto::AtomEnum::ATOM,
            &[wm_delete],
        )
        .map_err(|e| format!("设置 WM_PROTOCOLS 失败：{e}"))?;
        conn.change_property8(
            xproto::PropMode::REPLACE,
            win,
            net_wm_name,
            utf8,
            title.as_bytes(),
        )
        .map_err(|e| format!("设置标题失败：{e}"))?;
        conn.change_property8(
            xproto::PropMode::REPLACE,
            win,
            xproto::AtomEnum::WM_NAME,
            xproto::AtomEnum::STRING,
            title.as_bytes(),
        )
        .ok();
        // WM_CLASS：让窗口管理器知道这是谁，也方便用户按名字找
        conn.change_property8(
            xproto::PropMode::REPLACE,
            win,
            xproto::AtomEnum::WM_CLASS,
            xproto::AtomEnum::STRING,
            b"agentdesk\0AgentDesk\0",
        )
        .ok();

        conn.map_window(win).map_err(|e| format!("map_window 失败：{e}"))?;
        conn.flush().map_err(|e| format!("flush 失败：{e}"))?;
        // 无 WM 时要自己抢焦点（有 WM 时这步是多余的，但无害）
        let _ = conn.set_input_focus(xproto::InputFocus::PARENT, win, CURRENT_TIME);
        let _ = conn.flush();

        let keymap = build_keymap(&conn);
        log(&format!("[x11] PiP 窗口 0x{win:x} 已创建 {w}x{h}"));
        Ok(Gui {
            conn,
            screen,
            root,
            depth,
            win,
            gc,
            w,
            h,
            wm_delete,
            net_wm_name,
            closed: false,
            keymap,
        })
    }

    /// 宿主侧 keycode → keysym。`shift` 决定取第几层符号。
    pub fn keysym_of(&self, code: u8, shift: bool) -> Option<u32> {
        self.keymap
            .iter()
            .find(|(_, c, s)| *c == code && *s == shift)
            .map(|(k, _, _)| *k)
            .or_else(|| {
                self.keymap
                    .iter()
                    .find(|(_, c, _)| *c == code)
                    .map(|(k, _, _)| *k)
            })
    }

    pub fn set_title(&self, title: &str) {
        let utf8 = self
            .conn
            .intern_atom(false, b"UTF8_STRING")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(0);
        let _ = self.conn.change_property8(
            xproto::PropMode::REPLACE,
            self.win,
            self.net_wm_name,
            utf8,
            title.as_bytes(),
        );
        let _ = self.conn.flush();
    }

    /// 把一帧贴到窗口上。`dst` 是画面在客户区里的位置（留黑边的 letterbox 由调用方算）。
    pub fn blit(&self, shot_w: usize, shot_h: usize, data: &[u8], dst: (i16, i16, u16, u16)) {
        let (dx, dy, dw, dh) = dst;
        if dw == 0 || dh == 0 {
            return;
        }
        let scaled = scale(shot_w, shot_h, data, dw as usize, dh as usize);
        let _ = self.conn.put_image(
            xproto::ImageFormat::Z_PIXMAP,
            self.win,
            self.gc,
            dw,
            dh,
            dx,
            dy,
            0,
            self.depth,
            &scaled,
        );
        let _ = self.conn.flush();
    }

    /// 取一个事件，没有就 None。调用方自己控制节奏。
    pub fn poll(&mut self) -> Option<Event> {
        match self.conn.poll_for_event() {
            Ok(ev) => {
                if let Some(Event::ClientMessage(m)) = &ev {
                    if m.data.as_data32()[0] == self.wm_delete {
                        self.closed = true;
                    }
                }
                ev
            }
            Err(e) => {
                log(&format!("[x11] 事件读取失败：{e}"));
                self.closed = true;
                None
            }
        }
    }

    /// 抓 PiP 窗口自己（预留给 `shot` 命令；当前未接，先留着免得以后重写）。
    #[allow(dead_code)]
    pub fn grab_self(&self) -> Option<Shot> {
        let reply = self
            .conn
            .get_image(
                xproto::ImageFormat::Z_PIXMAP,
                self.win,
                0,
                0,
                self.w,
                self.h,
                !0u32,
            )
            .ok()?
            .reply()
            .ok()?;
        let (w, h) = (self.w as usize, self.h as usize);
        if reply.data.len() < w * h * 4 {
            return None;
        }
        let mut out = Vec::with_capacity(w * h * 4);
        for px in reply.data.chunks_exact(4).take(w * h) {
            out.extend_from_slice(&[px[0], px[1], px[2], 0xff]);
        }
        Some(Shot { w, h, data: out })
    }
}

/// 双线性缩放到目标尺寸，输出 BGRA。
/// 为什么不用最近邻：默认 PiP 大约 0.7 倍缩放，文字用最近邻会碎成一团，
/// 而这张图是给人的唯一视觉通道，糊掉等于没有。
fn scale(sw: usize, sh: usize, src: &[u8], dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh * 4];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    let xr = sw as f32 / dw as f32;
    let yr = sh as f32 / dh as f32;
    for y in 0..dh {
        let sy = ((y as f32 + 0.5) * yr - 0.5).max(0.0);
        let y0 = sy as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f32;
        for x in 0..dw {
            let sx = ((x as f32 + 0.5) * xr - 0.5).max(0.0);
            let x0 = sx as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f32;
            let i00 = (y0 * sw + x0) * 4;
            let i10 = (y0 * sw + x1) * 4;
            let i01 = (y1 * sw + x0) * 4;
            let i11 = (y1 * sw + x1) * 4;
            let o = (y * dw + x) * 4;
            for c in 0..3 {
                let a = src[i00 + c] as f32 * (1.0 - fx) + src[i10 + c] as f32 * fx;
                let b = src[i01 + c] as f32 * (1.0 - fx) + src[i11 + c] as f32 * fx;
                out[o + c] = (a * (1.0 - fy) + b * fy).round().clamp(0.0, 255.0) as u8;
            }
            out[o + 3] = 0xff;
        }
    }
    out
}

/// 画面在客户区里的位置：保持宽高比，居中，四周留黑边。
/// 这段几何和 Windows 侧 `thumb::dst_rect` 是同一套规则——点击映射必须和绘制
/// 用同一份几何，否则就会出现"看得见点不着"。
pub fn fit_rect(cw: u16, ch: u16, sw: u16, sh: u16) -> (i16, i16, u16, u16) {
    if sw == 0 || sh == 0 || cw == 0 || ch == 0 {
        return (0, 0, cw, ch);
    }
    let sx = cw as f64 / sw as f64;
    let sy = ch as f64 / sh as f64;
    let s = sx.min(sy);
    let dw = (sw as f64 * s).round().max(1.0) as u16;
    let dh = (sh as f64 * s).round().max(1.0) as u16;
    (((cw - dw) / 2) as i16, ((ch - dh) / 2) as i16, dw, dh)
}

/// 客户区坐标 → 桌面坐标。落在黑边上就返回 None（点在黑边上不该乱动目标）。
pub fn map_point(cw: u16, ch: u16, sw: u16, sh: u16, cx: i32, cy: i32) -> Option<(i32, i32)> {
    let (dx, dy, dw, dh) = fit_rect(cw, ch, sw, sh);
    if cx < dx as i32 || cy < dy as i32 || cx >= (dx as i32 + dw as i32) || cy >= (dy as i32 + dh as i32)
    {
        return None;
    }
    let rx = (cx - dx as i32) as f64 / dw as f64;
    let ry = (cy - dy as i32) as f64 / dh as f64;
    Some((
        (rx * sw as f64).round().clamp(0.0, (sw - 1) as f64) as i32,
        (ry * sh as f64).round().clamp(0.0, (sh - 1) as f64) as i32,
    ))
}

/// 光标画到帧上：X 抓图不含光标，不自己画的话 PiP 里根本看不到指针。
/// 32x32 的箭头，填充白色描边黑色，够看清位置。
pub fn draw_cursor(data: &mut [u8], w: usize, h: usize, cx: i32, cy: i32) {
    const ARROW: [&str; 16] = [
        "#...............",
        "##..............",
        "#o#.............",
        "#oo#............",
        "#ooo#...........",
        "#oooo#..........",
        "#ooooo#.........",
        "#oooooo#........",
        "#ooooooo#.......",
        "#oooooooo#......",
        "#ooooo#####.....",
        "#oo#oo#.........",
        "#o##oo#.........",
        "##.#oo#.........",
        "#...#oo#........",
        "....#oo#........",
    ];
    for (row, line) in ARROW.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            let (fill, edge) = match ch {
                '#' => ([0u8, 0, 0], false),
                'o' => ([255u8, 255, 255], false),
                _ => continue,
            };
            let x = cx + col as i32;
            let y = cy + row as i32;
            if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
                continue;
            }
            let i = (y as usize * w + x as usize) * 4;
            let _ = edge;
            data[i] = fill[0];
            data[i + 1] = fill[1];
            data[i + 2] = fill[2];
            data[i + 3] = 0xff;
        }
    }
}

/// 复用 COPY_FROM_PARENT，避免调用点到处写 0 而看不出含义。
pub const _UNUSED: u32 = COPY_FROM_PARENT;
