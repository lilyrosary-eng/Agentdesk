# 打发布包：release exe + 并行启动工具 + README + 快速开始
#
# 用法：
#   .\tools\pack.ps1                       # 输出到 ..\AgentDesk-发布包-<版本>
#   .\tools\pack.ps1 -Out "D:\某处\包"      # 指定输出目录
#
# 【版本号规则（2026-12-02 定）】
#   版本号 = **打包时的时间** `yyyyMMdd-HHmmss`，同时写进三处：
#     1. exe 内部（build.rs 读 AGENTDESK_BUILD → `--version` 与日志首行）
#     2. 目录名 / zip 名
#     3. 包内 `版本.txt`
#   目的：让 agent（和人）不需要靠 mtime 猜新旧 —— 文件复制、解压都会改 mtime，
#   但版本号字符串不会。看名字谁大谁新，exe 自报也是同一个值。

param(
    [string]$Out = "",
    [string]$Version = "",
    [switch]$SkipBuild
)

# 【2026-12-02 修】不能用 Stop：PowerShell 5.1 把 native 命令（cargo）写到 stderr 的
# warning 也当 terminating error，导致"构建其实成功、脚本却退出"。构建结果用下面的
# _pack_build.log 里 ': error' 行数自己判，warning 只显示不中断。
$ErrorActionPreference = 'Continue'
$repo = Split-Path -Parent $PSScriptRoot
$cargo = "C:\Users\Rosary\.cargo\bin\cargo.exe"

if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = Get-Date -Format 'yyyyMMdd-HHmmss'
}
if ([string]::IsNullOrWhiteSpace($Out)) {
    $Out = Join-Path (Split-Path -Parent $repo) "AgentDesk-发布包-$Version"
}
# 构建期注入：Cargo 只在 AGENTDESK_BUILD **变化**时重编 build.rs 的产物，
# 所以每次打包给一个新值，exe 自报的版本号才会跟着变。
$env:AGENTDESK_BUILD = $Version
Write-Host "[pack] 版本号（= 打包时间）: $Version" -ForegroundColor Cyan
Write-Host "[pack] 输出目录: $Out" -ForegroundColor Cyan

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

# 【2026-12-02 修】发布包里的 agentdesk.exe 如果正在运行，Remove-Item/Copy-Item 都会失败。
# 旧版脚本不校验失败、继续往下压 zip，会打出"README 是新的、exe 是旧的"的半新半旧包
# （实测踩过一次：zip 里 exe 还是 16:04 的）。现在：
#   1) 先按**路径**关掉发布包里自己的实例（绝不按名杀，避免误伤别的会话）；
#   2) 清空目录失败就硬失败，不继续；
#   3) 复制完再核对大小，对不上同样硬失败。
if (Test-Path -LiteralPath $Out) {
    $outExe = Join-Path $Out 'agentdesk.exe'
    Get-Process agentdesk -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $outExe } |
        ForEach-Object {
            Write-Host "[pack] 关闭发布包里的运行实例 pid=$($_.Id)（只动 $outExe）" -ForegroundColor Yellow
            Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
        }
    Start-Sleep -Milliseconds 900
    try {
        Remove-Item -LiteralPath $Out -Recurse -Force -ErrorAction Stop
    } catch {
        Write-Host "[pack] 失败：清空 $Out 时被占用——$($_.Exception.Message)" -ForegroundColor Red
        Write-Host "        关掉占用该目录的程序后重试，或用 -Out 换一个输出目录。脚本不会继续（防止打出半新半旧的包）。" -ForegroundColor Red
        throw
    }
}
New-Item -ItemType Directory -Path $Out -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $Out 'tools') -Force | Out-Null

$dstExe = Join-Path $Out 'agentdesk.exe'
Copy-Item -LiteralPath $exe -Destination $dstExe -Force -ErrorAction Stop
$srcLen = (Get-Item -LiteralPath $exe).Length
$dstLen = (Get-Item -LiteralPath $dstExe).Length
if ($srcLen -ne $dstLen) {
    throw "[pack] 复制后大小不一致（目标 $dstLen / 源 $srcLen），发布包里是坏 exe，已中止"
}
Write-Host ("[pack] exe 校验通过：{0:N0} B / {1}" -f $dstLen, (Get-Item -LiteralPath $dstExe).LastWriteTime.ToString('HH:mm:ss')) -ForegroundColor Green

