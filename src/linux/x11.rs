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
use x11rb::protocol::damage::ConnectionExt as _;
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
    /// 服务端的 keysyms_per_keycode。改映射时必须原样传回这个数，
    /// 否则等于把整张键盘表重排，别的键会一起坏掉。
    per: u8,
    /// XDamage 对象：只在画面真的变了时才做 5.7MB 的 XGetImage
    damage: Option<u32>,
    dirty: bool,
}

impl Desk {
    pub fn open(name: &str) -> Result<Desk, String> {
        let (conn, screen) = open(Some(name))?;
        let s = &conn.setup().roots[screen];
        let (w, h) = (s.width_in_pixels, s.height_in_pixels);
        let root = s.root;
        let per = conn
            .get_keyboard_mapping(conn.setup().min_keycode, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.keysyms_per_keycode)
            .unwrap_or(1);
        let mut d = Desk {
            conn,
            screen,
            root,
            w,
            h,
            keymap: Vec::new(),
            per,
            damage: None,
            dirty: true,
        };
        // XDamage：NON_EMPTY = 只报"有东西变了"，不传脏矩形（我们反正整屏抓）
        if let Ok(dmg) = d.conn.generate_id() {
            let created = d
                .conn
                .damage_create(dmg, root, x11rb::protocol::damage::ReportLevel::NON_EMPTY)
                .is_ok();
            if created {
                // XDamage 的事件选择复用 SelectInput，mask bit0 = DamageNotify
                let selected = d
                    .conn
                    .change_window_attributes(
                        dmg,
                        &xproto::ChangeWindowAttributesAux::new()
                            .event_mask(xproto::EventMask::from(1u32)),
                    )
                    .is_ok();
                let _ = d.conn.flush();
                if selected {
                    d.damage = Some(dmg);
                    log(&format!("[x11] XDamage 已启用（damage=0x{dmg:x}）"));
                }
            }
        }
        d.keymap = d.build_keymap();
        log(&format!(
            "[x11] 桌面 {name} 已连接，{w}x{h}，键盘映射 {} 条，keysyms_per_keycode={}",
            d.keymap.len(),
            d.per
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

    /// 排空桌面连接上的事件，看有没有 DamageNotify。
    /// 返回"自上次抓帧以来画面是否变过"。没有 XDamage 时恒 true（退回原来的轮询）。
    pub fn poll_damage(&mut self) -> bool {
        if self.damage.is_none() {
            return true;
        }
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            if matches!(ev, x11rb::protocol::Event::DamageNotify(_)) {
                self.dirty = true;
            }
        }
        self.dirty
    }

    /// 抓完一帧后清空 damage 状态，否则 X 会一直认为"还没修好"、事件停不下来。
    pub fn clear_damage(&mut self) {
        if let Some(d) = self.damage {
            let _ = self.conn.damage_subtract(d, 0u32, 0u32);
            let _ = self.conn.flush();
            self.dirty = false;
        }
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
        // ---- 通道正规化（别假设内存顺序）----
        // X11 的 ZPixmap 原始字节由两件事决定：连接的 image byte order，以及视觉的
        // red/green/blue mask。老代码直接 `[px[0], px[1], px[2], 0xff]` 拷贝，等于假设
        // "LSBFirst + 标准 R=0xff0000/G=0xff00/B=0xff" —— 这个假设在绝大多数 Linux 成立，
        // 但它是个没写出来的假设，一旦不成立就是红蓝互换（Windows 侧正是这么把粉色截成紫色的）。
        // 现在按 mask 真正解析，并在日志里把实际值打出来，取证时能对。
        let setup = self.conn.setup();
        let lsb = setup.image_byte_order == xproto::ImageOrder::LSB_FIRST;
        let (rm, gm, bm) = {
            let root_vis = setup.roots[self.screen].root_visual;
            let mut found = None;
            'outer: for d in &setup.roots[self.screen].allowed_depths {
                for v in &d.visuals {
                    if v.visual_id == root_vis {
                        found = Some((v.red_mask, v.green_mask, v.blue_mask));
                        break 'outer;
                    }
                }
            }
            match found {
                Some(m) if m.0 != 0 && m.1 != 0 && m.2 != 0 => m,
                other => {
                    log(&format!(
                        "[x11] 警告：拿不到根视觉的通道 mask（{other:?}），退回标准 R=0xff0000/G=0xff00/B=0xff；\
                         若出现红蓝互换就是这里"
                    ));
                    (0x00ff_0000, 0x0000_ff00, 0x0000_00ff)
                }
            }
        };
        // 一次性把结论打进日志：出色彩问题时能立刻判断是"假设错"还是"别的原因"。
        log(&format!(
            "[x11] 像素序：byte_order={} R=0x{rm:06x} G=0x{gm:06x} B=0x{bm:06x} depth={} → 统一输出 BGRA",
            if lsb { "LSBFirst" } else { "MSBFirst" },
            reply.depth
        ));
        let rs = rm.trailing_zeros();
        let gs = gm.trailing_zeros();
        let bs = bm.trailing_zeros();
        let mut out = Vec::with_capacity(w * h * 4);
        for px in data.chunks_exact(4).take(w * h) {
            let v = if lsb {
                u32::from_le_bytes([px[0], px[1], px[2], px[3]])
            } else {
                u32::from_be_bytes([px[0], px[1], px[2], px[3]])
            };
            let r = ((v & rm) >> rs) as u8;
            let g = ((v & gm) >> gs) as u8;
            let b = ((v & bm) >> bs) as u8;
            out.extend_from_slice(&[b, g, r, 0xff]);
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
        if down {
            // 单键名（enter/tab/F1）不涉及 Shift；真需要的话由 tap 包一层
            let _ = shift;
            self.keycode_press(code, true);
        } else {
            self.keycode_press(code, false);
        }
        let _ = self.conn.flush();
        Ok(())
    }

    /// 按 keysym 发键（宿主侧转发过来的就是 keysym）。
    /// 返回 false 表示这块桌面的键盘映射里没有这个符号。
    pub fn key_sym(&self, ks: u32, down: bool) -> bool {
        match self.lookup(ks) {
            // 这里只发这个键本身。修饰键由调用方负责：转发真实输入时，
            // Shift 是作为独立事件来的；自己绕 Shift 会让"按住 Shift 再按字母"变成乱码，
            // 而且上一版在 key-up 分支里还多按了一次 Shift，导致 Shift 卡住、
            // 后面所有字母都变大写（实测踩过）。
            Some((code, _level)) => {
                self.keycode_press(code, down);
                let _ = self.conn.flush();
                true
            }
            None => false,
        }
    }

    /// 敲一下（按下再抬起），需要 Shift 的话把 Shift 包在整个过程外面。
    fn tap(&self, code: u8, shift: bool) {
        let sc = if shift { self.lookup(0xffe1).map(|(c, _)| c) } else { None };
        if let Some(sc) = sc {
            self.keycode_press(sc, true);
        }
        self.keycode_press(code, true);
        self.keycode_press(code, false);
        if let Some(sc) = sc {
            self.keycode_press(sc, false);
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
                // 非 ASCII（中文等）：X 的键码表里没有这个字符，XTEST 只能按物理键。
                // 做法和 xdotool 一样——临时把一个空闲键码映射到 Unicode keysym
                // （0x01000000 + 码位），按一下，再恢复。GTK/Qt/Electron 都认这条路。
                if self.type_unicode(ch) {
                    ok += 1;
                } else {
                    skipped += 1;
                }
                continue;
            };
            let Some((code, shift)) = self.lookup(ks) else {
                skipped += 1;
                continue;
            };
            self.tap(code, shift);
            ok += 1;
        }
        let _ = self.conn.flush();
        Ok((ok, skipped))
    }

    /// 打一个 Unicode 字符：借一个空闲键码，临时改映射，按完还原。
    ///
    /// 为什么不开剪贴板通道：剪贴板要自己持有 selection 并应答 SelectionRequest，
    /// 等于在桌面连接上再养一个事件循环；而改键映射是纯请求，不需要接收事件。
    /// 代价是改映射期间那块桌面上的输入法状态会抖一下，所以只在非 ASCII 时走这条路。
    fn type_unicode(&self, ch: char) -> bool {
        let ks = 0x0100_0000u32 + (ch as u32);
        let Some(code) = self.spare_keycode() else {
            log(&format!("[input] 没有空闲键码，放弃输入 {ch:?}"));
            return false;
        };
        // 先写两次同样的 keysym（第 0/1 层），避免按下时落到空层
        let per = self.per.max(1) as usize;
        let mut map = vec![0u32; per];
        map[0] = ks;
        if per > 1 {
            map[1] = ks;
        }
        if self
            .conn
            .change_keyboard_mapping(1, code, per as u8, &map)
            .is_err()
        {
            return false;
        }
        // 必须真的往返一次：客户端要靠 MappingNotify 才知道键盘变了
        let _ = self.conn.get_input_focus().ok().and_then(|c| c.reply().ok());
        std::thread::sleep(std::time::Duration::from_millis(12));
        self.keycode_press(code, true);
        self.keycode_press(code, false);
        let _ = self.conn.flush();
        std::thread::sleep(std::time::Duration::from_millis(12));
        // 还原成空映射
        let empty = vec![0u32; per];
        let _ = self.conn.change_keyboard_mapping(1, code, per as u8, &empty);
        let _ = self.conn.flush();
        true
    }

    /// 找一个当前完全没映射的键码（keysyms 全是 0）。找不到就退而求其次用最大键码。
    fn spare_keycode(&self) -> Option<u8> {
        let setup = self.conn.setup();
        let min = setup.min_keycode;
        let count = setup.max_keycode - min + 1;
        let reply = self
            .conn
            .get_keyboard_mapping(min, count)
            .ok()
            .and_then(|c| c.reply().ok())?;
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return None;
        }
        for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
            if chunk.iter().all(|&k| k == 0) {
                return Some(min + i as u8);
            }
        }
        None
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

/// 键名 → keysym：先按特殊键名查（enter/tab/…），再按单字符查（d / 1 / 逗号）。
fn resolve_keysym(name: &str) -> Option<u32> {
    if let Some(ks) = keysym_of(name) {
        return Some(ks);
    }
    let mut it = name.chars();
    match (it.next(), it.next()) {
        (Some(c), None) => keysym_for_char(c),
        _ => None,
    }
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
    /// WM_CHANGE_STATE / _NET_ACTIVE_WINDOW 这类 EWMH 消息用的原子
    wm_change_state: xproto::Atom,
    net_active_window: xproto::Atom,
    net_wm_state: xproto::Atom,
    net_wm_state_hidden: xproto::Atom,
    net_client_list: xproto::Atom,
    net_wm_opacity: xproto::Atom,
    wm_state_atom: xproto::Atom,
    pub closed: bool,
    /// 窗口当前是不是真的显示着（最小化/被隐藏时为 false）。
    /// 抓帧照旧，只是不往不可见的窗口上贴图——省一次 1MB 级的 PutImage。
    pub viewable: bool,
    /// 是否处于"收起"态（1x1 透明，保留任务栏图标）
    parked: bool,
    /// 逻辑尺寸：收起时窗口会被缩到 1x1，WM 回发的 ConfigureNotify 会把 w/h 改小，
    /// 所以还原必须用这份建窗口时记下的值，不能用 w/h。
    logic_w: u16,
    logic_h: u16,
    keymap: Vec<(u32, u8, bool)>,
}

impl Gui {
    pub fn open(w: u16, h: u16, title: &str, start_hidden: bool) -> Result<Gui, String> {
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

        let wm_change_state = conn
            .intern_atom(false, b"WM_CHANGE_STATE")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(0);
        let net_active_window = conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(0);
        let atom_of = |name: &[u8]| -> xproto::Atom {
            conn.intern_atom(false, name)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.atom)
                .unwrap_or(0)
        };
        let net_wm_state = atom_of(b"_NET_WM_STATE");
        let net_wm_state_hidden = atom_of(b"_NET_WM_STATE_HIDDEN");
        let net_client_list = atom_of(b"_NET_CLIENT_LIST");
        let wm_state_atom = atom_of(b"WM_STATE");
        let net_wm_opacity = atom_of(b"_NET_WM_WINDOW_OPACITY");
        let net_user_time = conn
            .intern_atom(false, b"_NET_WM_USER_TIME")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(0);

