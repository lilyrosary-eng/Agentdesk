# 并行多桌面任务启动器
#
# 一条命令起 N 个互相隔离的隐藏桌面，每个桌面一个 PiP 小窗，互不抢键鼠/前台。
# 这是「以多并发缓解虚拟桌面被抢」的入口：豆包自带虚拟桌面一次只能开一个，
# 这里可以同时开任意多个（每个命令一个）。
#
# 用法：
#   .\tools\run-parallel.ps1 -Cmd "cargo run --release", "python train.py", "node server.js"
#   .\tools\run-parallel.ps1 -Cmd "..." -Name "前端", "训练", "服务" -Stop   # 先清掉旧实例再起
#
# 注意：命令跑在隐藏桌面里，你看不到它们的窗口，只能通过各自的 PiP 小窗看。
#       标题栏 F1..F6 切任务，Ctrl+F1 新建任务，Alt+F4 退出该实例。

param(
    [Parameter(Mandatory = $true)][string[]]$Cmd,
    [string[]]$Name = @(),
    [string]$AgentDesk = "",
    [int]$WaitSec = 6,
    [switch]$Stop
)

$ErrorActionPreference = 'Stop'

# exe 位置：发布包里就在上一级目录，开发环境退回 target\release
if ([string]::IsNullOrWhiteSpace($AgentDesk)) {
    $cand = Join-Path (Split-Path -Parent $PSScriptRoot) 'agentdesk.exe'
    if (Test-Path -LiteralPath $cand) {
        $AgentDesk = (Resolve-Path -LiteralPath $cand).Path
    } else {
        $AgentDesk = 'D:\新建文件夹 (9)\agentdesk\target\release\agentdesk.exe'
    }
}

if (-not (Test-Path -LiteralPath $AgentDesk)) {
    throw "找不到 agentdesk.exe：$AgentDesk（先 cargo build --release --manifest-path ...）"
}

if ($Stop) {
    # 【只清自己起过的实例】以前这里是 `Get-Process agentdesk | Stop-Process`，
    # 会把**别的目录、别的会话**里的 AgentDesk 一起关掉（发布版和开发版同名）。
    # 现在只认两件事同时成立：① 在本脚本的记录文件里；② 进程路径还是本脚本那个 exe。
    $recFile = Join-Path $env:TEMP ("agentdesk\run-parallel_{0}.json" -f ([IO.Path]::GetFileName($AgentDesk)))
    $old = @()
    if (Test-Path -LiteralPath $recFile) {
        try { $old = @(Get-Content -LiteralPath $recFile -Raw | ConvertFrom-Json) } catch { $old = @() }
    }
    $killed = @()
    foreach ($o in $old) {
        $pr = Get-Process -Id $o.Pid -ErrorAction SilentlyContinue
        if ($pr -and $pr.Path -eq $AgentDesk) {
            Stop-Process -Id $pr.Id -Force -ErrorAction SilentlyContinue
            $killed += $pr.Id
        }
    }
    if ($killed.Count -gt 0) {
        Write-Host "[run-parallel] 已清理上次由本脚本启动的实例：$($killed -join ',')" -ForegroundColor Yellow
    } else {
        Write-Host "[run-parallel] 没有本脚本记录在案的旧实例；其他 AgentDesk 一律没动（含发布版/别的会话）" -ForegroundColor Yellow
    }
    Start-Sleep -Seconds 2
}

# 每个命令 = 一个实例 = 一块独立隐藏桌面（桌面名带 pid，天然不撞）
# 目标进程用 powershell.exe 承载，命令原文传进去，跑完不退出（-NoExit）方便回看。
# 命令里通常带空格，必须自己加引号再交给 Start-Process —— 它只做字面拼接，不会帮你转义。
function Q([string]$s) {
    if ($s -eq '') { return '""' }
    if ($s -notmatch '[\s"]') { return $s }
    return '"' + ($s -replace '"', '\"') + '"'
}
$rows = @()
for ($i = 0; $i -lt $Cmd.Count; $i++) {
    $label = if ($Name.Count -gt $i) { $Name[$i] } else { "任务$i" }
    $a = @('--tasks', '1', '--launch', 'powershell.exe', '-NoExit', '-Command', (Q $Cmd[$i]))
    $pr = Start-Process -FilePath $AgentDesk -ArgumentList $a -WindowStyle Hidden -PassThru
    Start-Sleep -Milliseconds 500
    $rows += [pscustomobject][ordered]@{
        实例 = $label
        PID  = $pr.Id
        端口 = ''
        命令 = $Cmd[$i]
    }
    Write-Host "[run-parallel] 已启动 $label → pid=$($pr.Id)" -ForegroundColor Green
}

Start-Sleep -Seconds $WaitSec

# 把本次启动的实例记下来：下次 `-Stop` 只清这些，不碰任何别的 AgentDesk。
$recFile = Join-Path $env:TEMP ("agentdesk\run-parallel_{0}.json" -f ([IO.Path]::GetFileName($AgentDesk)))
New-Item -ItemType Directory -Force -Path (Split-Path $recFile) | Out-Null
@($rows | ForEach-Object { [pscustomobject]@{ Pid = $_.PID; Cmd = $_.命令 } }) |
    ConvertTo-Json -Depth 3 | Set-Content -LiteralPath $recFile -Encoding utf8
Write-Host "[run-parallel] 本次实例已记录到 $recFile（-Stop 只清这些）" -ForegroundColor DarkGray

# 端口是自动顺延分配的，从落盘文件里认领各自的那一个
foreach ($r in $rows) {
    $f = Join-Path $env:TEMP "agentdesk\ctl_port_$($r.PID).txt"
    if (Test-Path -LiteralPath $f) {
        $r.端口 = (Get-Content -LiteralPath $f -Raw).Trim()
    } else {
        $r.端口 = '(未落盘，看日志)'
    }
    $log = Join-Path $env:TEMP "agentdesk\agentdesk_$($r.PID).log"
    Write-Host "[run-parallel] $($r.实例): 控制端口 $($r.端口) ｜ 日志 $log"
}

Write-Host ""
$rows | Format-Table -AutoSize
Write-Host "切到某个实例：点它的 PiP 小窗即可（各实例窗口已自动级联错开）" -ForegroundColor Cyan
