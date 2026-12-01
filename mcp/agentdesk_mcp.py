#!/usr/bin/env python3
"""AgentDesk MCP server（stdio，零第三方依赖）。

把 AgentDesk 的 ctl 命令暴露成 MCP tools。任何支持 stdio MCP 的客户端
（WorkBuddy / Claude Desktop / Cursor 等）加一段 mcpServers 配置即可用。

协议：MCP 2024-11-05（JSON-RPC 2.0 over stdio，换行分隔）。
启动前要先有一个 agentdesk 实例在跑（--no-gui 后台启动即可）。
"""
from __future__ import annotations

import json
import os
import sys
from pathlib import Path

_HERE = Path(__file__).resolve().parent
# 客户端有两个位置：仓库里在 tools/，打进 skill 后和本文件同目录
for _cand in (_HERE, _HERE.parent / "tools"):
    if (_cand / "agentdesk.py").exists():
        sys.path.insert(0, str(_cand))
        break
from agentdesk import Desk, _endpoint  # noqa: E402

PROTOCOL = "2024-11-05"
SERVER_INFO = {"name": "agentdesk-mcp", "version": "0.1.0"}

# (name, description, inputSchema) —— 一份手写表，避免运行时依赖 schema 文件位置。
TOOLS: list[dict] = [
    ("state", "查看任务数、显示号、PiP 尺寸、光标位置", {}),
    ("session", "查看会话名、实际 ctl 端口、私有目录", {}),
    ("tabs", "列出任务，* = 当前", {}),
    ("use", "切换任务；切换后所有 @eN 失效", {"task": {"type": "integer", "description": "任务号，从 1 起"}}),
    ("snapshot", "可交互树；@eN 跨快照稳定，[fN]=frame 号；full 展开结构，ax 看语义树，diff/wait 看变化", {"mode": {"type": "string", "enum": ["", "full", "ax", "diff", "wait"], "description": "快照模式"}}),
    ("click", "点 @eN 元素；危险动作按 policy 拦", {"ref": {"type": "string", "description": "@e1 或 @e1001（视觉格子）"}}),
    ("click!", "强制点危险动作（记日志；block 模式仍拒绝）", {"ref": {"type": "string"}}),
    ("type", "向 @eN 输入文本（支持中文）", {"ref": {"type": "string"}, "text": {"type": "string"}}),
    ("clickv", "点击后自动 diff", {"ref": {"type": "string"}}),
    ("typev", "输入后自动 diff", {"ref": {"type": "string"}, "text": {"type": "string"}}),
    ("fill", "批量填表：@e1 值 | @e2 值", {"spec": {"type": "string"}}),
    ("pin", "把页面内坐标钉成 @eN", {"x": {"type": "integer"}, "y": {"type": "integer"}, "label": {"type": "string"}}),
    ("goto", "导航并等加载完；受 allow 白名单约束；换页后编号失效", {"url": {"type": "string"}}),
    ("url", "当前地址 | 标题", {}),
    ("net", "网络请求与状态码", {"n": {"type": "integer", "description": "条数，默认 30"}}),
    ("netclear", "清空网络日志", {}),
    ("har", "导出 HAR 1.2 到文件", {"path": {"type": "string"}}),
    ("trace", "命令与回执轨迹", {"n": {"type": "integer"}}),
    ("replay", "逐行重放命令文件（仍走危险动作策略）", {"path": {"type": "string"}}),
    ("policy", "危险动作策略 off/warn/block/readonly", {"mode": {"type": "string", "enum": ["", "off", "warn", "block", "readonly"]}}),
    ("allow", "goto 域名白名单；空=不限制，reset=清空", {"hosts": {"type": "string", "description": "如 example.com,*.test.com 或 reset"}}),
    ("vshot", "视觉网格：给有内容的格子分配 @e1001+", {"cols": {"type": "integer"}, "rows": {"type": "integer"}}),
    ("vclick", "点视觉格子（@e1001+ 或老 @gN）", {"ref": {"type": "string"}}),
    ("fctx", "只看某个 frame 的快照；reset 恢复全部", {"frame": {"type": "string"}}),
    ("frame", "存帧图片到会话私有目录", {"tag": {"type": "string"}}),
    ("show", "显示 PiP", {}),
    ("hide", "收起 PiP", {}),
    ("help", "工具内自描述；help <命令> 看参数", {"cmd": {"type": "string"}}),
]


