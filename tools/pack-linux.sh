#!/usr/bin/env bash
# Linux 发布包：release 二进制 + 控制端 + 回归/压测脚本 + 文档。
# 用法：tools/pack-linux.sh [输出目录]
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

OUT="${1:-../agentdesk-linux-$(date +%Y%m%d)}"
OUT=$(realpath -m "$OUT")
STAGE="$OUT/agentdesk"
rm -rf "$OUT"
mkdir -p "$STAGE/tools" "$STAGE/skills" "$STAGE/mcp"

echo "[pack] cargo build --release"
cargo build --release >/dev/null 2>&1
BIN="target/release/agentdesk"
[ -x "$BIN" ] || { echo "[pack] 找不到 $BIN"; exit 1; }

cp "$BIN" "$STAGE/agentdesk"
cp README.md "$STAGE/README.md"
cp tools/agentdesk.py tools/ctl_schema.json tools/selftest.sh tools/stress.sh tools/check-win-cross.sh "$STAGE/tools/"
cp -r skills/agentdesk "$STAGE/skills/"
cp mcp/agentdesk_mcp.py "$STAGE/mcp/"
chmod +x "$STAGE/agentdesk" "$STAGE/tools/"*.sh "$STAGE/tools/agentdesk.py"

cat > "$STAGE/QUICKSTART.md" <<'EOF'
# AgentDesk Linux 快速开始

## 依赖
- x86_64 Linux，glibc
- Xvfb（虚拟显示）：`apt install xvfb` 或把可执行文件放到 `AGENTDESK_XVFB` 指定的路径
- 浏览器任务需要 Chromium/Edge；只用 xterm 之类不需要

程序本身用纯 Rust 的 x11rb，**不需要 libX11 开发头**，也不需要 root。

## 启动（后台，不抢主桌面）
```bash
./agentdesk --session work --launch xterm --no-gui
```
`--no-gui` = 不建 PiP 窗口、不抓全局热键、只开 ctl 通道；主桌面窗口/焦点完全不动。
每个实例自带独立 Xvfb 显示、独立 ctl 端口、独立会话目录。

## 用 Python 客户端
```python
import sys; sys.path.insert(0, "tools")
from agentdesk import Desk

with Desk() as d:                    # 自动读 /tmp/agentdesk/current.json
    print(d.cmd("state"))
    print(d.cmd("snapshot"))
    print(d.cmd("click @e1"))
```
命令行：`python3 tools/agentdesk.py snapshot`

## 常用命令
`help` 看全部；`help snapshot` 看单个命令。
`snapshot` / `snapshot ax` / `net` / `har` / `trace` / `vshot` / `fctx` / `policy readonly`。

## 自检与压测
```bash
AGENTDESK_XVFB=$(command -v Xvfb) ./tools/selftest.sh
AGENTDESK_XVFB=$(command -v Xvfb) ./tools/stress.sh
```

## 注意
- `--session` 区分实例；`--tasks N` 在一个实例里开 N 块独立桌面（最多 6）
- 危险动作默认 warn（拦下、可 `click!` 强制）；`policy block` 一律拒绝
- 全部状态在 `/tmp/agentdesk/`，token 文件权限 600
EOF

cat > "$STAGE/RELEASE_NOTES.txt" <<EOF
AgentDesk Linux 发布包
构建：$(date -u +%Y-%m-%dT%H:%M:%SZ)
版本：0.1.0（Cargo.toml）
校验：sha256 见 agentdesk.sha256
包含：Linux release 二进制、ctl_schema.json、Python 客户端、selftest.sh、stress.sh
不含：Xvfb（系统依赖，见 QUICKSTART.md）
EOF

(cd "$STAGE" && sha256sum agentdesk tools/agentdesk.py tools/ctl_schema.json > agentdesk.sha256)
tar -czf "$OUT.tar.gz" -C "$(dirname "$STAGE")" agentdesk
echo "[pack] 产物 $OUT.tar.gz ($(du -h "$OUT.tar.gz" | cut -f1))"
ls -la "$OUT.tar.gz"
