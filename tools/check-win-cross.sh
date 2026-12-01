#!/usr/bin/env bash
# 在 Linux 上验证 Windows 分支仍可编译（不需要 Windows 机器、不需要 mingw 链接器）。
# 用法：tools/check-win-cross.sh
# 前置：rustup target add x86_64-pc-windows-gnu
set -euo pipefail
cd "$(dirname "$0")/.."

# 优先用 rustup 那套 toolchain：发行版自带的 cargo 通常没装 windows target
if [ -x "$HOME/.cargo/bin/cargo" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

echo "== Windows 分支（交叉 check，不链接）=="
cargo check --target x86_64-pc-windows-gnu
echo "== Linux 分支 =="
cargo check
echo "OK：两端都通过"
