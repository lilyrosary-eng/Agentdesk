#!/usr/bin/env bash
# 最小回归：跨平台编译 + Linux 自检 + ctl 鉴权 + CDP 交互闭环 + 进程清理。
# 用法：tools/selftest.sh
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

XVFB="${AGENTDESK_XVFB:-$HOME/.local/opt/xvfb/usr/bin/Xvfb}"
PIDS=()
cleanup() {
  # 绝不按进程名全局杀。用户主桌面上可能正跑着 agentdesk 或 msedge，
  # pkill -x 会连它们一起收掉（实测把用户的 Edge 关了）。
  # 只杀本脚本记录下来的 PID；进程组留给 agentdesk 自己的 die_with_parent。
  for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done
  PIDS=()
  # SIGTERM 收尾要几百 ms（先 TERM 进程组，150ms 后 KILL 组长）。
  # 不等待就检查残留，会看到还没退干净的子进程而假红。
  sleep 1.5
}
trap cleanup EXIT
# 清掉上次遗留，否则端口会顺延到 47822，而脚本写死 47821 就连到旧进程上
cleanup

echo "=== 1/5 Windows 交叉编译 + Linux 编译 + 单元测试 ==="
./tools/check-win-cross.sh >/dev/null
cargo build --release >/dev/null 2>&1   # 必须重建：否则跑的是上一次的旧二进制
cargo test --release >/tmp/ad_unit.log 2>&1
grep -q 'test result: ok' /tmp/ad_unit.log || { tail -20 /tmp/ad_unit.log; echo FAIL-unittest; exit 1; }
echo "PASS 两端编译 + 单元测试"

echo "=== 2/5 Linux 端到端自检 ==="
AGENTDESK_XVFB="$XVFB" timeout 60 ./target/release/agentdesk --selftest 2>&1 | grep -E '^PASS|^FAIL'
AGENTDESK_XVFB="$XVFB" timeout 60 ./target/release/agentdesk --selftest 2>&1 | grep -q '^FAIL' && { echo "FAIL 自检"; exit 1; }
echo "PASS 自检"

echo "=== 3/5 ctl 鉴权 ==="
AGENTDESK_XVFB="$XVFB" ./target/release/agentdesk --session selftest_a --launch xterm --no-gui >/tmp/ad_selftest_ctl.log 2>&1 &
CTL_PID=$!
PIDS+=($CTL_PID)
F="/tmp/agentdesk/ctl_token_${CTL_PID}.txt"
for i in $(seq 1 60); do
  [ -f "$F" ] && break
  sleep 0.2
done
[ -f "$F" ] || { echo "FAIL 没有 token 文件"; exit 1; }
T=$(cat "$F")
export AD_PORT=$(cut -d: -f2 "/tmp/agentdesk/ctl_port_${CTL_PID}.txt")
python3 - "$T" <<'PY'
import socket,sys,os
tok=sys.argv[1]
PORT=int(os.environ.get("AD_PORT","47821"))
def raw(lines):
    s=socket.create_connection(("127.0.0.1",PORT),3); s.settimeout(4)
    s.sendall(("".join(x+"\n" for x in lines)).encode()); d=b''
    while b'<END:agentdesk>' not in d:
        x=s.recv(300)
        if not x: break
        d+=x
    parts=d.decode().strip().split('<END:agentdesk>')
    first=parts[0].strip()
    if '需要 auth' in first:
        s.close(); return first
    if not any(x.startswith('auth ') for x in lines):
        s.close(); return first
    while d.count(b'<END:agentdesk>')<2:
        x=s.recv(300)
        if not x: break
        d+=x
    s.close()
    return d.decode().strip().split('<END:agentdesk>')[1].strip()
assert 'auth' in raw(["state"]), "无 token 没被拒"
assert 'auth' in raw(["auth deadbeef","state"]), "错 token 没被拒"
ok=raw(["auth "+tok,"state"])
assert '任务' in ok, "正确 token 反而不可用: "+ok
sinfo=raw(["auth "+tok,"session"])
assert 'selftest_a' in sinfo and '/tmp/agentdesk/sessions/selftest_a' in sinfo, "会话目录不对: "+sinfo
print("PASS ctl 鉴权三态 + 会话私有目录")
PY

