# AgentDesk — 「独立桌面 Agent」Rust 原型（Windows + Linux 双端，多任务）

每个 Agent 任务一块**永远不成为输入桌面**的隐藏桌面，程序在里面真跑；用户在主桌面上用一个 PiP 小窗
切标签页看它、点它、打字给它。Agent 的光标、焦点、前台窗口都活在那块桌面里，**不抢用户键鼠**，
任务切走/锁屏也不被打断。

已端到端跑通（release 构建，`--selftest` 可复现）：

- 每任务独立桌面 + 独立目标进程 + 独立注入线程 + 独立抓帧线程；
- 抓帧 → 缩到 1280 宽的共享帧缓冲 → PiP 渲染（含标签栏与虚拟光标）；
- 键盘投递定向到焦点控件、鼠标投递定向到命中的最内层窗口；
- 多任务互不串台（自检回读每个任务自己的文本验证）。

### 5 分钟了解项目（先读这里）

> 本 README 同时是产品文档和开发日志（约 950 行踩坑/复盘散在各章节，第 13 章尤其集中）。
> 新 agent / 新用户按下面顺序读，其余章节按需查：

1. 本节（定位）+ [能力对标表 `docs/CAPABILITIES.md`](docs/CAPABILITIES.md) — 能做什么 / 和豆包差在哪（带代码行号）。
2. §2 架构（214 行起）+ §3 三条注入路径（243 行起）— 心智模型与能力边界的钥匙。
3. **平台分流**：Windows 走 §9 ctl（683 行起）；Linux/浏览器走 §11（848 行起）。
   `skills/agentdesk/SKILL.md` **只覆盖 Linux**，Windows 别照它发 `snapshot`。
4. 边界三处一起读：§7（656）、§11.5（1180）、§13.19（1568）。
5. 想看"为什么这么改"：第 13 章是开发日志，按编号顺序读即可；提交历史与协作消息是更细的进度记录。

## 0. 快速开始（浏览器 / 无 Xvfb / 事故记录）

### 一键切换浏览器（推荐入口）

不用记路径、协议参数、wrapper 陷阱——脚本全包：

```bash
./agentdesk browser list                 # 看本机有哪些浏览器、什么内核
./agentdesk browser use firefox          # 选 Firefox（或 edge / chrome / 360se…）
./agentdesk browser start https://x.com  # 一键启动：协议/headless 自动
./agentdesk browser doctor               # 冒烟自检：起→snapshot→click→关
./agentdesk browser current              # 当前选了谁
```

自动化的三件事：
1. **内核**：Gecko 自动走 WebDriver BiDi，Chromium 自动走 CDP，无需 `--engine`
2. **headless**：默认 `--headless`，不碰用户桌面、不依赖 Xvfb（`AGENTDESK_HEADLESS=0` 可关）
3. **wrapper**：检测到 `~/bin/firefox` 这类强制 `-profile` 的 wrapper 时，自动用真实二进制绕过

`list` 会标出每个候选的内核和 wrapper 状态；`doctor` 两端都实测通过。

**纯 Rust 实现**：发现/内核判定/wrapper 解析/启动/冒烟都在 `src/linux/browser.rs`，
与核心共用一份候选表（`mod.rs` 的 `spawn_browser` 复用 `browser::discover()`）。
Python 只保留既有控制端 `tools/agentdesk.py`。

### 无 Xvfb：--headless 纯 CDP 模式

不需要装 Xvfb。前提：机器上有 Chromium 系浏览器（edge/chrome/chromium）和 Python 3。

```bash
./agentdesk --session web --headless --browser https://example.com --no-gui
```

`--headless` 跳过 Xvfb/X11，浏览器用 `--headless=new` 起，所有页面操作走 CDP：

| 能用 | 不能用（明确报错，不崩溃） |
|---|---|
| `snapshot` `click @eN` `type @eN` `goto` `url` `net` `har` `trace` `fctx` `policy` `allow` `vclick` | `state` `read` `key` `vshot` `frame` `pin`（依赖 X11 桌面） |

`--headless` 必须配 `--browser`；没有 X 桌面时窗口程序（xterm 等）起不来。

### 内核级探测（不是名字白名单）

浏览器发现走**行为判据**：把 `--remote-debugging-port=0 --user-data-dir=...` 传给候选，
**写出 DevToolsActivePort 才算 Chromium 内核通过**。实测把 edge 软链成 `360se` 后照样通过，
说明 360/搜狗/QQ/傲游这类 Chromium 系套壳都能用，不需要逐个加名字。

三层机制：

1. **正向**：候选名覆盖主流 + 国产 Chromium 系；显式 `AGENTDESK_BROWSER=/path/to/browser` 优先。
2. **反向**：识别到 Gecko/WebKit（firefox / librewolf / waterfox / safari）时**立即判死**——
   它们不写 DevToolsActivePort，CDP 接不上；日志直说"协议不兼容"并给可操作建议，
   不白等 12 秒，也不静默失败。
3. **兜底**：全部失败时列出每个候选的失败原因，并提示显式指定 Chromium 系浏览器。
   用户显式指定的路径失败时**硬失败不降级**——避免"指定的没起来、偷偷用了别的"这种误导。

### Firefox：--engine bidi（WebDriver BiDi）

Firefox 的 `--remote-debugging-port` 是 **WebDriver BiDi**，不是 CDP——同端口、不同协议。
本版有独立客户端 `src/linux/bidi.rs`，复用同一个 JS_BOOT，输出格式与 CDP 一致：

```bash
AGENTDESK_BROWSER=/home/rosary/firefox/firefox \
  ./agentdesk --session ff --engine bidi --browser https://example.com --no-gui
```

已验证对齐：`snapshot` / `click @eN` / `type @eN` / `url` / `goto` / `net` / `har` /
`netclear` / `fctx` / `trace` / `tabs` / `policy` / `help`。
X11 专属命令（`state` / `read` / `key` / `vshot` / `frame` / `pin`）仍明确拒绝。

**两个坑**：① `~/bin/firefox` 这类 wrapper 会强制加 `-profile` 抢占你的 profile，
必须用真实二进制路径；② BiDi 只允许一个活动 session，客户端必须复用，不能每次 new。


探针已验证（无 DISPLAY）：snapshot 拿到 3 个 @eN，`type @e1 你好` 成功，`click @e2`
让 title→SAFE，`har` 正常落盘，`Page.captureScreenshot` 拿到 5757 字节 PNG。

### 两次误杀用户应用的事故（都已修）

**Windows**：拿 `notepad.exe` 当测试靶子 → Win11 记事本单实例，启动被重定向到用户已有窗口，
注入打进去、退出 `TerminateProcess` 连用户窗口一起杀。修法：`desktop::launch` 启动前枚举同名进程，
只拦不在我们 Job 里的（`IsProcessInJob`）；默认靶子换 `mspaint`；DB 后续做了自带靶标 `editwin`。

**Linux**：`tools/selftest.sh` / `tools/stress.sh` 里有 `pkill -x msedge`，不认实例不认 profile，
把用户主桌面的 Edge 一起收掉。修法：删掉所有 `pkill -x`；残留检查按 `/proc/<pid>/cmdline`
的 `agentdesk_browser_` profile 标记精确识别；`cleanup` 后等 1.5s 让 SIGTERM 收尾走完。

** Neu 教训**：隔离 display/profile 不是万能的——"按进程名全局杀"和"单实例重定向"都绕过隔离层。
判断"会不会误伤用户"要追到每一条清理路径，不能只看架构图。

### Skill / MCP 接入（别人拉取即用）

Release 里的 `agentdesk-skill.zip` 就是一份可直接放进 `~/.workbuddy/skills/` 的 skill：

```bash
unzip agentdesk-skill.zip -d ~/.workbuddy/skills/     # 得到 skills/agentdesk/
```

它自带两种接入：

- **MCP**：在客户端配置 `mcpServers.agentdesk.command = python3`、
  `args = ["/绝对路径/agentdesk/scripts/agentdesk_mcp.py"]`，零第三方依赖，
  暴露 28 个 tools（snapshot/click/type/net/har/vshot/fctx/policy…）。
- **Python 客户端**：`from agentdesk import Desk`，`with Desk() as d: d.batch([...])`。

两者都自动读 `/tmp/agentdesk/current.json` 找实例；启动实例见 `skills/agentdesk/SKILL.md`。

## 0a. Linux 发布包与压力测试

```bash
tools/pack-linux.sh                       # 产出 ../agentdesk-linux-<日期>.tar.gz
AGENTDESK_XVFB=$(command -v Xvfb) tools/stress.sh
```

`stress.sh` 实测五项：① 三个后台实例不动主桌面的活跃窗口/窗口列表；
② 三实例端口/会话/目录互不重叠；③ 单实例三任务各写专属标记文件，证明输入不串台；
④ 32 并发连接 × 20 条命令 = 640 条全成功；⑤ 进程回收干净。
注意 `MAX_CONN=32`，超限时回明确 err 而不是静默断连。

## 1. 运行

```powershell
cargo build --release --manifest-path "D:\新建文件夹 (9)\agentdesk\Cargo.toml"
.\target\release\agentdesk.exe                          # 1 个任务，目标默认 notepad
.\target\release\agentdesk.exe --tasks 3                # 起 3 块独立桌面
.\target\release\agentdesk.exe --launch calc.exe        # 换目标程序
.\target\release\agentdesk.exe --tasks 2 --selftest     # 自检：逐任务打字 + 点击，再核对不串台
.\target\release\agentdesk.exe --tasks 3 --envtest      # 自检：每任务环境变量独立、系统目录共享
.\target\release\agentdesk.exe --selftest --extra-win mspaint.exe   # 同一桌面再开一个窗口，测窗口切换
.\target\release\agentdesk.exe --launch mspaint.exe --spawn mspaint.exe --spawn mspaint.exe  # 一块桌面 3 个进程（notepad 是单实例，会被保护拦下）
.\target\release\agentdesk.exe --tasks 2 --thumb --ctltest          # 自检：控制接口全链路（tabs/use/type/read/click/key）
.\target\release\agentdesk.exe --tasks 2 --cursortest               # 自检：光标跟随延迟（含覆盖层窗口是否真挪）
.\target\release\agentdesk.exe --geomtest --focustest               # 自检：映射↔绘制同源 / 全程不抢前台
.\target\release\agentdesk.exe --pw                                # 强制回到 PrintWindow 后端（默认已是 DWM 缩略图）
```

### 1.1 后台启动：不在屏幕上、不抢前台、不挡视线

默认启动状态是**真正最小化**（任务栏有条目，屏幕上零占位），不是"沉到 Z 序底部的可见窗口"
—— 那种窗口在桌面上一直露着，用户最小化全部窗口时还会冒出来，"看不见"是假的。

```powershell
# 推荐启动方式
Start-Process .\target\release\agentdesk.exe -ArgumentList '--tasks','1','--launch','notepad.exe' -WindowStyle Hidden
```

实现要点（踩过的坑，别再改回去）：

1. Windows 对进程**第一次** `ShowWindow` 会忽略参数、改用 STARTUPINFO 的显示方式 ——
   带 `-WindowStyle Hidden` 拉起时那个值是"隐藏/最小化"，所以显示状态一开始就是错的。
   修法：`ShowWindow(SW_HIDE)` 吃掉第一次，再 `ShowWindow(SW_SHOWMINNOACTIVE)` 真正生效。
2. `SW_SHOWNOACTIVATE` 只保证"不激活"，Z 序仍在顶部 —— 视觉上就是弹到用户面前挡着，
   这不是后台。`SetWindowPos(HWND_BOTTOM)` 也只是"被别的窗口盖住"，窗口依然可见。
3. 最小化不影响任何功能：抓帧走 PrintWindow 合成 / `frame`，注入走 `PostMessage` 到目标窗口。
4. **测试与自动化脚本里不许出现 `SW_RESTORE` / `SW_SHOW` / `SetForegroundWindow`** —— 那就是抢前台。
   唯一允许的抬窗入口是用户显式的 `ctl show` 和调试用的 `--front`。

诊断开关：窗口状态变化打 `[probe]` 日志（`WM_ACTIVATE`/`WM_SHOWWINDOW`/`WM_WINDOWPOSCHANGED`/
`WM_SIZE=SIZE_MINIMIZED`/`SC_MINIMIZE`），用来判断"是我抢的还是用户点的"。

### 1.2 按需抓帧：挂着的时候几乎不耗 CPU

抓帧成本几乎全在 `PrintWindow + GetDIBits`，所以"一直按 idle 帧率硬抓"是浪费：
窗口最小化、没人操作、也没有人要帧时，抓帧线程**整体休眠**，只有 50ms 粒度的轻量检查。

```
只在三种情况抓：① 有人操作（输入后 1.5s 内）② 窗口可见（用户在看）③ 外部显式要帧（ctl frame / 自截图）
```

实测（单任务、窗口最小化、24 逻辑核）：

| 场景 | CPU（单核占比） | 说明 |
|---|---|---|
| 旧版持续抓帧 | 24.0% | 单核吃掉四分之一，挂机也一直烧 |
| 现在静置 | **0.6%** | 10 秒只花 0.06s CPU |
| 现在要一帧 | 310ms/次 | `ctl frame` 唤醒抓帧后返回新帧（不会拿到旧帧冒充） |

内存口径：工作集 27 MB / 私有 15 MB / 句柄 202（单任务、1920 宽合成、含一个记事本子进程之外的自身开销）。

控制参数：`AGENTDESK_FRAME_MS`（忙帧率，默认 50）、`AGENTDESK_IDLE_MS`（可见但静止，默认 400）、
`AGENTDESK_OFF_MS`（最小化休眠时长，默认 1500，按 50ms 粒度切分以便随时唤醒）。

> 注意：休眠是"没人看就不抓"，所以 `state` 里的 `帧=` 在最小化静置时**不会增长**，这是设计而非故障。
> 验收脚本据此判定：静置帧号不动 + `frame` 请求能在 1.5s 内拿到新帧。



