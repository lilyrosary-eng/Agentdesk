# WGC 抓帧可行性调研（2026-12-02）

## 结论：**不可行，不投入工程**

针对"GPU 合成窗口在隐藏桌面上 PrintWindow 全白"的问题，调研 Windows.Graphics.Capture (WGC)
是否能抓到 `CreateDesktop` 隐藏桌面里的窗口。**结论：不能。**

## 证据链（一手，按可信度排序）

1. **微软官方 sample 仓库 issue**（WGC 维护者 robmikh 确认）：
   https://github.com/microsoft/Windows.UI.Composition-Win32-Samples/issues/133
   - 报告者：在 `CreateDesktop` + `SwitchDesktop` 的新桌面上，`CreateForWindow` 返回
     `0x80070057 (E_INVALIDARG)`；即使在新桌面起了 explorer 并切过去，仍然失败。
   - 维护者列出的硬前提：Explorer 必须在跑 / 窗口在 Alt+Tab 里可见 / 非子窗口 /
     同完整性级别。隐藏桌面窗口不满足。

2. **同构环境实测**（Win10 19045 + `CreateDesktopW` + 从不 SwitchDesktop）：
   https://github.com/trycua/cua/issues/6824
   明确写：`BitBlt(GetDC(NULL))` 黑屏、`Windows.Graphics.Capture` 不可用，
   只能回退 PrintWindow（对 GDI 应用有效，GPU/D3D 应用未测）。

3. **API 层面**：windows-rs 0.58 没有 `GraphicsCaptureItem::CreateFromWindow(hwnd)`；
   必须走 COM interop（`IGraphicsCaptureItemInterop::CreateForWindow`），
   且该方法在隐藏桌面窗口上返回 E_INVALIDARG。

## 为什么 DB 的 DWM 缩略图兜底也不够

DB 在 `2b46ddb` 实现了"目标 PrintWindow 空白 → 改抓 PiP 的 DWM 缩略图"，并在
egui/AboutMusic 上实测 **PiP 缩略图同样是白图**（`_gpu_offscreen.bmp` /
`_gpu_onscreen.bmp` 各 5,136,538 B，颜色多样性 ≤3）。原因：隐藏桌面的 GPU 窗口
根本不参与 DWM 合成，DWM 缩略图拿不到它的表面。DB 的 `blank=1` 回执是正确止损
（agent 不再对白图瞎点），但不是"能看见像素"。

## 可行的替代方案（按推荐度）

1. **按应用走 CDP**（浏览器 / Chromium / Electron / WebView2）：
   - `Page.captureScreenshot` 拿真实渲染像素，不受 PrintWindow/GDI 限制；
   - agent 反馈已证实"只能通过 WebView2 CDP 完成功能验证"；
   - Linux 侧 `src/linux/cdp.rs`（822 行）已实现完整 CDP 协议，可按需移植子集到 Windows。
   - 前置条件：WebView2 需 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=<port>`。
2. **IDD 虚拟显示器**：微软维护者亲自推荐的"RDP 类应用"正解，让任务跑在参与真实 DWM 合成的虚拟 monitor 上，WGC/DXGI 复制都能用。代价：要写/部署内核驱动，复杂度最高。
3. **进程注入 / Present hook**：游戏/独占全屏场景唯一能读后台缓冲的路，但反作弊会拦。
4. **SwitchDesktop**：已否决（闪屏抢前台 + 切换后 WGC 仍失败）。

## 决策

不实现 WGC。把工程投入放到"按应用走 CDP"和"可接受的能力边界说明"上。
