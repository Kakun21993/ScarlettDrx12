# Starts the game with a replay for a car benchmark and waits until the world is loaded.
# Replay (ms since the title's first pad poll): A every 2 s until $PressSeconds; left stick forward from $StandAt
# for $StandSeconds (the character, loaded sitting, stands up); ONE tap of Y (0x20, enter vehicle) at $EnterAt
# for $EnterMs (and a second at $EnterAt2 when > 0); from $NudgeFrom a right-stick push (rx = +-$NudgeRx, 150 ms, alternating sides) every $NudgeEvery s for $NudgeSeconds
# (keeps the idle cinematic camera away); then all released.
# Exit 0: loaded. 2: a game is already running. 1: no world within $WaitSeconds (game left running).
param(
    [int]$PressSeconds = 44,
    [int]$WaitSeconds = 300,
    [int]$MinDraws = 1500,
    [double]$StandAt = 59,
    [double]$StandSeconds = 2,
    [double]$EnterAt = 95,
    [double]$EnterAt2 = 0,
    [int]$EnterMs = 300,
    [double]$NudgeFrom = 115,
    [int]$NudgeSeconds = 305,
    [double]$NudgeRx = 0.3,
    [double]$NudgeEvery = 30,
    [string]$ViewAt = '',
    [double]$GasAt = 0,
    [double]$GasSeconds = 600,
    [double]$Gas = 0.3,
    [int]$Taps = 1,
    [switch]$NoLoop,
    [switch]$Live,
    [double]$LiveStand = 46,
    [double]$LiveY = 80,
    [double]$PressEvery = 2,
    [string]$Remote = '',         # -Remote <name>: also DARNER_REMOTE=<name> (the layer's remote block); tools\remote-name.txt tells the tools
    [switch]$RemotePatch,         # with -Remote: also DARNER_REMOTE_PATCH=1 (build 4 code patches through the block)
    [string]$BenchCsv = '',       # with -Remote: also DARNER_BENCH_CSV=<path> (build 5 per-frame record; the file must not exist yet)
    [string]$Repo = '',           # -Repo <folder> / -CacheDir <folder>: passed to play.ps1 (refused when it has no such parameter); empty: as before
    [string]$CacheDir = '',
    [string]$Dlss = '',           # -Dlss off|dlaa|quality|...: passed to play.ps1 -Dlss (empty: its default, quality)
    [string]$ExtraSet = ''        # more DARNER_X=V,... appended to play.ps1's -Set (bench.ps1 -Config B)
)
$playArgs = @()
foreach ($kv in @(@('Repo', $Repo), @('CacheDir', $CacheDir), @('Dlss', $Dlss))) {
    if ($kv[1]) {
        if (-not (Select-String -Path (Join-Path $PSScriptRoot 'play.ps1') -Pattern ('\$' + $kv[0] + '\b') -Quiet)) { Write-Output "FAILED: play.ps1 has no -$($kv[0]) parameter yet"; exit 1 }
        $playArgs += @("-$($kv[0])", "`"$($kv[1])`"")
    }
}
$research = $PSScriptRoot   # (kit) the tools folder: the Python tools read remote-name.txt, launch-time.txt, camera-loop.txt here
$input_file = Join-Path $research 'start-input-car.txt'
$titleLog = Join-Path $research 'start-titles.log'

$running = @(Get-CimInstance Win32_Process -Filter "Name='darner.exe'" -ErrorAction SilentlyContinue |
    Where-Object { $_.CommandLine -notmatch '\s(warm|preload|shaders)(\s|$)' })
if ($running.Count -gt 0) {
    Write-Output "REFUSED: the game is already running (pid $($running[0].ProcessId))."
    exit 2
}

function Bits([double]$v) { '{0:x}' -f [BitConverter]::ToInt32([BitConverter]::GetBytes([single]$v), 0) }
function Ms([double]$s) { [int]($s * 1000) }

if ($Live) {
    # -Live (event-driven start, 18:2x): the whole replay is marker steps every 100 ms from 2 s (so input can be given
    # from the start and the idle camera never comes), with the A presses (title screens) written into them until
    # $PressSeconds. No fixed stand-up, push or Y: board-live.py writes those into the table when the game is ready.
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('0 0 0 0 0 0 0 0 0')
    $n = [int]($NudgeSeconds * 10)
    # several Ys (retries): board-live.py clears the later ones through the table once the player is in the car
    $ys = @($LiveY, ($LiveY + 12), ($LiveY + 24), ($LiveY + 36))
    for ($i = 0; $i -lt $n; $i++) {
        $ms = 2000 + 100 * $i
        $btn = if ($ms -lt $PressSeconds * 1000 -and ($ms % (Ms $PressEvery)) -lt 200) { 4 } else { 0 }
        # fixed inputs inside the steps (Y through live table writes never registered in 6 launches, 18:2x-18:3x):
        # stand-up ly = 1 for 2 s at $LiveStand, a small rx push at $LiveY - 5, Y for 300 ms at $LiveY
        foreach ($y in $ys) { if ($ms -ge (Ms $y) -and $ms -lt (Ms $y) + 300) { $btn = 0x20 } }
        $ly = if ($ms -ge (Ms $LiveStand) -and $ms -lt (Ms ($LiveStand + 2))) { Bits 1.0 } else { 0 }
        $rxv = Bits (0.001 + $i * 0.000001)
        foreach ($y in $ys) { if ($ms -ge (Ms ($y - 5)) -and $ms -lt (Ms ($y - 5)) + 200) { $rxv = Bits $NudgeRx } }
        $lines.Add(('{0:x} 0 {1:x} 0 0 0 {3} {2} 0' -f $ms, $btn, $rxv, $ly))
    }
    [System.IO.File]::WriteAllText($input_file, (($lines -join "`n") + "`n"))
    "2000 $n" | Set-Content (Join-Path $research 'camera-loop.txt')
} else {
$lines = New-Object System.Collections.Generic.List[string]
$lines.Add('0 0 0 0 0 0 0 0 0')
for ($t = 2; $t -lt $PressSeconds; $t += 2) {
    $lines.Add(('{0:x} 0 4 0 0 0 0 0 0' -f ($t * 1000)))
    $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f ($t * 1000 + 300)))
}
$lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f ($PressSeconds * 1000 + 1000)))
if ($Taps -ge 1) {                         # (no stand-up for a save that loads in a car)
    $lines.Add(('{0:x} 0 0 0 0 0 {1} 0 0' -f (Ms $StandAt), (Bits 1.0)))
    $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f (Ms ($StandAt + $StandSeconds))))
}
# -Taps 1 (default since 2026-11-30 17:xx): the bench-base save always loads on foot at the beach bar, so only ONE Y tap
# is sent, at $EnterAt2 when given (else $EnterAt); board.py reads this file, sees one tap and puts the character beside
# the car once before it. -Taps 2 gives the old two taps (for a save that loads in a car: out at tap 1, in at tap 2).
if ($Taps -eq 1 -and $EnterAt2 -gt 0) { $EnterAt = $EnterAt2; $EnterAt2 = 0 }
# Seen 2026-11-30 18:1x: a lone Y tap 64 s after the last input did nothing (the idle camera takes the first input);
# so a small right-stick push 5 s before the tap wakes the game first.
if ($Taps -eq 1) {
    $lines.Add(('{0:x} 0 0 0 0 0 0 {1} 0' -f (Ms ($EnterAt - 5)), (Bits $NudgeRx)))
    $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f ((Ms ($EnterAt - 5)) + 150)))
}
# -Taps 0: no Y at all (a save that loads with the player already in a car: bench-base-city).
if ($Taps -ge 1) {
    $lines.Add(('{0:x} 0 20 0 0 0 0 0 0' -f (Ms $EnterAt)))
    $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f ((Ms $EnterAt) + $EnterMs)))
}
if ($EnterAt2 -gt 0) {
    $lines.Add(('{0:x} 0 20 0 0 0 0 0 0' -f (Ms $EnterAt2)))
    $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f ((Ms $EnterAt2) + $EnterMs)))
}
if ($NoLoop) {
    $sign = 1
    for ($ms = (Ms $NudgeFrom); $ms -lt (Ms ($NudgeFrom + $NudgeSeconds)); $ms += (Ms $NudgeEvery)) {
        $lines.Add(('{0:x} 0 0 0 0 0 0 {1} 0' -f $ms, (Bits ($sign * $NudgeRx))))
        $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f ($ms + 150)))
        $sign = -$sign
    }
} else {
    # Camera loop (default since 2026-11-30 18:xx): from $NudgeFrom for $NudgeSeconds one step every 100 ms, neutral but
    # with a unique marker in rx (0.001 + i * 0.000001, far below the dead zone). The layer reads the file once into a
    # table in its own heap; noclip.py finds that table by the markers and writes rx of steps not yet played (the
    # closed-loop camera, `noclip.py camera` / `path`). It also replaces the 30 s nudges (noclip.py pushes when quiet).
    $n = [int]($NudgeSeconds * 10)
    for ($i = 0; $i -lt $n; $i++) {
        $lines.Add(('{0:x} 0 0 0 0 0 0 {1} 0' -f ((Ms $NudgeFrom) + 100 * $i), (Bits (0.001 + $i * 0.000001))))
    }
    "{0} {1}" -f (Ms $NudgeFrom), $n | Set-Content (Join-Path $research 'camera-loop.txt')
}
$lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f (Ms ($NudgeFrom + $NudgeSeconds))))
# VIEW (0x2, the camera-mode button) tapped for 200 ms at each of the seconds in $ViewAt (comma list; none by default)
foreach ($s in @($ViewAt -split ',' | Where-Object { $_ -match '\d' })) {
    $lines.Add(('{0:x} 0 2 0 0 0 0 0 0' -f (Ms ([double]$s))))
    $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f ((Ms ([double]$s)) + 200)))
}
# Right trigger (gas) held at $Gas from $GasAt s for $GasSeconds s (none by default): wakes the car's physics so the game
# sees it moving (noclip.py writes the body's velocity); every replay line is a full pad state, so rt goes in each one.
if ($GasAt -gt 0) {
    $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f (Ms $GasAt)))
    $lines.Add(('{0:x} 0 0 0 0 0 0 0 0' -f (Ms ($GasAt + $GasSeconds))))
}
$lines = @($lines | Sort-Object { [Convert]::ToInt64(($_ -split ' ')[0], 16) })
if ($GasAt -gt 0) {
    $lines = @($lines | ForEach-Object {
        $w = $_ -split ' '
        $ms = [Convert]::ToInt64($w[0], 16)
        if ($ms -ge (Ms $GasAt) -and $ms -lt (Ms ($GasAt + $GasSeconds))) { $w[4] = Bits $Gas }
        $w -join ' ' })
}
[System.IO.File]::WriteAllText($input_file, (($lines -join "`n") + "`n"))
}

if ($Remote) { $Remote | Set-Content (Join-Path $research 'remote-name.txt') } else { Remove-Item (Join-Path $research 'remote-name.txt') -ErrorAction SilentlyContinue }
$t0 = Get-Date
Start-Process powershell.exe -WindowStyle Hidden -ArgumentList (@('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$(Join-Path $PSScriptRoot 'play.ps1')`"", '-RamGB', '0') + $playArgs + @('-Set', "DARNER_INPUT_REPLAY=$input_file$(if ($Remote) { ",DARNER_REMOTE=$Remote" })$(if ($Remote -and $RemotePatch) { ',DARNER_REMOTE_PATCH=1' })$(if ($Remote -and -not [string]::IsNullOrEmpty($BenchCsv)) { ",DARNER_BENCH_CSV=$BenchCsv" })$(if ($ExtraSet) { ",$ExtraSet" })"))
"{0:HH:mm:ss} launched (car replay: stand {1} s, Y at {2} s and {5} s, nudges {3}..{4} s)" -f $t0, $StandAt, $EnterAt, $NudgeFrom, ($NudgeFrom + $NudgeSeconds), $EnterAt2 | Set-Content $titleLog
[string]::Format([Globalization.CultureInfo]::InvariantCulture, 'LAUNCHED {0:F3}', (([DateTimeOffset]$t0).ToUnixTimeMilliseconds() / 1000.0))
[string]::Format([Globalization.CultureInfo]::InvariantCulture, '{0:F3}', (([DateTimeOffset]$t0).ToUnixTimeMilliseconds() / 1000.0)) | Set-Content (Join-Path $research 'launch-time.txt')

$last = ''
$deadline = $t0.AddSeconds($WaitSeconds)
while ((Get-Date) -lt $deadline) {
    Start-Sleep -Milliseconds 1000
    $g = Get-CimInstance Win32_Process -Filter "Name='darner.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -notmatch '\s(warm|preload|shaders)(\s|$)' } | Select-Object -First 1
    if (-not $g) { continue }
    $p = Get-Process -Id $g.ProcessId -ErrorAction SilentlyContinue
    if (-not $p) { continue }
    $title = $p.MainWindowTitle
    if ($title -and $title -ne $last) {
        $last = $title
        "{0:N0}s  {1}" -f ((Get-Date) - $t0).TotalSeconds, $title | Add-Content $titleLog
    }
    if ($title -match '(?i)(\d+)\s*draws') {
        if ([int]$Matches[1] -gt $MinDraws) {
            "WORLD LOADED after {0:N0}s (pid {1}): {2}" -f ((Get-Date) - $t0).TotalSeconds, $g.ProcessId, $title
            exit 0
        }
    }
}
"FAILED: no world within $WaitSeconds s; last title: $last"
exit 1