界面：顶部标签栏点击切任务（或 `F1`–`F6`）、`+` 新建任务（或 `Ctrl+F1`）、`F7` 在**同一任务内轮换窗口**
（一个应用常开好几个窗口，不能只认最上层）、`F8` 重新聚焦目标、`F9` 存一帧、`Alt+F4` 退出。
日志与落帧在 `%TEMP%\agentdesk\`：`agentdesk.log`、`frame_selftest.bmp`、`frame_auto20.bmp`…

可调环境变量：`AGENTDESK_FRAME_MS`（忙时抓帧间隔，默认 50）、`AGENTDESK_IDLE_MS`（空闲间隔，默认 400）、
`AGENTDESK_CURSOR_MS`（光标采样间隔，默认 16）、`AGENTDESK_PW_FULL=0`（先试便宜的普通 `PrintWindow`，
失败再回退 FULL）、`AGENTDESK_OVL_PX`（光标基准像素，默认 32，仅自检时放大看皮肤细节）、
`AGENTDESK_SKIN`（强制皮肤，见 5.7.1 表）、`AGENTDESK_SHOT=<ms>`（定时自截图）、`AGENTDESK_SHOT_TOP=1`（自截图时才提 Z 序，仍带
`SWP_NOACTIVATE` 不抢焦点；默认完全不动 Z 序）、`AGENTDESK_PORT`（控制端口，默认 47821）、
`AGENTDESK_VIS_THUMB=0`（关掉"可见态自动切 DWM 缩略图"）、`AGENTDESK_HQ=1`（缩放用 HALFTONE 高清版，慢 6 倍）、
`AGENTDESK_PROF=1`（每 20 帧打一行单帧画像）、`AGENTDESK_ALWAYS=1`（无视最小化休眠持续抓帧，仅基准用）、
`AGENTDESK_NO_CTL=1`（关掉控制接口）。

## 2. 架构

```
主桌面（用户的）
┌──────────────────────────────────────────────┐
│ PiP 窗口 1100x760                            │
│  ├ 标签栏：任务1 任务2 +（点/F1-F6/Ctrl+F1） │
│  ├ 活动任务帧（Arc<Mutex<Shared>>，WM_APP+1）│
│  └ 鼠标/键盘 → Action ─────────┐             │
└────────────────────────────────┼─────────────┘
                                 │ 只发给活动任务的注入线程
   ┌─────────────────────────────┴───────────────────────────┐
   │ 任务 0                任务 1                 任务 2      │
   │ 隐藏桌面 A            隐藏桌面 B             隐藏桌面 C   │
   │ notepad.exe           notepad.exe            …           │
   │ 注入线程(绑 A)        注入线程(绑 B)                     │
   │ 抓帧线程(仅活动时抓)  抓帧线程(非活动暂停)               │
   └─────────────────────────────────────────────────────────┘