        // _NET_WM_USER_TIME = 0 的含义是"这次映射不是用户操作引起的"，
        // 窗口管理器据此不会把焦点抢给新窗口。启动即最小化的意图靠它兜底。
        if net_user_time != 0 && !start_hidden {
            // 只有"摆出来"的场景才声明 user_time=0（表示不是用户操作、别抢焦点）。
            // 启动即收起的场景不能写它：mutter 会因此把后续的最小化请求当成
            // "非用户发起的"而忽略。这条是试出来的，别想当然。
            let _ = conn.change_property32(
                xproto::PropMode::REPLACE,
                win,
                net_user_time,
                xproto::AtomEnum::CARDINAL,
                &[0],
            );
        }

        conn.map_window(win).map_err(|e| format!("map_window 失败：{e}"))?;
        conn.flush().map_err(|e| format!("flush 失败：{e}"))?;
        // 先等 WM 把 MapRequest 处理完（收到 MapNotify）再谈收起，
        // 否则会有一帧在屏幕上闪一下，收起请求也可能被当成噪音丢掉。
        let t0 = std::time::Instant::now();
        while start_hidden && t0.elapsed() < std::time::Duration::from_millis(600) {
            match conn.poll_for_event() {
                Ok(Some(Event::MapNotify(m))) if m.window == win => break,
                Ok(Some(_)) => continue,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        if !start_hidden {
            // 无 WM 时要自己抢焦点；有 WM 时这步多余但无害。
            // 启动即最小化时**绝不能**调它——那正是"召唤 agent 顺手把你的窗口顶掉"的来源。
            let _ = conn.set_input_focus(xproto::InputFocus::PARENT, win, CURRENT_TIME);
            let _ = conn.flush();
        }

        let keymap = build_keymap(&conn);
        log(&format!("[x11] PiP 窗口 0x{win:x} 已创建 {w}x{h}"));
        let mut g = Gui {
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
            wm_change_state,
            net_active_window,
            net_wm_state,
            net_wm_state_hidden,
            net_client_list,
            wm_state_atom,
            net_wm_opacity,
            closed: false,
            viewable: true,
            parked: false,
            logic_w: w,
            logic_h: h,
            keymap,
        };
        if start_hidden {
            // 时间线探针：map 之后 mutter 到底按什么顺序处理（调试用，AGENTDESK_TRACE=1 才打）
            if std::env::var("AGENTDESK_TRACE").ok().as_deref() == Some("1") {
                for i in 0..8 {
                    let st = g
                        .conn
                        .get_window_attributes(g.win)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|a| format!("{:?}", a.map_state))
                        .unwrap_or_else(|| "?".into());
                    log(&format!(
                        "[probe] t={}00ms map_state={st} WM_STATE={} client_list={}",
                        i,
                        g.wm_state_str(),
                        g.in_client_list()
                    ));
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            // 建好之后再按"多策略"收起：能进任务栏就进任务栏，
            // WM 不认才退到 unmap。这条路径和 ctl hide 完全同一份代码。
            g.iconify();
        }
        Ok(g)
    }

    /// 键名 → keycode（热键注册用）。
    pub fn keycode_of(&self, name: &str) -> Option<u8> {
        let ks = resolve_keysym(name)?;
        self.keymap
            .iter()
            .find(|(k, _, s)| *k == ks && !*s)
            .map(|(_, c, _)| *c)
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

    /// 收起窗口：缩到 1×1 + 全透明，**不 unmap**。
    ///
    /// 三条路都试过，只有这条能同时满足"留任务栏图标"和"屏幕上不出现"：
    /// - `unmap`：窗口变 Withdrawn，直接从 `_NET_CLIENT_LIST` 消失，任务栏/Alt-Tab 都没了（xprop 实测）；
    /// - `WM_CHANGE_STATE(IconicState)`：mutter 忽略（root/窗口/no-event 三种写法都试过）；
    /// - 移到屏幕外：mutter 会把位置夹回屏幕内（configure 发了，xwininfo 仍是 x=0）。
    ///
    /// 1×1 + opacity=0 的好处是全部由客户端说了算，不依赖 WM 配合：
    /// 窗口仍是 Normal、仍在 client list（任务栏里有它），但屏幕上只有一个透明像素，
    /// 鼠标也几乎点不到。用户从任务栏点它 → FocusIn → 我们自动还原成正常大小。
    pub fn iconify(&mut self) -> &'static str {
        self.parked = true;
        self.viewable = false;
        let _ = self.conn.configure_window(
            self.win,
            &xproto::ConfigureWindowAux::new().x(0).y(0).width(1).height(1),
        );
        if self.net_wm_opacity != 0 {
            let _ = self.conn.change_property32(
                xproto::PropMode::REPLACE,
                self.win,
                self.net_wm_opacity,
                xproto::AtomEnum::CARDINAL,
                &[0],
            );
        }
        let _ = self.conn.flush();
        log(&format!(
            "[gui] 已收起为 1x1 透明（任务栏保留：WM_STATE={} client_list={}）",
            self.wm_state_str(),
            self.in_client_list()
        ));
        "parked"
    }

    fn wm_state_str(&self) -> String {
        if self.wm_state_atom == 0 {
            return "?".into();
        }
        match self
            .conn
            .get_property(false, self.win, self.wm_state_atom, self.wm_state_atom, 0, 2)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(r) => match r.value32().and_then(|mut it| it.next()) {
                Some(0) => "Withdrawn".into(),
                Some(1) => "Normal".into(),
                Some(3) => "Iconic".into(),
                Some(v) => format!("{v}"),
                None => "空".into(),
            },
            None => "读不到".into(),
        }
    }

    /// 窗口是否还在 WM 的客户端列表里（在 = 任务栏/Alt-Tab 里找得到它）。
    fn in_client_list(&self) -> bool {
        if self.net_client_list == 0 {
            return false;
        }
        let Some(r) = self
            .conn
            .get_property(false, self.root, self.net_client_list, xproto::AtomEnum::WINDOW, 0, 512)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        r.value32().map(|mut it| it.any(|w| w == self.win)).unwrap_or(false)
    }

    /// 召回窗口：先 map（可能处于 unmap 状态），再用 _NET_ACTIVE_WINDOW 请求激活。
    /// 有些 WM 对已映射但被遮挡的窗口不会因为 map 而置顶，所以要两条一起发。
    pub fn activate(&mut self) {
        let _ = self.conn.map_window(self.win);
        if self.parked {
            let _ = self.conn.configure_window(
                self.win,
                &xproto::ConfigureWindowAux::new()
                    .x(60)
                    .y(60)
                    .width(u32::from(self.logic_w))
                    .height(u32::from(self.logic_h)),
            );
            if self.net_wm_opacity != 0 {
                let _ = self.conn.change_property32(
                    xproto::PropMode::REPLACE,
                    self.win,
                    self.net_wm_opacity,
                    xproto::AtomEnum::CARDINAL,
                    &[0xffff_ffff],
                );
            }
            self.parked = false;
        }
        if self.net_active_window != 0 {
            let ev = xproto::ClientMessageEvent::new(
                32,
                self.win,
                self.net_active_window,
                [1u32, CURRENT_TIME, 0, 0, 0],
            );
            let _ = self.conn.send_event(
                false,
                self.root,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            );
        }
        let _ = self.conn.set_input_focus(xproto::InputFocus::PARENT, self.win, CURRENT_TIME);
        let _ = self.conn.flush();
        self.viewable = true;
        log("[gui] 窗口已召回");
    }

    pub fn is_parked(&self) -> bool {
        self.parked
    }

    pub fn toggle(&mut self) {
        if self.viewable {
            let _ = self.iconify();
        } else {
            self.activate();
        }
    }

    /// 抓一个全局热键。`mods` 是 X 的修饰位（ControlMask=4、Mod1Mask=8…），
    /// `name` 是键名（enter/space/d 这种）。
    ///
    /// 要把 CapsLock/NumLock 的组合也一并抓掉，否则用户开着大写锁就按不出来。
    pub fn grab_hotkey(&self, mods: xproto::ModMask, name: &str) -> bool {
        let Some(ks) = resolve_keysym(name) else {
            log(&format!("[gui] 热键名不认识：{name}"));
            return false;
        };
        let Some((code, _)) = self
            .keymap
            .iter()
            .find(|(k, _, s)| *k == ks && !*s)
            .map(|(_, c, s)| (*c, *s))
        else {
            log(&format!("[gui] 键盘映射里没有 {name}"));
            return false;
        };
        let mut ok = true;
        for extra in [
            xproto::ModMask::default(),
            xproto::ModMask::LOCK,
            xproto::ModMask::M2,
            xproto::ModMask::LOCK | xproto::ModMask::M2,
        ] {
            if self
                .conn
                .grab_key(
                    false,
                    self.root,
                    mods | extra,
                    code,
                    xproto::GrabMode::ASYNC,
                    xproto::GrabMode::ASYNC,
                )
                .is_err()
            {
                ok = false;
            }
        }
        let _ = self.conn.flush();
        if ok {
            log(&format!("[gui] 已抓热键 mods={mods:?} key={name}(code={code})"));
        } else {
            log(&format!("[gui] 热键 {name} 抓取失败（多半被别的程序占了）"));
        }
        ok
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

/// 给外部（HTTP 预览）用的缩放入口。
pub fn scale_to(s: &Shot, dw: usize, dh: usize) -> Vec<u8> {
    scale(s.w, s.h, &s.data, dw, dh)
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
