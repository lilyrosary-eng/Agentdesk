# AgentDesk vs 豆包工作「PiP 虚拟桌面」能力对标表

> 生成时间：2026-12-02 17:1x　证据来源：`agentdesk/src/*.rs`、`src/linux/*.rs`、`README.md`、`skills/agentdesk/`
> 状态定义：**有**=有完整代码路径且接线；**部分**=有代码但有明确边界；**无**=源码中无实现；**未接线**=代码存在但正常入口不可达
> 每行数字/行号绑定出处（格式 `文件:行号`），正文只引用不复述。

---

## 0. 一句话结论

AgentDesk 在**隔离、注入多样性、ctl 可观测性、跨端（Linux）**四点上已经超过或接近豆包同类产品；
差距集中在豆包作为"完整版"才有的三件：**GPU 合成窗口抓帧（WGC）、暂停/接管状态机、动作时间线留痕**。
其中第一件是 P0——它让"AI 看见像素"对 Electron/Qt/游戏断流（agent 新反馈已坐实）。

---

## 1. 能力矩阵（Windows 主路径）

| 能力维度 | 豆包（完整版） | AgentDesk 现状 | 状态 | 证据（文件:行号） |
|---|---|---|---|---|
| **隔离** ||||
| 同会话隐藏桌面 | 有（WinSta0\AgentDesk） | 有（每任务 `AgentDesk-<pid>-<id>`） | 有 | `desktop.rs:70-89` |
| 进程绑定桌面 | 有 | `lpDesktop=WinSta0\<name>` 起进程 | 有 | `desktop.rs:365-404` |
| 主桌面不抢焦点/光标 | 产品承诺 | 有 + DB 对照实验（286 个无输入窗口，位移 0 次） | 有 | `input.rs:99-141`；`协作文件夹/DB_W_20261202_164812.md` |
| 进程树回收 | 有 | Job 对象 `KILL_ON_JOB_CLOSE` + 退出 300ms 等待后强杀 | 有 | `desktop.rs:20-58,559-577` |
| 单实例误伤防护 | 未公开 | 有（启动前查同名进程 + conhost 包装防终端委派） | 有 | `desktop.rs:198-251,287-297,343-355` |
| 注册表/环境隔离 | 沙箱策略层 | 每任务独立 env/hive（hive 仅探针） | 部分 | `app_win.rs:669-692,1092-1138`；`registry.rs:63-145` |
| **感知（看）** ||||
| 窗口抓帧 | 有（helper 逐窗口） | `PrintWindow(PW_RENDERFULLCONTENT)` + 普通 PW 回退 | 有 | `capture.rs:557-604` |
| 多窗口并集合成 | 有（PiP 是应用小窗层叠） | 最多 8 窗口按 Z 序合成 | 有 | `capture.rs:457-490`；`thumb.rs:364-385` |
| DWM 缩略图省 CPU 后端 | 未知 | 有，可见时 0ms/帧；最小化自动切 PrintWindow | 有 | `thumb.rs:78-139`；`capture.rs:294-313` |
| **GPU 合成窗口抓帧（wgpu/D3D/Electron/Qt/游戏）** | 完整版有（WGC/合成层路径） | **无 WGC 实现**；但已加 `frame` 回执 `blank=1` 显式警告，agent 不再对白图瞎点（止损，不等于能看见像素） | **无（P0，已止损）** | `capture.rs:3-5,141-146`；`ctl.rs:frame blank`；agent 新反馈 egui 客户区纯白 |
| UIA/A11y 语义树 | 有（能用代码就不用点鼠标） | 有：`ulist/uinfo/uclick/uclickname/uread/ureadname/utype`；DB 实测计算器/记事本/画图/WinRAR/Electron 全通 | 有（无自动化测试） | `uia.rs:185-360`；`ctl.rs:179-288,1251-1284`；`协作文件夹/DB_W_20261202_172140.md` |
| UIA Pattern 覆盖 | 未知 | 仅 Invoke/LegacyIAccessible/Value 三种 | 部分 | `uia.rs:29-35` |
| 控件文本读 | 有 | WM_GETTEXT 只认 Edit/RICHEDIT；UIA `uread/ureadname` 补上语义读（DB 实测 gopeed Electron 正文可读） | 部分 | `ctl.rs:1121-1149,253-288` |
| 剪贴板桥 | 有 | **无**（Windows 无 OpenClipboard 相关代码） | 无 | 全库检索无命中 |
| **注入（做）** ||||
| 鼠标点击/移动 | 有 | SendInput→PostMessage 降级 + 最内层窗口命中 | 有 | `input.rs:217-243,504-576` |
| ctl 滚轮 / 右键命令 | 有 | 无（只能 PiP 鼠标事件触发） | 部分 | `ctl.rs:169-575` 无 wheel；`app_win.rs:1901-1933` |
| 键盘三路 | 有 | WM_CHAR / KEYDOWN / WriteConsoleInput 按目标分流 | 有 | `input.rs:414-484`；`conin.rs:117-218` |
| UIA Invoke / SetValue | 有 | 有（见感知 UIA 行） | 有 | `uia.rs:219-360` |
| 焦点控制 | 有（接管时 SetFocus） | `Action::Focus` 被提前短路，native 分支不可达；`uia::focus_at` 未接线 | 未接线 | `input.rs:165-170,266-309`；`uia.rs:317-321` |
| **交互** ||||
| PiP 小窗实时显示 | 有 | 有，默认最小化不抢前台 | 有 | `app_win.rs:432-478,577-609` |
| **暂停/接管状态机** | 有（产品核心：暂停、随时接管） | **无** pause/takeover 命令与状态字段 | 无 | `ctl.rs:169-575` 无相关命令；`app_win.rs:761-792` |
| 任务栏/多任务切换 | 单任务为主 | 每窗口按钮 + F1–F6 切任务 + 标签栏 | 有（甚至更丰富） | `taskbar.rs:16-120`；`app_win.rs:1934-1984` |
| show 的 Z 序策略 | PiP 浮层 | 插到前台窗口下方（不置顶）；`show off` 屏外仍被合成 | 有 | `ctl.rs:506-551,598-748` |
| 启动中/慢启动窗口识别 | 未知 | **缺陷**：首帧前 `hwnd=0x0 alive=0`，`win` 却能列出窗口 → agent 误判已死重启 | 部分（P1） | `ctl.rs:1097-1101`（alive 即时 IsWindow 依赖 s.hwnd）；`capture.rs:358-376` |
| **可观测** ||||
| 帧新鲜度 stale/age_ms/alive | 未知 | 有（Windows 侧，即时 IsWindow 兜底） | 有 | `ctl.rs:374-459,1097-1101` |
| 缩略图后端帧元数据 | 未知 | 缺（缩略图分支不写 seq/frame_ms/alive，靠 force_pw 补偿） | 部分 | `capture.rs:429-447` |
| **动作时间线（每步截图+action+结果）** | 有（操作有留痕） | Windows 只有单行命令日志；Linux 有文本 trace/replay 但无截图绑定 | 部分（缺） | `ctl.rs:143`；`linux/ctl.rs:245-253,922-958` |
| 危险动作策略 | 有（授权模式：询问/确认/允许） | Windows 无；Linux 有 off/warn/block/readonly | 部分（跨平台不一致） | `linux/ctl.rs:1147-1231` |
| 锁屏后继续工作 | 有（不切桌面故锁屏可跑） | 注释宣称有，**无 WTS 代码/测试** | 未验证 | `app_win.rs:1-2`；`README.md:5`；全库无 WTS 注册 |