```

| 文件 | 职责 |
|---|---|
| `win.rs` | 全部 Win32 FFI 手写声明（零第三方 crate） |
| `desktop.rs` | `CreateDesktopW` 建桌面、`lpDesktop` 起进程、窗口/子控件枚举 |
| `capture.rs` | 抓帧线程：`PrintWindow` → 缩放 → `GetDIBits` → 共享帧；自适应帧率 |
| `input.rs` | 注入线程：先 `SetThreadDesktop` 绑桌面，再按消息路径定向投递 |
| `frame.rs` | 每任务一份 `Shared` + `ACTIVE` 指针 + BMP 落盘 |
| `main.rs` | 多任务表、标签栏、消息循环、坐标反算、自检 |

## 3. 三条注入路径（关键结论）

| 路径 | 结论 |
|---|---|
| `SendInput` / `mouse_event` | **在隐藏桌面上必然失败**，`GetLastError()=5 ACCESS_DENIED`。它只往**当前会话的输入桌面**注射，`SetThreadDesktop` 成功也没用 |
| `PostMessage`（本原型采用） | 可用。绕过输入队列，不要求桌面是活动桌面；代价是对只认 RawInput / 只吃真实设备事件的程序（游戏、部分 Electron 壳）无效 |
| 虚拟 HID / 注入驱动 | 能覆盖上一条所有场景，但需要签名驱动；不属于用户态原型 |

`SendInput` 首次返回 5 时自动**一次性降级**为消息注入并打日志，不再重试。

## 4. 踩过的坑（都已在代码/日志里留痕）

1. 子进程不加 `CREATE_NEW_CONSOLE`，控制台程序挂到父进程控制台上，**根本不在自己桌面建窗口**。
2. `CreateDesktopW` 遇到**同名桌面直接返回旧句柄**，会把上一轮没清干净的窗口继承过来 → 桌面名带 pid + 序号。
3. `SetThreadDesktop` 必须在**还没创建过任何窗口**的线程里调用。
4. 没有 `PW_RENDERFULLCONTENT=0x2`，不少窗口抓出来是空白或只剩边框。
5. 记事本这类程序不吃顶层窗口的 `WM_CHAR`，必须投到 `Edit`。
6. **可打印键不能补 `WM_KEYUP`**：经典 `Edit` 会把它当成第二次插入，`hello` 变 `hheelllloo`（15 字符变 30）。
7. 隐藏桌面上的窗口可能还没"激活"，第一次点击只被 `WM_MOUSEACTIVATE` 吃掉 → 自检里点两次。
8. 状态栏文本读不到（要走 `SB_GETTEXT`）；跨进程能直接读的只有 `WM_GETTEXT` / `WM_GETTEXTLENGTH`。
9. 强杀进程会跳过清理，留下孤儿子进程 → 正常退出 `WaitForSingleObject(300ms)` → `TerminateProcess` → `CloseDesktop`。
10. **环境块不能用字节切片比对键名**：`s[..prefix.len()]` 撞上多字节键会 panic，表现为"起了第一个任务就卡死、
    日志只留一行"。改成 `split_once('=')` + `eq_ignore_ascii_case` 才对。

## 5. 开销账本（release 构建实测）

最新一轮（2026-11-30）实测，4K / 250% 缩放下 notepad，抓帧上限宽 1920：

| 场景 | 单核 CPU | 单帧成本 | 画面来源 |
|---|---|---|---|
| 最小化 + 无人操作（按需休眠） | **0.0~0.2%** | 0 帧 | — |
| 最小化 + 外部要帧 | 0.2% | ~130 ms/帧（PrintWindow 95 + 缩放 9 + 读回 6） | PrintWindow 合成 |
| **可见（PiP 展开）** | **1.2%** | ≈0（只更新元数据） | DWM 缩略图，60Hz 原生合成 |
| 老版本可见态（单后端 PrintWindow） | 25.7% | ~175 ms/帧 | PrintWindow 合成 |

三条降本手段（都在这一版里）：

1. **双后端自动切换**：PiP 可见 → 挂 DWM 缩略图（系统合成，我们只写元数据，60Hz 画面）；
   PiP 最小化 → 注销缩略图、改用 PrintWindow 抓帧。两条路各用在它便宜的场合。
   判据是 `IsIconic==0 && IsWindowVisible!=0`（`SW_HIDE` 也要算作不可见，否则画面会停住）。
2. **缩放算法**：`HALFTONE`（2854→1920 实测 61 ms/帧）改默认 `COLORONCOLOR`（9 ms）。
   画质肉眼看不出差别（菜单/状态栏/标题栏都清晰），需要极致清晰度时 `AGENTDESK_HQ=1`。
3. **按需休眠**（上一版）：最小化 + 无人看 → 50ms 粒度小睡，要帧立刻醒。

单帧剩余成本主要在 `PrintWindow`（整窗重画 DWM 重定向表面，95 ms），这也是"最小化态可见"
这条路的物理下限。再往下只有脏矩形增量 / 共享纹理零拷贝这类更深改造。

## 5.5 抓帧后端二：DWM 缩略图

`DwmRegisterThumbnail(我们的 PiP, 目标窗口)` 让 **DWM 自己**把目标窗口合成到 PiP 上，
本进程一次 `PrintWindow` 都不做。关键实测结论：**源窗口在非活动桌面上也能被合成**。

| 后端 | 工作集 | 单核 CPU | 何时用 |
|---|---|---|---|
| PrintWindow | 20.6 MB | ~0.2%（按需）/ 25.7%（持续） | PiP 最小化时（唯一能后台出画的路） |
| DWM 缩略图 | 14.8 MB | **~1.2%** | PiP 可见时（自动切换） |

要点：

- 缩略图是 DWM 合成层，`BitBlt(自身窗口 DC)` 读不到它，只能从**屏幕 DC** 读。
  所以缩略图态下 `ctl frame` 走"屏幕读 PiP 画面区"并标注 `(缩略图层·屏幕读 DWM 合成结果)`，
  **不会**拿共享缓冲里的旧像素冒充新帧。
- 切任务 / 切后端必须**注销**自己的缩略图，否则几张会叠在同一个 PiP 上、或盖住 PrintWindow 自绘画面。
- 挂不上就自动回退 PrintWindow（日志留痕 `挂缩略图失败，回退 PrintWindow`）。
- `AGENTDESK_VIS_THUMB=0` 可关掉自动切换（全程 PrintWindow，用于对照基准）。
- 坐标映射变了：缩略图把整窗**铺满**目标矩形（没有 letterbox），所以 `map_pointer` 用比例直算；
  自检里"点进中段再打字"在两种后端下都通过（`tazsk0 ok` / `tazsk1 ok`）。
- 缩略图模式下不能往画面区做 GDI 自绘（会盖住合成层）。虚拟光标走的是**独立覆盖层窗口**，
  不受影响，两种后端下都显示；只有 `ctl frame` 需要额外走"屏幕读画面区"取真帧。
- 挂不上就自动回退 PrintWindow（日志留痕 `挂缩略图失败，回退 PrintWindow`）。

`--thumbtest` 是这条路线的独立探针：把 PiP 置顶挪到空白区，分别采样"未注册 / 注册后 / 注销后"
的非主色比例，用来判断"到底是不是 DWM 画出来的"。

**等比留边**：缩略图会把源窗口拉伸到目标矩形，直接铺满会把 16:9 压扁。`thumb::dst_rect` 统一算
"在标签栏以下的客户区里按源窗口宽高比居中"，挂缩略图和鼠标坐标反算用的是同一份几何。

**光标覆盖层**：GDI 画不到合成层上，所以另开一个 16×16 的 `WS_EX_LAYERED` 置顶小窗
（`TRANSPARENT|NOACTIVATE|TOOLWINDOW`，洋红色键透传），每 400ms 跟着 `Shared.cursor` 挪位置。
踩到的坑：隐藏窗口上画的 GDI 内容不可靠，显示前必须重画一次；光标初始值 `(-1,-1)` 落在窗口外
会被判"不可见"，所以拿不到有效位置时先归到窗口中心。

**自截图**：`AGENTDESK_SHOT=<毫秒>` 让程序自己从屏幕 DC 读整窗（含 DWM 缩略图与覆盖层）落 BMP——
外部脚本截屏会踩 DPI 缩放（250% 下拿到的坐标是缩放后的），自己截才准。

长挂实测（3 任务，`--thumb`，87 秒）：

```
12s: 句柄=203 WS=14.9MB
87s: 句柄=204 WS=14.9MB   20 秒采样单核 CPU=0.62%
```

句柄与内存都不随时间涨，CPU 稳定在单核 1% 以内。

## 5.6 光标"一秒一帧"的根因与修法（本轮）

现象：缩略图模式下画面是 DWM 实时合成的，但 PiP 里那个光标要"一顿一顿"地跳，体感约一秒一帧。

根因有三层，叠在一起：

1. 光标只在**抓帧循环**里被写一次，缩略图模式那圈循环固定 `Sleep(400)`；
2. 那 400ms 里写的还不是真光标位置 —— 老代码只会"落点在窗口外就归窗口中心"，所以看起来像钉在中间；
3. 覆盖层小窗只在抓帧 tick 时被 `SetWindowPos`，鼠标事件本身不通知它。

修法（三处，互相独立）：

- **位置维护改由事件驱动**：`input.rs` 的 `Move` 分支执行 `SetCursorPos`（每桌面一份光标，隐藏桌面可用，
  不像 `SendInput` 恒 err=5）后立刻写共享态并 `PostMessage(WM_OVERLAY)`；`map_pointer` 手动拖 PiP 时同样即时刷新。
- **抓帧循环不再碰光标**：只保留"光标还未知（-1,-1）时给个初值"，不再拿窗口中心覆盖。
- **另起一条 16ms 的跟踪线程**兜住"程序自己挪光标"的情况（`AGENTDESK_CURSOR_MS` 可调），
  只有位置变化才通知 UI 线程；隐藏桌面（非输入桌面）上它 `GetCursorPos` 恒 `err=5`（Windows 既定行为），所以连续 5 次失败就显式退出并留日志，
  不空转占 CPU。

量化（`--cursortest`，24 次移动，2 个任务）：

```
[cursortest] 24 次移动：共享态到位 24 次（平均延迟 2 ms，最大 2 ms），覆盖层窗口实挪 24 次 → 结论=通过
[cursor#0] 连续 5 次 GetCursorPos 失败(err=5)，退出跟踪：光标位置改由输入/鼠标事件维护
```

另外本轮把 **DWM 缩略图改成默认后端**（`--pw` 才回 PrintWindow）。之前默认跑的是 PrintWindow 那条，
CPU ~12.7% 且画面本身就不流畅——这是"整体卡"的另一半原因。

## 5.7 光标外观：用自己的 .cur 皮肤，而不是"画一个点"

用户明确要"蓝色的透明玻璃光标"，不是程序自己画的橙色圆点，也不要系统的经典箭头。
现在光标外观来自皮肤文件，像素由程序自己解出来：

- 资产：`assets/normal.cur`（箭头）、`assets/text.cur`（I 型），来自用户给的 `蓝色透明玻璃光标` 主题包，
  用 `include_bytes!` 编进二进制，运行时不需要任何外部文件。
- 解析：`src/cursor.rs` 直接读 `ICONDIR` + `BITMAPINFOHEADER` + XOR 位图 + AND 掩码，
  取真实 32bpp alpha；老格式没有 alpha 时按 AND 掩码兜底（会打日志）。
- 渲染：双线性缩放到目标像素数后写进 32bpp 预乘 BGRA，再 `UpdateLayeredWindow(ULW_ALPHA)`。
- 皮肤选择：`ChildWindowFromPointEx` 命中指针下面的子控件，`Edit`/`RICHEDIT` → I 型，其余 → 箭头。

为什么要自己解而不能 `DrawIconEx`：**本机（真 Windows 10 24H2）`DrawIconEx` 对 cursor 句柄返回 1 却一个像素都不画**
（黑底实测非黑像素 0/144），之前只能退到"自己画的经典箭头"。自己解析 .cur 之后这条路整个不需要了。

尺寸曾经只有 **5 个物理像素**，根因是 DPI：本机 `GetDpiForSystem()` = 240（250%），
app 看到的逻辑像素比屏幕物理像素大 2.5 倍，交给 `SetWindowPos` 的尺寸被系统再缩一次。
现在按 `MIN_CURSOR_PHYS=15` 物理像素设下限后再乘回 DPI 比例（`dpi_scale()`，启动时打日志）。

自检（`--cursortest` 的 A 段，跟窗口/合成无关，纯粹验皮肤解码）：

```
[cursortest] 皮肤 normal 32x32 热点=(5,3) 32px 覆盖=446/1024 平均alpha=63.9 → ...\cursor_normal.bmp
[cursortest] 皮肤 text 32x32 热点=(6,15) 32px 覆盖=293/1024 平均alpha=28.4 → ...\cursor_text.bmp
[overlay] 系统 DPI=240（缩放 2.50x）
[overlay] 光标绘制来源 = 皮肤 text.cur
```

覆盖 446/1024、平均 alpha 63.9 说明是"半透明的玻璃箭头"（不是实心块）跟素材一致；
`_skins_sheet.png` 是 15 支皮肤排在一张棋格底上的对照表，`_cursor_*.png` 是单支放大图。

### 5.7.1 整套皮肤 + 动画（本轮）

主题包里的 15 个光标全部编进二进制（`assets/`，319KB），`.cur` 走静态解析，`.ani` 走 RIFF/ACON 解析：

| 皮肤 | 源文件 | 类型 | 什么时候用 |
|---|---|---|---|
| arrow | normal.cur | 静态 | 默认箭头 |
| ibeam | text.cur | 静态 | 指针落在 `Edit`/`RICHEDIT` 上 |
| link | link.ani | 4 帧 / 1464ms | 类光标是 `IDC_HAND` |
| busy | busy.ani | 41 帧 / 1336ms | `IDC_WAIT` |
| working | working.ani | 12 帧 / 24 步 / 1992ms | `IDC_APPSTARTING` |
| help | help.ani | 8 帧 / 3914ms | `IDC_HELP` |
| cross | precision.cur | 静态 | `IDC_CROSS` |
| move / horiz / vert / diag1 / diag2 | 同名 .cur | 静态 | `IDC_SIZEALL` / `SIZEWE` / `SIZENS` / `SIZENWSE` / `SIZENESW` |
| no | unavailable.cur | 静态 | `IDC_NO` |
| up | alternate.cur | 静态 | `IDC_UPARROW` |
| pen | handwriting.cur | 静态 | 目前只留给 `AGENTDESK_SKIN=pen` 手动指定 |

判定链：`ChildWindowFromPointEx` 找指针下面的子控件 → 类名 `Edit`/`RICHEDIT` 直接 I 型 →
否则读该类挂的 `GCLP_HCURSOR`，和标准 `IDC_*` 比一遍得到皮肤 → 都不中则箭头。
`AGENTDESK_SKIN=<arrow|ibeam|link|busy|working|help|cross|pen|move|horiz|vert|diag1|diag2|up|no>` 可强制指定。

`.ani` 的解析不是"取第一帧蒙事"：读 `anih`（帧数/步数/默认时长）、`rate`（每步 jiffies）、`seq `（步→帧映射），
1 jiffy = 1/60s，`iDispRate=0` 时按 Windows 默认 6 jiffies。working.ani 就是 12 帧压到 24 步的典型例子。

动画推进靠一条 40ms 线程，但只在 `OVERLAY_ANIM` 开关为 1（当前皮肤确实是动画）时才 `PostMessage(WM_OVERLAY)`，
静态皮肤下它只是空转读一个原子变量，不吃 CPU。换皮肤会重置计时，避免"切回箭头还停在动画中段"。

自检（`--cursortest` 的 A/C 段，均与窗口/合成无关）：

```
[cursortest] 皮肤 ibeam 32x32 热点=(6,15) 静态 32px 覆盖=293/1024 平均alpha=28.4 → cursor_ibeam.bmp
[cursortest] 皮肤 working 32x32 热点=(5,3) 动画 12帧/24步 32px 覆盖=446/1024 平均alpha=64.3 → cursor_working.bmp
[cursortest] 皮肤自检 15 支：通过 15 支，失败 0 支
[cursortest] 动画 working：总时长 1992ms，t=0 之外 3 个采样点有 3 个与之不同 → 通过
[overlay] 动画 link 切到第 2 帧（t=762ms）        ← 运行时日志，证明确实在翻帧
```

## 6. 共享底座：已落地的"用户态近似"

真实 CoW 镜像层要内核 minifilter + 签名驱动，原型里先用**环境层隔离**做近似，效果已够验证设计：

| 层 | 做法 | 现状 |
|---|---|---|
| 程序本体 | 所有任务跑同一个安装目录里的同一份 exe（不复制、不进镜像） | 已共享，一份磁盘占用 |
| 用户配置 | 每任务 `LOCALAPPDATA` / `APPDATA` / `TEMP` 指向 `%TEMP%\agentdesk\tasks\taskN\…` | 已隔离，写入互不可见 |
| 系统目录 | `SystemRoot` 等继承宿主，全部任务同一份 | 已共享，只读 |

`desktop::build_env` 的做法：`GetEnvironmentStringsW` 拿到宿主环境块 → 按需覆盖/追加键 →
拼成 UTF-16 双 NUL 结尾的块 → `CreateProcessW` 带 `CREATE_UNICODE_ENVIRONMENT`。
`--envtest` 用 `cmd /c set > env.txt` 把子进程环境 dump 到各任务目录再核对。

实测（3 任务，release）：

```
[envtest] 写时复制层：3 份环境，LOCALAPPDATA 去重 3 份 → 每任务独立=true
[envtest] 共享底座：SYSTEMROOT 去重 1 份 → 同一份系统=true
```

这套近似的边界：它隔离的是"程序把配置写哪儿"，不隔离注册表 / `ProgramData` / 全局命名对象。
要真正把这三个也做成分层，得上 minifilter 或容器（见第 7 节限制）。

## 6.5 下一步（未做）

设计已定，本版落了第一条，后两条按序推进：

1. **每任务一块桌面 + 一条注入线程（已实现）**：块与块之间天然隔离——各有一颗光标、一个前台、
   一个键盘焦点、一条输入队列；互不抢焦点，切走不中断。
2. **共享只读底座（用户态近似已实现，见第 6 节）**：宿主供一份只读安装目录/镜像层，任务桌面只挂写时复制（CoW）的上层。
   用户态可先近似：同一份安装目录 + 每任务独立 `%LOCALAPPDATA%` / 配置目录（启动时改环境块）；
   真正的共享镜像层要 minifilter 或容器/沙箱，需要签名驱动。
3. **按需唤醒、只算一次**：现在非活动任务是"不抓帧"；下一步可以进一步降级为
   "只留状态（窗口/焦点/标题）不保画面"，切回来再补一帧。
4. **任务内多窗口**（已实现）：每任务一个 `target` 覆盖最上层窗口，`F7` 轮换；
   自检 `--extra-win` 在同一桌面再起一个程序，实测两个窗口间切换后抓帧标题跟着变（通过=true）。

## 6.6 注册表层：实测到哪一步为止（`--hivetest`）

"每任务连注册表都独立"是理想，先把能测的都测了，结论如下（本机 Win11，令牌 Medium 完整性、
Administrators 为 **deny-only**）：

| 动作 | 需要什么 | 实测结果 |
|---|---|---|
| `RegSaveKeyW` 生成 hive 文件 | `SeBackupPrivilege` | 令牌里**根本没有**该特权（err=1300）→ 调用 1314 |
| 手拼一份最小 hive 再加载 | 无（我自己写的生成器） | `RegLoadAppKey` 报 **1009 ERROR_BADDB**，即格式还差点东西 |
| `RegLoadAppKeyW` 加载合法 hive | **无特权** | 设计上就为应用场景准备，运行期可无提权 |
| `RegOverridePredefKey` 重定向 HKCU | 无特权 | 只作用于**本进程**，子进程不继承 |

所以把"程序本体共享、配置隔离"这条链补全，只有三条路：

1. **模板路线（推荐）**：安装器用一次管理员权限生成 `empty.hive`，之后每个任务复制一份 + `RegLoadAppKey`
   挂上，运行期全程无提权。代码里 `seed_template` / `load_from_template` 就是这两半，
   `--hivetest` 会跑"模板 → 复制 → 加载 → 写入 → 交叉核对"。
2. **每任务独立 Windows 账户**：每账户自带一份 `NTUSER.DAT` 与配置文件，天然隔离，不需要驱动；
   代价是要建账户、传令牌、桌面 ACL 授权。
3. **内核 minifilter**：拦 `RegNtPreCreateKeyEx` 做真正的重定向，要签名驱动，产品化才值。

`--hivetest` 在本机的真实输出（失败也是结论，不是静默）：

```
[hive] 启用特权 SeBackupPrivilege ok=false err=1300
[hive] 本令牌拿不到 SeBackupPrivilege，无法生成模板 ...\empty.hive
[hive] 结论：生成模板与 RegSaveKey 都不行（1314/1300）
[hive] 运行期 RegLoadAppKey 本身不需要特权 —— 先由安装器/一次提权生成 empty.hive，之后按任务复制即可
```

## 6.9 环境事实（先把话说准）

之前几轮我把若干"非输入桌面的既定行为"误判成 Wine 特性，实测这台机器就是**真 Windows**：

```
Windows 10 IoT Enterprise LTSC 2024  26100.9974  24H2
显示器物理 3840x2160 / 缩放 250%（系统 DPI=240，不是 96）
会话：console(1) 与 rdp/远程(2) 各一个，程序跑在其一
```

由此更正三条：

1. `GetCursorPos` / `SetCursorPos` 在隐藏桌面上恒 `err=5`（ACCESS_DENIED）——**这是 Windows 的行为**
   （光标属于输入桌面），不是 Wine bug。所以"位置由注入侧自己维护"不是兜底，而是唯一正确做法。
2. `DrawIconEx` 对 cursor 句柄返回 1 但不落像素——真 Windows 上实测如此，所以光标像素必须自己解 .cur。
3. `WS_CHILD + WS_EX_LAYERED` 的 `CreateWindowEx` 返回 `err=87`——这套参数组合在本机不接受，
   改用 owned popup 是被逼出来的正解。

DPI 也顺带纠正：程序带 PerMonitorV2 清单（`SetProcessDpiAwarenessContext` 返回 err=183 "已存在"），
`GetWindowRect` / `BitBlt` 都在物理像素域，两者同域不用换算。
之前把自截图按 DPI 除了一次，截出来的图整体错位——已改回直取。
250% 屏上另外修了两处观感：PiP 默认尺寸改为「主屏宽 ×55%，上限 2400」（3840 屏 → 2112×1456，
`AGENTDESK_WIN` 可覆盖），标签栏 30/132/44 改成按 DPI 缩放。

### 6.9.1 注入矩阵（本机实测，2026-11）

| 目标 | 抓帧 | 定位窗口 | `WM_CHAR` 打字 | 结论 |
|---|---|---|---|---|
| notepad（经典 Win32 `Edit`） | ✓ | ✓ | ✓ 中文可打、任务间不串台 | 完全可用 |
| mspaint.exe | ✓ | ✓ | 报 ok 但画布不落笔（canvas 不吃字符消息） | 需键盘事件级注入 |
| calc.exe（UWP / XAML 岛） | ✓ | ✓ | 报 ok、界面无反应 | 必须走 UIA |
| powershell.exe（conhost） | ✓ 窗口可见 | ✓ hwnd 能拿到 | **实测无效**：`type echo injected-ok > 探针` + `key enter` 后探针文件不存在 | 必须走 ConPTY/贴命令 |

控制台那条是决定性反证：不仅"看起来没反应"，而是命令根本没执行（探针文件不存在）。

### 6.9.2 控制台通道（真 Windows 打通，用户态、零提权）

`WM_CHAR` 对 conhost 永远无效（上表已证），所以控制台目标单独走一条路：`src/conin.rs`。

```
FreeConsole → AttachConsole(目标 pid) → GetStdHandle(STD_INPUT_HANDLE)
            → WriteConsoleInputW(KEY_EVENT_RECORD)
```

三个必须处理对的副作用（都在代码注释里）：

1. `SHIFT_PRESSED` 是 `0x0010`，曾误写成 `0x0004`（那是 `RIGHT_CTRL_PRESSED`），结果所有大写
   和符号变成 `Ctrl+键`：截图里 PowerShell 回显成 `Set-ontent -^Path $env:^T^E^M`。
2. 逐字符 attach/detach 太慢（每个字符 60 多次系统调用），改为 `ATTACHED_PID` 缓存，换目标才重挂；
   `FreeConsole` 返回 err=6 属正常（已脱开）。
3. **挂上别人的控制台后，本进程 stdout 指向对方的终端** —— 日志会往用户屏幕上写字。
   所以 `util::log` 在 `conin::attached()` 时只写文件；同时改成可失败写入，
   因为 `FreeConsole` 之后 `println!` 会 panic 直接带崩进程。

端到端验证：向 powershell 注入 `Write-Host 注入成功-123AB | Out-File -Encoding utf8 $env:TEMP\conin_ok.txt`，
截图确认整行原样出现（中文、符号、管道全对），探针文件真生成在隔离目录
`%TEMP%\agentdesk\tasks\task0\temp\`。

### 6.9.3 点击错位：真根因是 `WindowFromPoint` 跨桌面

用户报"点的时候会错位"。几何本身是自洽的（映射与绘制同源，见 6.9.4），真正的坑在命中测试：

`hit_window` 原来调 `WindowFromPoint(x, y)`。它只在**调用者所在的那张桌面**里查找 ——
目标窗口跑在隐藏桌面上，它根本看不见，跨桌面时返回 null，或返回主桌面上同坐标的无关窗口
（连 PiP 窗口自己都可能被返回）。拿那个句柄做 `ScreenToClient`，换算出的客户区坐标就是错的，
表现为"点哪儿偏哪儿，偏多少看运气"。

修法：在**目标窗口树内**用 `ChildWindowFromPointEx`（接受 hwnd 参数、跨桌面可用）自顶向下逐层下降。

```
[input] 点击：屏幕(685,772) → Edit 客户区(134,233) msg=0x201
```

每次按下都留这一行账（点击频率低，不淹日志）：点在哪、命中哪个类、客户区坐标是多少。

真机验收：记事本灌 10 行等长文本，点客户区 `(100,498)`（该行中心 500），再键入 `XXXX` ——
落点在第 5 行、第 5 个字符前，与预测一致；x/y 两个方向都对得上，误差在 1~2px（字形抗锯齿级别）。

### 6.9.4 几何同源 + 两个对账自检

两处修正：

1. `map_pointer` 里"先减 `tab_h()` 再拿带 tab 的 `dst.top` 比对"是**确定 Bug**（垂直整体偏一个
   标签栏高度，250% 下约 75 物理像素）。改为只用一套坐标空间（完整客户区），标签带直接 `return None`。
2. `GetWindowRect` ≠ DWM 合成画面。实测差 `(l13,t0,r13,b13)`：`2854x1322 @(548,418)` 对
   `2880x1335 @(535,418)`。原来用它同时当映射矩形和源尺寸，就是"越靠边偏得越多"。
   改用 `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)`，并用 `DwmQueryThumbnailSourceSize`
   对账：源尺寸 `2854x1322` 与可见矩形 `2854x1322` **差异 (0,0)** —— 映射用可见矩形即精确。

`[geom]` 日志原来每 250ms 刷一次（一次运行 69 行），已改为仅在矩形变化时打印。

两个自检：

- `--geomtest`：5 个画面分数点，走"映射反算 → 目标坐标 → 用绘制侧公式画回"两条独立路径对账，
  误差 ≤1px 判通过。实测 5/5 通过，误差 0.0~0.6px。
- `--focustest`：六步动作（起点/move/click/type/提 Z 序/自截图）后各按 200/300/400/500ms 采样
  `GetForegroundWindow`。结论=`全程没抢前台（命中 0 处）`。

### 6.9.5 缩略图内容确实落在 dst（像素实测）

担心"DWM 是不是没铺满 QUAD"，于是逐像素量了一遍（PiP 整窗截图，客户区原点是 `(16,72)`）：

| 项 | 实测 | 理论 |
|---|---|---|
| 画面内容上下边界（截图 y） | 314..1272 | 312..1275 |
| 客户区标签栏 | `tab_h()=75` | ok |

差 2~3px，是抗锯齿边缘，不是错位。所以 DWM 铺的就是 `dst_rect` 算出来的那个矩形。

### 6.9.6 桌面级：一块桌面装多个进程（`--spawn`）

桌面才是隔离单位，一块桌面天然可以装任意多个进程、任意多个窗口。"每个任务只起一个进程"
只是 `--launch` 入口的便利假设，不是架构限制。

```powershell
agentdesk.exe --launch mspaint.exe --spawn mspaint.exe --spawn mspaint.exe
```

实测同一任务桌面里 3 个窗口，`ctl win` 能列出来并逐个切过去：

```
ok 3 个窗口（任务 0）
*1 hwnd=0xa0984  title="无标题 - 画图"
 2 hwnd=0x4099a  title="无标题 - 记事本"
 3 hwnd=0x3200c4 title="无标题 - 记事本"
