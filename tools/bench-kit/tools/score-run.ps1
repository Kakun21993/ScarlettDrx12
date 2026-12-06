# Scores game runs from the layer's own logs, the same way every time, for the time spent in the world
# (frames with more than 1,500 draws).
#   .\score-run.ps1                 the newest log
#   .\score-run.ps1 -Last 4         the newest four, side by side
#   .\score-run.ps1 -Since 02:00    every log of today written since that time
#   .\score-run.ps1 -From 13:20:00 -To 13:25:30   count only log lines stamped between those times (may cross midnight)
# CLOCK: the stamp at the start of every log line (2026-11-30T05:26:58.5Z, the 8 characters at offset 11 are what -From/-To are
# compared with) is UTC, NOT local time: the first lines of a log carry the time in the file name (darner-...-YYYYMMDD-HHMMSS-pid.log is UTC too),
# and the file's local write time may differ from UTC. So -From/-To must be given in UTC (bench.ps1 converts with (Get-Date).ToUniversalTime()).
# -Dir: the layer's log folder; default LogsDir of ..\kit-config.json (else %LOCALAPPDATA%\darner\logs).
param([int]$Last = 1, [string]$Since = '', [string]$Dir = '', [string]$From = '', [string]$To = '')
if (-not $Dir) {
    try { $Dir = (& (Join-Path $PSScriptRoot '..\kit-config.ps1') 3>$null).LogsDir } catch { }
    if (-not $Dir) { $Dir = "$env:LOCALAPPDATA\darner\logs" }
}
$useWin = [bool]($From -or $To)
if ($useWin) {
    if (-not $From) { $From = '00:00:00' }; if (-not $To) { $To = '23:59:59' }
    $fromS = ([timespan]$From).TotalSeconds; $toS = ([timespan]$To).TotalSeconds
}
$esc = [char]27
function Med($v) { $x = @($v | Sort-Object); if ($x.Count) { $x[[int](($x.Count - 1) / 2)] } else { 0 } }
function Pct($v, $p) { $x = @($v | Sort-Object); if ($x.Count) { $x[[int](($x.Count - 1) * $p)] } else { 0 } }
function Score($file) {
    $frames = @(); $room = @(); $mem = @(); $ft = @(); $sweep = @(); $pass = @(); $world = $null; $tests = ''
    $n = 0
    # (Shared: the game may still be writing it.)
    $stream = [IO.FileStream]::new($file.FullName, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
    $reader = [IO.StreamReader]::new($stream)
    while ($null -ne ($raw = $reader.ReadLine())) {
        $n++
        if ($n -eq 1) {
            $want = 'DARNER_CARD_WINDOWS_MB', 'DARNER_TEXSPK_PASS_MS', 'DARNER_POOL_SMALL', 'DARNER_VRAM_BUDGET_MB', 'DARNER_TEXTURE_ROOM_PERCENT', 'DARNER_FRAMEGEN_X', 'DARNER_MENU_CONSOLE', 'DARNER_MENU_DLSS'
            $tests = ($want | ForEach-Object { $m = [regex]::Match($raw, "$_=(\S+)"); if ($m.Success) { ($_ -replace 'DARNER_(MENU_)?', '') + '=' + $m.Groups[1].Value } }) -join ' '
            continue
        }
        if ($raw.IndexOf('darner_gpu') -lt 0) { continue }
        $l = $raw -replace "$esc\[[0-9;]*m", ''
        $t = if ($l.Length -gt 19) { $l.Substring(11, 8) } else { '' }
        if ($useWin) {
            if ($t -notmatch '^\d\d:\d\d:\d\d$') { continue }
            $ts = ([timespan]$t).TotalSeconds
            if ($fromS -le $toS) { if ($ts -lt $fromS -or $ts -gt $toS) { continue } } elseif ($ts -lt $fromS -and $ts -gt $toS) { continue }
        }
        if ($l -match 'darner_gpu::host: ([\d.]+) fps, ([\d.]+) ms/frame \(([\d.]+) preparing: copies ([\d.]+) ms ([\d.]+) MB, textures ([\d.]+) ms ([\d.]+) MB; ([\d.]+) on the GPU.*?(\d+) draws/frame, dropped (\d+).*?(\d+) uploaded so far \((\d+) MB\), (\d+) waiting') {
            if ([int]$Matches[9] -gt 1500) {
                if (-not $world) { $world = $t }
                $frames += [pscustomobject]@{ t = $t; fps = [double]$Matches[1]; prep = [double]$Matches[3]; copies = [double]$Matches[4]; gpu = [double]$Matches[8]; draws = [int]$Matches[9]; dropped = [int]$Matches[10]; upMB = [int]$Matches[12]; waiting = [int]$Matches[13] }
            }
        } elseif (-not $world) { continue }
        elseif ($l -match 'frame times: (\d+) frames, median ([\d.]+) ms.*?longest ([\d.]+); \d+ over 50 ms, (\d+) over 100 ms') { $ft += [pscustomobject]@{ n = [int]$Matches[1]; longest = [double]$Matches[3]; over = [int]$Matches[4] } }
        elseif ($l -match "texture queue's room.*?= (\d+) MB against a line of (\d+) MB.*?(\d+) MB in texture copies\): (no room)?") { $room += [pscustomobject]@{ counted = [int]$Matches[1]; line = [int]$Matches[2]; copies = [int]$Matches[3]; full = [bool]$Matches[4] } }
        elseif ($l -match 'memory now: committed (\d+) MB, the card.s own (\d+) MB in use of a budget of (\d+) MB, the PC.s shared with the card (\d+) MB') { $mem += [pscustomobject]@{ commit = [int]$Matches[1]; card = [int]$Matches[2]; shared = [int]$Matches[4] } }
        elseif ($l -match '(\d+) looks for textures to let go, ([\d.]+) ms each.*?(\d+) host copies let go as idle since the start \((\d+) MB\)') { $sweep += [pscustomobject]@{ t = $t; ms = [double]$Matches[2]; mb = [int]$Matches[4] } }
        elseif ($l -match 'passes: (\d+) the frame.s \((\d+) ms\), (\d+) early \((\d+) ms\).*?(\d+) stopped at their time.*?slots taken (\d+):.*?(\d+) memory not there.*?(\d+) held back for room.*?(\d+) uploaded ahead, (\d+) uploaded in the pass') {
            $pass += [pscustomobject]@{ passes = [int]$Matches[1] + [int]$Matches[3]; ms = [int]$Matches[2] + [int]$Matches[4]; stopped = [int]$Matches[5]; taken = [int]$Matches[6]; notThere = [int]$Matches[7]; held = [int]$Matches[8]; uploaded = [int]$Matches[9] + [int]$Matches[10] }
        }
    }
    $reader.Dispose()
    $name = [regex]::Match($file.Name, '\d{8}-(\d{6})').Groups[1].Value + ' UTC'
    if (-not $frames.Count) { return [pscustomobject]@{ run = $name; tests = $tests; note = 'never in the world' } }
    $secs = ([timespan]$frames[-1].t - [timespan]$frames[0].t).TotalSeconds; if ($secs -lt 0) { $secs += 86400 }; $secs = [Math]::Max(1, $secs)
    $fn = ($ft.n | Measure-Object -Sum).Sum
    [pscustomobject]@{
        run              = $name
        tests            = ($tests -replace 'TEXTURE_ROOM_PERCENT=84 ?', '' -replace 'CONSOLE=series-x ?', '' -replace 'DLSS=quality ?', '')
        window           = if ($useWin) { "$From-$To" } else { $null }
        'world min'      = [Math]::Round($secs / 60, 1)
        'fps med'        = Med $frames.fps
        'fps p10'        = Pct $frames.fps 0.1
        '>100ms %'       = if ($fn) { [Math]::Round(100 * ($ft.over | Measure-Object -Sum).Sum / $fn, 1) } else { 0 }
        'worst ms'       = [int](($ft.longest | Measure-Object -Maximum).Maximum)
        'prep ms'        = Med $frames.prep
        'copies ms'      = Med $frames.copies
        'gpu ms'         = Med $frames.gpu
        'draws med'      = Med $frames.draws
        'dropped med'    = Med $frames.dropped
        'tex waiting med' = Med $frames.waiting
        'tex waiting p90' = Pct $frames.waiting 0.9
        'tex MB/s'       = [Math]::Round(($frames[-1].upMB - $frames[0].upMB) / $secs, 0)
        'no room %'      = if ($room.Count) { [Math]::Round(100 * @($room | Where-Object full).Count / $room.Count, 0) } else { 0 }
        'tex copies MB'  = Med $room.copies
        'card MB'        = Med $mem.card
        'shared MB'      = Med $mem.shared
        'commit med MB'  = Med $mem.commit
        'commit max MB'  = ($mem.commit | Measure-Object -Maximum).Maximum
        'let go MB/min'  = if ($sweep.Count -gt 1) { [Math]::Round(($sweep[-1].mb - $sweep[0].mb) / ($secs / 60), 0) } else { 0 }
        'sweep ms'       = if ($sweep.Count) { $sweep[-1].ms } else { 0 }
        'passes out of time %' = if ($pass.Count) { [Math]::Round(100 * ($pass.stopped | Measure-Object -Sum).Sum / [Math]::Max(1, ($pass.passes | Measure-Object -Sum).Sum), 0) } else { 0 }
        'loader ms/s'    = if ($pass.Count) { [Math]::Round(($pass.ms | Measure-Object -Sum).Sum / (5.0 * $pass.Count), 0) } else { 0 }
        'uploads/s'      = if ($pass.Count) { [Math]::Round(($pass.uploaded | Measure-Object -Sum).Sum / (5.0 * $pass.Count), 0) } else { 0 }
        'not delivered/s' = if ($pass.Count) { [Math]::Round(($pass.notThere | Measure-Object -Sum).Sum / (5.0 * $pass.Count), 0) } else { 0 }
    }
}
$logs = Get-ChildItem $Dir -File -Filter '*.log' | Sort-Object LastWriteTime
if ($Since) { $logs = $logs | Where-Object { $_.LastWriteTime -ge (Get-Date $Since) } } else { $logs = $logs | Select-Object -Last $Last }
$rows = @($logs | ForEach-Object { Score $_ })
# One column per run, one line per measure.
$names = $rows | ForEach-Object { $_.PSObject.Properties.Name } | Select-Object -Unique | Where-Object { $_ -ne 'window' -or $useWin }
foreach ($name in $names) { '{0,-22} {1}' -f $name, (($rows | ForEach-Object { '{0,-34}' -f "$($_.$name)" }) -join ' ') }
