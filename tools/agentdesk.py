#!/usr/bin/env python3
"""AgentDesk 控制端。只做三件事：找 token、鉴权、发一行命令。

用法：
    from agentdesk import Desk
    d = Desk()                       # 自动找最新的实例
    print(d.cmd("snapshot"))
    print(d.cmd("click @e3"))

    # 命令行
    python3 tools/agentdesk.py snapshot
    python3 tools/agentdesk.py click @e2

多实例时用 AGENTDESK_PID 或 Desk(port=..., token=...) 指定。
"""
from __future__ import annotations

import os
import socket
import sys
from pathlib import Path

STATE = Path(os.environ.get("AGENTDESK_STATE", "/tmp/agentdesk"))


def _newest(kind: str) -> tuple[int, str]:
    """从 ctl_port_<pid>.txt / ctl_token_<pid>.txt 里取最新实例的 (pid, 值)。"""
    cands = []
    for f in STATE.glob(f"ctl_{kind}_*.txt"):
        try:
            pid = int(f.stem.rsplit("_", 1)[1])
        except (ValueError, IndexError):
            continue
        cands.append((f.stat().st_mtime, pid, f.read_text().strip()))
    if not cands:
        raise RuntimeError(f"没找到 {STATE}/ctl_{kind}_*.txt，AgentDesk 还没起来")
    _, pid, value = max(cands)
    return pid, value


class Desk:
    def __init__(self, port: int | None = None, token: str | None = None, timeout: float = 90.0):
        forced_pid = os.environ.get("AGENTDESK_PID")
        if forced_pid:
            if port is None:
                port = int((STATE / f"ctl_port_{forced_pid}.txt").read_text().split(":")[-1])
            if token is None:
                token = (STATE / f"ctl_token_{forced_pid}.txt").read_text().strip()
        if port is None:
            port = int(_newest("port")[1].split(":")[-1])
        if token is None:
            token = _newest("token")[1]
        self.port = port
        self.token = token
        self.timeout = timeout

    def cmd(self, command: str) -> str:
        """一条命令一次连接；ctl 的回执以换行结束，可能有多行。"""
        s = socket.create_connection(("127.0.0.1", self.port), timeout=5)
        s.settimeout(self.timeout)
        try:
            s.sendall(f"auth {self.token}\n{command}\n".encode())
            data = b""
            while True:
                chunk = s.recv(65536)
                if not chunk:
                    break
                data += chunk
                if data.count(b"\n") >= 2 and (data.endswith(b"\n") or len(chunk) < 65536):
                    break
        finally:
            s.close()
        text = data.decode(errors="replace").strip()
        lines = text.split("\n")
        return "\n".join(lines[1:]) if lines and lines[0].startswith("ok authenticated") else text


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(2)
    print(Desk().cmd(" ".join(sys.argv[1:])))
