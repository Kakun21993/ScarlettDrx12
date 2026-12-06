# The bench kit's one command (README.md): (stop a running game with -Restart) -> your fixed save -> fresh launch of
# darner.exe (built with --features bench-remote) -> world -> the route (default: cam-city, the camera flight) -> scorecard
# for the flight only (score-run.ps1 -From/-To) and the per-frame report (bench-report.py) -> game closed, your saves put back.
# scripts\bench.ps1 in the repository is a different tool (menu-driven walk, summary.json); this one is the route bench.
#
# Paths come from ..\kit-config.json (via ..\kit-config.ps1): the fixed save is <kit>\save\<Base>\saves (the shipped
# save\bench-base by default; save\README.md), your live saves are kept in SaveBackupDir during the run,
# records and results2.csv go to ResultsDir, routes are read from <kit>\routes.
# SAVES: every run starts from the same save, save\<Base>\saves, mirrored over the live saves folder
# (LiveSavesDir, default %LOCALAPPDATA%\darner\data\7952987A\saves) after the game has been stopped; the user's own saves are mirrored into save-backups\before-bench\saves
# first (marker file save-backups\bench-in-progress.txt says they are there; if the marker already exists an earlier run was interrupted, the live folder
# holds benchmark state and before-bench is NOT overwritten). On every way out the game is stopped and before-bench is mirrored back and the marker deleted,
# unless -KeepOpen: then the game stays running and the NEXT run of bench.ps1 without -KeepOpen puts the user's saves back.
#
# Options:
#   -Path <file>        the noclip path (default bench-path.txt). Lines starting with a digit are keyframes (first column = seconds);
#                       a line "# shots: 30 90 150" lists the seconds at which pictures are taken; other # lines are comments.
#   -Restart            stop a running game first (without it a running game is REFUSED, exit 2)
#   -KeepOpen           leave the game running afterwards and the benchmark save in place (see SAVES)
#   -Close              accepted and ignored (closing is the default now)
#   -ShotAt 30,90,150   seconds into the path for pictures (default: the "# shots:" line, else 20/40/60/80 % of the path length);
#                       each is shot.ps1 -Width 960 saved as bench-shot-<yyyyMMdd-HHmmss of path start>-<NNN>s.png in this folder
#   -NudgeEvery 30      seconds between the small right-stick pushes that keep the idle cinematic camera away (-NudgeRx: how far, 0.3)
#   -EnterAt -EnterAt2 -SettleSeconds   as before (start-game-car.ps1 / board.py timing)
# The scorecard is cut to the flight with times in UTC, the clock of the game's log lines (see score-run.ps1).
param([string]$Path = '', [string]$Test = '', [switch]$Restart, [switch]$Close, [switch]$KeepOpen,
      [double]$NudgeRx = 0.3, [double]$NudgeEvery = 30, [double]$EnterAt = 95, [double]$EnterAt2 = 90, [int]$SettleSeconds = 2, [int[]]$ShotAt = @(),
      [string]$Base = 'bench-base', [int]$Taps = -1, [switch]$Gas, [switch]$Fixed, [double]$PressEvery = 2,
      [switch]$OnFoot, [double]$FootUp = 50, [switch]$Remote, [switch]$Record,
      [switch]$Car, [switch]$Shots, [switch]$NoRecord, [ValidateSet('', 'new')][string]$Build = '', [ValidateSet('', 'A', 'B', 'C')][string]$Config = '', [switch]$NoPanel, [switch]$InGame, [switch]$InGameCam, [switch]$InGamePlayer)
