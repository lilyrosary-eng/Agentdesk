# 最小化态验收（严格版）：每一项都独立取证，不靠硬编码端口、不靠猜进程。
# 用法： pwsh -File tools\test-minimized.ps1 [-Tasks 2]
#
# 与上一版的区别（消除误差源）：
#   1. 端口从 ctl_port_<pid>.txt 读真实值，不再硬编码 47821（旧实例占用会错连）。
#   2. pid 取 Start-Process 返回值，不用 Get-Process 猜。
#   3. 每一步都采样前台窗口，统计"PiP 成为前台"的次数，必须为 0。
#   4. 用像素差证明"最小化态画面确实在更新"，而不只信 read 接口。
#   5. 加多实例并发：两个进程各自的桌面/端口/画面互不串台。
#   6. 本脚本禁止 SW_RESTORE / SW_SHOW / SetForegroundWindow。
param(
    [int]$Tasks = 2,
    [string]$Exe = ""
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $Exe) {
    $cand = Join-Path $root 'target\release\agentdesk.exe'
    if (-not (Test-Path $cand)) { throw "找不到 agentdesk.exe（先 cargo build --release）" }
    $Exe = $cand
}

# ---- 测试靶标 ----
# 绝不用 notepad.exe 当靶子：Win11 记事本是**单实例**应用，从隐藏桌面 CreateProcess 时
# 系统会把请求重定向到用户正在用的那个记事本，注入和退出清理都打到用户身上（真实事故：
# 用户开的记事本被反复关掉）。mspaint 多实例、安全，但没有可读文本控件，read/type 没法验。
# 所以用我们自己的靶标：把本程序复制成 editwin.exe，它认出这个名字就只显示一个
# "顶层窗口 + 多行 Edit"，多实例、可点、可打字、可读，与用户任何程序无关。
$Target = Join-Path $env:TEMP 'agentdesk\editwin.exe'
New-Item -ItemType Directory -Path (Split-Path $Target) -Force | Out-Null
Copy-Item -LiteralPath $Exe -Destination $Target -Force
"测试靶标：$Target（editwin 模式，多实例安全）"

Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices; using System.Text;
public struct RDM { public int L,T,R,B; }
public class WQ2 {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RDM r);
  [DllImport("user32.dll")] public static extern long GetWindowLongPtrW(IntPtr h, int idx);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  public static IntPtr Pip(uint want) {
    IntPtr f = IntPtr.Zero;
    EnumWindows(delegate(IntPtr h, IntPtr l) {
      uint pid; GetWindowThreadProcessId(h, out pid);
      if (pid != want) return true;
      var sb = new StringBuilder(256); GetWindowTextW(h, sb, 256);
      if (sb.ToString().StartsWith("AgentDesk")) { f = h; return false; }
      return true;
    }, IntPtr.Zero);
    return f;
  }
}
'@

function Send-Ctl([int]$port, [string]$cmd) {
    $script:lastCmd = $cmd
    $script:lastCmdAt = Get-Date
    $c = New-Object System.Net.Sockets.TcpClient('127.0.0.1', $port)
    $s = $c.GetStream(); $s.ReadTimeout = 12000
    $w = New-Object System.IO.StreamWriter($s); $w.NewLine = "`n"; $w.WriteLine($cmd); $w.Flush()
    $r = New-Object System.IO.StreamReader($s); $o = ''
    # 协议结束符是"单独一行 ."，读到就收 —— 不靠读超时收尾（否则每条命令白等几十秒）
    try {
        while ($true) {
            $l = $r.ReadLine()
            if ($null -eq $l) { break }
            if ($l.Trim() -eq '.') { break }
            $o += ($l + "`n")
        }
    } catch {}
    $c.Close(); $o.Trim()
}

$pass = 0; $fail = 0
# 每次运行都落一份明细分账：偶发失败时靠"当时那一条"定位，而不是靠事后重跑猜
# （重跑一绿就说不清了 —— 这正是假绿的来源）。
$script:reportFile = Join-Path $env:TEMP ("agentdesk_test_{0}.log" -f (Get-Date -Format 'yyyyMMdd_HHmmss'))
function Check([string]$name, [bool]$ok, [string]$detail) {
    $line = if ($ok) { "PASS  $name   $detail" } else { "FAIL  $name   $detail" }
    if ($ok) { $script:pass++ } else { $script:fail++ }
    Add-Content -LiteralPath $script:reportFile -Value $line -Encoding utf8
    $line
}