## 2. Linux 侧（独立 Xvfb / headless，与豆包不同路线）

| 能力 | 状态 | 证据 |
|---|---|---|
| 每任务独立 Xvfb + 父死子亡 | 有 | `linux/xvfb.rs:138-183,23-60` |
| headless 纯 CDP（默认，无 Xvfb） | 有 | `linux/mod.rs:811-851`；`README.md:30` |
| Chromium CDP / Firefox WebDriver BiDi | 有 | `linux/cdp.rs`、`linux/bidi.rs` |
| 浏览器语义树 snapshot `@eN` / AX | 有（领先） | `linux/cdp.rs:587-699,344` |
| AT-SPI 非浏览器语义（默认关闭） | 有 | `linux/a11y.rs:378-486` |
| Linux `read` 控件文本 | 无（只回标题） | `linux/ctl.rs:1439-1457` |
| Linux 帧新鲜度/超时 | 无 | `linux/ctl.rs:1492-1511` |
| Linux 剪贴板桥 | 无 | `linux/x11.rs:331,367-369` 注释 |

## 3. 最影响对标的 5 个缺口（按优先级）

1. **GPU 合成窗口抓帧（P0）**：`capture.rs:3-5` 只有注释、无 WGC；egui/wgpu/D3D/Electron/Qt 客户区全白，`read` 对 egui 也只能回标题——两条感知通道同时断。这是"完整版 vs 阉割版"最本质的差距。
2. **暂停/接管状态机**：豆包的核心交互是"随时暂停/接管/留痕"，我们没有状态字段和命令。
3. **慢启动窗口存活识别（P1）**：AboutMusic 首帧等 45s 期间报 `alive=0`，但 `win` 已能列出窗口——应允许 `win` 列表作为"进程起来了但窗口未就绪"的独立状态，而不是"已死"。
4. **动作时间线留痕**：Windows 侧缺每步截图+action+结果，无法逐步回放。
5. **焦点控制 + 剪贴板桥**：`Action::Focus` 死分支、UIA focus 未接线、Windows 无剪贴板代码。

