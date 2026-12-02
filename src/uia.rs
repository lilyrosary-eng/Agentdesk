//! UIAutomation 通道：给"不认窗口消息"的程序（UWP / XAML / MFC 自绘）提供第二条操作路径。
//!
//! 背景（用户一手反馈，2026-12-02）："几乎只有系统自带的软件能在我们这里使用。"
//! 实测：
//!   - 新版画图（窗口类 `Afx:...`）：`PostMessage` 的 WM_LBUTTONDOWN 与完整 down+move+up
//!     拖拽序列**完全不响应**，点击前后帧 diff = 0；
//!   - 计算器（UWP，`ApplicationFrameWindow` + `Static`）：点击只落在 XAML 岛外层的 Static 上；
//!   - 记事本 / 自家 editwin：正常。
//!
//! 根因是隐藏桌面不是输入桌面，`SendInput` 恒 err=5；能通用绕开的只剩 UIA。
//!
//! 本模块只做四件事：
//!   1. `info_at(x,y)`  —— 取该点元素的名称/控件类型/类名/是否可用（诊断 + 给 agent 看）
//!   2. `click_at(x,y)` —— 依次尝试 InvokePattern → LegacyIAccessible.DoDefaultAction
//!   3. `focus_at(x,y)` —— SetFocus（很多自绘控件靠这个把输入焦点挪过去）
//!   4. `read_at(x,y)` / `set_value_at(x,y,text)` —— ValuePattern 读写
//!
//! 线程模型：COM 按 MTA 初始化，每个线程各自 `ensure_com()`。
//! 所有 UIA 调用都可能跨进程阻塞，调用方自己控制超时（本模块内部不 sleep）。

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{Interface, Result as WResult, BSTR};
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCondition, IUIAutomationElement,
    IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern, IUIAutomationValuePattern,
    TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_InvokePatternId,
    UIA_LegacyIAccessiblePatternId, UIA_NamePropertyId, UIA_ValuePatternId,
    UIA_ValueValuePropertyId, UIA_PROPERTY_ID,
};

thread_local! {
    /// 每个线程一个 IUIAutomation（COM 对象不能跨 apartment 随意共享）
    static AUTOMATION: std::cell::RefCell<Option<IUIAutomation>> = const { std::cell::RefCell::new(None) };
    static COM_OK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static FIRST_CALL_LOGGED: AtomicBool = AtomicBool::new(false);

fn ensure_com() -> bool {
    COM_OK.with(|ok| {
        if ok.get() {
            return true;
        }
        unsafe {
            // RPC_E_CHANGED_MODE(0x80010106) 表示该线程已按别的模式初始化过 —— 那也算成功，
            // 直接用已有的 apartment。
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() {
                let code = hr.0 as u32;
                if code != 0x8001_0106 {
                    crate::util::log(&format!(
                        "[uia] CoInitializeEx 失败 hr=0x{code:08x}（UIA 通道不可用）"
                    ));
                    return false;
                }
            }
        }
        ok.set(true);
        true
    })
}

fn automation() -> Option<IUIAutomation> {
    if !ensure_com() {
        return None;
    }
    AUTOMATION.with(|cell| {
        if let Some(a) = cell.borrow().as_ref() {
            return Some(a.clone());
        }
        let created: WResult<IUIAutomation> =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) };
        match created {
            Ok(a) => {
                *cell.borrow_mut() = Some(a.clone());
                if !FIRST_CALL_LOGGED.swap(true, Ordering::Relaxed) {
                    crate::util::log("[uia] IUIAutomation 已创建");
                }
                Some(a)
            }
            Err(e) => {
                crate::util::log(&format!("[uia] CoCreateInstance(CUIAutomation) 失败 {e}"));
                None
            }
        }
    })
}

fn element_at(x: i32, y: i32) -> Option<IUIAutomationElement> {
    let a = automation()?;
    unsafe {
        if let Ok(e) = a.ElementFromPoint(POINT { x, y }) {
            return Some(e);
        }
    }
    // ElementFromPoint 依赖"输入桌面"，我们的窗口在隐藏桌面上，通常直接拿不到。
    // 这时退回 handle 路径（见 element_at_hwnd）。
    None
}