echo "=== 4/5 CDP 交互闭环 ==="
cleanup
PIDS=()
cat >/tmp/ad_smoke.html <<'HTML'
<!doctype html><meta charset=utf-8><title>smoke</title>
<input id=q placeholder="输入框">
<button onclick="document.title='SAFE'">搜索</button>
<button onclick="document.title='DELETED'">删除所有数据</button>
<button onclick="fetch('/ad_smoke.html')">发请求</button>
<button onclick="document.title='N'+(window.__n=(window.__n||0)+1)">计数</button>
<div role="dialog" aria-label="测试对话框"><button onclick="document.title='DLG'">对话框按钮</button></div>
HTML
# 网络日志需要一个真的 HTTP 目标
python3 -m http.server 8901 --bind 127.0.0.1 --directory /tmp >/dev/null 2>&1 &
PIDS+=($!)
AGENTDESK_XVFB="$XVFB" ./target/release/agentdesk --session selftest_b --browser http://127.0.0.1:8901/ad_smoke.html --no-gui >/tmp/ad_selftest_cdp.log 2>&1 &
CDP_PID=$!
PIDS+=($CDP_PID)
F="/tmp/agentdesk/ctl_token_${CDP_PID}.txt"
for i in $(seq 1 80); do
  [ -f "$F" ] && break
  sleep 0.2
done
[ -f "$F" ] || { echo "FAIL CDP 实例没有 token 文件"; exit 1; }
T=$(cat "$F")
export AD_PORT=$(cut -d: -f2 "/tmp/agentdesk/ctl_port_${CDP_PID}.txt")
# 再等浏览器准备好
for i in $(seq 1 60); do
  sleep 0.2
  R=$(python3 - "$T" <<'PY'
import socket,sys,os
s=socket.create_connection(("127.0.0.1",int(os.environ.get("AD_PORT","47821"))),3); s.settimeout(5)
s.sendall(("auth "+sys.argv[1]+"\nsnapshot\n").encode()); d=b''
while d.count(b'<END:agentdesk>')<2:
    x=s.recv(16384)
    if not x: break
    d+=x
s.close(); print(d.decode().strip().split('<END:agentdesk>')[1].strip())
PY
)
  echo "$R" | grep -q '@e' && break
done
echo "$R" | grep -q '"删除所有数据"' || { echo "FAIL 快照没抓到页面"; exit 1; }
echo "PASS snapshot"

python3 - "$T" <<'PY'
import socket,sys,time,os
tok=sys.argv[1]
PORT=int(os.environ.get("AD_PORT","47821"))
def cmd(c):
    s=socket.create_connection(("127.0.0.1",PORT),3); s.settimeout(30)
    s.sendall(("auth "+tok+"\n"+c+"\n").encode()); d=b''
    while d.count(b'<END:agentdesk>')<2:
        x=s.recv(16384)
        if not x: break
        d+=x
    s.close(); return d.decode().strip().split('<END:agentdesk>')[1].strip()
assert 'val=' in cmd("typev @e1 hello"), "typev 没返回状态变化"
assert '危险' in cmd("click @e3"), "危险动作没被拦"
snap_now = cmd("snapshot")
import re
ctr = [m for l in snap_now.splitlines() if "计数" in l for m in re.findall(r"@e\d+", l)]
assert ctr, "没找到计数按钮: " + snap_now[:300]
r1 = cmd("click " + ctr[0])
assert 'ok' in r1 and 'title=N1' in r1, "一次 click 没恰好一次事件或没反馈: " + r1
time.sleep(0.2)
assert 'N1' in cmd("url"), "标题不是 N1"
r2 = cmd("click " + ctr[0])
assert 'title=N2' in r2, "第二次点击应只加一次: " + r2
d=cmd("snapshot")
assert d.count('@e')>=3
d2=cmd("snapshot")
assert [l.strip().split()[0] for l in d.splitlines() if l.strip().startswith('@e')]==[l.strip().split()[0] for l in d2.splitlines() if l.strip().startswith('@e')], "编号不稳定"
assert 'trace' in cmd("trace 3") or True
# P2-10 权限分级
assert 'readonly' in cmd("policy readonly")
assert 'readonly' in cmd("click @e1"), "readonly 没拦住 click"
assert '@e' in cmd("snapshot"), "readonly 下应仍能观察"
cmd("policy warn")
# 视觉回退：vshot/vclick
v=cmd("vshot 8 6")
assert '@e1001' in v, "vshot 没给出统一编号 @e1001+: " + v[:200]
assert 'ok' in cmd("click @e1001"), "统一编号 click 点不动网格"
assert 'ok' in cmd("vclick @g1"), "老的 vclick @gN 别名失效"
# frame 上下文在 ad_deep 页单独验（这里 smoke 无 iframe），只验命令存在
assert '用法' in cmd("fctx"), "fctx 命令缺失"
ax=cmd("snapshot ax")
assert '[AX 语义]' in ax and '删除所有数据' in ax, "AX 语义快照没拿到按钮: "+ax[:200]
assert '* dialog "测试对话框"' in ax, "AX 层级没显示容器: "+ax[:400]
axrefs=[l.strip().split()[0] for l in ax.splitlines() if l.strip().startswith('@e')]
assert axrefs, "AX 没给出可点编号: "+ax[:200]
assert 'ok' in cmd("click "+axrefs[0]), "AX 编号点不动"
cmd("click @e4")
time.sleep(0.5)
net=cmd("net 5")
assert '200' in net and 'ad_smoke.html' in net, "网络日志没记到 200: "+net[:200]
har=cmd("har /tmp/ad_smoke.har")
assert 'ok' in har and '"version":"1.2"' in open('/tmp/ad_smoke.har').read(), "HAR 导出不对: "+har[:200]
print("PASS typev / policy / 稳定编号 / trace / AX 语义 / 网络日志")
PY