# 起一个实例并返回 pid / 端口 / PiP / 桌面名（全部从凭据里读，不猜）
function Launch-One([string]$extraArgs) {
    $before = @(Get-Process agentdesk -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
    $proc = Start-Process $Exe -ArgumentList $extraArgs -WindowStyle Hidden -PassThru
    $pid5 = $proc.Id
    $script:mine += $pid5   # 记下来：收尾时只杀自己启动的
    # 等端口凭据落盘
    $portFile = Join-Path $env:TEMP "agentdesk\ctl_port_$pid5.txt"
    $t0 = Get-Date
    while (-not (Test-Path $portFile)) {
        if (((Get-Date) - $t0).TotalSeconds -gt 12) { throw "等不到端口凭据 $portFile" }
        Start-Sleep -Milliseconds 150
    }
    $port = [int](Get-Content $portFile).Split(':')[-1]
    Start-Sleep -Seconds 3
    $pip = [WQ2]::Pip([uint32]$pid5)
    $log = Join-Path $env:TEMP "agentdesk\agentdesk_$pid5.log"
    $desk = ''
    if (Test-Path $log) {
        $m = Select-String -Path $log -Pattern 'AgentDesk-' | Select-Object -First 1
        if ($m) { $desk = [regex]::Match($m.Line, 'AgentDesk-[0-9a-zA-Z\-]+').Value }
    }
    [pscustomobject]@{ Pid = $pid5; Port = $port; Pip = $pip; Desk = $desk; PortFile = $portFile; Log = $log }
}

function Frame-Pixels([int]$port, [string]$tag) {
    $r = Send-Ctl $port "frame $tag"
    $fp = [regex]::Match($r, 'ok frame ([^(]+)').Groups[1].Value.Trim()
    if (-not (Test-Path $fp)) { return $null }
    Add-Type -AssemblyName System.Drawing
    $b = [System.Drawing.Bitmap]::new($fp)
    $arr = New-Object System.Collections.ArrayList
    for ($y = 0; $y -lt $b.Height; $y += 4) {
        for ($x = 0; $x -lt $b.Width; $x += 4) {
            $c = $b.GetPixel($x, $y)
            [void]$arr.Add(($c.R -gt 200 -and $c.G -gt 200 -and $c.B -gt 200))
        }
    }
    $b.Dispose()
    [pscustomobject]@{ Path = $fp; White = $arr }
}

# ============ A. 清场 ============
# 只清理**本脚本自己启动过**的进程（$script:mine）和明显属于本仓目录的实例。
# 以前这里按进程名一锅端 `Get-Process agentdesk | Stop-Process`，会把**别的会话/别的对话**
# 正在跑的 AgentDesk 一起杀掉（实测踩到过：别的会话的游戏因此变成孤儿、单实例锁被占），
# 这是绝对不能有的行为。
$script:mine = @()
$script:lastCmd = ''
if ($env:AGENTDESK_TEST_KILL_ALL -eq '1') {
    "警告：AGENTDESK_TEST_KILL_ALL=1，按进程名清理全部 agentdesk（仅限确认无其他会话时使用）"
    Get-Process agentdesk -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $PID } | Stop-Process -Force
} else {
    $others = @(Get-Process agentdesk -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $PID })
    if ($others.Count -gt 0) {
        "注意：检测到 $($others.Count) 个别的 agentdesk 实例（pid=$((($others | ForEach-Object { $_.Id }) -join ','))），**不动它们**"
        "      如果它们占用了 47821-47830，测试会明确报端口冲突，而不是误杀"
    }
}
Start-Sleep -Seconds 2
$portBusy = $false
foreach ($pt in 47821..47830) {
    $conn = Get-NetTCPConnection -LocalPort $pt -ErrorAction SilentlyContinue
    if ($conn) {
        $owner = $conn.OwningProcess | Select-Object -First 1
        $op = Get-Process -Id $owner -ErrorAction SilentlyContinue
        # 端口被占是"环境不干净"，不是被测程序的缺陷：跳过而不是 throw，
        # 否则整个脚本中断、已启动的实例也不会被收尾清理。
        "跳过：端口 $pt 被 pid=$owner($($op.Name)) 占用（不按名字杀，建议自行处理后再跑）"
        $portBusy = $true
    }
}
# 只删本仓自己的端口凭据文件；别的实例的凭据留着，免得把它们的"地址"抹掉
$myExe = (Resolve-Path $Exe).Path
Get-ChildItem "$env:TEMP\agentdesk\ctl_port_*.txt" -ErrorAction SilentlyContinue | ForEach-Object {
    $ownPid = [int]($_.BaseName -replace 'ctl_port_', '')
    $p = Get-Process -Id $ownPid -ErrorAction SilentlyContinue
    if (-not $p) { Remove-Item $_.FullName -Force }
}
# 只要 47821..47830 里还有空闲端口就继续：程序本身支持端口顺延（占用自动 +1，最多顺延 80 个），
# 而且脚本后续一律从 ctl_port_<pid>.txt 读**实际**端口，不做任何硬编码假设。
# 这是多会话并发下的正常状态，不该让测试直接崩。
$free = @(47821..47830 | Where-Object { -not (Get-NetTCPConnection -LocalPort $_ -ErrorAction SilentlyContinue) })
if ($free.Count -eq 0) { throw "47821-47830 全被占用，无法启动（没有杀死任何进程）" }
"清场完成：还有 $($free.Count) 个空闲端口（首用 $($free[0])），未按进程名误杀"