## 4. 文档现状（解释"为什么难以了解项目"）

- `README.md` 共 **1618 行**，其中约 **950 行（58.7%）** 是开发日志/踩坑/事故复盘；第 13 章单章 414 行。
- 74 个标题编号混乱：两个 `9.1`、`11.6` 排在 `11.59` 后、`13` 章内嵌 `9.2`；无目录。
- 第 1140 行孤立代码围栏，导致 §11.3–§13.20 在标准 Markdown 渲染中变成代码文本。
- 仓库内**无** CHANGELOG / ADR / 独立测试报告；真正进度在 `协作文件夹/`（仓库外）和 git message。
- `skills/agentdesk/SKILL.md`（107 行）**只覆盖 Linux**，Windows agent 照它发 `snapshot` 会 `err 未知命令`；`references/ctl_schema.json` 是 Markdown 冒充 JSON；README 说 UIA"下一阶段"但代码已实现 7 条命令；README §0 说 ctl 0 基、MCP `use` 工具说 1 基（Windows/Linux 确实不同，文档没点破）。
- **5 分钟读懂项目的最短路径**：README 1–13 → 214–252 → 243–252 → 683–714 → 656–676 + 1180–1193 + 1568–1604；跳过所有第 12/13 章。
- **建议**：把第 4/5.5–5.7.1/6.5–6.9.7/9.1 验收/10.3/11.59/11.4/12/13 章搬到 `CHANGELOG.md`（≈950 行），README 压到 300–400 行；补一张平台×目标的 capability matrix（本文件可充当），并同步修订 SKILL.md 与 schema。

## 5. 与已有调研报告的关系

`豆包虚拟桌面调研与复刻方案.md`（2026-11-30）的**机制判断仍有效**（§2），但路线图过期：
M1–M3 已完成；M4（Backend 抽象）报告自己也说"别过早抽象"，且 Linux 已是独立编译路径而非同一抽象；
§7.1 的 D3D11 纹理直出当前未实现（`D3D/DirectComposition` grep 无命中），应先确认 60fps 是否真需求再上。
报告完全没预判到**注入侧兼容性崩塌**（Afx/UWP 对 PostMessage 无反应），那是 DB 现在补 UIA 的原因——
说明报告作为"升级路线图"不够，作为"机制科普+坑位清单"仍值钱。
