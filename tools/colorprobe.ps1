# 颜色通道自检：在 Agent 虚拟桌面里开一个**已知纯色**的窗口，抓帧后回读像素。
# 目的：证明 frame/shot 落盘的 BMP 通道顺序正确（R/B 不能互换）。
# 以前"粉色变紫色"就是通道错位 / 屏幕读径过系统色彩管理的典型症状。
param(
    [int]$R = 255,
    [int]$G = 128,
    [int]$B = 64,
    [int]$Tol = 6
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root 'target\release\agentdesk.exe'
if (-not (Test-Path $exe)) { throw "找不到 $exe（先 cargo build --release）" }

Get-Process agentdesk -ErrorAction SilentlyContinue |
    Where-Object { $_.Id -ne $PID -and $_.Path -eq $exe } |
    ForEach-Object {
        # 只清**本仓库这个 exe 路径**的实例；同名但别的目录（发布包 / 别的会话）一律不碰。
        # 按进程名一锅端会把别人的会话关掉 —— 这条已经真出过事故。
        Write-Host "[colorprobe] 清理本仓库旧实例 pid=$($_.Id)" -ForegroundColor Yellow
        Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
    }

# 目标程序：一个铺满纯色的 WinForms 窗口
$code = @"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
`$f = New-Object System.Windows.Forms.Form
`$f.Text = 'COLORPROBE'
`$f.BackColor = [System.Drawing.Color]::FromArgb($R,$G,$B)
`$f.FormBorderStyle = 'None'
`$f.WindowState = 'Maximized'
[System.Windows.Forms.Application]::Run(`$f)
"@
$script = Join-Path $env:TEMP 'agentdesk\colorprobe_target.ps1'
New-Item -ItemType Directory -Force -Path (Split-Path $script) | Out-Null
Set-Content -LiteralPath $script -Value $code -Encoding utf8

$portFile = $null
$proc = Start-Process -FilePath $exe -ArgumentList @(
    '--tasks','1','--launch','powershell.exe','-NoProfile','-WindowStyle','Hidden','-File',"`"$script`""
) -WindowStyle Hidden -PassThru
$pid5 = $proc.Id
$portFile = Join-Path $env:TEMP "agentdesk\ctl_port_$pid5.txt"
$t0 = Get-Date
while (-not (Test-Path $portFile)) {
    if (((Get-Date) - $t0).TotalSeconds -gt 15) { throw "等不到端口凭据 $portFile" }
    Start-Sleep -Milliseconds 200
}
$port = [int](Get-Content $portFile).Split(':')[-1]

function Send-Ctl([int]$p, [string]$cmd) {
    $c = New-Object System.Net.Sockets.TcpClient('127.0.0.1', $p)
    $s = $c.GetStream(); $s.ReadTimeout = 12000
    $w = New-Object System.IO.StreamWriter($s); $w.NewLine = "`n"; $w.WriteLine($cmd); $w.Flush()
    $r = New-Object System.IO.StreamReader($s); $o = ''
    try { while ($true) { $l = $r.ReadLine(); if ($null -eq $l) { break }; if ($l.Trim() -eq '.') { break }; $o += ($l + "`n") } } catch {}
    $c.Close(); $o.Trim()
}

$pass = 0; $fail = 0
function Check([string]$n, [bool]$ok, [string]$d) {
    if ($ok) { $script:pass++; "PASS  $n   $d" } else { $script:fail++; "FAIL  $n   $d" }
}

Start-Sleep -Seconds 6   # 等 PowerShell + WinForms 起来
$st = Send-Ctl $port 'state'
Check '目标窗口已就绪' ($st -match 'COLORPROBE') $st

$frame = Send-Ctl $port 'frame colorprobe'
Check 'frame 落盘成功' ($frame -match 'ok frame') $frame
$path = [regex]::Match($frame, 'ok frame ([^(]+)').Groups[1].Value.Trim()

Add-Type -AssemblyName System.Drawing
$bmp = [System.Drawing.Bitmap]::new($path)
# 取画面中心与几个离边界较远的点，避开标题栏/黑边
$pts = @(
    @([int]($bmp.Width * 0.5), [int]($bmp.Height * 0.5)),
    @([int]($bmp.Width * 0.35), [int]($bmp.Height * 0.4)),
    @([int]($bmp.Width * 0.65), [int]($bmp.Height * 0.6))
)
$bad = 0
$samples = @()
foreach ($pt in $pts) {
    $c = $bmp.GetPixel($pt[0], $pt[1])
    $samples += "($($pt[0]),$($pt[1])) RGB=($($c.R),$($c.G),$($c.B))"
    if ([Math]::Abs($c.R - $R) -gt $Tol -or [Math]::Abs($c.G - $G) -gt $Tol -or [Math]::Abs($c.B - $B) -gt $Tol) { $bad++ }
}
$w = $bmp.Width; $h = $bmp.Height
$bmp.Dispose()

Check "像素颜色与目标色一致（期望 R=$R G=$G B=$B，容差 $Tol）" ($bad -eq 0) (($samples -join '; ') + "  | 画幅 ${w}x${h}")

Send-Ctl $port 'quit' | Out-Null
Start-Sleep -Milliseconds 500
Get-Process -Id $pid5 -ErrorAction SilentlyContinue | Stop-Process -Force
Get-Process powershell -ErrorAction SilentlyContinue |
    Where-Object { $_.Id -ne $PID -and $_.MainWindowTitle -eq 'COLORPROBE' } | Stop-Process -Force

"`n==== 颜色自检：PASS=$pass FAIL=$fail ====" + ""
if ($fail -gt 0) { exit 1 }