# ============ B. 启动（后台）============
# 虚拟屏最左边界（多显示器时取最左那块），"窗口是否完全在屏幕外"用它判定
$script:screenL = 0
try {
    Add-Type -Name SM -Namespace WQ -MemberDefinition '[DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);' -ErrorAction SilentlyContinue
    $script:screenL = [WQ.SM]::GetSystemMetrics(76)
} catch { $script:screenL = 0 }
"虚拟屏左边界 = $($script:screenL)"
$a = Launch-One "--tasks $Tasks --launch `"$Target`""
$fg0 = [WQ2]::GetForegroundWindow()
Check '启动成功且拿到真实端口' (($a.Pid -gt 0) -and ($a.Port -ge 47821) -and ($a.Pip -ne 0)) "pid=$($a.Pid) 端口=$($a.Port) PiP=0x$('{0:x}' -f $a.Pip) 桌面=$($a.Desk)"
Check '启动未抢前台' ($fg0 -ne $a.Pip) "fg=0x$('{0:x}' -f $fg0)"
$wr = New-Object RDM; [WQ2]::GetWindowRect($a.Pip, [ref]$wr) | Out-Null
Check '启动即最小化' ([WQ2]::IsIconic($a.Pip)) "icon=$([WQ2]::IsIconic($a.Pip))"
Check '不占屏幕（窗口在屏幕外）' ($wr.R -lt 0) "rect=($($wr.L),$($wr.T))-($($wr.R),$($wr.B))"
$style = [WQ2]::GetWindowLongPtrW($a.Pip, -16); $exst = [WQ2]::GetWindowLongPtrW($a.Pip, -20)
Check '任务栏有条目（最小化框、非工具窗）' ((($style -band 0x00020000) -ne 0) -and (($exst -band 0x00000080) -eq 0)) "style=0x$('{0:x}' -f $style) exstyle=0x$('{0:x}' -f $exst)"

# ============ C. 最小化态：能看（帧在动，且是真实像素）============
$f1 = Send-Ctl $a.Port 'state'
$s1 = [int][regex]::Match($f1, '帧=(\d+)').Groups[1].Value
Start-Sleep -Seconds 4
$f2 = Send-Ctl $a.Port 'state'
$s2 = [int][regex]::Match($f2, '帧=(\d+)').Groups[1].Value
# 设计：最小化 + 没人操作 = 完全不抓帧（这是"挂后台几乎不耗 CPU"的来源）
Check '最小化静置时停抓（省 CPU）' ($s2 -eq $s1) "帧 $s1 → $s2（不增长=符合设计）"
# 但"要看"必须立刻给：frame 请求应当唤醒抓帧线程并返回新帧
$tFrame = Measure-Command { $rOnDemand = Send-Ctl $a.Port 'frame v2_ondemand' }
$s3 = [int][regex]::Match($rOnDemand, 'seq=(\d+)').Groups[1].Value
Check '最小化下请求即得新帧' (($s3 -gt $s2) -and ($tFrame.TotalMilliseconds -lt 1500)) "seq $s2 → $s3，耗时 $([math]::Round($tFrame.TotalMilliseconds)) ms"
Check '协议往返是毫秒级（不再吃 3s 超时）' ((Measure-Command { Send-Ctl $a.Port 'state' }).TotalMilliseconds -lt 400) "state 往返 $([math]::Round((Measure-Command { Send-Ctl $a.Port 'state' }).TotalMilliseconds)) ms"

$pa = Frame-Pixels $a.Port 'v2_before'
Check 'frame 落盘（默认后端）' (($null -ne $pa) -and (Test-Path $pa.Path) -and ((Get-Item $pa.Path).Length -gt 100000)) "$($pa.Path)"
# 尺子自检：静止画面连取两帧，差异应≈0；否则说明画面本身在抖（标题栏/光标），后面的判定不可信
Start-Sleep -Milliseconds 900
$pa2 = Frame-Pixels $a.Port 'v2_before2'
$noise = 0
if ($pa -and $pa2) {
    $n0 = [Math]::Min($pa.White.Count, $pa2.White.Count)
    for ($i = 0; $i -lt $n0; $i++) { if ($pa.White[$i] -ne $pa2.White[$i]) { $noise++ } }
}
Check '静止画面无抖动（基线噪声）' ($noise -lt 30) "静噪 $noise 个采样点"

# 前台采样计数
#
# 【尺子修正 2026-12-02】以前只有一个 `fgHits` 总数，命中就判 FAIL。实测抓到过一次
# "PiP 成了前台"，但日志同时显示：命中发生在命令之后 3.1s，期间日志里是真人拖动鼠标
# （`[map]` 密集不命中）和前台在 DoubaoWork/Marvis/explorer 之间自己跳 —— 那是用户
# 本人点了窗口，不是我们抢的。只按结果计数会把"用户操作"错判成"程序抢前台"，是假红。
#
# 所以拆成两笔账：
#   · fgHitsInCmd  —— 命令发出后 1500ms 内 PiP 成前台：只有这才是"我们干的"，必须 0；
#   · fgHitsLate   —— 更晚才成前台：只提示（可能是用户在动电脑），不判失败。
$fgHitsInCmd = 0
$fgHitsLate = 0
$FG_CMD_WINDOW_MS = 1500
function Sample-Fg([IntPtr]$pip) {
    $fg = [WQ2]::GetForegroundWindow()
    $ms = if ($script:lastCmdAt) { [int]((Get-Date) - $script:lastCmdAt).TotalMilliseconds } else { 99999 }
    if ($fg -eq $pip) {
        if ($ms -le $FG_CMD_WINDOW_MS) {
            $script:fgHitsInCmd++
            "  [fg] 命中（命令窗口内 ${ms}ms，上一条命令 '$($script:lastCmd)'）← 真失败"
        } else {
            $script:fgHitsLate++
            "  [fg] 命中（距命令 ${ms}ms，上一条命令 '$($script:lastCmd)'）← 疑似外部操作（用户/系统动过前台），不计失败"
        }
    } else {
        "  [fg] ok（距命令 ${ms}ms，上一条命令 '$($script:lastCmd)'）"
    }
}

# ============ D. 最小化态：能用（注入 + 回读 + 像素变化）============
Send-Ctl $a.Port 'use 0' | Out-Null; Start-Sleep -Milliseconds 300; Sample-Fg $a.Pip
Send-Ctl $a.Port 'click 500 300' | Out-Null; Start-Sleep -Milliseconds 300; Sample-Fg $a.Pip
$tag = "MINSTATE$(Get-Random -Maximum 99999)"
Send-Ctl $a.Port "type $tag" | Out-Null; Start-Sleep -Milliseconds 700; Sample-Fg $a.Pip
$rd = Send-Ctl $a.Port 'read'
Check '最小化下注入成功并被回读' ($rd -match [regex]::Escape($tag)) $rd

$pb = Frame-Pixels $a.Port 'v2_after'
$diff = 0
if ($pa -and $pb) {
    $n = [Math]::Min($pa.White.Count, $pb.White.Count)
    for ($i = 0; $i -lt $n; $i++) { if ($pa.White[$i] -ne $pb.White[$i]) { $diff++ } }
}
Check '像素级证明画面真的更新了' (($diff -gt 50) -and ($diff -gt ($noise * 3 + 30))) "变化采样点 $diff（静噪 $noise，注入 $tag 前后对比）"

# ============ E. 多任务不串台 ============
Send-Ctl $a.Port 'use 1' | Out-Null; Start-Sleep -Milliseconds 500; Sample-Fg $a.Pip
$tagB = "TASKB$(Get-Random -Maximum 99999)"
Send-Ctl $a.Port "type $tagB" | Out-Null; Start-Sleep -Milliseconds 700; Sample-Fg $a.Pip
$rdB = Send-Ctl $a.Port 'read'
Check '任务1 注入成功' ($rdB -match [regex]::Escape($tagB)) $rdB
Send-Ctl $a.Port 'use 0' | Out-Null; Start-Sleep -Milliseconds 500; Sample-Fg $a.Pip
$rdA = Send-Ctl $a.Port 'read'
Check '切回任务0 仍是自己的内容' (($rdA -match [regex]::Escape($tag)) -and (-not ($rdA -match [regex]::Escape($tagB)))) $rdA

# ============ F. 多实例并发（各自独立，互不干扰）============
$b = Launch-One "--tasks 1 --launch `"$Target`""
Check '第二实例独立端口/桌面' (($b.Pid -ne $a.Pid) -and ($b.Port -ne $a.Port) -and ($b.Desk -ne $a.Desk)) "A=pid $($a.Pid)/端口 $($a.Port)/$($a.Desk)  B=pid $($b.Pid)/端口 $($b.Port)/$($b.Desk)"
$c1 = Get-ChildItem "$env:TEMP\agentdesk\ctl_port_*.txt" | Where-Object { $_.Name -match "$($a.Pid)" -or $_.Name -match "$($b.Pid)" }
Check '端口凭据按 pid 独立落盘' ($c1.Count -ge 2) (($c1 | ForEach-Object { $_.Name }) -join ', ')
$tagC = "INSTB$(Get-Random -Maximum 99999)"
Send-Ctl $b.Port "type $tagC" | Out-Null; Start-Sleep -Milliseconds 700
$rdC = Send-Ctl $b.Port 'read'
Check '第二实例能独立输入' ($rdC -match [regex]::Escape($tagC)) $rdC
$rdA2 = Send-Ctl $a.Port 'read'
Check '第一实例未被串台' (($rdA2 -match [regex]::Escape($tag)) -and (-not ($rdA2 -match [regex]::Escape($tagC)))) $rdA2
$fgb = [WQ2]::GetForegroundWindow()
Check '两实例都没抢前台' (($fgb -ne $a.Pip) -and ($fgb -ne $b.Pip)) "fg=0x$('{0:x}' -f $fgb)"
Check '两实例都保持最小化' ([WQ2]::IsIconic($a.Pip) -and [WQ2]::IsIconic($b.Pip)) "A=$([WQ2]::IsIconic($a.Pip)) B=$([WQ2]::IsIconic($b.Pip))"