/// 按窗口句柄 + 屏幕坐标找元素：`ElementFromHandle` 只认句柄，跨桌面可用；
/// 然后遍历后代，取"包含该点且面积最小"的那个（= 最内层控件）。
///
/// 为什么需要这条：`ElementFromPoint` 是基于输入桌面的全局命中，隐藏桌面上的窗口
/// 它在系统层面就"看不见"——实测计算器上 42 个网格点全部返回空。
fn element_at_hwnd(hwnd: isize, x: i32, y: i32) -> Option<IUIAutomationElement> {
    let a = automation()?;
    unsafe {
        let root = match a.ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _)) {
            Ok(r) => r,
            Err(e) => {
                crate::util::log(&format!("[uia] ElementFromHandle(0x{hwnd:x}) 失败 {e}"));
                return None;
            }
        };
        let cond: IUIAutomationCondition = a.CreateTrueCondition().ok()?;
        let arr = root.FindAll(TreeScope_Descendants, &cond).ok()?;
        let n = arr.Length().ok()?;
        let mut best: Option<(i32, IUIAutomationElement)> = None;
        let mut sampled = 0;
        for i in 0..n {
            let Ok(e) = arr.GetElement(i) else { continue };
            let Ok(r) = e.CurrentBoundingRectangle() else { continue };
            if sampled < 5 {
                sampled += 1;
                crate::util::log(&format!(
                    "[uia] 元素#{i} rect=({},{})-({},{}) name='{}'",
                    r.left,
                    r.top,
                    r.right,
                    r.bottom,
                    prop_string(&e, UIA_NamePropertyId)
                ));
            }
            if x >= r.left && x < r.right && y >= r.top && y < r.bottom {
                let area = (r.right - r.left).saturating_mul(r.bottom - r.top);
                if best.as_ref().map_or(true, |(ba, _)| area < *ba) {
                    best = Some((area, e));
                }
            }
        }
        crate::util::log(&format!(
            "[uia] ElementFromHandle(0x{hwnd:x}) 子树 {n} 个元素，查点 ({x},{y}) → {}",
            if best.is_some() { "命中" } else { "未命中" }
        ));
        best.map(|(_, e)| e)
    }
}

/// 统一的"取该点元素"。
///
/// **顺序很重要**：有句柄时必须以句柄路径为准。
/// `ElementFromPoint` 查的是**输入桌面**（主桌面）的全局命中 —— 在隐藏桌面的任务里调用它，
/// 拿回来的是主桌面上同坐标的无关窗口（实测：查计算器的点，返回了豆包窗口的
/// `Chrome_RenderWidgetHostHWND`，name='那得先确认这是个真需求'）。
/// 这就是"跨桌面同名 API 会骗人"的又一例，和 `WindowFromPoint` 的坑一模一样。
fn resolve_element(hwnd: isize, x: i32, y: i32) -> Option<IUIAutomationElement> {
    if hwnd != 0 {
        if let Some(e) = element_at_hwnd(hwnd, x, y) {
            return Some(e);
        }
    }
    element_at(x, y)
}