```

每次切换都重新挂缩略图，源尺寸对账依旧 (0,0)：

```
[thumb] 已注册缩略图 handle=0x3 src=0x3200c4 dest=2080x963
[geom] 源尺寸 2854x1322 ｜ 可见矩形 2854x1322 ｜ 差异 (0,0) → 一致
```

`F7`（键盘）和 `win N`（协议）走的是同一份 `window_list` + `target` 状态，
所以人和 agent 看到的是同一个"当前窗口"。

**还没做的**：PiP 一次只显示一个窗口（当前那个）。桌面里有 >1 个可见窗口时，其余窗口
"存在但看不见"，要靠 `win`/F7 切。要不要做网格合成（一次看到全部）是个取舍：
多窗口合成会牺牲每个窗口的可读性，也把映射从"单矩形"变成"按格子分段"，是另一个量级的改动。

### 6.9.7 取证通道：屏幕法可用，`PrintWindow` 抓不到合成层

`shot` 是从**屏幕 DC** 读自己的窗口。缩略图属于 DWM 合成层，GDI 抓不到，所以只能读屏。
读屏就有一个必然问题：**被别的窗口压在上面时会截到遮挡物**。

- `AGENTDESK_SHOT_TOP=1`：临时 `HWND_TOPMOST + SWP_NOACTIVATE`，截图后立刻
  `HWND_NOTOPMOST` 复原。注意 `HWND_TOP` 压不过同样是 TOPMOST 的程序（豆包客户端就是），
  所以取证必须真 TOPMOST —— 但**焦点和前台一概不碰**，这是用户反复抱怨过的红线。
- `shotpw`：`PrintWindow(PW_RENDERFULLCONTENT)` 抓 PiP。实测 **全黑（非黑占比 0.0%）**，
  明确打日志并返回 err。结论：合成层内容只能读屏，这条通道留着做"哪天能用了"的探针。


## 7. 已知限制

- 只验证了**经典 Win32 控件**（notepad 的 `Edit`）。RichEdit / UWP / WinUI、Chromium 系（Electron）
  对消息注入的接受度不同，需要逐个实测。
  已实测两例：`--launch calc.exe`（UWP 计算器）能抓帧、能定位焦点控件（`CalcFrame` → `Static` XAML 岛），
  `type 5+3` + `key enter` 全部"投递成功"但界面毫无反应 —— **XAML 岛不认 `WM_CHAR`**，这类只能走 UIA 或设备级注入；
  `--launch powershell.exe`（控制台）：字符消息完全无效，但**已打通独立通道**——见 6.9.2，
  走 `AttachConsole + WriteConsoleInputW`，中文/符号/管道都实测可行。Windows Terminal / `cascadia`
  走的还是同一个控制台句柄族，但类名匹配未在真机上验证过。
- 游戏、带反作弊、只认 RawInput 的程序：必须上虚拟 HID / 驱动。
- **校验"真实按键状态"的框架一律点不动**（W 的实测结论，2026-12-01）：Tk（tkinter）的 Button
  在 `ButtonRelease` 里用 `GetKeyState`/`GetAsyncKeyState` 复查键态，`PostMessage` 只投消息、
  不改真实键态，所以 9 次点击客户区命中正确但回调不触发。同理适用于任何"按物理键态判定"的框架。
  目前消息注入可用范围：原生 Win32（notepad `Edit`、本项目靶标 `editwin` 的 `Edit`）、
  Chromium/Electron（`typek` 走 KEYDOWN）；**不可用**：Tk、XAML 岛（UWP calc）、RawInput 类。
- 抓帧是整窗 `PrintWindow`，成本随窗口分辨率线性涨；GPU 加速窗口偶发黑帧。
- 自检覆盖键盘与单击；拖拽、双击、右键菜单、滚轮、多显示器坐标还没进自检。
- 任务内窗口切换已做（F7 轮换，抓帧跟着换），但只按 Z 序过滤可见窗口，还没有窗口列表 UI。
- 控制接口是"坐标 + 消息注入"级别：没有 UIA 语义树，`read` 只认 `Edit`/`RICHEDIT` 子控件与顶层标题；
  拖拽、滚轮、右键菜单、双击都还没进协议（`click` 只做单击且必须点两次）。

## 8. 与"豆包工作 · 虚拟桌面"的对照

调研见同目录 `..\豆包虚拟桌面调研与复刻方案.md`：豆包是**同会话隐藏桌面 + PiP 内转发**这一条路
（本机取证未见任何字节驱动/服务），不抢键鼠、可接管、锁屏也能干活，与本原型同族；
差别在于它做了完整的 UIA 语义层、任务编排与产品化封装。本原型做到的是"多块独立桌面 + 看得见 + 打得进"。

## 9. Agent 控制接口（`ctl`）：让程序自己长出手

前面所有版本都得"人拿鼠标点 PiP"。这一层让**外部 Agent 直接驱动**：一个只 bind 回环地址的行协议 TCP 服务，
默认 `127.0.0.1:47821`（`AGENTDESK_PORT` 可换，`AGENTDESK_NO_CTL` 可整条关掉）。

| 命令 | 作用 |
|---|---|
| `tabs` | 列出所有任务：`task <i> active=<0/1> hwnd=0x.. cursor=(x,y) title=".."` |
| `use N` | 切到任务 N（等价于点标签栏） |
| `click X Y` | 在 PiP 客户区坐标点一下：自动扣标签栏高度、按当前后端几何反算到目标窗口，再 120ms 间隔点两次 |
| `move X Y` | 只移动光标：`SetCursorPos` 到目标桌面的坐标（每桌面一份光标），并立刻刷新覆盖层 |
| `type 文本` | 逐字符 `WM_CHAR`（**中文/符号都能打**，不走 vk 映射），字符间隔 8ms |
| `key enter\|tab\|back\|esc\|up\|down\|left\|right\|space\|del` | 按键 |
| `read` | 读回文本：先找 `Edit`/`RICHEDIT` 子控件，读不到才退回顶层窗口（顶层只能读到标题，会标注来源） |
| `state` | 活动任务状态（句柄/目标尺寸/光标/后端/帧号`帧=`/`age_ms=`/`alive=`/视图数/标题）。`alive=0` 表示目标窗口已销毁，别再对它下注入命令 |
| `frame [tag]` | **从共享帧直接落盘 BMP**：完全不碰窗口（不显示/不置顶/不读屏幕），最小化、隐藏、被完全遮挡时都能取到当前画面。回执带 `stale=0/1 age_ms=N`；目标已退出时返回 `err target_gone`（不会拿旧帧冒充新帧）。Agent 侧只该用这条 |
| `shot [tag]` | 与 `frame` **完全同源**（早期是"读屏幕像素"，会把压在 PiP 上的窗口一起截进来，已废弃）；两个名字只是为了脚本兼容，落盘文件名不同 |
| `show` / `hide` | 显示 PiP（**不激活、不抢前台、不改 Z 序**）/ 最小化。要后台验收用 `show off`（窗口停在屏幕外，DWM 仍合成、frame 仍取真像素） |
| `help` / `quit` | 帮助 / 关连接（服务继续跑） |

**任务号口径**：ctl 的 `tabs` 输出与 `use N` 都是 **0 基**（`task 0`、`use 0`）；
PiP 标签栏上显示的"任务1/任务2"是 1 基 UI 文案。F1→任务0、F2→任务1。

回复格式：`ok ...` 或 `err ...`，多行用 `\n` 分隔，**最后单独一行 `.`** 作为结束符。
安全边界：只监听回环、无鉴权（同机同用户即可用），不对外暴露、不做远程调用。

> 踩坑记录：结束符必须是**独立的一行**。旧实现把 `reply.as_bytes()` 和 `".\n"` 直接拼接，
> reply 末尾没有换行就变成 `ok xxx.\n` —— 结束符粘在正文后面，客户端永远等不到单独 `.`，
> 只能等读超时（实测每条命令白等 3 秒，Agent 侧体感就是"这个接口很卡"）。
> 现在服务端统一写 `reply.trim_end() + "\n.\n"`；客户端读到单独 `.` 立即收，往返降到毫秒级（实测 state 2~4ms）。


### 9.1 最小化态可用性（硬约束：任何 ctl 命令都不许把窗口拉起来）

Agent 侧所有操作都走"注入目标桌面 / 读共享帧"，**与 PiP 窗口的可见性完全无关**。验收脚本
`tools\test-minimized.ps1`（一条命令跑完全套，16 项判定）：

```powershell
pwsh -File tools\test-minimized.ps1 -Tasks 2
```

实测（启动即最小化，全程 `-WindowStyle Hidden`，脚本内不出现任何 restore/show）：

```
PASS  启动未抢前台            fg=0x40692 PiP=0x5801e4
PASS  启动即最小化（不是沉底可见） icon=True
PASS  任务栏有条目（有最小化框、非工具窗） style=0x36cf0000 exstyle=0x100
PASS  最小化后仍在抓帧        帧 25 → 47
PASS  最小化后 frame 落盘      frame_min1.bmp  5,120,694 B  (1920x889)
PASS  画面不是纯色块          单色占比 91.7%（记事本白底，正常）
PASS  最小化后能打字并被回读   ok 最小化可输入122.
PASS  切到任务1后输入         ok 任务B468.
PASS  切回任务0仍是自己的文本 ok 最小化可输入122.
PASS  全程未抢前台 / 全程保持最小化
PASS  重复取帧（仍最小化） / 收尾仍未抢前台
==== 结果：PASS=16  FAIL=0 ====
```

三条设计约束（别再破坏）：

1. **抓帧入口**：`frame` 读共享帧，不经过屏幕、不经过窗口；最小化时画面上连标题栏都有（比 PiP 窗口 DC 更完整）。
2. **注入入口**：`click/move/type/key` 全走 `PostMessage`/`SendMessage` 到目标窗口与控件，窗口最小化不影响命中链。
3. **没有"必须抬窗"的路径**：`shot` 在最小化时直接拒绝；`AGENTDESK_SHOT_TOP=1` 只用于人工排查，默认关闭；
   验收脚本与自动化流程里**禁止** `SW_RESTORE`/`SW_SHOW`/`SetForegroundWindow`（那就是抢前台）。


自检：`--ctltest` 让程序自己跑一遍 `tabs → use 0 → state → type → read → click → key enter → type Z → read`，
逐项打印"通过/不通过"，末行给结论。本机实测 8 项全通过：

```
[ctltest] 通过 tabs ok 2 个任务 / task 0 active=1 hwnd=0x2d09d0 ... title="无标题 - 记事本" / ...
[ctltest] 通过 state ok task=0 hwnd=0x2d09d0 目标窗口=2880x1335 光标=(1975,1085) 后端=dwm-thumbnail ...
[ctltest] 通过 type ok type 7 字符
[ctltest] 通过 read 含写入内容 ok ctl自检ok
[ctltest] 通过 click ok click (300,200) → 目标窗口 (1343,598)
[ctltest] 通过 key enter + 续写 ok ctl自检ok\r\nZ
[ctltest] 通过 tcp 发命令 127.0.0.1:47821 写入=Ok(())
[ctltest] 通过 tcp 回读 ok 2 个任务 / ...
[ctltest] 结束：通过 8 项，不通过 0 项 → 结论=通过
```

外部客户端（PowerShell）实测同一序列也通，且**任务之间互不串**：

```
== type ==        ok type 14 字符
== read ==        ok hello agent 中文
== key enter ==   ok key enter
== type 第二行 ==  ok type 7 字符
== read ==        ok hello agent 中文\r\n第二行 abc     ← 没有重复字符
== use 0 ==       ok use 0
== read ==        ok 无标题 - 记事本（顶层窗口文本=标题）
== type task0 only == ok type 10 字符
== read ==        ok task0 only                        ← 另一块桌面的记事本没被污染
```

### 9.1 这一层踩出来的三个坑（都在代码注释里留了）

1. **无头驱动没有 WM_PAINT，注入线程的 target 还是 0**：手工点 PiP 时是绘制流程把"当前目标窗口"喂给注入线程的，
   Agent 直接发 `type` 就没人喂 → 字符全部 `err=0`。修法：`send()` 里按当前抓帧窗口补一条 `Action::Target`。
2. **覆盖层窗口有线程归属**：抓帧线程直接 `SetWindowPos` 会让系统给 UI 线程发 `WM_WINDOWPOSCHANGING`，
   而 UI 线程此时正拿着帧锁等这次调用 → 两边互等，整个程序假死（`Responding=False`，ctl 全部无响应）。
   修法：非 UI 线程只 `PostMessage(WM_OVERLAY)`，真正的 Win32 调用统一在 UI 线程做；`update_overlay` 也改成
   锁内只拷快照、锁外再做系统调用。
3. **跨进程 `SendMessage` 会无限等**：`read` 用 `SendMessageW(WM_GETTEXT)` 在目标线程忙时直接挂住。
   修法：全部换 `SendMessageTimeoutW(..., SMTO_ABORTIFHUNG, 300ms)`，超时打日志并返回空，不再阻塞调用方。

另外两个小事实：顶层窗口的 `WM_GETTEXT` 拿到的是**标题**而不是正文（所以 `read` 先找 `Edit` 子控件）；
同进程回环 socket 用 1 字节 `read` 逐字读会收不到数据（原因未定），外部 PowerShell 客户端整行读正常（自检里两段分开判）。

---

## 10. 多实例并发：真正的"上位替代"

豆包工作自带的虚拟桌面**一次只能开一个**，开着 A 项目就跑不了 B，多个项目只能排队抢。
本方案的隐藏桌面名带实例 pid（`WinSta0\AgentDesk-<pid>-<n>`），所以**同一时刻可以开任意多个实例**，
每块桌面各自一套任务、各自一个 PiP 小窗，互不抢键鼠、互不抢前台。

### 10.1 一条命令起 N 个

```powershell
# 每个命令 → 一块独立隐藏桌面 + 一个 PiP 小窗
.\tools\run-parallel.ps1 -Cmd "cargo run --release", "python train.py", "node server.js" `
                          -Name "前端", "训练", "服务"
```