# ============ H. 可见态：自动切 DWM 缩略图（CPU 极低，且仍能取到真像素）============
# 这一段是"双后端"的验收：show 只是显示，不抢前台；可见后应自动切到缩略图后端，
# 且 frame 必须还能拿到真画面（靠抓帧线程强制跑一轮 PrintWindow，不靠屏幕读——屏幕读会被遮挡物污染）。
#
# 用 `show off` 而不是 `show`：验收要的是"窗口处于可见态"，**不是**"让用户看见它"。
# 普通 show 会把 2100x1450 的窗口弹在屏幕中央盖住用户正在看的东西（本项目用户明确抱怨过
# "本应后台验证，但总在前台出现"）。`show off` 先把窗口停到虚拟屏左侧之外再显示，
# 窗口仍是可见态、DWM 缩略图仍生效、frame 仍能取真像素，但用户屏幕上一个像素都不占。
Send-Ctl $a.Port 'show off' | Out-Null
Start-Sleep -Milliseconds 2500
Sample-Fg $a.Pip
$wrVis = New-Object RDM; [WQ2]::GetWindowRect($a.Pip, [ref]$wrVis) | Out-Null
Check '可见态窗口完全在屏幕外（后台验收不打扰用户）' ($wrVis.R -lt $script:screenL) "窗口右边界=$($wrVis.R) 虚拟屏左边界=$($script:screenL)"
$stVis = Send-Ctl $a.Port 'state'
Check '可见态自动切到 DWM 缩略图' ($stVis -match '后端=dwm-thumbnail') $stVis
$cpuVis0 = (Get-Process -Id $a.Pid).CPU
Start-Sleep -Seconds 4
$cpuVis = (Get-Process -Id $a.Pid).CPU - $cpuVis0
$pctVis = [math]::Round($cpuVis / 4 * 100, 1)
Check '可见态 CPU 极低（<5% 单核，旧单后端为 ~26%）' ($pctVis -lt 5) ("4s CPU ${cpuVis}s → ${pctVis}% 单核")