fn prop_string(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> String {
    unsafe {
        match e.GetCurrentPropertyValue(id) {
            Ok(v) => v.to_string(),
            Err(_) => String::new(),
        }
    }
}

/// 取整数属性（控件类型走这里：`type=50000` 是 Button）。拿不到返回 0。
///
/// 走 `to_string()` 再解析，而不是去摸 VARIANT 的联合体字段——`ulist` 已经证明
/// 这条路径能把 50000/50020 稳定打印出来，没必要为了省一次解析去碰裸 union。
fn prop_i32(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> i32 {
    prop_string(e, id).trim().parse::<i32>().unwrap_or(0)
}

/// 列出目标窗口里所有"有名字"的元素：`序号 | 名称 | 控件类型 | 屏幕矩形`。
///
/// 这是 agent"看懂界面"的基础能力：有了名字和矩形，就能按语义点击（点"七"而不是猜坐标），
/// 也能在点不动时判断到底是"没有这个控件"还是"有控件但注入不进去"。
pub fn list(hwnd: isize, limit: usize) -> Vec<String> {
    let Some(a) = automation() else { return Vec::new() };
    unsafe {
        let Ok(root) = a.ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _)) else {
            return Vec::new();
        };
        let Ok(cond) = a.CreateTrueCondition() else { return Vec::new() };
        let Ok(arr) = root.FindAll(TreeScope_Descendants, &cond) else { return Vec::new() };
        let n = arr.Length().unwrap_or(0) as usize;
        let mut out = Vec::new();
        for i in 0..n {
            if out.len() >= limit {
                break;
            }
            let Ok(e) = arr.GetElement(i as i32) else { continue };
            let name = prop_string(&e, UIA_NamePropertyId);
            if name.is_empty() {
                continue;
            }
            let Ok(r) = e.CurrentBoundingRectangle() else { continue };
            let ctype = prop_string(&e, UIA_ControlTypePropertyId);
            out.push(format!(
                "{i} | {name} | type={ctype} | ({},{})-({},{})",
                r.left, r.top, r.right, r.bottom
            ));
        }
        out
    }
}

/// 按**名字**点：找 name 完全相等（退化为包含）且可 Invoke 的元素，直接 Invoke。
///
/// 这是给 agent 的语义入口——比猜坐标稳得多，也绕开了"点在哪"的所有几何问题。
/// 实测计算器：`click_by_name("7")` 能直接按到按钮（按钮 type=50000 Button）。
pub fn click_by_name(hwnd: isize, want: &str) -> Option<(String, &'static str)> {
    let (elem, name) = find_by_name(hwnd, want)?;
    unsafe {
        if let Ok(p) = elem.GetCurrentPattern(UIA_InvokePatternId) {
            if let Ok(inv) = p.cast::<IUIAutomationInvokePattern>() {
                if inv.Invoke().is_ok() {
                    return Some((name, "InvokePattern"));
                }
            }
        }
        if let Ok(p) = elem.GetCurrentPattern(UIA_LegacyIAccessiblePatternId) {
            if let Ok(leg) = p.cast::<IUIAutomationLegacyIAccessiblePattern>() {
                if leg.DoDefaultAction().is_ok() {
                    return Some((name, "LegacyIAccessible.DoDefaultAction"));
                }
            }
        }
    }
    None
}

/// 找元素：先精确匹配名字，再退化为包含匹配（取第一个命中的）。
fn find_by_name(hwnd: isize, want: &str) -> Option<(IUIAutomationElement, String)> {
    let a = automation()?;
    unsafe {
        let root = a.ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _)).ok()?;
        let cond: IUIAutomationCondition = a.CreateTrueCondition().ok()?;
        let arr = root.FindAll(TreeScope_Descendants, &cond).ok()?;
        let n = arr.Length().ok()?;
        let mut fuzzy: Option<(IUIAutomationElement, String)> = None;
        for i in 0..n {
            let Ok(e) = arr.GetElement(i) else { continue };
            let name = prop_string(&e, UIA_NamePropertyId);
            if name.is_empty() {
                continue;
            }
            if name == want {
                return Some((e, name));
            }
            if fuzzy.is_none() && name.contains(want) {
                fuzzy = Some((e, name));
            }
        }
        fuzzy
    }
}

/// 按名字读值（输入框/文本控件）：找 name 匹配的元素，取它的 Value。
pub fn read_by_name(hwnd: isize, want: &str) -> Option<String> {
    let (e, _) = find_by_name(hwnd, want)?;
    unsafe {
        if let Ok(p) = e.GetCurrentPattern(UIA_ValuePatternId) {
            if let Ok(vp) = p.cast::<IUIAutomationValuePattern>() {
                if let Ok(v) = vp.CurrentValue() {
                    return Some(v.to_string());
                }
            }
        }
    }
    let v = prop_string(&e, UIA_ValueValuePropertyId);
    if v.is_empty() { None } else { Some(v) }
}