# DEFAULT since 2026-11-30 23:30: the CAMERA benchmark (neither -OnFoot nor -Car): test cam-city (benchmarks\cam-city.txt),
# remote block and per-frame record always on; after the stand-up cam-hover.py carries the character 90 m above the camera
# (the game fills traffic and people around the character, not the camera) and cam-bench.py flies
# the free camera (camfly.py) along the route, tags carrying the CAMERA's values. -Shots: the route's "# shots:" pictures
# (the frames they were taken on go to <record>.shots.txt and bench-report.py leaves them out); without it no pictures.
# -OnFoot: the older character flight (city-air; its route is not in this kit); -Car: the older car flight (refused in this kit).
# -Build new: the layer in AltLayerDir with the cache AltCacheDir of kit-config.json (play.ps1 -Repo / -CacheDir); none: LayerDir / CacheDir.
# -InGame (2026-12-04): the LAYER flies the DEV camera along the route (player held 90 m over it) and moves the player
# (DARNER_BENCH_ROUTE, the layer's route.rs, in a build with --features bench-remote; main does not have route.rs yet: pull request #665 brings it to the post-merge branch): route-go.py only raises route_go in the
# remote block and then reads the block. Nothing outside the game reads or writes its memory during the flight (the
# old flights read it ~200 times a second and pinned rows through WriteProcessMemory, which inflated write watch ~10x).
# -InGamePlayer: the same route, but the PLAYER flies it with the game's own camera following (no dev camera).
# -InGameCam: the same as -InGame (kept as a name).
if ($InGameCam -or $InGamePlayer) { $InGame = [switch]$true }
if ($InGame) { $OnFoot = [switch]$true; $Remote = [switch]$true; $Record = [switch](-not $NoRecord); if (-not $Test) { $Test = 'cam-city' } }
$CamMode = -not ($OnFoot -or $Car)
if (-not $Test) { $Test = if ($CamMode) { 'cam-city' } elseif ($OnFoot) { 'city-air' } else { 'city' } }
if ($CamMode) { $Remote = [switch]$true; $Record = [switch](-not $NoRecord) }   # -NoRecord: no DARNER_BENCH_CSV (tool-cost test C2)
# -Config: A = LayerDir's build; B = AltLayerDir's build with the switches below turned off; C = AltLayerDir's build as it is.
if ($Config -eq 'A') { $Build = '' } elseif ($Config) { $Build = 'new' }
$extraSet = if ($Config -eq 'B') { 'DARNER_WINDOWS_BAR_MB=0,DARNER_TEXTURE_KEEP_FREE_MB=0,DARNER_SMALL_WHEN_FULL=0,DARNER_CARD_CPU_FILE=0,DARNER_TEXTURE_SOFT_MB=0,DARNER_CARD_ALL=0,DARNER_PIPELINE_WAIT_ALL=0' } else { '' }
# (2026-12-01) the layer's numbers panel (F3) is on in every run: DARNER_PANEL=1 from the start;
# -NoPanel passes DARNER_PANEL=0 (explicitly off, for the tool-cost pair).
$panelSet = if ($NoPanel) { 'DARNER_PANEL=0' } else { 'DARNER_PANEL=1' }
$extraSet = (@($extraSet, $panelSet) | Where-Object { $_ }) -join ','
$cfg = & (Join-Path $PSScriptRoot '..\kit-config.ps1')   # (kit) every path from kit-config.json
if ($Car -or $Fixed) { Write-Output 'REFUSED: the car flight (-Car, -Fixed) is not part of this kit (board-live.py / board.py are left out).'; exit 1 }
if ($Build -eq 'new' -and -not ($cfg.AltLayerDir -and $cfg.AltCacheDir)) { Write-Output 'REFUSED: -Build new / -Config B|C need both AltLayerDir and AltCacheDir in kit-config.json (two builds must not share one cache).'; exit 1 }
$buildRepo = if ($Build -eq 'new') { $cfg.AltLayerDir } else { '' }
$buildCache = if ($Build -eq 'new') { $cfg.AltCacheDir } else { '' }
$buildName = if ($Build) { "$Build (repo $buildRepo, cache $buildCache)" } else { 'default (play.ps1''s own repo and cache)' }
# -Record (with -Remote; build 5 of the layer): the layer writes one CSV row per presented frame (DARNER_BENCH_CSV) to
# <ResultsDir>\records\<tests joined by ->-<yyyyMMdd-HHmmss>.csv; noclip.py tags each row with the route position and part
# (segment 0 = other, 1.. = the "# part:" lines in file order, names in <ResultsDir>\records\segments.txt); bench-report.py
# is run on it at the end, also after a failed run.
# -Remote (20:0x, behind a switch): the layer's remote block DARNER_REMOTE=darner-bench: Y through the block (board-live.py),
# camera loop, route clock and position pins through it (noclip.py), pictures through it (shot.ps1). Off: as row 8.
# -OnFoot (2026-11-30 20:0x): no car. Only the stand-up in the replay (46 s); the path starts the moment the character has left
# its seat (foot-ready.py) and noclip.py flies the character itself in its physics body's in-air mode, the route raised -FootUp m
# (the game keeps that mode only with nothing within about 15 m below; see noclip.py glide).
# Default (18:40): the event-driven start (start-game-car.ps1 -Live + board-live.py). -Fixed: the older fixed-time start (board.py).
$Live = -not $Fixed
if ($Record -and -not $Remote) { Write-Output 'note: -Record works only with -Remote (the layer is told through the remote launch); ignored'; $Record = $false }
$r = $PSScriptRoot
$py = $cfg.Python
$liveSaves = $cfg.LiveSavesDir
$baseSaves = Join-Path $cfg.SaveDir "$Base\saves"
# -Base <name>: the save in <kit>\save\<name>\saves (default bench-base). Any open-world save works: the tools carry the
# character to the route's start. -Taps 1 adds the stand-up push at 46 s for a save that loads with the character seated;
# the default (0) is for a save that loads on foot. A file named "seated" next to the save's saves folder makes the default 1
# (the shipped save\bench-base loads seated at the beach bar; save\README.md).
if ($Taps -lt 0) { $Taps = if (Test-Path -LiteralPath (Join-Path $cfg.SaveDir "$Base\seated")) { 1 } else { 0 } }
$userSaves = Join-Path $cfg.SaveBackupDir 'before-bench\saves'
$marker = Join-Path $cfg.SaveBackupDir 'bench-in-progress.txt'
function Get-Game { @(Get-CimInstance Win32_Process -Filter "Name='darner.exe'" -ErrorAction SilentlyContinue | Where-Object { $_.CommandLine -notmatch '\s(warm|preload|shaders)(\s|$)' }) }
function Get-Tree($dir) { $f = @(Get-ChildItem -LiteralPath $dir -Recurse -File -Force -ErrorAction SilentlyContinue); [pscustomobject]@{ Count = $f.Count; Bytes = [int64](($f | Measure-Object Length -Sum).Sum) } }
# Mirrors $Src over $Dst (robocopy /MIR; exit codes below 8 are success) and checks file count and total size match. Returns $true, or $false after printing why.
function Sync-Folder([string]$Src, [string]$Dst) {
    if (-not (Test-Path -LiteralPath $Src)) { Write-Host "FAILED: mirror source missing: $Src"; return $false }
    $null = New-Item -ItemType Directory -Force -Path $Dst
    $null = & robocopy.exe $Src $Dst /MIR /NJH /NJS /NFL /NDL /NP
    if ($LASTEXITCODE -ge 8) { Write-Host "FAILED: robocopy $Src -> $Dst exit $LASTEXITCODE"; return $false }
    $a = Get-Tree $Src; $b = Get-Tree $Dst
    if ($a.Count -ne $b.Count -or $a.Bytes -ne $b.Bytes) { Write-Host "FAILED: mirror check $Src ($($a.Count) files, $($a.Bytes) B) vs $Dst ($($b.Count) files, $($b.Bytes) B)"; return $false }
    return $true
}
function Stop-Game {
    Get-Game | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    for ($i = 0; $i -lt 60 -and @(Get-Game).Count -gt 0; $i++) { Start-Sleep -Seconds 1 }
    return (@(Get-Game).Count -eq 0)
}
# The one way out once the saves have been touched: closes the game and puts the user's saves back (unless -KeepOpen), then exits with $Code.
$script:touched = $false
$script:recordCsv = ''
# -Record: the record's path and line count, <ResultsDir>\records\segments.txt (bench-report.py --segments: "N name" lines),
# and the first 60 lines of bench-report.py. Called from Exit-Bench, so it runs after failed runs too (when the file exists).
function Show-Record {
    if (-not $script:recordCsv) { return }
    if (-not (Test-Path -LiteralPath $script:recordCsv)) { "record: no file at $($script:recordCsv) (the layer did not write one)"; return }
    $n = 0
    try {
        $fs = [IO.File]::Open($script:recordCsv, 'Open', 'Read', 'ReadWrite')
        $sr = New-Object IO.StreamReader($fs)
        while ($null -ne $sr.ReadLine()) { $n++ }
        $sr.Close()
    } catch { "record: could not count lines ($($_.Exception.Message))" }
    "record: $($script:recordCsv) ($n lines incl. header)"
    $names = @{}
    foreach ($tf in $testFiles) {
        $k = 0
        foreach ($p in (Read-PathFile $tf).Parts) { $k++; if (-not $names[$k]) { $names[$k] = $p.Name } elseif ($names[$k] -ne $p.Name) { $names[$k] += " / $($p.Name)" } }
    }
    $seg = Join-Path (Split-Path $script:recordCsv) 'segments.txt'
    @('0 other (holds, links, climbs)') + @($names.Keys | Sort-Object | ForEach-Object { "$_ $($names[$_])" }) | Set-Content -LiteralPath $seg -Encoding utf8
    $ex = @(); if (Test-Path -LiteralPath "$($script:recordCsv).shots.txt") { $ex = @('--exclude-presents', "$($script:recordCsv).shots.txt") }
    @(& $py "$PSScriptRoot\bench-report.py" $script:recordCsv --segments $seg @ex 2>&1 | ForEach-Object { "$_" }) | Select-Object -First 150
}
function Exit-Bench([int]$Code) {
    if ($CamMode) { New-Item -ItemType File -Force (Join-Path $PSScriptRoot 'cam-hover.stop') | Out-Null }   # the character carrier stops
    if ($script:touched) {
        if ($KeepOpen) {
            Write-Output "game left running (-KeepOpen); the user's saves are in $userSaves and will be put back by the next run of bench.ps1 without -KeepOpen"
        } else {
            if (-not (Stop-Game)) { Write-Output 'FAILED: the game did not stop; the user''s saves were NOT put back (marker kept).'; exit 1 }
            Start-Sleep -Seconds 3
            if (-not (Sync-Folder $userSaves $liveSaves)) { Write-Output 'FAILED: could not put the user''s saves back (marker kept, they are in before-bench).'; exit 1 }
            Remove-Item -LiteralPath $marker -Force -ErrorAction SilentlyContinue
            Write-Output "user's saves put back"
        }
    }
    Show-Record
    exit $Code
}
# Seconds list from the path file: keyframe lines (start with a digit) and an optional "# shots: 30 90 150" line.
function Read-PathFile([string]$File) {
    $lines = @(Get-Content $File)
    $secs = @($lines | Where-Object { $_ -match '^\s*\d' } | ForEach-Object { [double](($_ -split '\s+' | Where-Object { $_ })[0]) })
    $shots = @()
    $m = $lines | Where-Object { $_ -match '^\s*#\s*shots:\s*\d' } | Select-Object -First 1
    if ($m) { $shots = @(([regex]::Matches(($m -replace '^\s*#\s*shots:', ''), '\d+')) | ForEach-Object { [int]$_.Value }) }
    # "# part: NAME FROM TO" lines: stretches of the route (seconds into it) that get a scorecard column of their own.
    $parts = @($lines | ForEach-Object { if ($_ -match '^\s*#\s*part:\s*(\S+)\s+([\d.]+)\s+([\d.]+)') { [pscustomobject]@{ Name = $Matches[1]; From = [double]$Matches[2]; To = [double]$Matches[3] } } })
    [pscustomobject]@{ Len = ($secs | Measure-Object -Maximum).Maximum; Shots = $shots; Parts = $parts }
}
# One scorecard with a column per window (the whole flight, then each part), from score-run.ps1 run once per window.
function Show-Scores($windows) {
    $cols = @(); $names = New-Object System.Collections.Generic.List[string]
    foreach ($w in $windows) {
        $col = @{}
        foreach ($line in @(& "$PSScriptRoot\score-run.ps1" -Dir $cfg.LogsDir -Last 1 -From $w.From.ToString('HH:mm:ss', [Globalization.CultureInfo]::InvariantCulture) -To $w.To.ToString('HH:mm:ss', [Globalization.CultureInfo]::InvariantCulture))) {
            if ("$line".Length -lt 23) { continue }
            $n = "$line".Substring(0, 22).Trim(); $col[$n] = "$line".Substring(23).Trim()
            if (-not $names.Contains($n)) { $names.Add($n) }
        }
        $cols += $col
    }
    '{0,-22} {1}' -f 'part', (($windows | ForEach-Object { '{0,-20}' -f $_.Name }) -join ' ')
    foreach ($n in $names) { if ($n -ne 'tests') { '{0,-22} {1}' -f $n, (($cols | ForEach-Object { '{0,-20}' -f "$($_[$n])" }) -join ' ') } }
    if ($cols.Count -and $cols[0]['tests']) { 'tests                  ' + $cols[0]['tests'] }
}
# One line per part (and one for the whole flight) appended to <ResultsDir>\results2.csv, read back from the printed
# scorecard (fixed columns: label 22 chars, then 21 per window) and the flight-start memory snapshot line.
function Write-Results($test, $windows, $scoreLines, $flightAt, $clean, $mem, $rec = '') {
    # rows with the build and cache columns (23:3x) go to results2.csv: results.csv's header has no such columns and is left as it is
    $null = New-Item -ItemType Directory -Force -Path $cfg.ResultsDir
    $csv = Join-Path $cfg.ResultsDir 'results2.csv'
    $labels = @($scoreLines | Where-Object { "$_".Length -gt 23 -and "$_" -notmatch '^part\s' -and "$_" -notmatch '^tests' } | ForEach-Object { "$_".Substring(0, 22).Trim() })
    if (-not (Test-Path $csv)) {
        'time,test,part,launch_to_flight_s,clean,' + (($labels | ForEach-Object { $_ -replace '[^A-Za-z0-9]+', '_' }) -join ',') + ',mem_flight_start,record,build,cache,config' | Set-Content $csv -Encoding utf8
    }
    $withRec = $true
    $rec = $rec + '","' + $(if ($Build) { $Build } else { 'default' }) + '","' + $(if ($buildCache) { $buildCache } else { 'default' }) + '","' + $(if ($Config) { $Config } else { '-' }) + $(if ($NoPanel) { '/nopanel' } else { '/panel' })
    $m = ("$mem" -replace ',', ';' -replace '\|', '/').Trim()
    for ($k = 0; $k -lt $windows.Count; $k++) {
        $vals = foreach ($s in $scoreLines) {
            $s = "$s"; if ($s.Length -le 23 -or $s -match '^part\s' -or $s -match '^tests') { continue }
            $at = 23 + 21 * $k; if ($s.Length -gt $at) { $s.Substring($at, [Math]::Min(20, $s.Length - $at)).Trim() -replace ',', ';' } else { '' }
        }
        # (kit) invariant culture: a comma-decimal Windows locale would otherwise write 52,3 and shift the CSV's columns
        [string]::Format([Globalization.CultureInfo]::InvariantCulture, '{0:yyyy-MM-dd HH:mm:ss},{1},{2},{3},{4},{5},"{6}"', (Get-Date), $test, ($windows[$k].Name -replace ',', ';'),
            $(if ($flightAt) { [string]::Format([Globalization.CultureInfo]::InvariantCulture, '{0:F1}', [double]$flightAt) } else { '' }), $(if ($clean) { 'clean' } else { 'NOT CLEAN' }), ($vals -join ','), $m) |
            ForEach-Object { if ($withRec) { $_ + ',"' + $rec + '"' } else { $_ } } |
            Add-Content $csv -Encoding utf8
    }
}
if ($MyInvocation.InvocationName -eq '.') { return }   # dot-sourced for tests: functions only
# (ours, 2026-12-01) one bench.ps1 at a time, whoever starts it: a named mutex, taken before anything is checked or
# touched. 2026-12-01 02:54 two runners (two kit.sh) passed the 'is a game running?' check in the same second and
# launched two games. Windows lets go of the mutex when this process ends, also when it is killed.
$script:benchMutex = New-Object System.Threading.Mutex($false, 'Local\darner-bench-kit')
$benchOwn = $false
try { $benchOwn = $script:benchMutex.WaitOne(0) } catch { if ($_.Exception -is [System.Threading.AbandonedMutexException] -or $_.Exception.InnerException -is [System.Threading.AbandonedMutexException]) { $benchOwn = $true } else { throw } }
if (-not $benchOwn) { Write-Output 'REFUSED: another bench.ps1 is running (one benchmark at a time). Nothing was changed.'; exit 2 }

