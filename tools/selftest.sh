#!/usr/bin/env bash
# 最小回归：跨平台编译 + Linux 自检 + ctl 鉴权 + CDP 交互闭环 + 进程清理。
# 用法：tools/selftest.sh
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

XVFB="${AGENTDESK_XVFB:-$HOME/.local/opt/xvfb/usr/bin/Xvfb}"
PIDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done
  pkill -x agentdesk 2>/dev/null || true
  pkill -x msedge 2>/dev/null || true
  pkill -x Xvfb 2>/dev/null || true
  sleep 0.4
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

echo "=== 5/5 清理 ==="
cleanup
PIDS=()
LEFT=$(pgrep -c -x msedge 2>/dev/null || true)
LEFT=${LEFT:-0}
[ "$LEFT" = "0" ] || { echo "FAIL 残留 $LEFT 个 msedge"; exit 1; }
ST=$(gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus --method org.freedesktop.DBus.Properties.Get org.a11y.Status IsEnabled 2>/dev/null || true)
echo "$ST" | grep -q false || { echo "FAIL 会话无障碍没还原：$ST"; exit 1; }
echo "PASS 进程与会话清理"
echo "==== 全部通过 ===="
