# 打发布包：release exe + 并行启动工具 + README + 快速开始
#
# 用法：
#   .\tools\pack.ps1                       # 默认输出到 ..\AgentDesk-发布包
#   .\tools\pack.ps1 -Out "D:\某处\包"      # 指定输出目录

param(
    [string]$Out = "D:\新建文件夹 (9)\AgentDesk-发布包",
    [switch]$SkipBuild
)

# 【2026-12-02 修】不能用 Stop：PowerShell 5.1 把 native 命令（cargo）写到 stderr 的
# warning 也当 terminating error，导致"构建其实成功、脚本却退出"。构建结果用下面的
# _pack_build.log 里 ': error' 行数自己判，warning 只显示不中断。
$ErrorActionPreference = 'Continue'
$repo = Split-Path -Parent $PSScriptRoot
$cargo = "C:\Users\Rosary\.cargo\bin\cargo.exe"

if (-not $SkipBuild) {
    Write-Host "[pack] cargo build --release" -ForegroundColor Cyan
    # 只杀**本仓库目录下**的 agentdesk.exe。绝不能按进程名 kill：
    # 别的会话可能也在跑 agentdesk（常见是复制成 agentdesk_f24.exe 的隔离实例），
    # 按名杀会把别人的实例和它的子进程树一起干掉（用户已明确否决这种互杀）。
    $repoExe = (Join-Path $repo 'target\release\agentdesk.exe')
    Get-Process agentdesk -ErrorAction SilentlyContinue |
        Where-Object { $_.Id -ne $PID -and $_.Path -eq $repoExe } |
        ForEach-Object {
            Write-Host "[pack] 关闭本仓库实例 pid=$($_.Id)（只动 $repoExe）" -ForegroundColor Yellow
            Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
        }
    Start-Sleep -Seconds 1
    & $cargo build --release --manifest-path (Join-Path $repo 'Cargo.toml') --message-format short 2>&1 |
        Out-File -Encoding utf8 (Join-Path $repo '_pack_build.log')
    $bad = (Select-String -Path (Join-Path $repo '_pack_build.log') -Pattern ': error').Count
    if ($bad -gt 0) {
        Get-Content (Join-Path $repo '_pack_build.log') -Tail 20
        throw "[pack] 构建失败（$bad 条 error），先修再打包"
    }
    Write-Host "[pack] 构建通过" -ForegroundColor Green
}

$exe = Join-Path $repo 'target\release\agentdesk.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw "[pack] 找不到 $exe" }

if (Test-Path -LiteralPath $Out) { Remove-Item -LiteralPath $Out -Recurse -Force }
New-Item -ItemType Directory -Path $Out -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $Out 'tools') -Force | Out-Null

Copy-Item -LiteralPath $exe -Destination (Join-Path $Out 'agentdesk.exe')
Copy-Item -LiteralPath (Join-Path $repo 'tools\run-parallel.ps1') -Destination (Join-Path $Out 'tools\run-parallel.ps1')
Copy-Item -LiteralPath (Join-Path $repo 'README.md') -Destination (Join-Path $Out 'README.md')

# run-parallel.ps1 已支持"包内上一级找 exe"，无需再改写路径

$quick = @'
AgentDesk 快速开始
===================

1. 单个程序跑在独立桌面（PiP 小窗里操作，不抢你的键鼠/前台）：
   .\agentdesk.exe --launch notepad.exe
   .\agentdesk.exe --launch powershell.exe            # 交互式命令行

2. 多个项目同时并行（每个一个独立桌面，互不干扰）：
   .\tools\run-parallel.ps1 -Cmd "cargo run --release","python train.py" -Name "前端","训练"

3. 一个桌面里塞多个程序（窗口堆叠显示）：
   .\agentdesk.exe --launch notepad.exe --spawn mspaint.exe

4. 一个实例内开多块桌面（F1-F6 切换，Ctrl+N 新建）：
   .\agentdesk.exe --tasks 3 --launch notepad.exe

按键：F1-F6 切任务 / Ctrl+N 新任务 / F7 任务内窗口轮换 / F9 存帧 / Alt+F4 退出
控制接口：默认 tcp://127.0.0.1:47821，被占会自动顺延，实际端口见
          %TEMP%\agentdesk\ctl_port_<pid>.txt
日志：%TEMP%\agentdesk\agentdesk_<pid>.log（每个实例一份）

详细设计与坑：README.md
'@
Set-Content -LiteralPath (Join-Path $Out '快速开始.txt') -Value $quick -Encoding utf8

$zip = "$Out.zip"
if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
Compress-Archive -Path $Out -DestinationPath $zip -CompressionLevel Optimal
Write-Host ""
Write-Host "[pack] 目录: $Out"
Get-ChildItem -LiteralPath $Out -Recurse -File | ForEach-Object {
    "  {0,-40} {1,10:N0} B" -f $_.FullName.Replace($Out, ''), $_.Length
}
Write-Host "[pack] 压缩包: $zip ($('{0:N0}' -f (Get-Item -LiteralPath $zip).Length) B)" -ForegroundColor Green
