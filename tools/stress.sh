#!/usr/bin/env bash
# 压力测试：后台不抢前台 + 多实例并发隔离 + 单实例多任务不串台 + 高并发命令 + 资源回收。
# 用法：AGENTDESK_XVFB=/path/to/Xvfb tools/stress.sh
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

XVFB="${AGENTDESK_XVFB:-$(command -v Xvfb || true)}"
[ -n "$XVFB" ] || { echo "FAIL 找不到 Xvfb"; exit 1; }
BIN="$PWD/target/release/agentdesk"
[ -x "$BIN" ] || { echo "FAIL 先 cargo build --release"; exit 1; }
HOST_DISPLAY="${DISPLAY:-:0}"

PIDS=()
cleanup() {
  # 绝不按进程名全局杀。用户主桌面上可能正跑着 agentdesk 或 msedge，
  # pkill -x 会连它们一起收掉（实测把用户的 Edge 关了）。
  # 只杀本脚本记录下来的 PID；进程组留给 agentdesk 自己的 die_with_parent。
  for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done
  PIDS=()
  sleep 0.5
}
trap cleanup EXIT
cleanup

host_state() {
  DISPLAY="$HOST_DISPLAY" xprop -root _NET_ACTIVE_WINDOW _NET_CLIENT_LIST 2>/dev/null \
    | sed 's/0x[0-9a-f]*/WIN/g' | sort | tr '\n' ' ' || true
}

echo "=== 1/5 主桌面不被抢 ==="
BEFORE=$(host_state)
for n in a b c; do
  AGENTDESK_XVFB="$XVFB" "$BIN" --session "stress_$n" --launch xterm --no-gui \
    >"/tmp/stress_$n.log" 2>&1 &
  PIDS+=($!)
done
sleep 6
AFTER=$(host_state)
echo "  主桌面 before: ${BEFORE:0:100}"
echo "  主桌面 after : ${AFTER:0:100}"
[ "$BEFORE" = "$AFTER" ] || { echo "FAIL 主桌面窗口/焦点被改动"; exit 1; }
# 前台进程名不能变成 agentdesk（--no-gui 不建 PiP 窗口）
[ -z "$(DISPLAY="$HOST_DISPLAY" xwininfo -root -children 2>/dev/null | grep -i agentdesk || true)" ] \
  || { echo "FAIL 主桌面出现 AgentDesk 窗口"; exit 1; }
echo "PASS 三个后台实例没碰主桌面（焦点/窗口列表不变）"

echo "=== 2/5 多实例端口/会话/目录隔离 ==="
python3 - <<'PY'
import json, os, socket
from pathlib import Path
st = Path("/tmp/agentdesk")
seen = set()
for name in ("stress_a", "stress_b", "stress_c"):
    # 每个会话自己的目录；入口文件按 pid 找
    toks = list(st.glob("ctl_token_*.txt"))
    found = None
    for t in toks:
        pid = int(t.stem.rsplit("_", 1)[1])
        p = st / f"ctl_port_{pid}.txt"
        if not p.exists():
            continue
        port = int(p.read_text().split(":")[-1])
        s = socket.create_connection(("127.0.0.1", port), 3); s.settimeout(10)
        s.sendall((f"auth {t.read_text().strip()}\nsession\n").encode())
        buf = b""
        while buf.count(b"<END:agentdesk>") < 2:
            x = s.recv(4096)
            if not x: break
            buf += x
        s.close()
        rep = buf.decode().split("<END:agentdesk>")[1].strip()
        if name in rep:
            found = (pid, port, rep)
            break
    assert found, f"没找到会话 {name}"
    pid, port, rep = found
    assert port not in seen, f"端口撞了 {port}"
    seen.add(port)
    assert f"/sessions/{name}" in rep, rep
    print(f"  {name}: pid={pid} port={port}")
print("PASS 三实例端口/会话目录互不重叠")
PY

echo "=== 3/5 单实例多任务输入不串台 ==="
# 用第四个实例，3 个任务；各任务打不同的字，再逐个回报
AGENTDESK_XVFB="$XVFB" "$BIN" --session stress_multi --tasks 3 --launch xterm --no-gui \
  >/tmp/stress_multi.log 2>&1 &
