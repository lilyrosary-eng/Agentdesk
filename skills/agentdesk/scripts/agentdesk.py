#!/usr/bin/env python3
"""AgentDesk 控制端。

用法：
    from agentdesk import Desk
    d = Desk()                       # 自动找当前实例
    print(d.cmd("snapshot"))
    print(d.cmd("click @e3"))

    # 一轮多条命令：复用一条连接，只握手一次
    with Desk() as d:
        for line in d.batch(["snapshot", "click @e2", "url"]):
            print(line)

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


class Reply:
    """统一回执：不管命令原本返回 ok/纯数据，agent 只看 kind 和 text。

    print(reply) 仍然是原文，旧脚本不用改。
    """

    def __init__(self, text: str):
        self.text = text.strip()
        if self.text.startswith("err ") or self.text == "err":
            self.kind = "err"
        elif self.text.startswith("ok ") or self.text == "ok":
            self.kind = "ok"
        else:
            self.kind = "data"
        self.ok = self.kind != "err"

    def __str__(self) -> str:
        return self.text

    def __repr__(self) -> str:
        return f"<Reply {self.kind}: {self.text[:80]}>"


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
    """单条 cmd() 保持"一次一连接"的老语义；with 块内复用连接。"""

    def __init__(self, port: int | None = None, token: str | None = None, timeout: float = 90.0):
        if port is None or token is None:
            p, t = _endpoint()
            port = p if port is None else port
            token = t if token is None else token
        self.port = port
        self.token = token
        self.timeout = timeout
        self._sock: socket.socket | None = None
        self._buf = bytearray()
        self._authed = False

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

    def _ensure(self) -> socket.socket:
        if self._sock is None:
            self._sock = socket.create_connection(("127.0.0.1", self.port), timeout=5)
            self._sock.settimeout(self.timeout)
            self._buf = bytearray()
            self._authed = False
        return self._sock

    def _send_one(self, command: str) -> str:
        s = self._ensure()
        s.sendall(f"{command}\n".encode())
        return self._read_reply(s, self._buf)

    def cmd(self, command: str) -> Reply:
        """返回统一 Reply（kind=ok/data/err）；print 出来仍是原文。"""
        if self._sock is not None:
            return Reply(self._send_one(command))
        s = self._ensure()
        try:
            s.sendall(f"auth {self.token}\n{command}\n".encode())
            self._read_reply(s, self._buf)  # 握手回执
            return Reply(self._read_reply(s, self._buf))
        finally:
            self.close()

    def batch(self, commands: list[str]) -> list[Reply]:
        """一条连接跑完所有命令，只握手一次。"""
        s = self._ensure()
        if not self._authed:
            s.sendall(f"auth {self.token}\n".encode())
            hello = self._read_reply(s, self._buf)
            if "需要 auth" in hello:
                raise RuntimeError(hello)
            self._authed = True
        return [Reply(self._send_one(c)) for c in commands]

    def close(self) -> None:
        if self._sock is not None:
            try:
                self._sock.close()
            finally:
                self._sock = None
                self._buf = bytearray()
                self._authed = False

    def __enter__(self) -> "Desk":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(2)
    print(Desk().cmd(" ".join(sys.argv[1:])))