# Tests: -Test a,b runs routes\a.txt then b.txt in ONE launch (each its own scorecard, pictures and results.csv rows); -Path FILE runs one file.
$testFiles = @(if ($Path) { $Path } else { @($Test -split ',' | ForEach-Object { Join-Path $cfg.RoutesDir "$($_.Trim()).txt" }) })
foreach ($tf in $testFiles) { if (-not (Test-Path $tf)) { Write-Output "FAILED: no test file $tf"; exit 1 } }; $len = ($testFiles | ForEach-Object { (Read-PathFile $_).Len } | Measure-Object -Sum).Sum; $Path = $testFiles[0]; $pf = Read-PathFile $Path
# (kit) Checks before anything is touched (saves, game): a missing piece would otherwise only show up minutes later as
# "no world within 300 s" or "the character never left its seat", with the real cause hidden in a hidden window.
$pre = @()
if ($cfg.Unset.Count) { $pre += "kit-config.json: set $($cfg.Unset -join ', ') (README.md, Set-up step 3)" }
elseif (-not (Test-Path -LiteralPath $cfg.GameExe)) { $pre += "GameExe not found: $($cfg.GameExe)" }
$layerExe = Join-Path $(if ($Build -eq 'new') { $cfg.AltLayerDir } else { $cfg.LayerDir }) 'target\release\darner.exe'
if (-not $cfg.Unset.Count -and -not (Test-Path -LiteralPath $layerExe)) { $pre += "no darner.exe at $layerExe (build it in LayerDir: cargo build --release --locked -p darner --features bench-remote)" }
$pyOk = $false
try { $null = & $py -c 'import numpy' 2>$null; $pyOk = ($LASTEXITCODE -eq 0) } catch { }
if (-not $pyOk) { $pre += "Python '$py' did not run, or it has no numpy (kit-config.json 'Python'; then: python -m pip install numpy pillow)" }
if (-not (Test-Path -LiteralPath $liveSaves)) { $pre += "no live saves folder ${liveSaves}: start the game once with tools\play.ps1 -RamGB 0 until the world has loaded (README.md, Set-up step 4), or set LiveSavesDir" }
if ($pre.Count) { $pre | ForEach-Object { Write-Output "REFUSED: $_" }; Write-Output 'Nothing was changed.'; exit 1 }
if (@(Get-Game).Count -gt 0) {
    if (-not $Restart) { Write-Output 'REFUSED: a game is running; use -Restart (a benchmark needs a fresh launch).'; exit 2 }
    if (-not (Stop-Game)) { Write-Output 'FAILED: the game did not stop.'; exit 1 }
    Start-Sleep -Seconds 5
}
# Saves: nothing is changed unless the fixed save exists.
if (-not (Test-Path -LiteralPath $baseSaves)) { Write-Output "FAILED: no fixed save at $baseSaves (the kit ships saveench-base: copy the kit out of the repository again, README.md Set-up step 1; or pass -Base <your folder>)"; exit 1 }
if (-not (Test-Path -LiteralPath $marker)) {
    if (-not (Sync-Folder $liveSaves $userSaves)) { exit 1 }
    "bench started {0:yyyy-MM-dd HH:mm:ss}; the user's saves are in before-bench\saves" -f (Get-Date) | Set-Content -LiteralPath $marker
    $script:touched = $true
} else {
    $aside = Join-Path $cfg.SaveBackupDir ('interrupted-{0:yyyyMMdd-HHmmss}\saves' -f (Get-Date))
    $null = Sync-Folder $liveSaves $aside      # in case someone played on the benchmark's save since then
    Write-Output "an earlier run was interrupted: the user's saves stay in $userSaves (not copied again); what was live now is kept in $aside"
    $script:touched = $true
}
if (-not (Sync-Folder $baseSaves $liveSaves)) { Exit-Bench 1 }
Write-Output 'fixed benchmark save in place'
# What else holds memory (the user's other programs stay open): before the launch, at the flight's start and at its end.
& "$r\mem-snapshot.ps1" -Label 'before launch'