MPID=$!
PIDS+=($MPID)
sleep 6
python3 - "$MPID" <<'PY'
import sys, socket, time
from pathlib import Path
pid = sys.argv[1]
st = Path("/tmp/agentdesk")
token = (st / f"ctl_token_{pid}.txt").read_text().strip()
port = int((st / f"ctl_port_{pid}.txt").read_text().split(":")[-1])
s = socket.create_connection(("127.0.0.1", port), 3); s.settimeout(30)
buf = bytearray()
def cmd(c):
    s.sendall((c + "\n").encode())
    out = []
    while True:
        while b"\n" in buf:
            raw, rest = bytes(buf).split(b"\n", 1); buf[:] = rest
            line = raw.decode(errors="replace")
            if line.startswith("<END:agentdesk>"):
                return "\n".join(out)
            out.append(line)
        d = s.recv(65536)
        if not d: return "\n".join(out)
        buf.extend(d)
s.sendall(f"auth {token}\n".encode()); cmd("")  # 吃掉握手回执
tabs = cmd("tabs")
assert "共 3 个任务" in tabs, tabs
print("  ", tabs.replace("\n", " | ")[:120])
# 逐任务输入不同的 shell 命令，让各自写专属标记文件。`url` 是浏览器命令，
# xterm 任务要用"文件里写了什么"来判串台——标题不一定随输入变化。
for i, word in enumerate(("ALPHA", "BRAVO", "CHARLIE"), 1):
    assert "ok" in cmd(f"use {i}"), f"use {i} 失败"
    marker = f"/tmp/stress_marker_{i}"
    Path(marker).unlink(missing_ok=True)
    assert "ok" in cmd(f"type echo {word} > {marker}"), f"type {word} 失败"
    assert "ok" in cmd("key enter"), "enter 失败"
    time.sleep(0.3)
    assert Path(marker).read_text().strip() == word, \
        f"任务{i}标记不对: {Path(marker).read_text()!r}（可能串台）"
print("PASS 3 任务各自收到输入，标记文件证明不串台")
s.close()
PY

echo "=== 4/5 高并发命令（32 连接 × 20 条）==="
python3 - "$MPID" <<'PY'
import sys, socket, concurrent.futures as cf
from pathlib import Path
pid = sys.argv[1]
st = Path("/tmp/agentdesk")
token = (st / f"ctl_token_{pid}.txt").read_text().strip()
port = int((st / f"ctl_port_{pid}.txt").read_text().split(":")[-1])

def worker(k):
    s = socket.create_connection(("127.0.0.1", port), 5); s.settimeout(20)
    buf = bytearray()
    def read():
        out = []
        while True:
            while b"\n" in buf:
                raw, rest = bytes(buf).split(b"\n", 1); buf[:] = rest
                line = raw.decode(errors="replace")
                if line.startswith("<END:agentdesk>"):
                    return "\n".join(out)
                out.append(line)
            d = s.recv(65536)
            if not d: return "\n".join(out)
            buf.extend(d)
    s.sendall(f"auth {token}\n".encode()); read()
    ok = 0
    for j in range(20):
        cmd = ("state", "tabs", "session", "trace 1", "help snapshot")[j % 5]
        s.sendall((cmd + "\n").encode())
        r = read()
        if r and not r.startswith("err "):
            ok += 1
    s.close()
    return ok

with cf.ThreadPoolExecutor(max_workers=32) as ex:
    results = list(ex.map(worker, range(32)))
total = sum(results)
assert total == 640, f"640 条命令只成功 {total}"
print(f"PASS 32 并发 × 20 条 = {total} 条全部成功")
PY

echo "=== 5/5 资源回收 ==="
# 只杀多任务实例，看子进程/线程有没有残留
kill "$MPID" 2>/dev/null || true
sleep 2
LEFT_X=$(pgrep -c -x xterm 2>/dev/null || true)
LEFT_X=${LEFT_X:-0}
# 系统里本来可能有别的 xterm，只记录不硬断言；断言 agentdesk 自己退出干净
[ "$(pgrep -c -x agentdesk 2>/dev/null || true)" = "3" ] || {
  echo "FAIL 多任务实例退出后 agentdesk 数量不对"; exit 1; }
echo "  剩余 agentdesk 3（另外三个 stress 实例仍在），xterm 总数 $LEFT_X"
echo "PASS 进程回收正常"

echo "==== 压力测试全部通过 ===="