/// 该点元素的摘要：`名称 | 控件类型 | 类名 | 是否可用`
pub fn info_at(hwnd: isize, x: i32, y: i32) -> Option<String> {
    let e = resolve_element(hwnd, x, y)?;
    let name = prop_string(&e, UIA_NamePropertyId);
    let ctype = prop_string(&e, UIA_ControlTypePropertyId);
    let cls = unsafe { e.CurrentClassName().map(|s| s.to_string()).unwrap_or_default() };
    let enabled = unsafe { e.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(false) };
    Some(format!(
        "name='{}' type={} class='{}' enabled={}",
        name, ctype, cls, enabled
    ))
}

/// 点该位置：Invoke → LegacyIAccessible 默认动作。返回用了哪条路（None = 两条都不支持）。
pub fn click_at(hwnd: isize, x: i32, y: i32) -> Option<&'static str> {
    let e = resolve_element(hwnd, x, y)?;
    unsafe {
        if let Ok(p) = e.GetCurrentPattern(UIA_InvokePatternId) {
            if let Ok(inv) = p.cast::<IUIAutomationInvokePattern>() {
                if inv.Invoke().is_ok() {
                    return Some("InvokePattern");
                }
            }
        }
        if let Ok(p) = e.GetCurrentPattern(UIA_LegacyIAccessiblePatternId) {
            if let Ok(leg) = p.cast::<IUIAutomationLegacyIAccessiblePattern>() {
                // Legacy 的 DoDefaultAction 在**容器**上也返回 S_OK，但什么都不会发生——
                // 实测画图的白画布（Pane/Custom 类）就属于这种，会让我们误报"点成功"。
                // 所以只在元素确实是可交互控件（按钮/列表项/菜单项/复选框…）时才认它。
                let ct = prop_i32(&e, UIA_ControlTypePropertyId);
                if is_interactive(ct) && leg.DoDefaultAction().is_ok() {
                    return Some("LegacyIAccessible.DoDefaultAction");
                }
            }
        }
    }
    None
}

/// 可交互控件类型白名单（UIA_*ControlTypeId）。容器/文档/面板/自绘区一律不在内。
fn is_interactive(ct: i32) -> bool {
    matches!(
        ct,
        50000 // Button
            | 50002 // CheckBox
            | 50003 // ComboBox
            | 50005 // Hyperlink
            | 50007 // ListItem
            | 50011 // MenuItem
            | 50013 // RadioButton
            | 50015 // Slider
            | 50016 // Spinner
            | 50019 // TabItem
            | 50024 // TreeItem
            | 50029 // DataItem
            | 50031 // SplitButton
    )
}

/// 把输入焦点设到该元素（自绘控件常用）。
pub fn focus_at(hwnd: isize, x: i32, y: i32) -> bool {
    let Some(e) = resolve_element(hwnd, x, y) else { return false };
    unsafe { e.SetFocus().is_ok() }
}

/// 读该位置的文本（ValuePattern 的 Value，退化为 Name）。
pub fn read_at(hwnd: isize, x: i32, y: i32) -> Option<String> {
    let e = resolve_element(hwnd, x, y)?;
    unsafe {
        if let Ok(p) = e.GetCurrentPattern(UIA_ValuePatternId) {
            if let Ok(vp) = p.cast::<IUIAutomationValuePattern>() {
                if let Ok(v) = vp.CurrentValue() {
                    let s = v.to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
    }
    let v = prop_string(&e, UIA_ValueValuePropertyId);
    if !v.is_empty() {
        return Some(v);
    }
    let n = prop_string(&e, UIA_NamePropertyId);
    if n.is_empty() { None } else { Some(n) }
}

/// 往该位置的输入框写值（ValuePattern.SetValue）。返回是否成功。
pub fn set_value_at(hwnd: isize, x: i32, y: i32, text: &str) -> bool {
    let Some(e) = resolve_element(hwnd, x, y) else { return false };
    unsafe {
        if let Ok(p) = e.GetCurrentPattern(UIA_ValuePatternId) {
            if let Ok(vp) = p.cast::<IUIAutomationValuePattern>() {
                let b = BSTR::from(text);
                if vp.SetValue(&b).is_ok() {
                    return true;
                }
            }
        }
    }
    false
}