脚本会打印每个实例的 pid、**实际控制端口**、日志路径，并按序号把窗口**级联错开**
（不然新窗口正压在旧窗口上，看起来像"只开了一个"）。

实测三实例（`实例A/B/C` 各写自己 TEMP 里的 probe.txt）：

```
[run-parallel] A: 控制端口 127.0.0.1:47821 ｜ 日志 ...\agentdesk_20224.log
[run-parallel] B: 控制端口 127.0.0.1:47822 ｜ 日志 ...\agentdesk_27336.log
[run-parallel] C: 控制端口 127.0.0.1:47823 ｜ 日志 ...\agentdesk_29360.log

pid 20224 → 实例A        ← 三份互不覆盖，隔离成立
pid 27336 → 实例B
pid 29360 → 实例C
```

### 10.2 并发必需的四处"按实例分层"

| 资源 | 单实例时的写法 | 并发下会怎样 | 现在 |
|---|---|---|---|
| 桌面名 | `AgentDeskN` | 两实例撞同一桌面、进程互相看到 | `AgentDesk-<pid>-N` |
| ctl 端口 | 固定 47821 | 第二个 bind 失败、直接没控制接口 | 47821 起自动顺延 80 个，实际端口落盘 `ctl_port_<pid>.txt` |
| 日志 | 共用 `agentdesk.log` | 两进程交叉追加，排查信息搅成一团 | `agentdesk_<pid>.log`（`AGENTDESK_LOG` 可指定） |
| 任务可写层 | `tasks/taskN` | 两实例的任务 0 写同一份 local/temp，互相污染 | `tasks/<pid>/taskN` |

### 10.3 命令行参数必须带引号（这轮修的硬伤）

`desktop::launch` 原来是"用空格硬拼"命令行，任务命令里只要有空格（`powershell -Command "xxx"` 基本都带）
就被拆成多个参数，子进程收到半截命令、静默失败。现在按 Windows 规则逐参数加引号
（`desktop::quote_arg`：包引号、内部 `"` 转 `\"`、结尾反斜杠加倍），
`run-parallel.ps1` 侧也补了同样的引号处理（`Start-Process` 只做字面拼接，不会替你转义）。

### 10.4 一个实例内部：多任务 + 多窗口

- 一个实例内可以用 `--tasks N`（最多 6）开多块桌面，F1–F6 切、**Ctrl+F1** 新建（代码实际绑定见 `app_win.rs:1970`）；**只有活动任务抓帧**，
  所以 N 块桌面同时跑，CPU 仍按"只开一个"计。
- 一块桌面里可以塞多个进程（`--spawn` 可重复），PiP 以**所有窗口并集取景**、按真实 Z 序堆叠，
  点击按命中的那扇窗反算坐标并自动切焦点。

---

## 11. Linux 端（Xvfb 独立显示）

Windows 与 Linux 现在是**两个互不影响的编译分支**：`src/main.rs` 只做分派，
`#[cfg(windows)]` 走 `app_win.rs`，`#[cfg(target_os = "linux")]` 走 `src/linux/`。
`cargo build --release` 在两边是同一条命令，不需要 feature 开关；
`x11rb` 只在 Linux 目标的 `[target.'cfg(target_os = "linux")'.dependencies]` 里，Windows 侧仍是零依赖单 exe。

### 11.1 隔离单位换了

| Windows | Linux |
|---|---|
| `CreateDesktop` 隐藏桌面 | 每个任务一个 **Xvfb** 实例（`:90` 起找空号） |
| `STARTUPINFO.lpDesktop` | `DISPLAY=:9x` |
| `PrintWindow` / DWM 缩略图 | `XGetImage` 抓根窗口 |
| `SendInput` / `PostMessage` | **`XTEST` 伪设备事件** |
| `GetGUIThreadInfo` 找焦点 | 自己 `SetInputFocus`（Xvfb 里没有窗口管理器） |

两处值得记下来的差异：

- **注入是设备级的。** `XTEST` 走服务器输入队列，Electron/Chromium/游戏全都认——Windows 那条
  "XAML/Electron 不吃 `PostMessage`" 的死路在 Linux 上根本不存在。代价是没有窗口消息这条捷径：
  `read` 只能回窗口标题，读控件文本要走 AT-SPI，本版未接。
- **没有免费的重绘通知。** 所以抓帧后必须自己判断"画面真的变了没有"，否则每 100ms 发一张
  1MB 级的 `PutImage`，主线程会堵在发送上（这个坑实测踩过，见 11.4）。

### 11.2 运行

```bash
sudo apt install xvfb            # 或用 AGENTDESK_XVFB 指定绝对路径
cargo build --release
./target/release/agentdesk --launch xterm          # 默认：唤起即收起，不打扰你的桌面
./target/release/agentdesk --launch nautilus --size 1600x900
./target/release/agentdesk --launch xterm --no-gui # 只开 ctl 通道，不建 PiP
./target/release/agentdesk --front                 # 启动就把窗口摆出来（自己看的时候用）
./target/release/agentdesk --selftest              # 7 项端到端自检
```

**唤起即收起**：默认启动后 PiP 窗口是 unmapped 的——不弹窗、不抢焦点、不占任务栏。
按 `Ctrl+Alt+D` 召回/收起（热键可用 `AGENTDESK_HOTKEY=ctrl+shift+j` 改），
或者用 ctl 的 `show` / `hide`。

> **"收起"= 缩到 2×2 + `_NET_WM_WINDOW_OPACITY=0`，不是 unmap。**
> 三条路都实测过：`unmap` 会让窗口变 Withdrawn、从 `_NET_CLIENT_LIST` 消失（任务栏和 Alt-Tab 都没了）；
> `WM_CHANGE_STATE(IconicState)` 发到 root 被 mutter 忽略（root / 窗口 / NoEventMask 三种写法都试过）；
> 移到屏幕外会被 mutter 夹回屏幕内（configure 发了，xwininfo 仍 x=0）。
> 只有"缩小 + 全透明"完全由客户端说了算：窗口仍是 Normal、仍在 client list（**任务栏图标保留**），
> 屏幕上只剩一个透明像素。用户从任务栏点回来 → FocusIn → 自动还原成正常大小。
> 尺寸要用建窗口时记下的"逻辑尺寸"还原，不能用 `w/h`——收起时 WM 回发的 ConfigureNotify 会把它们改成 2。

### 11.54 多会话隔离（`--session`）

```bash
./target/release/agentdesk --session alpha --launch xterm
./target/release/agentdesk --session beta  --browser https://example.com
> session
会话 alpha | ctl 端口 47821 | 任务 1 | 私有目录 /tmp/agentdesk/sessions/alpha
```

帧、轨迹、a11y 凭据都按会话分目录写，后起的实例不会覆盖前一个的状态。
端口天然顺延（47821、47822…），`session` 命令报的是**实际绑定**的端口，不是配置值。

**无障碍开关只能有一个主人**：两会话都开 `--a11y` 时，后起的那个会被拒绝并打日志
（实测 A 开启、B 跳过；A 退出后 IsEnabled 还原、owner 文件清除）。
否则两个会话各存一份"之前是 false"，先退出的会把另一个还开着的开关关掉。

### 11.55 语义层（`snapshot` / `@eN`）：默认关闭，理由很硬

```bash
./target/release/agentdesk --a11y --launch gnome-calculator
> snapshot
```

`--a11y` 会打开 **会话级** 的 `org.a11y.Status.IsEnabled`——整个用户会话的所有应用
（包括你自己正在用的）都会接上无障碍桥。所以它默认关闭，且：

- **退出时会还原**（SIGTERM/SIGINT 也会，见 `signal()` 那段）；
- 被 `kill -9` 这类强杀时来不及还原，会留一个 `/tmp/agentdesk/a11y_dirty` 凭据，
  下次启动第一件事就是按它还原。

> **血案**：第一版顺手把 `ScreenReaderEnabled` 也设成 true 了。那个标志的语义是
> "有读屏软件在运行"，客户端据此决定要不要播报——结果 systemd 拉起了 speech-dispatcher，
> 用户那边鼠标悬停什么都开始朗读。**这个标志一个字节都不能碰。**

### 11.58 浏览器任务（`--browser`）：真正的"指哪打哪"

```bash
./target/release/agentdesk --browser https://example.com
> snapshot
[页面语义] @eN 只对这次快照有效；界面变了要重新 snapshot
@e1 input[text] "搜索框" 8,93 185x21
@e2 button[submit] "搜索按钮" 197,90 69x25
@e3 a "一个链接" 270,94 64x17
> type @e1 浏览器里打字
> click @e2
> url
file:///tmp/ad_test.html | CLICKED:浏览器里打字
```

**ctl 也要鉴权**（P0-3）：启动后随机 token 写到 `/tmp/agentdesk/ctl_token_<pid>.txt`（权限 600），
并打进日志；每条 TCP 连接**首行**必须发 `auth <token>`。之前 ctl 端口对本地任意进程裸开，
任何脚本都能发 `click`——门锁了窗户开着，这个洞补上了。

**`@eN` 跨快照稳定**：页面里用 WeakMap 把元素绑到持久编号，元素不变编号就不变；
消失的编号不复用。agent 可以缓存计划，不必每次快照后重排指令。

**穿透 shadow DOM 与同源 iframe**：`querySelectorAll` 不进这两个根，
真实页面里按钮藏在里面就等于看不见。现在递归收集（最多 5 层，仅同源）。
实测：影子按钮 → title `SHADOW_CLICKED`；iframe 里的按钮 → `IFRAME_CLICKED`。

**AX 语义视图** `snapshot ax`：走 CDP `Accessibility` 域，拿**计算后的**可访问名字
（比如 `aria-labelledby` 指向的文字，DOM 快照只能看到 `innerText`）。

```
DOM 快照:  @e1 div "点我"
AX 快照:   button "带标签的按钮"      ← aria-labelledby 的计算结果
```

AX 快照带**层级**：容器节点用 `* role "name"` 标出、不占编号，子节点缩进；
agent 能看出“这个删除按钮属于哪个弹窗”，而不是面对一张扁平列表。

```
    @e1 button "打开对话框"
    * dialog "确认对话框"
      @e2 button "删除"
      @e3 button "取消"
```

桥接路径：`backendDOMNodeId → DOM.resolveNode → callFunctionOn → __adRegisterAx`，
拿到的 `@eN` 和 DOM 快照共用一套编号，可以直接 `click` / `type`。

> 两个血案：① CDP 响应 id 用 `contains` 前缀匹配会把 id=15/100 当成 id=1，
> 拿到别的请求结果（已加单测钉住）；② `Runtime.callFunctionOn` 把 objectId
> 绑到 **`this`**，不是第一个参数——写成 `function(e){...}` 时 e 恒为 undefined。

**快照带状态**，一次就够 agent 判断要不要点，不用反复试：

```
@e1 input[text] "搜索框" 8,93 185x21 focus val=hello
@e4 input[checkbox] "记住我" 342,95 13x13 unchecked
```
状态位：`disabled` / `checked` / `unchecked` / `expanded=..` / `focus` / `offscreen` / `val=..`。

**`snapshot full`** 额外展开标题、label、列表项等结构节点（默认只给可交互的）。
`full` 不改变已有元素的编号（`@eN` 跨快照稳定），只会多展开结构节点。

**手工钉坐标**：`pin <x> <y> [标签]` 把一个屏幕上的点变成 `@eN`，之后照编号点。
坐标是页面内 client 坐标，点击时走 `document.elementFromPoint`，所以钉在控件上就等价于点控件。

**`click_when <元素名字的一部分>`** 把 `wait → diff → click` 合成一步：
编号从采集到点击之间不会过期。实测 1.6s 等到动态出现的按钮并点中，页面标题变成 `NEW_CLICKED`。

**危险动作策略**（`policy`）：

```
> policy
当前策略 warn（off=放行 / warn=拦下可强制 / block=一律拒绝）
> click @e3                 # 名字里有"删除所有数据"
err 危险动作被拦截：危险:删除。确认要继续就用 click! @e3，或 policy off
> click! @e3                # 显式强制，放行并记录日志
ok 点了 button
> policy block              # 连 click! 也拒绝
```

判定在页面里做（它有真实文本），关键词只覆盖"明确不可逆"的动作
（删除/清空/支付/下单/注销/格式化/permanently…，不含普通的"确认/提交"）。
`click_when` 同样受约束。

**视觉回退** `vshot [列] [行]`：非浏览器应用没有语义树时，把当前帧切成网格、
只给"有内容"的格子编号（默认 8×6，实测 48 格筛到 14 格）。编号是 **@e1001+**，
和语义元素共用一套 @eN 空间——agent 只认 `click @eN`，不用记两套前缀。
（`vclick @gN` 作为老别名保留。）

**编号空间**：`@e1..1000` = 语义元素，`@e1001+` = 视觉格子；都由 `click` 处理。

**frame 上下文** `fctx <N|reset>`：快照每行带 `[fN]`（0=主文档），
`fctx 1` 让后续 snapshot 只看 frame 1 的元素，避免主文档和 iframe 混在一起。

**权限分级** `policy readonly` + `allow <域名...>`：readonly 在 dispatch 最外层拦下所有
动作类命令（只留观察），白名单限制 `goto` 的目标域名。空白名单=不限制。

**客户端**（`tools/agentdesk.py`）：`Reply.kind` 统一为 ok/data/err（print 仍是原文）；
`with Desk() as d: d.batch([...])` 一条连接跑多条命令，只握手一次。

**点击反馈**：`click` 的回执现在直接带后果，不用再发一条 `url`：

```
ok 点了 button
  → url=file:///tmp/ad_fb.html | title=CLICKED_OK
  ! JS 异常: Error: boom        ← 页面抛异常时才有
```

**协议帧边界**：每条回执以 `<END:agentdesk>` 行结束，客户端不用靠"凑够两行换行"猜。

**自描述**：`help` 列全部命令，`help snapshot` 给参数——工具内就能查，不用翻 README。

**动作后自动验证**：`clickv @eN` / `typev @eN 文本` = 动作 + 立刻 diff，
不再需要 agent 自己发第二条命令。实测输入后返回 `~ @e1 ... focus val=王五 ← 之前 []`。

**批量填表**：`fill @e1 张三 | @e2 13800000000` 一次填完（分隔符 `|`，因为文本里有空格）。

**网络日志** `net [条数]` / `netclear`：CDP `Network` 域记录点击引发的请求。

```
> net 5
共 2 条，最近 2 条：
GET http://127.0.0.1:8901/ok.json -> 200
GET http://127.0.0.1:8901/missing.json -> 404
```

