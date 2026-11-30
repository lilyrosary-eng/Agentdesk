# AgentDesk — Windows「独立桌面 Agent」Rust 原型

一块**永远不成为输入桌面**的隐藏桌面，程序在里面真跑，用户在主桌面上通过一个小窗看它、点它、打字给它。
Agent 的光标、焦点、前台窗口都活在那块桌面里，**不抢用户的键鼠**，任务切走也不会被打断（锁屏同理）。

原型已经端到端跑通：建桌面 → 隔离桌面里启动 notepad → `PrintWindow` 抓帧 → 渲染进 PiP 小窗 →
消息注入把 `hello agentdesk` 打进隔离桌面的记事本（`--selftest` 回读控件文本长度 = 15，并落帧留证）。

---

## 1. 运行

```powershell
cargo build --manifest-path "D:\新建文件夹 (9)\agentdesk\Cargo.toml"
.\target\debug\agentdesk.exe                              # 默认在隔离桌面里开 notepad
.\target\debug\agentdesk.exe --launch calc.exe            # 换目标程序
.\target\debug\agentdesk.exe --selftest                    # 自动自检：打字 + 回读长度 + 落帧
```

窗口内快捷键：`F8` 重新聚焦目标窗口，`F9` 手动存一帧，`Alt+F4` 退出。
全量日志与落帧都在 `%TEMP%\agentdesk\`：`agentdesk.log`、`frame_auto20.bmp`、`frame_selftest.bmp`…

## 2. 架构

```
主桌面（用户的）                          Agent 桌面（WinSta0\AgentDesk-<pid>）
┌───────────────────────────┐            ┌──────────────────────────────────┐
│ PiP 窗口 1100x720          │            │ notepad.exe（正常窗口、正常消息循环）│
│  ├ 帧缓冲（SHARED 互斥量） │◀──抓帧────│  PrintWindow(PW_RENDERFULLCONTENT) │
│  ├ 蓝色虚拟光标（不显示系统光标）│         └──────────────────────────────────┘
│  └ 鼠标/键盘 → Action ─────┼──注入────▶ 窗口绑定线程：定位 hwnd → PostMessage
└───────────────────────────┘
```

| 文件 | 职责 |
|---|---|
| `win.rs` | 全部 Win32 FFI 手写声明（零第三方 crate） |
| `desktop.rs` | `CreateDesktopW` 建桌面、`lpDesktop` 起进程、窗口枚举/子控件枚举 |
| `capture.rs` | 抓帧线程：找可见顶层窗口 → `PrintWindow` → `GetDIBits` → 写共享帧 |
| `input.rs` | 注入线程：先 `SetThreadDesktop` 绑桌面，再按消息路径投递 |
| `frame.rs` | 共享帧结构 + 手写 BMP 落盘（`WM_APP+1` 通知重绘） |
| `main.rs` | PiP 窗口、消息循环、坐标反算（letterbox）、自检 |

## 3. 三条注入路径（关键结论）

| 路径 | 结论 |
|---|---|
| `SendInput` / `mouse_event` | **在隐藏桌面上必然失败**，`GetLastError()=5 ACCESS_DENIED`。它只往**当前会话的输入桌面**注射，`SetThreadDesktop` 成功也没用 |
| `PostMessage`（本原型采用） | 可用。绕过输入队列，不要求桌面是活动桌面；代价是对只认 RawInput / 只吃真实设备事件的程序（游戏、部分 Electron 壳）无效 |
| 虚拟 HID / 注入驱动 | 能覆盖上一条的所有场景，但需要签名驱动；那是另一条工程量，不属于用户态原型 |

`SendInput` 第一次返回 5 时自动**一次性降级**为消息注入并打日志，不再每帧重试。

### 定向到内层控件（两个必须做对的细节）

1. **鼠标**：投 `WindowFromPoint` 命中的**最内层窗口**，不是顶层窗口。
2. **键盘**：投目标线程 `GetGUIThreadInfo().hwndFocus` 的**焦点控件**。

往顶层窗口投 `WM_CHAR`，记事本一个字都不插——输入在 `Edit` 子控件上。
这两个定位都必须在**绑定到目标桌面的线程**里做，否则拿不到隐藏桌面的窗口。

### 一个字插两遍的坑（本次修掉）

症状：`hello agentdesk`（15 字符）打进去变成 `hheelllloo aaggeennttddeesskk`（30 字符），文本长度 15→30。

隔离过程：打印每次投递（15 次，`ok=1`）→ 排除我方重投；关掉 `SendInput`、关掉抓帧线程、换
`SendMessage` 都照样重复 → 问题在**目标侧**。最终定位：**给可打印键额外投的那条 `WM_KEYUP`，
经典 `Edit` 会当成第二次插入**。

修法：可打印键（字母/数字/空格/回车/Tab/退格）只投 `WM_CHAR`，**不补 KEYUP**；
方向键、F 键、修饰键等仍走 `WM_KEYDOWN/WM_KEYUP`。修完回读长度 = 15，画面为 `hello agentdesk`。

## 4. 踩过的坑（都已在代码/日志里留痕）

1. 子进程不加 `CREATE_NEW_CONSOLE`，控制台程序会挂到父进程控制台上，**根本不在自己桌面建窗口**。
2. `CreateDesktopW` 遇到**同名桌面直接返回旧句柄**，会把上一轮没清干净的窗口一起继承 → 桌面名带 pid。
3. `SetThreadDesktop` 必须在**还没创建过任何窗口**的线程里调用。
4. 没有 `PW_RENDERFULLCONTENT=0x2`，很多窗口抓出来是空白或只有边框。
5. 记事本这类程序不吃顶层窗口的 `WM_CHAR`，必须定向到 `Edit`。
6. 桌面坐标系是**该桌面自己的分辨率**（本机 3840x2160），不是主窗口坐标，PiP 里要做 letterbox 反算。
7. 强杀进程会跳过清理，留下孤儿子进程 → 正常退出走 `WaitForSingleObject(300ms)` → `TerminateProcess` → `CloseDesktop`。

## 5. 开销账本（"像只开了一个"到底有多重）

实测（本机 Win11，debug 构建，notepad 目标，抓帧 20fps、帧 2880x1335）：

| 项 | 数值 |
|---|---|
| 本体 exe | ~302 KB，零依赖 |
| 进程内存 | 工作集 ~46 MB（其中帧缓冲 ~15 MB） |
| CPU | 5 秒内消耗 ~1.0 s ≈ 单核 20%（debug + 每帧整窗 `PrintWindow`） |
| 桌面对象 | 一块内核桌面对象（几 KB 级），**不额外起服务/驱动/虚拟机** |

结论：跑起来和"多开一个窗口"是同量级；成本主要在**整窗抓帧**，不在隔离本身。
降成本的路子（下一步）：脏矩形增量、`DwmGetWindowAttribute`/共享纹理零拷贝、按需降帧、
release 构建。

## 6. 下一步：多任务各自独立、又共享的桌面

目标形态：任务 A、任务 B 各有自己的桌面（互不抢焦点、互不干扰），但**共享一份只读的系统/应用底座**，
体感上"只多开了一个"。

- **每任务一块桌面 + 一条注入线程**：天然隔离（各有一颗光标、一个前台、一个键盘焦点）。这是 Windows 现成能力。
- **共享只读层**：镜像/只读挂载层由宿主统一供给，任务桌面只挂写时复制（CoW）的上层。用户态可先用
  "同一份安装目录 + 每任务独立用户配置目录"近似；真正的共享镜像层需要 minifilter 或容器/沙箱（要驱动签名）。
- **共享一条"真实性"通道**：锁屏/切走后任务继续跑，靠的是"桌面从不成为输入桌面"，不是靠抢焦点。

## 7. 已知限制

- 只验证了**经典 Win32 控件**（notepad 的 `Edit`）。RichEdit/UWP/WinUI、Chromium 系（Electron）对消息注入的接受度不同，需要逐个实测。
- 游戏、带反作弊、只认 RawInput 的程序：必须上虚拟 HID / 驱动。
- 抓帧是整窗 `PrintWindow`，高分辨率 + 高帧率时 CPU 明显；GPU 加速窗口偶发黑帧。
- 交互式鼠标路径（PiP 里点击 → 命中内层控件）已实现，但自动化验证目前只覆盖键盘；鼠标需人工点验。
- 单任务单窗口。多窗口/多任务编排、UIA 语义操作、文本整串插入（`EM_REPLACESEL`）都还没做。

## 8. 与"豆包工作 · 虚拟桌面"的对照

调研结论见同目录 `..\豆包虚拟桌面调研与复刻方案.md`：豆包是**同会话隐藏桌面 + PiP 内转发**这一条路
（本机取证未见任何字节驱动/服务），不抢键鼠、可接管、锁屏也能干活，与本原型同一族实现；
差别在于它做了完整的 UIA 语义层、多任务编排与产品化封装，本原型只做到"看得见 + 打得进"。