# 自报版本必须和本次打包的版本号一致，否则就是拿到了上次编译的 exe（build.rs 没重跑）。
$selfVer = (& $dstExe --version 2>&1 | Out-String).Trim()
if ($selfVer -ne "agentdesk $Version") {
    throw "[pack] exe 自报版本为 '$selfVer'，与本次版本 '$Version' 不一致 —— 大概率是复用旧 exe，已中止"
}
Write-Host "[pack] exe 自报版本核对通过：$selfVer" -ForegroundColor Green

Copy-Item -LiteralPath (Join-Path $repo 'tools\run-parallel.ps1') -Destination (Join-Path $Out 'tools\run-parallel.ps1')
Copy-Item -LiteralPath (Join-Path $repo 'README.md') -Destination (Join-Path $Out 'README.md')

# run-parallel.ps1 已支持"包内上一级找 exe"，无需再改写路径

$quick = @'
AgentDesk 快速开始
===================

1. 单个程序跑在独立桌面（PiP 小窗里操作，不抢你的键鼠/前台）：
   .\agentdesk.exe --launch mspaint.exe
   .\agentdesk.exe --launch powershell.exe            # 交互式命令行

2. 多个项目同时并行（每个一个独立桌面，互不干扰）：
   .\tools\run-parallel.ps1 -Cmd "cargo run --release","python train.py" -Name "前端","训练"

3. 一个桌面里塞多个程序（窗口堆叠显示）：
   .\agentdesk.exe --launch mspaint.exe --spawn mspaint.exe

4. 一个实例内开多块桌面（F1-F6 切换，Ctrl+F1 新建）：
   .\agentdesk.exe --tasks 3 --launch mspaint.exe

按键：F1-F6 切任务 / Ctrl+F1 新任务 / F7 任务内窗口轮换 / F9 存帧 / Alt+F4 退出
控制接口：默认 tcp://127.0.0.1:47821，被占会自动顺延，实际端口见
          %TEMP%\agentdesk\ctl_port_<pid>.txt
日志：%TEMP%\agentdesk\agentdesk_<pid>.log（每个实例一份）

详细设计与坑：README.md
'@
Set-Content -LiteralPath (Join-Path $Out '快速开始.txt') -Value $quick -Encoding utf8

# 版本清单：拿到包就能确认这是哪次构建，不用比对 mtime。
$git = "C:\Program Files\Git\cmd\git.exe"
$commit = ""
if (Test-Path -LiteralPath $git) {
    $commit = (& $git -C $repo log --oneline -1 2>&1 | Out-String).Trim()
}
$verTxt = @"
AgentDesk 发布包
================
版本号（= 打包时间）: $Version
exe 大小: $($dstLen.ToString('N0')) B
构建提交: $commit
打包时间: $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss')

版本号规则：文件名里的版本号就是打包时间，字符串越大越新；
exe 自己 `--version` 也会打印同一个值（启动日志第一行同样）。
判断新旧请看版本号，不要看文件修改时间（复制/解压会改它）。
"@
Set-Content -LiteralPath (Join-Path $Out '版本.txt') -Value $verTxt -Encoding utf8


$zip = "$Out.zip"
if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
Compress-Archive -Path $Out -DestinationPath $zip -CompressionLevel Optimal
Write-Host ""
Write-Host "[pack] 目录: $Out"
Get-ChildItem -LiteralPath $Out -Recurse -File | ForEach-Object {
    "  {0,-40} {1,10:N0} B" -f $_.FullName.Replace($Out, ''), $_.Length
}
Write-Host "[pack] 压缩包: $zip ($('{0:N0}' -f (Get-Item -LiteralPath $zip).Length) B)" -ForegroundColor Green
