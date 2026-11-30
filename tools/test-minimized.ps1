# 最小化态验收：窗口最小化 / 后台时，能不能看、能不能截、能不能用，且全程不抢前台。
# 用法：  pwsh -File tools\test-minimized.ps1 [-Tasks 2] [-Port 47821]
param(
    [int]$Tasks = 2,
    [int]$Port = 47821,
    [string]$Exe = ""
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $Exe) {
    $cand = Join-Path $root 'target\release\agentdesk.exe'
    if (Test-Path $cand) { $Exe = $cand } else { throw "找不到 agentdesk.exe（先 cargo build --release）" }
}

Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices; using System.Text;
public class WQ {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern long GetWindowLongPtrW(IntPtr h, int idx);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  public static IntPtr Pip(uint want) {
    IntPtr found = IntPtr.Zero;
    EnumWindows(delegate(IntPtr h, IntPtr l) {
      uint pid; GetWindowThreadProcessId(h, out pid);
      if (pid != want) return true;
      var sb = new StringBuilder(256); GetWindowTextW(h, sb, 256);
      if (sb.ToString().StartsWith("AgentDesk")) { found = h; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
'@
# 本脚本**不允许**恢复/激活窗口：只做 SW_MINIMIZE(6)，任何 SW_RESTORE(9)/SW_SHOW(5) 都不许出现。

function Send-Ctl([string]$cmd) {
    $c = New-Object System.Net.Sockets.TcpClient('127.0.0.1', $Port)
    $s = $c.GetStream(); $s.ReadTimeout = 10000
    $w = New-Object System.IO.StreamWriter($s); $w.NewLine = "`n"; $w.WriteLine($cmd); $w.Flush()
    $r = New-Object System.IO.StreamReader($s); $o = ''
    try { while ($true) { $l = $r.ReadLine(); if ($null -eq $l) { break }; $o += ($l + "`n") } } catch {}
    $c.Close(); $o.Trim()
}

$pass = 0; $fail = 0
function Check([string]$name, [bool]$ok, [string]$detail) {
    if ($ok) { $script:pass++; "PASS  $name   $detail" } else { $script:fail++; "FAIL  $name   $detail" }
}

# ---- 启动（后台，不拉前台）----
Get-Process agentdesk, notepad -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $PID } | Stop-Process -Force
Start-Sleep -Seconds 2
Get-ChildItem "$env:TEMP\agentdesk\frame_*.bmp" -ErrorAction SilentlyContinue | Remove-Item -Force

Start-Process $Exe -ArgumentList '--tasks', "$Tasks", '--launch', 'notepad.exe' -WindowStyle Hidden
Start-Sleep -Seconds 7
$pr = Get-Process agentdesk | Select-Object -First 1
$pip = [WQ]::Pip([uint32]$pr.Id)
$fg0 = [WQ]::GetForegroundWindow()
Check '启动后台化' (($pr.Id -gt 0) -and ($pip -ne 0)) "pid=$($pr.Id) PiP=$pip"
Check '启动未抢前台' ($fg0 -ne $pip) "fg=0x$('{0:x}' -f $fg0) PiP=0x$('{0:x}' -f $pip)"
# 启动就该是"真最小化"，不是沉在 Z 序底部的可见窗口（后者在桌面上露着、显示桌面时还会出来）
Check '启动即最小化（不是沉底可见）' ([WQ]::IsIconic($pip)) "icon=$([WQ]::IsIconic($pip))"
$style = [WQ]::GetWindowLongPtrW($pip, -16)
$exst = [WQ]::GetWindowLongPtrW($pip, -20)
$hasMinBox = ($style -band 0x00020000) -ne 0
$isTool = ($exst -band 0x00000080) -ne 0
Check '任务栏有条目（有最小化框、非工具窗）' ($hasMinBox -and (-not $isTool)) "style=0x$('{0:x}' -f $style) exstyle=0x$('{0:x}' -f $exst)"

# ---- 最小化 ----
[WQ]::ShowWindow($pip, 6) | Out-Null   # SW_MINIMIZE
Start-Sleep -Seconds 2
Check '已进入最小化' ([WQ]::IsIconic($pip)) "icon=$([WQ]::IsIconic($pip))"

# ---- 1. 最小化后还能"看到"（帧持续刷新）----
$f1 = (Send-Ctl 'state')
$s1 = [regex]::Match($f1, '帧=(\d+)').Groups[1].Value
Start-Sleep -Seconds 3
$f2 = Send-Ctl 'state'
$s2 = [regex]::Match($f2, '帧=(\d+)').Groups[1].Value
Check '最小化后仍在抓帧' ([int]$s2 -gt [int]$s1) "帧 $s1 → $s2"
Check 'state 报告后端' ($f2 -match '后端=printwindow') ($f2 -replace '\|', ' ')

# ---- 2. 最小化后还能"截图"（不碰窗口）----
$r = Send-Ctl 'frame min1'
$fp = [regex]::Match($r, 'ok frame ([^(]+)').Groups[1].Value.Trim()
$ok = (Test-Path $fp)
$len = if ($ok) { (Get-Item $fp).Length } else { 0 }
Check '最小化后 frame 落盘' ($ok -and $len -gt 100000) "$fp  $len B"

if ($ok) {
    Add-Type -AssemblyName System.Drawing
    $b = [System.Drawing.Bitmap]::new($fp)
    $tot = 0; $white = 0; $black = 0
    for ($y = 0; $y -lt $b.Height; $y += 30) {
        for ($x = 0; $x -lt $b.Width; $x += 30) {
            $c = $b.GetPixel($x, $y); $tot++
            if ($c.R -gt 240 -and $c.G -gt 240 -and $c.B -gt 240) { $white++ }
            if ($c.R -lt 15 -and $c.G -lt 15 -and $c.B -lt 15) { $black++ }
        }
    }
    $uni = [math]::Round(($white + $black) * 100 / $tot, 1)
    Check '画面不是纯色块' ($uni -lt 95) "尺寸 $($b.Width)x$($b.Height) 单色占比 $uni%"
    $b.Dispose()
}

# ---- 3. 最小化后还能"用"（注入 + 回读）----
Send-Ctl 'use 0' | Out-Null
Start-Sleep -Milliseconds 400
Send-Ctl 'click 500 300' | Out-Null
Start-Sleep -Milliseconds 300
$tag = "最小化可输入$(Get-Random -Maximum 999)"
Send-Ctl "type $tag" | Out-Null
Start-Sleep -Milliseconds 600
$rd = Send-Ctl 'read'
Check '最小化后能打字并被回读' ($rd -match [regex]::Escape($tag)) $rd

# ---- 4. 最小化后多任务切换互不串台 ----
Send-Ctl 'use 1' | Out-Null
Start-Sleep -Milliseconds 500
$tag2 = "任务B$(Get-Random -Maximum 999)"
Send-Ctl "type $tag2" | Out-Null
Start-Sleep -Milliseconds 600
$rd2 = Send-Ctl 'read'
Check '切到任务1后输入' ($rd2 -match [regex]::Escape($tag2)) $rd2
Send-Ctl 'use 0' | Out-Null
Start-Sleep -Milliseconds 500
$rd3 = Send-Ctl 'read'
Check '切回任务0仍是自己的文本' ($rd3 -match [regex]::Escape($tag)) $rd3

# ---- 5. 全过程没把窗口拉起来、没抢前台 ----
$fg1 = [WQ]::GetForegroundWindow()
Check '全程未抢前台' ($fg1 -ne $pip) "fg=0x$('{0:x}' -f $fg1)"
Check '全程保持最小化' ([WQ]::IsIconic($pip)) "icon=$([WQ]::IsIconic($pip))"
$sc = Send-Ctl 'state'
"STATE  " + ($sc -replace '\|', ' ')

# ---- 6. 收尾：**不恢复窗口**（恢复=抢前台，正是要杜绝的动作），只验证最小化态还能再取帧 ----
Start-Sleep -Seconds 2
$r2 = Send-Ctl 'frame after'
$fp2 = [regex]::Match($r2, 'ok frame ([^(]+)').Groups[1].Value.Trim()
Check '重复取帧（仍最小化）' ((Test-Path $fp2) -and ((Get-Item $fp2).Length -gt 100000) -and [WQ]::IsIconic($pip)) "$fp2 icon=$([WQ]::IsIconic($pip))"
Check '收尾仍未抢前台' ([WQ]::GetForegroundWindow() -ne $pip) "fg=0x$('{0:x}' -f [WQ]::GetForegroundWindow())"

"`n==== 结果：PASS=$pass  FAIL=$fail ===="
if ($fail -gt 0) { exit 1 }
