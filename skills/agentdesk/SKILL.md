---
name: agentdesk
description: 通过独立虚拟桌面操控 GUI 程序（浏览器/桌面应用），不抢用户前台键鼠。当用户要求打开网页/应用并点击、填表、抓取页面语义、查网络请求、多任务并行操作，或提到 AgentDesk/独立桌面/CDP 控制时使用。提供 28 个 MCP tools 与 Python 客户端两种调用方式。
agent_created: true
---

# AgentDesk skill

让 agent 在一块**独立虚拟桌面**里操作 GUI：浏览器、xterm、桌面应用都行；用户的主桌面焦点/窗口/键鼠不受影响。

## 何时用

- 要真实点击/填写网页，而不只是读 HTML
- 要看“计算后的”可访问语义（`aria-labelledby`、AX 树）或网络请求
- 要同时跑多个互不干扰的桌面任务
- 用户提到 AgentDesk、独立桌面、CDP 语义快照

## 两种接入方式

### 方式 A：MCP（推荐，零依赖）

在 MCP 客户端配置里加（路径换成实际位置）：

```json
{
  "mcpServers": {
    "agentdesk": {
      "command": "python3",
      "args": ["/absolute/path/to/skills/agentdesk/scripts/agentdesk_mcp.py"]
    }
  }
}
```

启动前必须先有一个 agentdesk 实例在跑。常用 MCP tools：`snapshot` / `snapshot ax` / `click` / `type` / `net` / `har` / `state` / `vshot` / `fctx` / `policy` / `help`。

### 方式 B：Python 客户端

```python
import sys
sys.path.insert(0, "/absolute/path/to/skills/agentdesk/scripts")
from agentdesk import Desk

with Desk() as d:                 # 自动读 /tmp/agentdesk/current.json
    print(d.cmd("snapshot"))      # 返回 Reply，.kind = ok/data/err
    print(d.cmd("click @e2"))
    results = d.batch(["state", "snapshot", "url"])   # 一条连接多命令
```

## 没有 Xvfb 的机器

```bash
./agentdesk --session web --headless --browser https://example.com --no-gui
```

`--headless` 不需要 Xvfb，浏览器用 `--headless=new` + CDP。
可用：`snapshot` / `click @eN` / `type @eN` / `goto` / `net` / `har` / `fctx` / `policy`。
不可用（会明确报错）：`state` / `read` / `key` / `vshot` / `frame` / `pin`（依赖 X11）。

浏览器发现按**内核行为**而非名字：以 DevToolsActivePort 是否出现判定 Chromium 内核，
所以 360/搜狗/QQ/傲游等 Chromium 套壳都能用。显式指定用 `AGENTDESK_BROWSER=/path/to/browser`。
Firefox 走 WebDriver BiDi（另一套协议）：`--engine bidi` + `AGENTDESK_BROWSER=<真实二进制路径>`，
已对齐 snapshot/click/type/goto/net/har/fctx 等命令。注意 wrapper 脚本会抢你的 profile，必须指定真实二进制。

## 一键浏览器切换（推荐）

```bash
./agentdesk browser list       # 发现 + 标内核/wrapper
./agentdesk browser use firefox
./agentdesk browser start https://example.com
./agentdesk browser doctor     # 冒烟自检
```

自动选协议（Gecko→BiDi，Chromium→CDP）、默认 headless、自动绕过 wrapper 陷阱。

## 启动实例（后台）

```bash
./agentdesk --session work --launch xterm --no-gui
./agentdesk --session web  --browser https://example.com --no-gui
./agentdesk --session many --tasks 3 --launch xterm --no-gui
```

`--no-gui` = 不建 PiP 窗口、不抓全局热键，主桌面完全不被碰。每个实例独立 Xvfb 显示、ctl 端口、会话目录。依赖：Xvfb（`apt install xvfb`），浏览器任务另需 Chromium/Edge。

## 标准操作流程

1. `state` / `tabs` 确认实例和任务
2. `snapshot`（或 `snapshot ax` 看语义树）拿到 `@eN`
3. `click @eN` / `type @eN 文本`；回执自带 url/title 变化和 JS 异常
4. DOM 变了就重新 `snapshot`；换页/切任务后旧编号会明确失效
5. 非浏览器应用：`vshot` 生成 `@e1001+` 视觉格子，同样用 `click`
6. 出问题查 `net` / `trace` / `har` / `frame`

## 关键约定

- 编号：`@e1..1000` = 语义元素；`@e1001+` = 视觉网格格子；都用 `click`
- 安全：`policy` 默认 `warn`（危险动作拦下可 `click!` 强制），`readonly` 全通道只读，`allow` 限制 goto 域名
- 危险动作不要擅自 `click!`；先告诉用户得到了什么确认
- 详细命令表见 `references/ctl_schema.json`

## 常见坑

- “err 还没有 snapshot” → 先发 `snapshot`
- “@eN 已过期” → 切任务/换页后必须重新 snapshot
- 连接报 `err 连接数已达上限 32` → 用 `with Desk() as d: d.batch([...])` 复用连接
- 浏览器没起来 → 确认 `--browser` 参数和 `--no-gui` 一起用，实际端口在 `session` 命令里看