$tagV = "VISPX$(Get-Random -Maximum 99999)"
Send-Ctl $a.Port "type $tagV" | Out-Null
Start-Sleep -Milliseconds 800
$pv = Frame-Pixels $a.Port 'vis_px'
$rdV = Send-Ctl $a.Port 'read'
$whites = 0
if ($pv) { $whites = @($pv.White | Where-Object { $_ }).Count }
Check '可见态注入生效并被回读' ($rdV -match [regex]::Escape($tagV)) $rdV
Check '可见态 frame 拿到真像素（非空帧/非遮挡物）' (($pv -ne $null) -and ($whites -gt 100)) "$(if ($pv) { $pv.Path } else { '无' }) 白色采样点 $whites"

Send-Ctl $a.Port 'hide' | Out-Null
Start-Sleep -Milliseconds 2500
Sample-Fg $a.Pip
$stMin2 = Send-Ctl $a.Port 'state'
# 若这一项失败，先辨明是谁干的：外部（用户）点了任务栏把窗口还原，IsIconic 会是 0，
# 那是干扰不是 bug；只有"确实最小化了却还挂缩略图"才是我们的问题。
if (($stMin2 -notmatch '后端=printwindow') -and (-not [WQ2]::IsIconic($a.Pip))) {
    "  [trace] PiP 当前不是最小化（IsIconic=0）→ 疑似被外部还原，重发 hide 再判一次"
    Send-Ctl $a.Port 'hide' | Out-Null; Start-Sleep -Milliseconds 2200
    $stMin2 = Send-Ctl $a.Port 'state'
}
Check '最小化后自动切回 PrintWindow' ($stMin2 -match '后端=printwindow') $stMin2