def build_tools() -> list[dict]:
    out = []
    for name, desc, props in TOOLS:
        required = [k for k in props if k not in ("mode", "label", "n", "cols", "rows", "cmd", "tag", "hosts")]
        out.append({
            "name": name,
            "description": desc,
            "inputSchema": {
                "type": "object",
                "properties": props,
                "required": required,
            },
        })
    return out


def join_args(name: str, a: dict) -> str:
    """把 MCP 的结构化参数拼成 ctl 的一行命令。"""
    order = {
        "use": ["task"],
        "snapshot": ["mode"],
        "click": ["ref"], "click!": ["ref"], "type": ["ref", "text"],
        "clickv": ["ref"], "typev": ["ref", "text"],
        "fill": ["spec"], "pin": ["x", "y", "label"],
        "goto": ["url"], "net": ["n"], "har": ["path"],
        "trace": ["n"], "replay": ["path"], "policy": ["mode"],
        "allow": ["hosts"], "vshot": ["cols", "rows"], "vclick": ["ref"],
        "fctx": ["frame"], "frame": ["tag"], "help": ["cmd"],
    }
    parts = []
    for k in order.get(name, []):
        v = a.get(k)
        if v is None or v == "":
            continue
        parts.append(str(v).lower() if isinstance(v, bool) else str(v))
    return " ".join(parts)


def run_command(name: str, a: dict) -> str:
    allowed = {t[0] for t in TOOLS} | {"quit"}
    if name not in allowed:
        return f"err 未知命令 {name}"
    try:
        d = Desk()
        return str(d.cmd(name + (" " + join_args(name, a) if a else "")))
    except Exception as e:  # noqa: BLE001 - MCP 层要把任何失败转成 text content
        return f"err MCP 调用失败：{e}"


def reply(id_, result):
    return {"jsonrpc": "2.0", "id": id_, "result": result}


def error(id_, code, message):
    return {"jsonrpc": "2.0", "id": id_, "error": {"code": code, "message": message}}


def handle(msg: dict) -> dict | None:
    method = msg.get("method")
    id_ = msg.get("id")
    if method == "initialize":
        return reply(id_, {
            "protocolVersion": PROTOCOL,
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": SERVER_INFO,
        })
    if method in ("notifications/initialized", "initialized"):
        return None
    if method == "ping":
        return reply(id_, {})
    if method == "tools/list":
        return reply(id_, {"tools": build_tools()})
    if method == "tools/call":
        p = msg.get("params") or {}
        name = p.get("name", "")
        args = p.get("arguments") or {}
        text = run_command(name, args)
        return reply(id_, {
            "content": [{"type": "text", "text": text}],
            "isError": text.startswith("err ") or text.startswith("err"),
        })
    if id_ is not None:
        return error(id_, -32601, f"unknown method: {method}")
    return None


def main() -> None:
    try:
        _endpoint()  # 启动前就发现不了实例的话，早失败早说
    except RuntimeError as e:
        print(f"[agentdesk-mcp] {e}", file=sys.stderr, flush=True)
        sys.exit(1)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError as e:
            out = error(None, -32700, f"parse error: {e}")
        else:
            out = handle(msg)
        if out is not None:
            sys.stdout.write(json.dumps(out, ensure_ascii=False) + "\n")
            sys.stdout.flush()


if __name__ == "__main__":
    main()