点击“没反应”时，这是唯一能区分“请求没发出去 / 发出了但失败 / 成功但页面没更新”的证据。
读取前会先排空异步事件，避免看到 `-> …`（请求发了但状态还没进来）。

**轨迹与重放**：每条命令和回执都记进 `/tmp/agentdesk/ctl_trace_<pid>.log`；
`trace 20` 看最近 20 条；`replay <文件>` 逐行重放（仍走策略检查）。

**进程组回收**：Chromium 会再起十几个 renderer/GPU 子进程。以前只杀直接 child，
实测留下了 **31 个 msedge 孤儿**；现在每个子进程独占进程组（`process_group(0)`），
退出时对 `-pgid` 发 TERM+KILL。实测 14 个 msedge → `pkill agentdesk` 后 0 个。
这是 Windows 侧 Job Object 的 Linux 对应物。

**`goto <url>`** 会等到 `document.readyState == complete`（最多 12s）才返回标题，
避免 agent 拿着上一页的编号就动手。

**增量观察** `snapshot diff` / `snapshot wait`：

```
> snapshot diff
差异：新增 1 / 消失 0 / 变化 0（@eN 是本次快照的编号）
+ @e3 button[submit] "新按钮1" 270,8 63x25

> snapshot wait        # 等到有变化才返回，最多 8s，实测 1.2s 返回
```

比较的"身份"是 标签+名字+位置大小，状态位单列——所以输入框里多打一个字报"变化"，
不会被当成"删掉旧的又新增一个"。

| 100 按钮页面 | 字节 |
|---|---|
| 整页快照 | 4012 |
| 无变化的 diff | **35** |

**工具层**：`tools/ctl_schema.json` 列出 22 条命令及参数；`tools/agentdesk.py` 是最小 Python 客户端——自动找 token、鉴权、发命令，多实例用 AGENTDESK_PID 指定。

```python
from agentdesk import Desk
d = Desk()
print(d.cmd("snapshot"))
```

**回归脚本**：`tools/selftest.sh` 一条命令跑完（会先 cargo build --release，否则会拿旧二进制跑出假结果）：两端编译、Linux 端到端自检、
ctl 鉴权三态、CDP 快照/输入/策略/稳定编号/trace、进程与会话清理。

**开销实测**（本地回环，取 5 次平均）：

| 页面 | 快照耗时 | 输出 | 约 token |
|---|---|---|---|
| 4 个元素 | 3 ms | 184 字节 | ~61 |
| 100 个按钮 | 9 ms | 4012 字节 | ~1337 |

两点往返 + 页面内一次 `querySelectorAll`，成本基本线性；上限 150 个元素。
"手工编号 + 按编号调用"并不重，重的是页面本身元素多——那是不可避免的信息量。

浏览器跑在**虚拟桌面里**（`DISPLAY=:9x`），不是你的桌面。CDP 走
`--remote-debugging-port=0`（真实端口写进 `DevToolsActivePort`），传输是手写的
WebSocket，不引库；`snapshot` 的文本由页面里的 JS 拼好，Rust 只搬运字符串——
省 token，也省掉一整层 JSON 解析。编号（`@eN`）由页面里的 `window.__ad.refs` 持有，
点击/输入都按编号，坐标不出页面。

> **血案**：第一版 `spawn_browser` 忘了设 `DISPLAY`，浏览器直接开到了用户的 `:0` 上，
> 窗口在 PiP 里一片空白、`windows` 命令说"桌面里没有窗口"才暴露出来。
> 现在这个函数必须传 display，空值直接拒绝启动。

### 11.59 XDamage 按需抓帧

抓帧原来每 100ms 固定 `XGetImage` 一次整屏（1600×900×4 = 5.7MB），
静止画面也在烧铜。现在桌面侧创建 XDamage 对象（`NON_EMPTY`），
只在收到 `DamageNotify` 时才抓；每秒强制抓一次兜底
（PiP 里的光标是我们自己画的，不产生 X 的 damage 事件）。

实测 21 秒空闲：改造前 **204 次 XGetImage**，改造后 **20 次**（约 1/10）；
有变化时仍然最快 100ms 一帧。没装/不支持 XDamage 时退回原来的轮询，不会坏。

### 11.6 无窗口预览（`--serve`）：主桌面上一个窗口都不出现

```bash
./target/release/agentdesk --launch xterm --no-gui --serve 7788
# 启动日志里会打印带 token 的完整地址，浏览器打开即可（可以看、可以点、可以打字，支持中文）
#   [http] 无窗口预览就绪：http://127.0.0.1:7788/?t=6e837b2c4fdee0d8
```
# 服务只绑回环。要从手机/另一台机器看，走 SSH 转发，别把端口开到公网：
#   ssh -L 7788:127.0.0.1:7788 用户@这台机器
#   （无鉴权、无 TLS，暴露到公网等于把桌面交给任何人）
```

这是"完全不影响主桌面"最彻底的形态：**不建任何 X 窗口**，帧通过
`multipart/x-mixed-replace` 推给浏览器，输入走普通 GET 请求。

- **每个请求都要带 token**（`?t=...`，启动时随机生成并打进日志）。端口只绑回环，
  但"回环"不等于安全——本机任何进程都能连上来驱动你的桌面，没 token 等于把按钮交出去。
- 帧是 JPEG（`image/jpeg` + multipart/x-mixed-replace = MJPEG）。之前用 BMP 一帧 1.8MB，
  现在 900 宽一帧实测 17.9KB（xterm 画面），复杂画面约 90KB，小 20–100 倍。
- 代价是体积：900 宽一帧约 1.8MB，7fps 约 12MB/s。只在回环/局域网用，别往公网暴露。
- 不带 `--no-gui` 时，PiP 窗口仍然会建出来（默认收起），两条通道可以同时用。

**收起时一切照常**：抓帧、点击、打字、`frame` 命令全部不依赖窗口是否可见——
它们走的是任务桌面（`:9x`）那条连接，和宿主窗口没有关系。只有"把帧贴到窗口上"这一步会跳过
（往不可见的窗口发 1MB 级 PutImage 纯属浪费），召回时靠 Expose 用缓存的最后一帧重画，不会缺帧。

ctl 协议与 Windows 完全一致（`tabs/use/click/type/key/windows/read/state/frame/quit`），
端口落盘在 `/tmp/agentdesk/ctl_port_<pid>.txt`。

### 11.3 `--selftest` 验的是什么

`PASS 抓帧`（画面不再是纯色，说明 `XGetImage` 抓到的是真内容，不是黑帧）、
`PASS 键入生效`（打字后画面变化 > 0.1%，说明 `XTEST` 真的进去了）、
`PASS 点击/指针`、`PASS 非 ASCII 显式跳过`。
判据是"链路每一段都真的动了"，不是"进程没崩"。

### 11.4 非 ASCII 输入：临时改键映射

X 没有 Windows 那种"直投字符"的通道（`WM_CHAR`），`XTEST` 只能按物理键。这里的做法和 `xdotool` 一样：
借一个空闲键码 → 临时映射成 Unicode keysym（`0x01000000 + 码位`）→ 敲一下 → 还原。

三个必须踩对的地方（都实测过）：

1. **`keysyms_per_keycode` 必须原样传回服务端的值**，随手填一个数等于把整张键盘表重排，
   之后所有字符都会错位。
2. **Shift 不能包在 key-up 里**。上一版在抬起字母时又补按了一次 Shift，结果 Shift 卡住，
   后面整行变成大写（`echo` → `ECHO`）。现在 Shift 只在"按下→抬起"整个键程外面包一层。
3. **中文字体必须是等宽的**。用 `Noto Sans CJK SC`（比例字体）会让 xterm 的字形挤在一起，
   看起来像"输入乱码"，实际是渲染问题；正确写法是 `-fa "Noto Sans Mono CJK SC"`。

### 11.5 已知限制（Linux）

- 非 ASCII 走的是"改键映射"路线：改映射那一瞬间，那块桌面上的输入法状态会抖一下。
  更稳的做法是剪贴板通道（自己持有 selection 并应答 `SelectionRequest`），代价是要在桌面连接上
  再养一个事件循环，留到下一步。
- **裸 Xvfb 里 xterm 默认是纯黑。** 没有窗口管理器也没有 X 资源，走核心字体时"窗口在、内容全空"。
  默认目标会自动补 `-fa "DejaVu Sans Mono" -fs 12`；自己传了参数就完全按你的来。
- **没有标签栏。** 任务切换走 ctl `use N`，窗口标题显示当前任务。Windows 那套 GDI 自绘任务栏
  在 Linux 上要另写（`x11rb` 画字得先拿字体），v1 先不做。
- 抓帧是整屏 `XGetImage`（1600×900×4 ≈ 5.7MB/帧，限速 10fps）。下一步走 `XDamage` 增量
  或 `XShmGetImage`，能省掉大半。
- 无窗口管理器 ⇒ 应用没有边框、不响应 resize、焦点全靠我们设。要更"像真的桌面"，
  得在里面再起一个轻量 WM（`matchbox`/`openbox` 之类），这是产品化时的事。

## 12. 本轮同时修掉的三个 Windows 侧硬伤

1. **点击不幂等**（`ctl.rs`）。老实现为了让隐藏桌面上的第一下点击不被 `WM_MOUSEACTIVATE` 吃掉，
   **每次点击都连点两下**——复选框点回原样、按钮回调触发两次。现在：同一窗口首次点击补一下
   （激活 + 命中），之后只点一次；要强制单点用 `click x y 1`。
2. **孙进程没人回收**（`desktop.rs`）。原来只 `TerminateProcess` 直接子进程，
   `--launch powershell.exe` 再起的程序全留成孤儿；硬杀 agentdesk 更是全留。
   现在所有子进程在 `CreateProcess` 后立刻挂进一个 `KILL_ON_JOB_CLOSE` 的 Job——
   本进程以**任何方式**退出，内核都会把整棵树收掉。
3. **ctl 连接数无上限**（`ctl.rs`）。每连接一个线程、开多少算多少，本机任意进程一个 for 循环
   就能把线程数顶穿。现在上限 8，超了直接拒。

## 13. 最小化态闭环 + 取证通道统一（2026-12）

### 9.2 帧新鲜度与目标存活（给自动化用的硬信号）

Agent 曾对着一张 8 秒前的死帧继续决策、继续点击——每条都回 `ok`，但目标进程早退出了。
现在两个信号必须一起看：

| 字段 | 出处 | 含义 |
|---|---|---|
| `state` 的 `alive=0/1` | `ctl.rs::state()` 即时 `IsWindow`（不依赖抓帧线程休眠） | 0 = 目标窗口已销毁，注入命令都会点空 |
| `state` 的 `age_ms=N` | `GetTickCount64 - Shared.frame_ms` | 最近一帧距今毫秒数 |
| `frame` 的 `stale=0/1` | 本轮有没有等到新帧 | 1 = 复用旧帧（等帧最多 1200ms） |
| `frame` 的 `age_ms=N` | 同上 | 旧帧到底多旧（此前只说"复用上一帧"，无法区分 50ms 和 8s） |
| `frame` → `err target_gone` | 目标桌面无可见窗口 | 旧帧只在磁盘留取证，**不再当新帧返回** |

**命令行契约**：未知 `--xxx` 一律打 `err unknown arg` 并退 2，**不会静默启动一个完整实例**
（以前打错 `--colorbmp` 会在用户桌面无声开实例 + 拉起 mspaint）。`--help` / `-h` 打印帮助后退 0，不启动。

### 13.1 截图颜色：粉变紫其实是 BMP 通道写反

`thumb.rs::save_bmp` 按 BMP 规范应该写 `B,G,R`，老代码写的是 `R,G,B` —— 于是每张落盘的
`frame_*.bmp` / `shot_*.bmp` / `bar_render.bmp` 都红蓝互换（白色、灰黑看不出来，粉色会变紫）。

根因不是"屏幕读经过色彩管理"，别再往那个方向查。确定性自检：

```powershell
.\agentdesk.exe --colorbmp
# [colorbmp] 期望 R=255 G=128 B=64 ｜ 读回 R=255 G=128 B=64 ｜ 行宽对齐=24 ｜ PASS 通道顺序正确
```

它造一块已知 BGRA 缓冲 → `save_bmp` → 按 BMP 规范读回逐通道比对，跟屏幕、DPI、色彩管理全无关。

### 13.2 最小化时点击为什么完全不可用

`GetClientRect` 在窗口最小化后返回 **0x0**。点击反算要靠客户区尺寸，尺寸是 0 →
所有点击都被判成"不在画面区"。修法是两层：

- `capture::client_size(pip)`：读不到就退回**上次有效的缓存值**（`CreateWindowExW` 之后立刻预热一次）；
- `app_win::map_pointer`：优先用**帧自己的几何** `s.cw/s.ch`（抓这一帧时记录的客户区），
  和实时值不一致时打印一行 `[map] 用帧几何 …`，实时值只做交叉校验。

这样"最小化能看到"和"最小化能点"终于对齐：`click 500 300 → ok click (500,300) → 目标窗口 (1234,628)`。

### 13.3 键盘三路：`type` / `typek` / `key`

两条完全不同的注入语义，混用一定出问题（都实测踩过）：

| 命令 | 发什么 | 用在哪 | 踩过的坑 |
|---|---|---|---|
| `type 文本` | `WM_CHAR` | 记事本、Win32 文本控件 | 改成 KEYDOWN 会因目标进程没有 shift 状态而**全部变大写** |
| `typek 文本` | `KEYDOWN`+`KEYUP` | Chromium / Electron / 内嵌浏览器 | 它们**不认 `WM_CHAR`**，只吃 keydown |
| `key 名字\|vk:0x5a` | `KEYDOWN`+`KEYUP`（带扫描码） | 游戏按键（RMMZ 的确认键 Z 就是 `key z`） | 给经典 Edit 补 KEYUP 会**插两遍**，故按类名分流 |

判定规则在 `input.rs::text_like`：目标窗口类名含 `edit` / `richedit` / `textbox` / `scintilla`
→ 视为文本控件，`key` 只发 down 不发 up；其余（游戏、Chromium）发完整 down+up。

`key` 支持的键名：`a`–`z`、`0`–`9`、`f1`–`f12`、`enter` `esc` `tab` `space` `back` `del`
`left` `right` `up` `down` `shift` `ctrl` `alt` `home` `end` `pgup` `pgdn`，以及任意
原始虚拟键 `vk:0x5a`。

### 13.4 取证只有一条路：抓帧真像素

屏幕 DC 读 PiP 那条通道（老的 `shot_window`）已经**删除**。它同时有三个死结：压在 PiP 上的
任何窗口都会被截进来（实测左侧 23px、底部 50px 是别人的程序、桌面图标和窗口阴影）、
最小化时读不到、想"干净"就得把 PiP 提到最前（等于动用户的 Z 序）。

现在 `ctl shot`、`AGENTDESK_SHOT`、`focustest` 全部走 `ctl::snapshot_bmp`：

- 缩略图后端下先 `force_pw_once()` 让抓帧线程跑一轮 `PrintWindow` 写真像素；
- 从共享帧落盘，回执明确标注"与 frame 同源：抓帧真像素，不含遮挡物"；
- 唯一残留的读屏代码是 `thumb::probe`，默认**直接拒绝执行**，必须显式
  `AGENTDESK_ALLOW_SCREEN=1` 且人就在旁边时才跑（纯调试用）。

### 13.5 不碰前台 / 不碰置顶（三次踩坑后彻底封死）

| 位置 | 以前 | 现在 |
|---|---|---|
| `ctl show` | `SW_RESTORE` + `SetForegroundWindow` | `SW_SHOWNOACTIVATE`（只显示，不激活、不提序） |
| `ctl hide` | `SW_MINIMIZE` | `SW_SHOWMINNOACTIVE`（不激活） |
| `thumb::raise_temporarily` | `HWND_TOPMOST` 抢一下再复原 | **已删除**（祸根：为了让截图不被遮挡，去动用户的 Z 序） |
| `AGENTDESK_SHOT_TOP=1` | `HWND_TOP` + `SWP_SHOWWINDOW` 提序 | 只打一行"已废弃"警告，**不执行任何 Z 序操作** |
| `input::Focus`（native 分支） | 直接 `SetForegroundWindow(hwnd)` | 目标若是 PiP 自己/父子链 → **直接拒绝**并打日志 |

`--focustest` 是唯一会提 Z 序的探针（`--focustest` 独有，正常启动永不触发），
它逐项验证"做完某个动作后 1.4 秒内前台有没有变成自己"：

```
[focustest] 做完「click」后 1.4 秒内：前台始终不是本进程
[focustest] 结论=通过：全程没抢前台（起点前台 0x1048c，命中 0 处）
```

### 13.6 分辨率：能配的是"抓帧"，不是"虚拟桌面"

`--res native` 让抓帧按 `GetSystemMetrics(SM_CXSCREEN)`（本机 3840）走，`--res 2560` 指定宽度，
也可以用环境变量 `AGENTDESK_RES` / `AGENTDESK_CAP_W`。默认上限 1920（省 CPU 和内存）。

**做不到的部分要说准**：`CreateDesktop` 创建的桌面没有独立分辨率，它永远跟物理显示器走
（本机 3840×2160 @250%）。想给虚拟桌面单独模拟一个分辨率，只有两条路，都不是用户态的：

1. 虚拟显示器驱动（IddCx，内核驱动）—— 类似 Parsec / 向日葵的虚拟屏；
2. 改真实显示器模式（`ChangeDisplaySettingsEx`）—— 会直接影响用户的主桌面，绝对不能碰。

所以现在是"抓帧可以是任意分辨率（含原生 4K），桌面尺寸跟显示器"。要真隔离分辨率得等虚拟显示器驱动。

### 13.7 进程树回收与多实例

- `--launch` 的子进程在 `CreateProcess` 后立刻 `AssignProcessToJobObject` 到
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job —— 父进程以任何方式退出（含被硬杀），
  整棵树由内核收掉，不会留下占着单实例锁的孤儿。
- `--launch` 现在把 `lpCurrentDirectory` 设成**目标 exe 所在目录**（`AGENTDESK_CWD` 可覆盖），
  不再继承 AgentDesk 自己的工作目录。
- `tools/test-minimized.ps1` 与 `tools/pack.ps1` 都**不再按进程名杀进程**：只动自己启动的
  pid（脚本用 `$script:mine` 记账），或只动本仓库 `target\release\agentdesk.exe` 那一个。
  复制成 `agentdesk_f24.exe` 这类隔离实例不会被误杀。

### 13.8 验收

```
pwsh -NoProfile -File tools\test-minimized.ps1 -Tasks 2
# ==== 结果：PASS=26  FAIL=0 ====
# 收尾：已清理本次启动的实例（…），未触碰其他会话