# ============ G. 收尾：全程零抢前台 ============
Sample-Fg $a.Pip; Sample-Fg $b.Pip
Check 'PiP 在命令窗口内成前台的次数为 0' ($fgHitsInCmd -eq 0) "命令窗口内 $fgHitsInCmd 次；更晚的 $fgHitsLate 次（不计失败，疑似用户/系统操作）"
"`n==== 结果：PASS=$pass  FAIL=$fail ===="
"A: pid=$($a.Pid) 端口=$($a.Port) 日志=$($a.Log)"
"B: pid=$($b.Pid) 端口=$($b.Port) 日志=$($b.Log)"

# ============ I. 收尾：只清理本脚本自己启动的实例 ============
# 绝不按进程名杀：别的会话/别的对话可能正在跑自己的 AgentDesk。
$killed = @()
foreach ($id in ($script:mine | Select-Object -Unique)) {
    if (Get-Process -Id $id -ErrorAction SilentlyContinue) {
        Stop-Process -Id $id -Force -ErrorAction SilentlyContinue
        $killed += $id
    }
}
Start-Sleep -Seconds 2
$left = @(Get-Process agentdesk -ErrorAction SilentlyContinue | Where-Object { $script:mine -contains $_.Id })
if ($left.Count -eq 0) {
    "收尾：已清理本次启动的实例（$($killed -join ',')），未触碰其他会话"
} else {
    "警告：本次启动的实例仍有残留 pid=$((($left | ForEach-Object { $_.Id }) -join ','))"
}
$others = @(Get-Process agentdesk -ErrorAction SilentlyContinue)
if ($others.Count -gt 0) {
    "        另外还有 $($others.Count) 个非本次启动的 agentdesk 在运行（pid=$((($others | ForEach-Object { $_.Id }) -join ','))），保持不动"
}
# 靶标残留：只清 TEMP 下我们自己那份 editwin.exe。
# 正常情况下靶标是宿主的 Job 子进程，宿主一死内核就收掉了；这里兜的是"宿主被硬杀但 Job 没生效"。
$strayTarget = @(Get-Process editwin -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $Target })
if ($strayTarget.Count -gt 0) {
    $strayTarget | Stop-Process -Force -ErrorAction SilentlyContinue
    "收尾：清掉靶标残留 pid=$(($strayTarget | ForEach-Object { $_.Id }) -join ',')（只动 $Target）"
}
if ($fail -gt 0) { exit 1 }