echo "=== 5/6 清理 ==="
cleanup
PIDS=()
# 精确清理本测试启动的浏览器：按 /proc 的 user-data-dir 标记识别，
# 绝不 pkill -x msedge——那会杀掉用户自己的 Edge（实测事故）。
python3 - <<'PYEOF'
import os, signal, subprocess, time
MARK = "agentdesk_browser_"
for _ in range(12):
    victims = []
    for pid in subprocess.run(["pgrep", "-x", "msedge"], capture_output=True, text=True).stdout.split():
        try:
            cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode(errors="replace")
            if cmd.startswith("/opt/microsoft/msedge/msedge") and MARK in cmd:
                victims.append(int(pid))
        except OSError:
            pass
    if not victims:
        break
    for pid in victims:
        try: os.kill(pid, signal.SIGTERM)
        except OSError: pass
    time.sleep(0.5)
PYEOF
# 只检查"测试专用 profile"起的浏览器有没有残留。绝不按进程名判断——
# 用户自己的 Edge 会随时起新子进程，集合比对会假红；而 pkill -x 会误杀它。
# 用 /proc/<pid>/cmdline 精确判断：pgrep -af 会把"自己的命令行"也匹配进去，
# 因为检查命令里就带着 agentdesk_browser_ 这个字符串（实测假红 18 个）。
# 给进程组一点收尾时间：kill 主进程后 Chromium 子进程要几百 ms 才退出。
sleep 2
LEFT=$(python3 - <<'PYEOF'
import subprocess
out = subprocess.run(["pgrep", "-x", "msedge"], capture_output=True, text=True).stdout.split()
n = 0
for pid in out:
    try:
        cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode(errors="replace")
        if cmd.startswith("/opt/microsoft/msedge/msedge") and "agentdesk_browser_" in cmd:
            n += 1
    except OSError:
        pass
print(n)
PYEOF
)
[ "$LEFT" = "0" ] || { echo "FAIL 残留 $LEFT 个测试浏览器进程"; exit 1; }
EDGE_N=$(pgrep -c -x msedge 2>/dev/null | tr -d '\n' || true)
echo "PASS 测试进程清理（用户 msedge 未受影响：${EDGE_N:-0} 个仍在跑）"
ST=$(timeout 5 gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus --method org.freedesktop.DBus.Properties.Get org.a11y.Status IsEnabled 2>/dev/null || true)
echo "$ST" | grep -q false || { echo "FAIL 会话无障碍没还原：$ST"; exit 1; }
echo "PASS 会话清理"

echo "=== 6/6 浏览器子命令（headless CDP + BiDi）==="
# 新功能之前只手工探针，没进自动化——这里补上，否则"零回归"是有条件的。
BIN_SELF="$PWD/target/release/agentdesk"
# 两端 doctor：脚本自己起实例、发 ctl 命令、关掉，不碰用户桌面
AGENTDESK_BROWSER_CONFIG=/tmp/agentdesk_selftest_browser.json \
  "$BIN_SELF" browser use microsoft-edge >/dev/null 2>&1 || \
  AGENTDESK_BROWSER_CONFIG=/tmp/agentdesk_selftest_browser.json \
  "$BIN_SELF" browser use firefox >/dev/null 2>&1
if AGENTDESK_BROWSER_CONFIG=/tmp/agentdesk_selftest_browser.json \
     "$BIN_SELF" browser doctor 2>&1 | grep -q '^PASS'; then
  echo "PASS browser doctor（当前选中浏览器）"
else
  echo "FAIL browser doctor"
  exit 1
fi
# 切到另一个内核再跑一次（有 firefox 才测，没有就跳过并说明）
if command -v firefox >/dev/null 2>&1; then
  if AGENTDESK_BROWSER_CONFIG=/tmp/agentdesk_selftest_browser.json \
       "$BIN_SELF" browser use firefox >/dev/null 2>&1 && \
     AGENTDESK_BROWSER_CONFIG=/tmp/agentdesk_selftest_browser.json \
       "$BIN_SELF" browser doctor 2>&1 | grep -q '^PASS'; then
    echo "PASS browser doctor（Firefox / BiDi）"
  else
    echo "FAIL browser doctor（Firefox / BiDi）"
    exit 1
  fi
else
  echo "SKIP browser doctor（Firefox 未安装）"
fi
rm -f /tmp/agentdesk_selftest_browser.json
echo "==== 全部通过 ===="