$nudgeFrom = if ($Taps -eq 0) { 46 } else { $EnterAt2 + 20 }
if ($Record) {
    $recDir = Join-Path $cfg.ResultsDir 'records'
    $null = New-Item -ItemType Directory -Force -Path $recDir
    $recFile = Join-Path $recDir ('{0}-{1:yyyyMMdd-HHmmss}.csv' -f (($testFiles | ForEach-Object { [IO.Path]::GetFileNameWithoutExtension($_) }) -join '-'), (Get-Date))
    if (Test-Path -LiteralPath $recFile) { Write-Output "FAILED: the record file already exists: $recFile"; Exit-Bench 1 }
    $script:recordCsv = $recFile
}
if ($InGame) { $extraSet = (@($extraSet, "DARNER_BENCH_ROUTE=$Path", "DARNER_BENCH_ROUTE_UP=$FootUp", $(if (-not $InGamePlayer) { "DARNER_BENCH_ROUTE_CAMERA=1" })) | Where-Object { $_ }) -join ',' }
$out = @(& "$r\start-game-car.ps1" -EnterAt $EnterAt -EnterAt2 $EnterAt2 -NudgeFrom $nudgeFrom -NudgeSeconds $(if ($KeepOpen) { 3600 } else { [int]$len + 120 }) -NudgeRx $NudgeRx -NudgeEvery $NudgeEvery -Taps $Taps -Live:$Live -PressEvery $PressEvery -LiveStand $(if ($Taps -eq 0) { 99999 } else { 46 }) -LiveY $(if ($Taps -eq 0 -or $OnFoot -or $Remote) { 99999 } else { 80 }) -Remote $(if ($Remote) { 'darner-bench' } else { '' }) -BenchCsv $script:recordCsv -Repo $buildRepo -CacheDir $buildCache -ExtraSet $extraSet)
if ($LASTEXITCODE -ne 0) { Write-Output "FAILED: start: $($out | Select-Object -Last 1)"; Exit-Bench 1 }
$out | Select-Object -Last 1
if ($script:recordCsv) { "record: $($script:recordCsv)" }
"build: $buildName; configuration: $(if ($Config) { $Config } else { 'none' })$(if ($extraSet) { " (-Set $extraSet)" })"
$launched = (($out | Where-Object { $_ -match '^LAUNCHED ' } | Select-Object -First 1) -replace '^LAUNCHED ', '').Trim()
if ($OnFoot -or $CamMode) { & $py "$r\foot-ready.py" $launched; if ($LASTEXITCODE -ne 0) { Write-Output 'FAILED: the character never left its seat'; Exit-Bench 4 } }
else {
if ($Live) { & $py "$r\board-live.py" $launched } else { & $py "$r\board.py" $launched $EnterAt $EnterAt2 }
if ($LASTEXITCODE -ne 0) { Write-Output 'FAILED: could not get into a car (board.py, see above).'; Exit-Bench 4 }
}
if (-not $Live) { Start-Sleep -Seconds $SettleSeconds }
if ($Gas) { & $py "$r\noclip.py" gas 0.6 6 }
if ($CamMode) {
    # the character carrier: cam-hover.py holds him 90 m over the route's first point now, over the camera once cam-bench.py writes the path
    $k0 = @(@(Get-Content $testFiles[0] | Where-Object { $_ -match '^\s*\d' })[0] -split '\s+' | Where-Object { $_ })
    [string]::Format([Globalization.CultureInfo]::InvariantCulture, '{{"p0": [{0}, {1}, {2}], "p1": [{0}, {1}, {2}], "t0": 0, "dur": 0}}', $k0[1], $k0[2], $(if ($env:KIT_CHAR_Z) { [double]$env:KIT_CHAR_Z } else { 90.0 })) | Set-Content (Join-Path $r 'cam-target.json') -Encoding ascii
    Remove-Item (Join-Path $r 'cam-hover.stop') -ErrorAction SilentlyContinue
    Start-Process -FilePath $py -ArgumentList "-u `"$r\cam-hover.py`"" -WorkingDirectory $r -RedirectStandardOutput "$r\cam-hover.log" -RedirectStandardError "$r\cam-hover.err" -WindowStyle Hidden
    "character carrier started (cam-hover.py, 90 m over $($k0[1]), $($k0[2]))"
    # (ours, 2026-11-30) the flight does not start while the game is still loading at the route's start: wait until the
    # layer's last "fps" line says no pipeline is being made and no shader was translated or made for 12 s
    # (at least 15 s, at most 240 s). Before: the flight began on fixed timing, into shader and texture loading.
    $lg = Get-ChildItem -LiteralPath $cfg.LogsDir -Filter '*play*.log' -ErrorAction SilentlyContinue | Sort-Object LastWriteTime | Select-Object -Last 1
    $w0 = Get-Date; $settled = $false
    while ($lg -and ((Get-Date) - $w0).TotalSeconds -lt 240) {
        Start-Sleep -Seconds 2
        $tail = @(Get-Content -LiteralPath $lg.FullName -Tail 600 -ErrorAction SilentlyContinue)
        $fpsLine = @($tail | Where-Object { $_ -match ' fps, ' }) | Select-Object -Last 1
        $busyLine = @($tail | Where-Object { $_ -match 'shader translated|host pipeline shaders' }) | Select-Object -Last 1
        $age = 999.0
        if ($busyLine -and "$busyLine".Length -ge 19) {
            $when = [datetime]::MinValue
            if ([datetime]::TryParse("$busyLine".Substring(0, 19) + 'Z', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::AdjustToUniversal, [ref]$when)) { $age = ([datetime]::UtcNow - $when).TotalSeconds }
        }
        if ($fpsLine -and "$fpsLine" -match '\(0 being made\)' -and $age -ge 12 -and ((Get-Date) - $w0).TotalSeconds -ge 15) { $settled = $true; break }
    }
    "loading at the route's start: $(if ($settled) { 'settled' } else { 'NOT settled (gave up waiting)' }) after $([int]((Get-Date) - $w0).TotalSeconds) s"
} else {
& $py "$r\noclip.py" where
if ($LASTEXITCODE -ne 0) { Write-Output 'FAILED: noclip.py where'; Exit-Bench 1 }
}

$launchUnix = [double]((Get-Content (Join-Path $r 'launch-time.txt') -ErrorAction SilentlyContinue) -replace ',', '.')
$allClean = $true
foreach ($Path in $testFiles) {
$pf = Read-PathFile $Path; $len = $pf.Len; $testName = [IO.Path]::GetFileNameWithoutExtension($Path)
$nameLine = (Get-Content $Path | Where-Object { $_ -match '^\s*#\s*name:' } | Select-Object -First 1) -replace '^\s*#\s*name:\s*', ''
"=== TEST $testName $(if ($nameLine) { ""($nameLine)"" }) ==="
# Pictures: -ShotAt, else the "# shots:" line of the path file, else 20/40/60/80 % of the path length.
$shotSecs = @($ShotAt)
if (-not $shotSecs.Count) { $shotSecs = @($pf.Shots) }
if (-not $shotSecs.Count) { $shotSecs = @(0.2, 0.4, 0.6, 0.8 | ForEach-Object { [int][Math]::Round($len * $_) }) }
$t0 = Get-Date
$stamp = '{0:yyyyMMdd-HHmmss}' -f $t0
$shotFiles = @()
$jobs = @()
foreach ($s in $(if ($CamMode) { @() } else { $shotSecs })) {
    $f = Join-Path $r ('bench-shot-{0}-{1:000}s.png' -f $stamp, $s)
    $shotFiles += $f
    $at = $t0.AddSeconds($s + 5)                   # +5: the flight starts about 5 s after this loop (jobs, memory snapshot)
    $jobs += Start-Job -ScriptBlock { param($at, $f, $w) $d = ($at - (Get-Date)).TotalMilliseconds; if ($d -gt 0) { Start-Sleep -Milliseconds $d }; & $w -Out $f -Width 960 } -ArgumentList $at, $f, "$r\shot.ps1"
    "picture at +$s s into the path: $(Split-Path $f -Leaf)"
}
$memStart = & "$r\mem-snapshot.ps1" -Label 'flight start'
$waited = ((Get-Date) - $t0).TotalSeconds          # starting the picture jobs and the snapshot took this long:
$t0 = Get-Date                                     # the flight, and the scored window, start here
$winFrom = $t0.ToUniversalTime()
$winTo = $winFrom.AddSeconds($len)
$footArgs = if ($OnFoot) { @('--foot-up', "$FootUp") } else { @() }
if ($CamMode) {
    $camArgs = @(); if ($script:recordCsv) { $camArgs += @('--record', $script:recordCsv) }
    if ($Shots) {
        $camArgs += @('--shots', (Join-Path $r ('bench-shot-{0}' -f $stamp)))
        if ($ShotAt.Count) { $camArgs += @('--shot-at', ($ShotAt -join ',')) }
        "pictures at $($(if ($ShotAt.Count) { $ShotAt } else { $pf.Shots }) -join ', ') s into the route: bench-shot-$stamp-NNNs.png"
    } else { 'pictures: none (-Shots takes them)' }
    $res = @(& $py "$r\cam-bench.py" $Path @camArgs 2>&1 | ForEach-Object { "$_" })
    $res | Where-Object { $_ -match '^(CAMERA|CHARACTER|PATH START|pictures|tags:|clean check|RESULT|FAILED|Traceback|\w+Error)' }
    if (-not ($res -match '^RESULT: camera route flown, clean')) {
        $why = @($res | Where-Object { $_ -match '^(RESULT|FAILED|\w+Error)' } | Select-Object -Last 1)
        Write-Output "FAILED: camera route not clean ($why)"; Exit-Bench 3
    }
    $shotFiles = @($res | Where-Object { $_ -match '^pictures: ' } | ForEach-Object { ($_ -replace '^pictures: ', '' -replace ';.*$', '') -split ', ' } | Where-Object { $_ -match 'png$' } | ForEach-Object { Join-Path $r $_ })
} elseif ($InGame) {
$res = @(& $py "$r\route-go.py" $Path $len 2>&1 | ForEach-Object { "$_" })
$res | Where-Object { $_ -match '^(FOOT|PATH START|on foot|route|clean check)' }
$res | Select-Object -Last 2
if (-not ($res -match 'RESULT: at the target and staying there')) { Write-Output 'FAILED: not at the target'; Exit-Bench 3 }
} else {
$res = @(& $py "$r\noclip.py" path $Path @footArgs 2>&1 | ForEach-Object { "$_" })
$res | Where-Object { $_ -match '^(FOOT|PATH START|on foot|held the last|pins:|tags:|clean check)' }
$res | Select-Object -Last 2
if (-not ($res -match 'RESULT: at the target and staying there')) { Write-Output 'FAILED: not at the target'; Exit-Bench 3 }
}
$wall = ((Get-Date) - $t0).TotalSeconds
$memStart
& "$r\mem-snapshot.ps1" -Label 'flight end'
"(the flight started {0:N1} s after the picture clocks were set; pictures assume 5 s)" -f $waited
if ($jobs.Count) { $null = Wait-Job $jobs -Timeout 30; $jobs | Remove-Job -Force -ErrorAction SilentlyContinue }
$made = @($shotFiles | Where-Object { Test-Path -LiteralPath $_ } | ForEach-Object { Split-Path $_ -Leaf })
"pictures made: " + $(if ($made.Count) { $made -join ', ' } else { '(none)' })
# The route clock: the "PATH START <unix seconds>" line noclip.py prints when the glide begins; else the time the command was started.
$ps = $res | Where-Object { $_ -match '^PATH START ([\d.]+)' } | Select-Object -First 1
if ($ps -and $ps -match '^PATH START ([\d.]+)') { $winFrom = [DateTimeOffset]::FromUnixTimeMilliseconds([int64]([double]$Matches[1] * 1000)).UtcDateTime }
else { 'note: no PATH START line from noclip.py; the windows count from the command start (a few seconds early)' }
$windows = @([pscustomobject]@{ Name = 'whole flight'; From = $winFrom; To = $winFrom.AddSeconds($len) })
foreach ($p in $pf.Parts) { $windows += [pscustomobject]@{ Name = "$($p.Name) ($($p.From)-$($p.To) s)"; From = $winFrom.AddSeconds($p.From); To = $winFrom.AddSeconds($p.To) } }
"flight window (UTC): {0:HH:mm:ss} to {1:HH:mm:ss} ($len s)" -f $winFrom, $winFrom.AddSeconds($len)
$scoreLines = @(Show-Scores $windows); $scoreLines
$flightAt = if ($ps -and $ps -match '^PATH START ([\d.]+)' -and $launchUnix) { [double]$Matches[1] - $launchUnix } else { $null }
if ($flightAt -and $pf.Parts.Count) { "launch to first part: {0:N1} s (route clock started {1:N1} s after launch; first part {2} s into the route)" -f ($flightAt + $pf.Parts[0].From), $flightAt, $pf.Parts[0].From }
$passengerNow = @($res | Where-Object { $_ -match '^PASSENGER' }).Count -eq 0
Write-Results $testName $windows $scoreLines $flightAt $passengerNow $memStart $script:recordCsv
$passenger = @($res | Where-Object { $_ -match '^PASSENGER' })
if ($passenger.Count) { "TEST $testName NOT CLEAN: someone got into the car ($($passenger[0]))"; $allClean = $false }
"TEST $testName done ({0:N0} s path)" -f $wall
}
if (-not $allClean) { "BENCH NOT CLEAN: someone got into the car in at least one test; the numbers above include that."; Exit-Bench 5 }
"BENCH OK ({0} test(s): {1})" -f $testFiles.Count, (($testFiles | ForEach-Object { [IO.Path]::GetFileNameWithoutExtension($_) }) -join ', ')
Exit-Bench 0