.\agentdesk.exe --ctltest    # 8/8：tabs/state/type/read/click/key/tcp 写/tcp 读
.\agentdesk.exe --colorbmp   # 通道自检 PASS
.\agentdesk.exe --focustest  # 前台命中 0 处
```

### 13.9 测试靶标：不再拿记事本当靶子（`editwin.exe`）

拿 `notepad.exe` 当验收靶子有两个硬伤，其中一个是**真事故**：

1. Win11 记事本是**单实例**应用。从隐藏桌面 `CreateProcess` 起它，系统会把请求
   重定向到用户已经在跑的实例 —— 我们拿到的"目标窗口"其实是**用户的窗口**，
   注入打进去、退出时连它一起 `TerminateProcess`。实测：用户正在用的记事本被反复关掉。
2. 换 `mspaint.exe` 虽然多实例、不再误伤，但它**没有可读文本控件**，
   `type` / `read` / `click X Y` 这一整套断言没法验。

现在用程序自己提供的靶标（`src/editwin.rs`）：一个顶层窗口 + 一个多行 Edit 控件，
多实例、可点、可打字、可读、大字号，与用户任何程序无关。

```powershell
# 测试脚本自动做这两步
Copy-Item agentdesk.exe "$env:TEMP\agentdesk\editwin.exe"
.\agentdesk.exe --launch "$env:TEMP\agentdesk\editwin.exe"
```

用**文件名**识别靶标模式（不是命令行参数）：`--launch <exe> [args]` 只把非 `--` 开头的
参数透传给子进程，`--launch editwin.exe --editwin` 里的 `--editwin` 会被**宿主自己**
解析到，宿主当场退化成靶标。复制成 `editwin.exe` 没有这个歧义。

靶标踩出来的两个坑（都已修，别再犯）：

- **焦点必须钉在 Edit 上**。只 `SetFocus` 一次不够，还得处理 `WM_ACTIVATE`/`WM_SETFOCUS`，
  并把落在顶层窗口的 `WM_CHAR`/`WM_KEYDOWN` 转发给 Edit —— 否则没点击过的窗口
  "打了但没进去"（第二实例 `read` 读不到任何内容就是这么来的）。
- **靶标进程也必须设 DPI 感知**。漏了它会被系统按 250% 虚拟化：创建 1400x900 的窗口，
  实际只渲染 760x525，PrintWindow 抓出来右上和下方**全黑**，连带"像素级证明画面在动"
  只采到 49 个点（阈值 50）。DPI 感知现在统一在 `app_win::run()` 最开头设置，两条路径共享。

另外 `desktop.rs` 的单实例检查对 `editwin*` 豁免：它是我们自己造的多实例靶子，
不加豁免的话多实例并发测试的第二个实例会被直接拒掉（验收假红）。

### 13.10 `ctl show` 必须能确定性地解除最小化

`show` 用 `SW_SHOWNOACTIVATE`（不激活、不碰 Z 序 —— 这点是对的），但实测它在
`--tasks 2` 时会**不解最小化**（`IsIconic` 仍为 1），于是 `state` 报 `printwindow`、
"可见态自动切缩略图"和"可见态 CPU 极低"两项一起假红。

现在 `show` 有兜底：先 `SW_SHOWNOACTIVATE`，若 `IsIconic` 仍非 0 就走
`SetWindowPlacement`（`showCmd = SW_SHOWNOACTIVATE`，同样不激活）。每一步都打一行日志：

```
[ctl] show hwnd=0xe0730 前 icon=1 ShowWindow(SW_SHOWNOACTIVATE)=24 后 icon=0
```

`show`/`hide` 之后还会 `capture::demand()` 叫醒抓帧线程 —— 后端切换发生在抓帧线程里，
它可能正在 `IDLE_MS`/`OFF_MS` 的休眠中，不唤醒就会滞后 1~2 秒报旧后端。

### 13.11 帧落盘不能占着共享锁（`frame`/`shot` 改成锁内 clone、锁外写盘）

`frame`/`shot` 原来是**持锁写 BMP**：`t.shared.lock()` 拿到手就 `save_bmp` 把 7~8MB 写下去。
两个后果：

1. 写盘期间抓帧线程拿不到锁，画面会"偶尔停一下"；
2. 落盘一旦撞上 Defender 扫描，整条 ctl 回执被拖到几秒，客户端先超时、文件后落盘 ——
   这就是"frame 偶发 ReadTimeout 但文件已经在了"的形状。

现在锁内只 `clone` 一份快照（`seq/w/h/data`），**出锁再写**，并给两条路径都加了耗时日志：

```
[ctl] frame xx 慢：等帧 12ms + 落盘 1830ms = 1842ms（客户端 ReadTimeout 建议 ≥ 8000）
```

超过 800ms 才打印，正常路径不刷日志。注意 `with_app` 返回的是 `Option<Option<T>>`
（外层=有没有 App，内层=闭包里取没取到），所以是 `snap.flatten().and_then(...)`，
少一次 `flatten` 就编不过（闭包返回单层 `Option` 时 `.flatten()` 又是多余的，这次两个坑都踩了）。

### 13.12 验收尺子本身也要验收：谁把 PiP 弄成前台的

"全程 PiP 成为前台的次数为 0"这一项踩过一次**假红**：某次连跑出现 2 次命中，
但同一条日志里能看到

```
[  12004ms] [input] SendInput 被拒(err=5，隐藏桌面不是输入桌面) → 降级为消息注入
[  12239ms] [probe] WM_ACTIVATE 被激活 fg=0xa061a
```

命中发生在 `show` 之后 3.1 秒，期间 `[map]` 在按真实鼠标轨迹密集打"不命中"、
前台自己在 DoubaoWork → Marvis → explorer 之间跳 —— 是**真人**点了窗口，不是程序抢的。
只按"结果等于 PiP"计数，就会把用户操作算成我们的 bug。

尺子现在拆两笔账（`tools/test-minimized.ps1`）：

| 计数 | 判据 | 说明 |
|---|---|---|
| `fgHitsInCmd` | 命令发出后 ≤1500ms 内 PiP 成前台 | 只有这个必须为 0（这才是我们干的） |
| `fgHitsLate` | 更晚才成前台 | 只打印，不计失败（疑似外部操作） |

每条采样都打印距上一条 ctl 命令的毫秒数和命令名，命中时直接标"真失败 / 疑似外部操作"。

同理，"最小化后自动切回 PrintWindow"失败时会先看 `IsIconic`：若为 0 说明窗口被**外部**
还原了（用户点了任务栏），脚本会打 `[trace]` 并重发一次 `hide` 再判，而不是直接判 FAIL。

`--ctltest` 也改成三态：默认靶子是 `mspaint.exe`，它**没有可读文本控件**，
`read` / `key enter + 续写` 两项在语义上不可测 —— 现在打 `跳过` 而不是 `不通过`
（假红会掩护真 bug）。换 `--launch editwin.exe` 时这两项会正常参与判定。

```
[ctltest] 结束：通过 6 项，跳过 2 项，不通过 0 项 → 结论=通过
```

### 13.13 `show off`：验收不许占用户的屏幕

**问题（用户原话）**："本应后台启动与验证的虚拟桌面，但总是在前台出现。"

查下来不是抢前台：冷启动 30 秒、`show` 后 40 秒采样，PiP 自抢前台都是 **0 次**
（`--focustest` 六个动作各 1.4 秒也是 0）。真实原因是**窗口本身弹在屏幕中央**：
2100x1450 的 PiP 出现在 (48,32)，正好盖住工作区，视觉上就是"冒到前面来了"。
还有一次 `show` 后 9.9 秒 PiP 成了前台，但 `GetLastInputInfo` 显示当时有真人输入、
光标正落在窗口矩形内 —— 是点到它了，不是程序抢的。

**做法**：`ctl show off`（别名 `offscreen`）—— 先按不激活方式显示，再把窗口停到
虚拟屏左边界之外。实测（3840x2160、250% 缩放）：

- 窗口矩形变成 (-4000,0)-(-3155,582)，完全离开所有显示器；
- `IsIconic` 仍为 0、`IsWindowVisible` 仍为 1 → **DWM 缩略图后端照常生效**；
- `frame` 照样取到真像素（白底靶标采样 805 点里 745 个白点，与屏内一致）。

所以"可见态"验收（缩略图后端、可见态 CPU、可见态注入与回读）全部可以在屏幕外跑完，
用户屏幕上一个像素都不占。`tools/test-minimized.ps1` 已改用 `show off`，并新增一条断言：
**窗口右边界必须小于虚拟屏左边界**（本次实测 -80 < 0，通过）。

两个踩过的坑：

1. **必须先显示、后移屏**。反过来的话 `GetWindowRect` 拿到的是最小化占位矩形（391x61），
   移到屏幕外之后 `ShowWindow` 又把窗口恢复成 2100x1450 盖回屏幕中央 —— 实测第一次就是这么失败的。
2. 即便顺序对了，也要对拿到的矩形做兜底：小于 800x600 就改用 `pip_size()` 的目标尺寸，
   否则等于移了个空壳。

### 13.14 误关别人的实例：两处真隐患（已修）

用户问"开发会不会影响发布版"。答案是**结构上不会**，但扫脚本时挖出两处会：

| 位置 | 原来的写法 | 后果 | 现在 |
|---|---|---|---|
| `tools/run-parallel.ps1 -Stop` | `Get-Process agentdesk \| Stop-Process` | 这个脚本**在发布包里**，双击带 `-Stop` 会关掉本机所有 AgentDesk —— 包括别的目录、别的会话 | 只清"本脚本上次启动并记录在 `%TEMP%\agentdesk\run-parallel_agentdesk.exe.json`、且路径仍是同一个 exe"的实例 |
| `tools/colorprobe.ps1` | 同样按名杀全部 | 一次颜色自检会把用户开着的窗口全关掉 | 只清**本仓库 `target\release\agentdesk.exe` 这个路径**的实例 |

其余按名清理只在显式设 `AGENTDESK_TEST_KILL_ALL=1` 时发生，并且开头会打警告。

**为什么结构上不会互相误伤**（实测：发布版与开发版同时跑）：

- 每个实例是独立进程 + 独立 `CreateDesktop` 桌面 + 独立 Job 对象，退出只回收自己的子进程树；
- 每个实例的控制端口写自己的 `ctl_port_<pid>.txt`，外部脚本从文件认领端口，
  不存在"硬编码 47821 打到别人的实例"（`tools/` 下已核实无硬编码端口）；
- 同名检查只针对**目标程序**（防止把用户正在用的单实例程序从隐藏桌面拉起后被系统重定向），
  不针对 AgentDesk 自己，所以多开照常。

一个已存在的限制照旧：多实例窗口会级联错开（`[main] 已有 N 个实例窗口 → 初始位置错开到 (x,y)`），
但如果你把两个都 `show` 出来，它们会互相盖住 —— 这是"多窗口同时可见"的必然结果，
不是 bug；验收场景请用 `show off`。

### 13.15 普通 `show` 也不许压在光标上

`show off` 解决的是"验收不许占屏幕"，但用户手动 `show` 时窗口仍会弹在 (48,32) 正中。
现在 `show` 会先读工作和光标位置，把窗口放到**光标所在半屏的对面**：

```
[ctl] show：光标=(300,300) 工作区=(0,0)-(3840,2040) → 窗口放 (1704,560) 2112x1456
[ctl] show：光标=(3500,1900) → 窗口放 (24,24)
[ctl] show：光标=(3500,300)  → 窗口放 (24,560)
```

三组实测都不压光标（判定用 `GetCursorPos` 是否落在窗口矩形内）。算出来的位置若仍盖住光标，
会翻到对角再试一次并打日志 —— 2100x1450 在 3840x2160 上占一半多，个别位置确实无解，尽力而为。

`AGENTDESK_SHOW_KEEP_POS=1` 保持原位（老行为）。

**写这个功能的探针差点被 DPI 骗了**：PowerShell 进程默认不是 DPI 感知的，
`GetWindowRect` 读回来是 250% 虚拟化后的尺寸（2112x1456 读成 845x582），
`SetCursorPos` 也一样被缩放，于是"压住光标 = True"全是假的。
探针里先 `SetProcessDPIAware()` 再读，三组才全部变成 False。
**任何几何类取证都要先确认测量进程的 DPI 感知状态**，否则测的是缩放后的影子。

### 13.16 启动控制台程序会在用户桌面弹出终端（已修：conhost 包一层）

用户一手报告："主桌面经常出现终端窗口。" 不是抢前台，是**终端真的长在用户桌面上**。

根因：本机默认终端应用是 **Windows Terminal**。`CreateProcessW` 带 `CREATE_NEW_CONSOLE`
启动 `powershell.exe`/`cmd.exe` 时，系统把新建控制台的 conhost **委派**给已经在主桌面运行的
`WindowsTerminal.exe`（单实例 + 已有控制台宿主）。`STARTUPINFO.lpDesktop` 管得住进程长在哪块桌面，
管不住这个委派；`-WindowStyle Hidden` 也挡不住。

实测三种启动方式（每项启动后等 7 秒，用 `EnumWindows` + `IsWindowVisible` 做差集）：

```
A --launch powershell.exe                      → 新增 OpenConsole + WindowsTerminal
                                                 主桌面多出 3 个可见窗口，含 "Windows PowerShell 5.1"
