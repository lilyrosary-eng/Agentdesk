#!/usr/bin/env python3
"""AgentDesk 控制端。只做三件事：找 token、鉴权、发一行命令。

用法：
    from agentdesk import Desk
    d = Desk()                       # 自动找当前实例
    print(d.cmd("snapshot"))
    print(d.cmd("click @e3"))

    # 命令行
    python3 tools/agentdesk.py snapshot
    python3 tools/agentdesk.py click @e2

多实例时用 AGENTDESK_PID 或 Desk(port=..., token=...) 指定。
回执以 `<END:agentdesk>` 行结束——不靠"凑够两行换行"猜。
"""
from __future__ import annotations

import json
import os
import socket
import sys
from pathlib import Path

STATE = Path(os.environ.get("AGENTDESK_STATE", "/tmp/agentdesk"))
END = "<END:agentdesk>"


def _endpoint() -> tuple[int, str]:
    """优先读固定入口 current.json；老版本没有就按 pid 文件找。"""
    cur = STATE / "current.json"
    if cur.exists():
        try:
            d = json.loads(cur.read_text())
            return int(d["port"]), d["token"]
        except (ValueError, KeyError, OSError):
            pass
    forced = os.environ.get("AGENTDESK_PID")
    if forced:
        port = int((STATE / f"ctl_port_{forced}.txt").read_text().split(":")[-1])
        token = (STATE / f"ctl_token_{forced}.txt").read_text().strip()
        return port, token
    cands = []
    for f in STATE.glob("ctl_token_*.txt"):
        try:
            pid = int(f.stem.rsplit("_", 1)[1])
        except (ValueError, IndexError):
            continue
        pf = STATE / f"ctl_port_{pid}.txt"
        if pf.exists():
            cands.append((
                f.stat().st_mtime,
                int(pf.read_text().split(":")[-1]),
                f.read_text().strip(),
            ))
    if not cands:
        raise RuntimeError(f"没找到 {STATE} 下的实例，AgentDesk 还没起来")
    _, port, token = max(cands)
    return port, token


class Desk:
    def __init__(self, port: int | None = None, token: str | None = None, timeout: float = 90.0):
        if port is None or token is None:
            p, t = _endpoint()
            port = p if port is None else port
            token = t if token is None else token
        self.port = port
        self.token = token
        self.timeout = timeout

    @staticmethod
    def _read_reply(s: socket.socket, buf: bytearray) -> str:
        lines: list[str] = []
        while True:
            while b"\n" in buf:
                raw, rest = bytes(buf).split(b"\n", 1)
                buf[:] = rest
                line = raw.decode(errors="replace")
                if line.startswith(END):
                    return "\n".join(lines)
                lines.append(line)
            chunk = s.recv(65536)
            if not chunk:
                return "\n".join(lines)
            buf.extend(chunk)

    def cmd(self, command: str) -> str:
        """一条命令一次连接；按 END 标记精确取回执，不猜行数。"""
        s = socket.create_connection(("127.0.0.1", self.port), timeout=5)
        s.settimeout(self.timeout)
        buf = bytearray()
        try:
            s.sendall(f"auth {self.token}\n{command}\n".encode())
            self._read_reply(s, buf)  # 握手回执
            return self._read_reply(s, buf)
        finally:
            s.close()


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(2)
    print(Desk().cmd(" ".join(sys.argv[1:])))