B --launch conhost.exe powershell.exe          → 新增终端进程 0 个，主桌面只多 PiP 自己
C --launch powershell.exe -WindowStyle Hidden  → 与 A 相同（无效）
```

现在 `desktop.rs::needs_conhost_wrap()` 对 `cmd / powershell / pwsh / bash / wsl` 统一改写为
`%SystemRoot%\System32\conhost.exe <原 exe> <原参数...>`；已经是 `conhost` 的不再套。
不包 GUI 程序（`wt.exe` 是 GUI 客户端，包了反而怪）。

**副作用与已核实的边界**：
- 子进程父链变成 `agentdesk → conhost → powershell`，Job 继承正常：杀主进程后 conhost 和 powershell 一起回收（实测残留 0）。
- 目标窗口标题会显示 conhost 的路径（`win` 会看到 `title="C:\WINDOWS\System32\conhost.exe"`），控制台内容本身在它里面。
- 抓帧后端对控制台退化为 `printwindow`（conhost 窗口不走 DWM 缩略图），实测 1920x999 帧非黑像素 9.7%，画面正常。
- conin 打字仍然通：`type` + `key enter` 能在 conhost 承载的 powershell 里执行（实测写入标记文件成功）。

### 13.17 `show` 之后不许盖在所有窗口之上（Z 序插到前台下方）

用户报："虚拟桌面窗口会出现在所有窗口之上，即使不是抢前台，但这也挺烦的。"
这是顶层窗口显示后的天然 Z 序，不是置顶。沉底（`HWND_BOTTOM`）用户已明确否决（"假后台"）。

现在的做法：`place_clear_of_user()` 摆好位置后，`sink_below_foreground()` 用
`SetWindowPos(pip, GetForegroundWindow(), …, SWP_NOMOVE|SWP_NOSIZE|SWP_NOACTIVATE)` 把它插到
**当前前台窗口的下方** —— 可见、可切换、不遮挡当前工作。前台是桌面/任务栏时不插（否则会被桌面盖住）。
`AGENTDESK_SHOW_TOPMOST=1` 跳过本步。

实测（前台=豆包 `Chrome_WidgetWin_1`）：`show` 后 `EnumWindows` 序里前台在第 3 位、PiP 在第 5 位，
即正好在前台下面。

### 13.18 "主桌面光标被移来移去"：产品路径不动，是探针动的

结论用两种实测钉死：

1. `input.rs` 里唯一的 `SetCursorPos` 在 `Action::Move`（注入线程内，已 `SetThreadDesktop` 绑定到隐藏桌面），
   在非输入桌面上恒 `err=5`，失败被记录 —— 不碰用户光标。`start()` 还有两道保险（绑定失败硬停、
   绑定后 `GetCursorPos` 若成功说明其实在主桌面也硬停），并打印"桌面归属自检通过：GetCursorPos=err5"。
2. 对照实验：起实例后连续 20 秒以 60ms 采样 `GetCursorPos` + `GetLastInputInfo`，同时发 10 个 ctl 操作
   （`move 10 10` / `move 700 400` / `click` 等）。判据是"`idle` 增量与采样间隔对齐（±45ms）= 该窗口无真人输入"。
   结果：**286 个无输入窗口，光标位移 0 次**。

因此历史上看到的"光标乱跑"来自**取证探针自己调的 `SetCursorPos`**（测 `show` 位置时用过 300,300 / 3500,1900 等）。
另有一个容易误认的来源：PiP 里的 overlay 光标是自绘的，它跟着 `s.cursor` 走，与主桌面光标无关。

> 尺子教训：第一版判据只写 `idle 增长 > 30ms` 就判"无输入"，结果用户中途动一下鼠标也被算成"无输入期间光标被移动"，
> 差点误判成产品 bug。**判无输入必须用 Δidle ≈ Δt（实测采样间隔），不能用固定阈值。**

### 13.19 有的程序就是点不动：鼠标注入的真实边界

用户问"好像有的软件就是没法用？" —— 是的，这是**架构限制**，不是坐标没算对。

注入走的是 `PostMessage`（往目标窗口投 `WM_MOUSEMOVE` / `WM_LBUTTONDOWN` / `WM_LBUTTONUP`），
因为隐藏桌面不是**输入桌面**，`SendInput` / `SetCursorPos` 在那儿恒 `err=5`。

实测（2026-12-02）：

| 目标 | 现象 |
|---|---|
| `editwin` 靶标、记事本一类 Win32 控件 | 正常：点击有效，`type` 打进去 `read` 能读回 |
| 新版画图（`mspaint`，窗口类 `Afx:...`） | **完全无反应**：单击不画点，down+20 步 move+up 的完整拖拽序列也不画，点击前后帧 diff = 0 |
| UWP / WinUI / XAML（`Windows.UI.Core.CoreWindow`、`ApplicationFrameWindow`） | 同类问题（走 CoreWindow / Pointer 栈，不看 Win32 鼠标消息） |

**能绕开吗？** 现有三条路都不干净：
- `SendInput` 到隐藏桌面 → 需要先 `SwitchDesktop` 把它切成输入桌面 → 用户屏幕会闪/黑一下，**违反"不干扰主桌面"，否决**。
- `InitializeTouchInjection` / `InjectTouchInput` → 同样是会话级输入栈，目标桌面不是输入桌面就不投。
- UIAutomation → 能操作控件（对 XAML 也有效），但要手写 COM vtable（零依赖约束下约 400~600 行），是**下一阶段的事**，不是补丁。

**这一版做的事：把边界显式化，不做假绿。**

1. `click` 的返回值里带上**实际命中的窗口类名**；命中 `Afx:*` / `Windows.UI.Core.CoreWindow` /
   `ApplicationFrameWindow` 时追加一句提示：
   ```
   ok click (900,500) → 目标窗口 (1552,863)，点击 1 次；注意：点击落到的窗口类
   Afx:00007FF745290000:8 常忽略合成鼠标消息，点了可能没反应（已知边界，见 README 13.19）
   ```
   类名取自**注入线程**实际命中的最内层子窗口（`input::LAST_HIT_CLASS`）——
   `ctl` 线程不在那块桌面上，自己调 `ChildWindowFromPointEx` 只能拿到顶层窗口，看不出问题。
2. 冷启动时如果还没有帧，`click` 会 `capture::demand()` 再等 500ms 重试一次，
   不再误报"不在画面区"（实测 7 秒时 mspaint 首帧还没到）。

**没做的事（重要）**：曾经试过"点击前后比像素，画面没变就提示没生效"。这个判据**不能进产品** ——
单次点击画面不变是正常的（焦点转移、插入符移动不一定产生像素差），在自家 `editwin` 靶标上就误报过一次。
假红比不说更糟。宁可只按窗口类提示，也不做像素级猜测。

### 13.20 留边点击不再静默丢弃

画面只占客户区的一部分：`dest=(66,0 1949x1258)`，而客户区是 2080x1368，左右留白 + 底部 110px 标签栏。
原来点在留边上直接"不命中"，用户体感就是"点了没反应、有错位"。

现在 `map_pointer()` 在留边会把点**贴合到最近的画面边缘**再换算，并打日志：

```
[map] (1109,1177) 在留边 → 贴合到 (1109,1164) 再算 = 目标(1839,1774)
```

底部标签栏带（`cy >= 画面高`）不贴合 —— 那是保留区，不能当成点击画面。
`AGENTDESK_CLICK_VERIFY` 已废弃（像素判据撤销）。

### 13.21 UIAutomation 通道：从"点不动"到"能用"（2026-12-02，本轮核心）

**问题定性**：13.19 只说得出"有的程序点不动"，说不清为什么、也没有出路。用户判定
"几乎只有系统自带的软件能用，这个完全是失败的"。实测矩阵把根因锁死在一句话上：

> 隐藏桌面**不是输入桌面**。`PostMessage` 出去的 `WM_LBUTTONDOWN` 只是往队列里塞一条消息，
> 它不改变线程的物理按键状态（`GetKeyState`）、不改变光标位置、不产生捕获。
> 凡是"按下"有语义的界面都不认它：画图的画布、UWP/XAML 的整个岛、任何读 `GetKeyState` 的自绘控件。

三条绕法只剩一条可用：

| 方案 | 结论 |
|---|---|
| `SendInput` | 要求当前线程在**输入桌面**，隐藏桌面恒 `err=5`；配 `SwitchDesktop` 会闪屏抢前台，已否决 |
| `InitializeTouchInjection` | 同样是会话级输入栈，同上 |
| **UIAutomation** | **进程间的辅助功能协议，不受输入桌面限制** —— 采用 |

**实现**（`src/uia.rs`，约 400 行，`windows` 0.58 crate）：

- `ElementFromHandle(hwnd)` 建根，`FindAll(TreeScope_Descendants, CreateTrueCondition())` 铺平子树，
  每个元素取 `CurrentBoundingRectangle`，命中规则是"包含该点且**面积最小**"。
- 命中后按 `InvokePattern` → `LegacyIAccessible.DoDefaultAction` 触发。
- **两个靠实测才发现的坑**：
  1. `ElementFromPoint` 查的是**输入桌面**。在隐藏桌面里调它，拿回来的是主桌面上同坐标的无关窗口
     （实测查计算器，拿回豆包窗口的 Chromium 元素，`name='那得先确认这是个真需求'`）。
     → 一律走 `ElementFromHandle`，绝不调 `ElementFromPoint`。
  2. `Legacy DoDefaultAction` 在**容器**上也返回 `S_OK`，但什么都不会发生。
     画图的白画布（Pane/Custom）就属于这种，会让我们误报"点成功"。
     → 加控件类型白名单 `is_interactive()`（Button/CheckBox/ComboBox/Hyperlink/ListItem/
     MenuItem/RadioButton/Slider/Spinner/TabItem/TreeItem/DataItem/SplitButton），容器一律不认。

**普通 `click` 改成 UIA 优先**：先按坐标走 UIA，找到可点控件就 Invoke（回执写明"经 UIA，
未经过鼠标消息"）；找不到（纯画布/自绘区/没有 provider）才退回 `PostMessage`。
`AGENTDESK_CLICK_UIA=0` 可强制走老路（排障用）。这样 agent 不用自己判断该用哪条通道。

**ctl 新增命令**（客户区坐标，内部 `resolve_screen()` 转屏幕坐标）：

```
ulist [N]          列出所有带名字的元素：序号 | 名称 | 类型 | 屏幕矩形
uclickname|ucn 名  按名字点（推荐）
uinfo X Y          该点是什么元素
uread X Y          读该点的值/文本
ureadname|urn 名   按名字读值/文本
uclick X Y / utype X Y 文本
```

**实测覆盖（2026-12-02，本机）**：

| 程序 | 类型 | 结果 |
|---|---|---|
| 计算器 | UWP / XAML | `ulist` 40 个按钮；`uclickname 7 → 加 → 8 → 等于`，`ureadname 结果` 得 **15** |
| 记事本 | Win11 单实例 UWP 化 | `ulist` 23 元素；`type` 打入 `hello123hello456`，状态栏"第 1 行，第 17 列" |
| 画图 | MFC / Afx Ribbon | `ulist` 65 元素（铅笔/橡皮擦/形状/颜色全在）；`uclickname 橡皮擦`、`用颜色填充` 帧哈希逐个变化，工具真的切了 |
| WinRAR | 经典 Win32 | 能启动，UIA 树正常 |
| gopeed | Electron / Chromium | `ulist` 35+ 元素，更新日志正文可整段读出 |

**剩下的真边界**（会不会有解，见 13.22）：

- **画布手绘**：画图白画布没有可 Invoke 的元素，`PostMessage` 又不带按键状态，画不出线。
  要画只有 `SwitchDesktop`，会闪屏抢前台 —— 不做。
- **画布抓帧**：画图的 Direct2D 画布用 `PrintWindow` 抓出来是**全黑**（Ribbon 正常）。
  这是抓帧后端的限制，不影响点击判断。

### 13.22 `--launch` 路径带空格且没加引号会启动失败（已修）

`--launch C:\Program Files\WinRAR\WinRAR.exe` 这种**没加引号**的写法，argv 会被空格拆成两段，
直接取 `argv[i+1]` 就变成 `C:\Program`，`CreateProcessW` 报 `err=2`。

本机上大多数第三方软件都装在 `Program Files` 下，这一步几乎是必踩的坑——
用户"第三方软件用不了"的体感，很可能有一部分就来自这里（程序根本没起来，PiP 里是空桌面）。

现在 `app_win.rs` 在 `--launch` 分支做路径拼接：**含分隔符但不是真实文件**时，
一段段吞入后续参数直到路径存在，并打日志：

```
[main] --launch 路径含空格且未加引号，已自动合并为 C:\Program Files\WinRAR\WinRAR.exe
```

只对含 `\` 或 `/` 的第一段做这件事，`--launch mspaint.exe foo` 这种"命令名 + 参数"不受影响。

