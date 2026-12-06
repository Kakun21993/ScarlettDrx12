<#
.SYNOPSIS
Runs the title unattended with the diagnostics build (through `darner play`,
the launcher's own settings), drives the menus into the world and summarises
frame times, so runs on different machines or with different switches can be
compared.

Frame rates for an issue or a pull request (benchmarks, A/B results) come
from the bench kit instead: tools\bench-kit (its README.md has the one
command). It flies the same route from your own save on every run and
records every frame. This script stays for menu walks, first-boot saves,
flicker detection and summary.json.

.DESCRIPTION
Each run gets a folder of its own (default: <cache_dir's parent>\bench\<time>-<label>)
holding the log, frames captured every -CaptureEvery seconds, the load
sampled every -SampleEvery seconds (samples.csv), the run's copy of the
title's data, summary.md and summary.json. The summary gives medians and
means of the frame lines, the p99 frame time (99th percentile of complete intervals
inside the window) and fps by draws per frame (median, interquartile range and
frame lines of each band). With a switch set to alt* the summary mixes the
two regimes: compare them band by band from the log instead.

The frame rates are of frames the title renders (presents): the frame line's
fps and the frame log's lengths count the title's own presents, so frames
made by DLSS frame generation are not in them (the summary says how many it
showed, and -FrameGen off, the default, keeps it off). The frame log
(`darner_gpu::framelog: frame times`) is a line every 5 s with every frame's
length in tenths of a millisecond, written by diagnostics builds only.

Smoothness and flicker, for what frame times do not show (a run with a good
median and p99 can still stop for 300 ms twice a minute, or show a wrong
frame on time). Diagnostics builds write a `smoothness:` line a second
(host/smooth.rs: every present we issue stamped, gaps over 150 ms counted as
pauses, over 50 ms and twice the running median as hitches, the mean
frame-to-frame change, and DXGI's own statistics of when frames reached the
screen); the summary gives pauses and hitches per minute, the longest gap,
the variability and the ten worst gaps (seconds into the run, to line up
with the log). With -Flicker (DARNER_FLICKER_DETECT=1) every presented
frame is also shrunk on the card and judged (host/flicker.rs): A-B-A
flicker, black flashes and frozen frames per minute, the ten worst events,
and their frames as PGMs in the run folder's flicker\.

The title is started as `darner play <exe> --dlss .. --set ..`: the
launcher's settings (ray tracing, the pipeline book, ...) with the options
below on top. `play` clears every other DARNER_* variable, so the run's own
(keys file, capture folder) go through --set. The F1 menu's saved choices
(darner-settings.txt in DARNER_HOME, else in %LOCALAPPDATA%\darner) would
override --dlss, the frame generation options and the resolution: the script
stops when they differ from what it was asked for (-AllowMenuFile runs
anyway); other saved switches are listed in the summary's notes. What `play`
finally used (its log
file's header) is in summary.json as `effective`.

Every run starts from the same saves: the title's data folder (the configured
data_dir, or -Seed) is copied for the run, so the run's autosaves never reach
it and two runs load the same checkpoint. The shader and pipeline caches are
shared: the first run of a build translates and compiles, later runs measure.

With -Soak the window is two hours (-Seconds 7200, after the same -Warmup)
and the run keeps moving: the -Route it needs is repeated until past the
window's end. A repetition starts when the one before has let go of its last
key (a pause before the first key comes back each time), and its times are
the route's own plus a whole number of those periods, so they do not drift.
It all goes to DARNER_KEYS, on the command line: the script stops before the
start when that would pass 32,000 characters (about one entry for every 3 s
of route) and never cuts a route short. The summary then gives the slope of
memory over the window (least squares on the samples' own times, MiB an
hour) for the title's private bytes (private_gb), the PC's commit charge
(commit_gb) and the card's used memory (vram_mb: nvidia-smi's figure for the
whole card, not Darner's own), each with its first, last and peak, R2, and
the slopes of the window's first and second halves and of its last 30
minutes. A slope is growth seen, not a leak found: growth that is gone by
the last 30 minutes is caches and pools filling up to a bound; memory that
falls in them, ending below its peak, is being given back; growth that holds
is sustained; a low R2 is memory going up and down, where a slope says little.
A soak that measured less than asked (the title exited or left a crash
record, the script was stopped, the samples or the route ran out) is
partial: the summary says why and what it measured, and the script exits 1.
-Seconds with -Soak measures that long instead and is never called a
two-hour soak. (The roadmap's goal: private bytes and commit under 0.1 GB,
102.4 MiB, an hour.) A new build or graphics driver makes `play` preload the
shaders before the game starts, which can take longer than -BootTimeout's
900 s (a soak smoke test on 2026-12-06 stopped there); the examples below
give it three hours.

Until the world starts (a 5-second frame line with 500 draws or more) the
script looks at a captured frame every two seconds and presses what that
screen needs: Down to "Next" on the legal notices, A on each unticked box of
the terms and then A on "Confirm", and A (Enter) every few seconds on any
other screen, which passes the start and first-boot screens and continues
the save. With -FirstBoot the run starts with no saves at all (a fresh
profile), and its data folder then holds a save to start later runs from
(-Seed <run folder>\data).

Needs the diagnostics build (scripted keys, frame capture):
    cargo build --profile diag -p darner --features diagnostics
or pass -Build.

.EXAMPLE
.\scripts\bench.ps1 -Label baseline
.\scripts\bench.ps1 -Label no-opt -Switches @{ DARNER_SHADER_OPT = '0' }
.\scripts\bench.ps1 -Compare <run folder>,<run folder>

.EXAMPLE
# The same walk in every run, from the world's first frame: 5 s ahead, turn
# right for 2 s, 6 s ahead (DARNER_KEYS_FROM=world).
.\scripts\bench.ps1 -Label walk -Route '5-10:W,10-12:L,12-18:W'

.EXAMPLE
# The same walk over and over for two hours, and how fast memory grows; a 10-minute try first.
.\scripts\bench.ps1 -Label soak-try -Soak -Seconds 600 -BootTimeout 10800 -Dlss off -RayTracing on -CaptureEvery 0 -Route '5-10:W,10-12:L,12-18:W'
.\scripts\bench.ps1 -Label soak -Soak -BootTimeout 10800 -Dlss off -RayTracing on -CaptureEvery 0 -Route '5-10:W,10-12:L,12-18:W'

.EXAMPLE
# No saves yet: make one, then measure from it.
.\scripts\bench.ps1 -FirstBoot -Label seed -Seconds 60
.\scripts\bench.ps1 -Seed <the seed run's folder>\data -Label baseline

.EXAMPLE
# The 0.5 baseline: ray tracing on and off, DLSS off and Quality (3 runs each).
.\scripts\bench.ps1 -Label rt1-dlssoff -RayTracing on -Dlss off -Seconds 360 -CaptureEvery 0
.\scripts\bench.ps1 -Label rt0-dlssq -RayTracing off -Dlss quality -Seconds 360 -CaptureEvery 0

.EXAMPLE
# Summarise an earlier run again, over another window.
.\scripts\bench.ps1 -From <run folder> -Warmup 60 -Seconds 120
#>
[CmdletBinding()]
param(
    # A name for the run folder and the summary.
    [string]$Label = 'run',
    # Switches for this run: @{ DARNER_RELAY = '0' }, or 'DARNER_RELAY=0'
    # (several as a list), which also passes through `powershell -File`.
    # A comma after a value, with no '=' in what follows, is part of the value ('A=1,2,3');
    # ';' always separates.
    # They go to `darner play --set`, after the options below (they win).
    [object]$Switches = @{},
    # The title's own ray tracing (DARNER_BVH_BUILDER=1/0); default: as
    # `play` has it (off, unless the F1 menu's file or -Switches turns it on).
    [ValidateSet('default', 'on', 'off')][string]$RayTracing = 'default',
    # DLSS in place of the title's upscaling (`play --dlss`); off or quality
    # for the baseline. Needs NVIDIA's files (`darner get-dlss`) unless off.
    [ValidateSet('off', 'dlaa', 'quality', 'balanced', 'performance')][string]$Dlss = 'quality',
    # DLSS frame generation: off (not even made ready: `--no-framegen-ready`),
    # ready (made ready, off: `play`'s own start), or 2 to 6 (frames shown for
    # each one rendered; the fps reported stay the rendered ones).
    [ValidateSet('off', 'ready', '2', '3', '4', '5', '6')][string]$FrameGen = 'off',
    # DARNER_PIPELINE_BOOK: write down the pipelines the title makes (for
    # `darner warm`).
    [ValidateSet('on', 'off')][string]$PipelineBook = 'on',
    # Flicker detection (DARNER_FLICKER_DETECT=1): each presented frame shrunk
    # on the card and judged for flicker, black flashes and frozen frames; the
    # frames of the first events go to the run folder's flicker\.
    [switch]$Flicker,
    # Run although the F1 menu's saved choices differ from these options.
    [switch]$AllowMenuFile,
    # Seconds measured, after -Warmup, from the world's first frame.
    [int]$Seconds = 180,
    # Two hours measured (7200 s, unless -Seconds says otherwise) with -Route repeated all the
    # way, and the summary's memory slopes an hour (see the description).
    [switch]$Soak,
    # Seconds of world frames left out first (pipelines still being made).
    [int]$Warmup = 30,
    # Give up if the world has not started after this many seconds.
    [int]$BootTimeout = 900,
    # Keep pressing A in the world (skips cutscenes; runs then differ more).
    [switch]$SkipCutscenes,
    # A route walked in the world: a file of lines `<seconds>:<key>` or
    # `<from>-<to>:<key>` (`#` starts a comment), or such entries separated by
    # commas. It goes to DARNER_KEYS with DARNER_KEYS_FROM=world, so the
    # seconds count from the world's first frame (builds without that switch
    # count them from when input starts). Keys: W/A/S/D move, I/J/K/L turn the
    # camera, Enter is A. Its text's hash is in the summary.
    [string]$Route,
    # Seconds between captured frames (0: none).
    [int]$CaptureEvery = 20,
    # Seconds between samples of the load (processor, memory, card) in
    # samples.csv (0: none). The card's columns need nvidia-smi.
    [int]$SampleEvery = 2,
    # The data folder runs start from (default: the configured data_dir).
    [string]$Seed,
    # The run folder (default: <cache_dir's parent>\bench\<time>-<label>).
    [string]$Out,
    # The title's executable (default: the one .exe in game_dir).
    [string]$Exe,
    # Build the diagnostics build first.
    [switch]$Build,
    # Walk the first-boot screens of a profile with no saves.
    [switch]$FirstBoot,
    # Summarise this earlier run folder again instead of running.
    [string]$From,
    # Print a table of earlier runs' summaries instead of running.
    [string[]]$Compare
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$darner = Join-Path $root 'target\diag\darner.exe'
$invariant = [Globalization.CultureInfo]::InvariantCulture
if ($Switches -isnot [hashtable]) {
    $table = @{}
    $last = $null
    foreach ($pair in @($Switches) | ForEach-Object { "$_" -split '[,;]' } | Where-Object { $_ }) {
        $name, $value = $pair -split '=', 2
        if ($null -eq $value) {
            # No '=' in it: a comma inside the previous value ('A=1,2,3'), put back.
            if ($null -eq $last) { throw "a switch is NAME=VALUE, not '$pair'" }
            $table[$last] += ',' + $pair.Trim()
            continue
        }
        $last = $name.Trim()
        $table[$last] = $value.Trim()
    }
    $Switches = $table
}
# -Soak: 7200 s, or what -Seconds says (said here, and never called a two-hour soak); the route repeats.
if ($Soak -and -not $PSBoundParameters.ContainsKey('Seconds')) { $Seconds = 7200 }
if ($Soak -and -not $From -and -not $Compare) {
    if (-not $Route) { throw '-Soak repeats a route: give one with -Route (bench has no built-in route yet)' }
    if ($Seconds -le 0) { throw "-Soak with -Seconds $Seconds measures nothing" }
    if ($Switches.Keys -match '^DARNER_KEYS(_FROM)?$') { throw '-Soak sets DARNER_KEYS from -Route: leave it out of -Switches' }
    if ($Seconds -ne 7200) { Write-Warning "-Soak with -Seconds ${Seconds}: $Seconds s measured, not the two-hour soak" }
}

# The summary's columns: the frame line's fields, per frame.
$metrics = @(
    @{ key = 'fps'; head = 'fps' },
    @{ key = 'ms'; head = 'ms/frame' },
    @{ key = 'prep'; head = 'preparing' },
    @{ key = 'gpu'; head = 'GPU' },
    @{ key = 'back'; head = 'copying back' },
    @{ key = 'draws'; head = 'draws' },
    @{ key = 'dropped'; head = 'dropped' },
    @{ key = 'making'; head = 'being made' }
)
$fields = 'fps', 'ms', 'prep', 'copyms', 'texms', 'gpu', 'back', 'draws', 'dropped', 'making'
# The 5-second frame line (darner_gpu::host, Meter::frame; its numbers are those of the last
# second's frames, and its text goes on after "being made)"). Builds since the Darner rename
# say "dropped N draws or dispatches", older ones "dropped N without a host pipeline".
$lineRe = [regex]('^(?<ts>\S+Z)\s+INFO darner_gpu::host: (?<fps>[\d.]+) fps, (?<ms>[\d.]+) ms/frame ' +
    '\((?<prep>[\d.]+) preparing: copies (?<copyms>[\d.]+) ms [\d.]+ MB, textures (?<texms>[\d.]+) ms [\d.]+ MB; ' +
    '(?<gpu>[\d.]+) on the GPU; (?<back>[\d.]+) copying back [\d.]+ MB\), (?<draws>\d+) draws/frame, ' +
    'dropped (?<dropped>\d+) (?:without a host pipeline|draws or dispatches) \((?<making>\d+) being made\)')
$worldDraws = 500
# The frame log's line of every frame's length (diagnostics builds).
# FrameTimes::line prints the batch after its last present. Its lengths are rounded up.
$timesRe = [regex]'^(?<ts>\S+Z)\s+INFO darner_gpu::framelog: frame times: (?<count>\d+) frames in (?<span>[\d.]+) s \((?<lost>\d+) not kept\): .*?; each \(0\.1 ms\): (?<each>[\d ]+)\s*$'
# DLSS and frame generation, once a second (streamline.rs `line`): to check the run had what was asked.
$dlssRe = [regex]'^(?<ts>\S+Z)\s+INFO darner_gpu::streamline: DLSS per frame: (?<up>[\d.]+) upscalings by DLSS'
$fgRe = [regex]('^(?<ts>\S+Z)\s+INFO darner_gpu::streamline: DLSS Frame Generation: (?<on>\d+) presents with it on, ' +
    '(?<off>\d+) off, (?<shown>\d+) frames shown by it')
$fsrRe = [regex]('^(?<ts>\S+Z)\s+INFO darner_gpu::streamline: FSR (?<version>[34]) frame generation: ' +
    '(?<on>\d+) presents with it on \((?<hudless>\d+) with the colour without the interface\), ' +
    '(?<off>\d+) off, (?<failed>\d+) prepare dispatches failed')
# Smoothness and flicker, about once a second (host/smooth.rs, host/flicker.rs): `name=value` fields,
# `t` the seconds since the first present, `events` a list of `<t>:<ms or kind>:<p|h or tiles>`.
$smoothRe = [regex]'^(?<ts>\S+Z)\s+INFO \S+: smoothness: (?<kv>t=.*)$'
$flickerRe = [regex]'^(?<ts>\S+Z)\s+INFO \S+: flicker: (?<kv>t=.*)$'
# Frame lines are grouped by draws: scenes of different weight differ more
# than switches do, so runs are compared band by band.
$bands = @(@(500, 2000), @(2000, 3000), @(3000, 4500), @(4500, 7000), @(7000, [int]::MaxValue))
# The load sampled while the title runs (samples.csv, every -SampleEvery s).
$sampleHead = 'at,cpu_pct,private_gb,commit_gb,gpu_pct,vram_mb,power_w'

function Format-Number($value, [string]$format = '0.#') {
    if ($null -eq $value) { return '-' }
    return ([double]$value).ToString($format, $invariant)
}

function Show-Compare([string[]]$dirs) {
    $runs = foreach ($d in $dirs) {
        $path = Join-Path $d 'summary.json'
        if (-not (Test-Path -LiteralPath $path)) { throw "no summary.json in $d" }
        Get-Content -Raw -LiteralPath $path | ConvertFrom-Json
    }
    $heads = ($metrics | ForEach-Object { $_.head }) -join ' | '
    ('| run | setup | frame lines | ' + $heads + ' | p99 frame time ms | 1 % low fps | 0.1 % low fps | GPU busy % | VRAM MB (peak) | not translated | refused | crashes |')
    ('|' + ('---|' * ($metrics.Count + 11)))
    foreach ($r in $runs) {
        $cells = ($metrics | ForEach-Object { Format-Number $r.median.($_.key) }) -join ' | '
        $setup = if ($r.config) { 'RT ' + $r.config.ray_tracing + ', DLSS ' + $r.config.dlss + ', FG ' + $r.config.frame_generation } else { '-' }
        ('| ' + $r.label + ' | ' + $setup + ' | ' + $r.lines + ' | ' + $cells + ' | ' + (Format-Number $r.p99_ms) + ' | ' +
            (Format-Number $r.low1_fps) + ' | ' + (Format-Number $r.low01_fps) + ' | ' + (Format-Number $r.load.gpu_pct) + ' | ' +
            (Format-Number $r.load.vram_mb) + ' (' + (Format-Number $r.load.vram_peak_mb) + ') | ' +
            $r.untranslated + ' | ' + $r.refused + ' | ' + (Format-Number $r.crashes) + ' |')
    }
    ''
    'Medians of the 5-second frame lines in each run''s window; the ms columns are per frame; fps are frames the title renders.'
    'p99 frame time is the 99th percentile of the selected frame intervals; 1 % low fps = 1000 / p99 ms.'
    foreach ($r in $runs) {
        if ($null -ne $r.p99_ms -and -not $r.frame_time_selection) {
            ('- ' + $r.label + ': older percentile summary used entire log batches; use -From to recalculate.')
        }
        foreach ($note in @($r.notes) -match '^frame (?:log|percentiles) ') {
            ('- ' + $r.label + ': ' + $note)
        }
    }
    'GPU busy % and VRAM: window means of nvidia-smi samples (a busy share says nothing about the limit by itself).'
    ''
    # The same runs band by band: fps of the median frame line in each.
    $bandHeads = ($bands | ForEach-Object { Format-Band $_ }) -join ' | '
    ('| run | ' + $bandHeads + ' |')
    ('|' + ('---|' * ($bands.Count + 1)))
    foreach ($r in $runs) {
        $cells = foreach ($b in $bands) {
            $hit = @($r.bands | Where-Object { $_.from -eq $b[0] })
            if ($hit.Count -and $hit[0].lines) {
                '{0} ({1}; IQR {2}-{3} ms)' -f (Format-Number $hit[0].fps), $hit[0].lines,
                    (Format-Number $hit[0].ms_p25), (Format-Number $hit[0].ms_p75)
            } else { '-' }
        }
        ('| ' + $r.label + ' | ' + ($cells -join ' | ') + ' |')
    }
    ''
    'fps of the median frame line by draws per frame (frame lines in the band; interquartile range of ms/frame).'
    if (@($runs | Where-Object { $_.soak }).Count) {
        ''
        '| run | soak | measured s | private MiB/h (R2) | commit MiB/h (R2) | card MiB/h (R2) |'
        '|---|---|---|---|---|---|'
        foreach ($r in $runs) {
            if (-not $r.soak) { ('| ' + $r.label + ' | no (-From <run> -Soak works the slopes out) | - | - | - | - |'); continue }
            $cells = foreach ($k in 'private_gb', 'commit_gb', 'vram_mb') {
                $g = $r.soak.memory.$k
                if ($null -eq $g.slope_mib_per_h) { '-' } else { (Format-Number $g.slope_mib_per_h) + ' (' + (Format-Number $g.r2 '0.###') + ')' }
            }
            ('| ' + $r.label + ' | ' + $r.soak.status + ', ' + $r.soak.requested_s + ' s asked | ' + (Format-Number $r.soak.measured_s) + ' | ' +
                ($cells -join ' | ') + ' |')
        }
        ''
        'Least-squares slopes of memory over each window (a partial run''s: of what it measured); card: nvidia-smi, the whole card.'
    }
    # Runs not set up alike are not compared as if they were: say where they differ.
    $traits = [ordered]@{
        window   = { param($r) $r.window }
        route    = { param($r) $r.config.route }
        setup    = { param($r) if ($r.config) { ($r.config.ray_tracing, $r.config.dlss, $r.config.frame_generation, $r.config.pipeline_book, $r.config.flicker_detect) -join '/' } }
        switches = { param($r) (@($r.switches.PSObject.Properties | Sort-Object Name | ForEach-Object { $_.Name + '=' + $_.Value }) -join ' ') }
        gpu      = { param($r) $r.gpu }
    }
    $differ = foreach ($name in $traits.Keys) {
        $values = @($runs | ForEach-Object { $v = & $traits[$name] $_; if ("$v") { "$v" } else { '-' } })
        if (@($values | Sort-Object -Unique).Count -gt 1) {
            '- ' + $name + ': ' + ((0..($runs.Count - 1) | ForEach-Object { $runs[$_].label + ' ' + $values[$_] }) -join '; ')
        }
    }
    if ($differ) {
        ''
        'These runs differ in (weigh their numbers with that in mind):'
        $differ
    }
}

# A log line for the notes, with absolute paths (user and machine names) left out.
function Hide-Paths([string]$text) {
    return ($text -replace '[A-Za-z]:[\\/](?:[^\\/:\r\n"''<>|*?]*[\\/])*[^\\/:\s"''<>|*?,;()]*', '<path>')
}

function Format-Band($band) {
    if ($band[1] -eq [int]::MaxValue) { return ('{0}+ draws' -f $band[0]) }
    return ('{0}-{1} draws' -f $band[0], $band[1])
}

# The value below which a share `p` (0 to 1) of the values lie.
function Get-Percentile([double[]]$values, [double]$p) {
    if ($values.Count -eq 0) { return $null }
    $sorted = [double[]]($values | Sort-Object)
    return $sorted[[int][math]::Min($sorted.Count - 1, [math]::Ceiling($p * $sorted.Count) - 1)]
}

# Only intervals wholly inside the requested window. The previous report happened before the
# first present of this batch finished, and this report happened after the last one finished.
# A printed interval of n tenths lasted between max(0,n-1) and n tenths. Those bounds let us
# keep even short windows between reports without putting a boundary frame on the wrong side.
function Get-WindowFrameTimes($batches, [datetime]$worldAt, [datetime]$from, [datetime]$to, $notes) {
    $kept = [Collections.Generic.List[double]]::new()
    $width = ($to - $from).TotalMilliseconds
    $uncertain = 0
    for ($i = 1; $i -lt $batches.Count; $i++) {
        $batch = $batches[$i]
        $previous = $batches[$i - 1].at
        # A batch following the cutoff report ends its first frame after the window.
        # Keep scanning in case a later stamp crosses back.
        if ($previous -ge $to -and $batch.at -gt $to) { continue }
        $span = ($batch.at - $previous).TotalMilliseconds
        if ($span -le 0) {
            $notes.Add('frame percentiles unavailable: frame-log timestamps went backwards or repeated')
            return
        }
        if ($batch.at -lt $worldAt) { continue }
        # The producer prints its monotonic batch duration to 0.1 s. A missing report or
        # a change of wall clock can put its frame times in a different window.
        # Allow 50 ms for rounding and 1 ms for printing. If the clocks disagree during
        # warmup, the window is ambiguous too: its bounds were set from the first world line.
        if ([math]::Abs($span - $batch.spanMs) -gt 51) {
            $notes.Add('frame percentiles unavailable: missing frame-log batch or inconsistent clocks')
            return
        }
        if ($batch.at -lt $from) { continue }
        if ($batch.lost -ne 0 -or $batch.count -ne $batch.each.Length) {
            $notes.Add('frame percentiles unavailable: missing frame times in the window')
            return
        }
        $firstEnd = ($previous - $from).TotalMilliseconds
        $earliestStart = $firstEnd - $batch.each[0]
        $latestEnd = ($batch.at - $from).TotalMilliseconds
        foreach ($ms in $batch.each) { $latestEnd -= [math]::Max(0.0, $ms - 0.1) }
        for ($j = 0; $j -lt $batch.each.Length; $j++) {
            $ms = $batch.each[$j]
            $shortest = [math]::Max(0.0, $ms - 0.1)
            $latestEnd += $shortest
            if ($earliestStart -ge 0 -and $latestEnd -le $width) {
                $kept.Add($ms)
            } elseif ($latestEnd - $shortest -ge 0 -and $earliestStart + $shortest -le $width) {
                $uncertain++
            }
            if ($j -eq 0) { $earliestStart = $firstEnd } else { $earliestStart += $shortest }
        }
    }
    if ($batches.Count -and ($batches[0].at -gt $from -or $batches[-1].at -lt $to)) {
        $notes.Add('frame log does not bracket the entire window; frame percentiles cover only the recorded part')
    }
    if ($uncertain) {
        $notes.Add("frame percentiles omit boundary intervals with ambiguous times at frame-log precision (count: $uncertain)")
    }
    return $kept
}

# A smoothness or flicker line's `name=value` fields.
function Read-Fields([string]$text) {
    $kv = @{}
    foreach ($token in ($text.Trim() -split '\s+')) {
        $k, $v = $token -split '=', 2
        if ($null -ne $v) { $kv[$k] = $v }
    }
    return $kv
}

# A field's number, or $null ('-': not known).
function Get-Num($value) {
    $d = 0.0
    if ($null -ne $value -and [double]::TryParse("$value", [Globalization.NumberStyles]::Float, $invariant, [ref]$d)) { return $d }
    return $null
}

# The sum of a field over lines, the fields not known left out.
function Get-FieldSum($lines, [string]$name) {
    $values = @($lines | ForEach-Object { Get-Num $_.f[$name] } | Where-Object { $null -ne $_ })
    if (-not $values.Count) { return $null }
    return ($values | Measure-Object -Sum).Sum
}

function Get-FieldMax($lines, [string]$name) {
    $values = @($lines | ForEach-Object { Get-Num $_.f[$name] } | Where-Object { $null -ne $_ })
    if (-not $values.Count) { return $null }
    return ($values | Measure-Object -Maximum).Maximum
}

# Minutes the lines cover: from the first one's `t` to the last's, and the second before the first.
function Get-Minutes($lines) {
    if (-not $lines.Count) { return $null }
    $t0 = Get-Num $lines[0].f['t']
    $t1 = Get-Num $lines[-1].f['t']
    if ($null -eq $t0 -or $null -eq $t1) { return $null }
    return ($t1 - $t0 + 1) / 60
}

# The events a line names, each with its seconds into the run (from the log's first line): the line's
# own time less its `t`, plus the event's.
function Get-Events($lines, [datetime]$start) {
    foreach ($l in $lines) {
        $tl = Get-Num $l.f['t']
        $list = $l.f['events']
        if ($null -eq $tl -or -not $list -or $list -eq '-') { continue }
        foreach ($e in ($list -split ',')) {
            $p = $e -split ':'
            if ($p.Count -lt 3) { continue }
            $te = Get-Num $p[0]
            if ($null -eq $te) { continue }
            [pscustomobject]@{
                s     = [math]::Round(($l.at.AddSeconds($te - $tl) - $start).TotalSeconds, 1)
                raw   = $p[1]
                value = Get-Num $p[1]
                tag   = $p[2]
            }
        }
    }
}

function Get-PerMinute($count, $minutes) {
    if ($null -eq $count -or -not $minutes) { return $null }
    return [math]::Round($count / $minutes, 2)
}

function Get-Median([double[]]$values) {
    if ($values.Count -eq 0) { return $null }
    $sorted = [double[]]($values | Sort-Object)
    $mid = [int][math]::Floor($sorted.Count / 2)
    if ($sorted.Count % 2) { return $sorted[$mid] }
    return ($sorted[$mid - 1] + $sorted[$mid]) / 2
}

# The least-squares line through points (t, v): its slope and R2 (null when v does not vary), or
# $null with fewer than 3 points or no spread in t. Sums taken about the means, so large values
# (60,000 MiB) with a small slope keep their precision.
function Get-Trend($t, $v) {
    $n = $t.Count
    if ($n -lt 3) { return $null }
    $mt = 0.0; $mv = 0.0
    for ($i = 0; $i -lt $n; $i++) { $mt += $t[$i]; $mv += $v[$i] }
    $mt /= $n; $mv /= $n
    $stt = 0.0; $stv = 0.0; $svv = 0.0
    for ($i = 0; $i -lt $n; $i++) {
        $dt = $t[$i] - $mt; $dv = $v[$i] - $mv
        $stt += $dt * $dt; $stv += $dt * $dv; $svv += $dv * $dv
    }
    if ($stt -le 0) { return $null }
    return @{ slope = $stv / $stt; r2 = $(if ($svv -gt 0) { $stv * $stv / ($stt * $svv) } else { $null }) }
}

# One memory counter over the window: t in hours from the window's start, v in MiB, in sample order.
# The overall slope is the figure; the halves and the last 30 minutes tell filling that levels off
# from growth that holds.
function Get-Growth($t, $v) {
    $n = $t.Count
    $g = [ordered]@{ samples = $n; hours = $null; slope_mib_per_h = $null; r2 = $null; first_mib = $null; last_mib = $null
        change_mib = $null; peak_mib = $null; first_half_mib_per_h = $null; second_half_mib_per_h = $null; last_30min_mib_per_h = $null }
    if (-not $n) { return $g }
    $peak = $v[0]
    foreach ($x in $v) { if ($x -gt $peak) { $peak = $x } }
    $g.hours = [math]::Round($t[$n - 1] - $t[0], 3)
    $g.first_mib = [math]::Round($v[0], 1); $g.last_mib = [math]::Round($v[$n - 1], 1)
    $g.change_mib = [math]::Round($v[$n - 1] - $v[0], 1); $g.peak_mib = [math]::Round($peak, 1)
    # The slope of the points from hour $lo to hour $hi.
    $slopeOf = {
        param([double]$lo, [double]$hi)
        $ts = [Collections.Generic.List[double]]::new(); $vs = [Collections.Generic.List[double]]::new()
        for ($i = 0; $i -lt $n; $i++) { if ($t[$i] -ge $lo -and $t[$i] -le $hi) { $ts.Add($t[$i]); $vs.Add($v[$i]) } }
        $fit = Get-Trend $ts $vs
        if ($fit) { [math]::Round($fit.slope, 1) } else { $null }
    }
    $fit = Get-Trend $t $v
    if ($fit) {
        $g.slope_mib_per_h = [math]::Round($fit.slope, 1)
        $g.r2 = if ($null -ne $fit.r2) { [math]::Round($fit.r2, 3) } else { $null }
    }
    $t0 = $t[0]; $t1 = $t[$n - 1]; $mid = ($t0 + $t1) / 2
    $g.first_half_mib_per_h = & $slopeOf $t0 $mid
    $g.second_half_mib_per_h = & $slopeOf $mid $t1
    # Only where it is a part of the window, not all of it.
    if ($t1 - $t0 -ge 1) { $g.last_30min_mib_per_h = & $slopeOf ($t1 - 0.5) $t1 }
    return $g
}

function Format-Decimal([decimal]$value) { return $value.ToString('0.############################', $invariant) }

# -Soak: the route's entries repeated to cover $cover seconds from the route's start. The period is
# the last release (a press without <to> is held 0.2 s); repetition k is each written time plus k
# periods, in decimal from the text, so fractions stay exact and nothing drifts. Each entry is checked
# as the title reads it (gameinput.rs, `scripted` and `key_code`), which skips a bad one without a word.
function Expand-Route([string[]]$entries, [double]$cover) {
    $parsed = @(foreach ($e in $entries) {
        $m = [regex]::Match($e, '^(?<from>\d+(?:\.\d+)?)(?:-(?<to>\d+(?:\.\d+)?))?:(?<key>\w+)$')
        if (-not $m.Success) { throw "-Route: '$e' is not <seconds>:<key> or <from>-<to>:<key>" }
        $key = $m.Groups['key'].Value
        if ($key -cnotmatch '^(?:Enter|Esc|Tab|Back|Up|Down|Left|Right|[A-Za-z0-9])$') {
            throw "-Route: '$e': the title has no key '$key' (a letter, a digit, Enter, Esc, Tab, Back, Up, Down, Left or Right)"
        }
        $from = 0d; $to = 0d
        $timed = $m.Groups['to'].Success
        if (-not [decimal]::TryParse($m.Groups['from'].Value, [Globalization.NumberStyles]::Number, $invariant, [ref]$from) -or
            ($timed -and -not [decimal]::TryParse($m.Groups['to'].Value, [Globalization.NumberStyles]::Number, $invariant, [ref]$to))) {
            throw "-Route: '$e': a time too large"
        }
        if ($timed -and $to -le $from) { throw "-Route: '$e' holds its key for no time (<to> must be after <from>)" }
        [pscustomobject]@{ from = $from; to = $(if ($timed) { $to } else { $null }); key = $key; end = $(if ($timed) { $to } else { $from + 0.2d }) }
    })
    if (-not $parsed.Count) { throw '-Route: no entries' }
    $period = 0d
    foreach ($p in $parsed) { if ($p.end -gt $period) { $period = $p.end } }
    # Every entry takes 4 characters or more ('9:W,'): past 10,000 it cannot fit the command line.
    if ([decimal]$cover / $period * $parsed.Count -gt 10000) {
        throw ("-Route: repeated for $cover s it is over 10,000 entries, too many for the command line; " +
            'a route with fewer entries for its length, or a shorter -Seconds')
    }
    $count = [int][math]::Ceiling([decimal]$cover / $period)
    $out = [Collections.Generic.List[string]]::new()
    for ($k = 0; $k -lt $count; $k++) {
        $shift = $k * $period
        foreach ($p in $parsed) {
            $at = Format-Decimal ($p.from + $shift)
            if ($null -ne $p.to) { $at += '-' + (Format-Decimal ($p.to + $shift)) }
            $out.Add($at + ':' + $p.key)
        }
    }
    return [pscustomobject]@{ keys = $out -join ','; period = $period; count = $count }
}

# The seed may already hold crashes from another run, even one with the same PID.
# The play log's name gives the UTC start and PID; each crash record gives its UTC time and PID.
function Get-RunCrashCount([string]$dir, [long]$observedUntil) {
    $data = Join-Path $dir 'data'
    if (-not (Test-Path -LiteralPath $data -PathType Container)) { return 0 }
    $folders = @($data) + @(Get-ChildItem -LiteralPath $data -Directory |
        Where-Object { $_.Name -match '^[0-9a-f]{8}$' } | ForEach-Object { $_.FullName })
    $starts = @{}
    $output = Join-Path $dir 'darner.out.txt'
    if (Test-Path -LiteralPath $output -PathType Leaf) {
        foreach ($line in Get-Content -LiteralPath $output) {
            if ($line -match '^Log: (?:.*[\\/])?(?:darner-play|victory-nvidia-play|play)-(\d{8}-\d{6})-(\d+)\.log\s*$') {
                $started = [DateTimeOffset]::MinValue
                if ([DateTimeOffset]::TryParseExact($Matches[1], 'yyyyMMdd-HHmmss', $invariant,
                    [Globalization.DateTimeStyles]::AssumeUniversal, [ref]$started)) {
                    $starts[$Matches[2]] = $started.ToUnixTimeSeconds()
                }
            }
        }
    }
    $count = 0
    foreach ($folder in $folders) {
        $file = Join-Path $folder 'crashes.log'
        if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { continue }
        foreach ($line in Get-Content -LiteralPath $file) {
            if ($line -notmatch '^unix time (\d+), process (\d+)\s*$') { continue }
            if (-not $starts.Count) { return $null }
            $time = [long]$Matches[1]
            if ($starts.ContainsKey($Matches[2]) -and $time -ge $starts[$Matches[2]] -and $time -le $observedUntil) { $count++ }
        }
    }
    return $count
}

# Reads a run folder's log and writes summary.json and summary.md.
function Write-Summary([string]$dir, [hashtable]$facts) {
    $log = Join-Path $dir 'darner.log'
    $rows = New-Object System.Collections.Generic.List[object]
    $untranslated = @{}
    $refused = @{}
    $notes = New-Object System.Collections.Generic.List[string]
    $times = New-Object System.Collections.Generic.List[object]
    $dlssLines = New-Object System.Collections.Generic.List[object]
    $fgLines = New-Object System.Collections.Generic.List[object]
    $fsrLines = New-Object System.Collections.Generic.List[object]
    $smoothLines = New-Object System.Collections.Generic.List[object]
    $flickerLines = New-Object System.Collections.Generic.List[object]
    $first = $null
    $worldSince = $null
    $samples = @()
    $short = $false
    # Opened sharing writes: a title that did not exit when stopped still holds
    # its log open, and ReadLines then threw and the run had no summary (2 of
    # 18 walking runs, 2026-11-30).
    $stream = [System.IO.FileStream]::new($log, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete)
    $reader = [System.IO.StreamReader]::new($stream)
    $logLines = New-Object System.Collections.Generic.List[string]
    try { while ($null -ne ($l = $reader.ReadLine())) { $logLines.Add($l) } } finally { $reader.Dispose() }
    foreach ($raw in $logLines) {
        # A log written with colours (no NO_COLOR) reads the same.
        $line = $raw -replace "$([char]27)\[[0-9;]*m", ''
        if (-not $first -and $line -match '^(\S+Z)\s') { $first = [datetime]::Parse($Matches[1], $invariant).ToUniversalTime() }
        $t = $timesRe.Match($line)
        if ($t.Success) {
            $times.Add([pscustomobject]@{
                at   = [datetime]::Parse($t.Groups['ts'].Value, $invariant).ToUniversalTime()
                count = [int]$t.Groups['count'].Value
                lost = [int]$t.Groups['lost'].Value
                spanMs = 1000 * [double]::Parse($t.Groups['span'].Value, $invariant)
                # Tenths of a millisecond in the line.
                each = [double[]]@($t.Groups['each'].Value.Trim() -split '\s+' | ForEach-Object { [double]::Parse($_, $invariant) / 10 })
            })
            continue
        }
        $d = $dlssRe.Match($line)
        if ($d.Success) {
            $dlssLines.Add([pscustomobject]@{
                at = [datetime]::Parse($d.Groups['ts'].Value, $invariant).ToUniversalTime()
                up = [double]::Parse($d.Groups['up'].Value, $invariant)
            })
            continue
        }
        $g = $fgRe.Match($line)
        if ($g.Success) {
            $fgLines.Add([pscustomobject]@{
                at    = [datetime]::Parse($g.Groups['ts'].Value, $invariant).ToUniversalTime()
                on    = [double]$g.Groups['on'].Value
                off   = [double]$g.Groups['off'].Value
                shown = [double]$g.Groups['shown'].Value
            })
            continue
        }
        $g = $fsrRe.Match($line)
        if ($g.Success) {
            $fsrLines.Add([pscustomobject]@{
                at      = [datetime]::Parse($g.Groups['ts'].Value, $invariant).ToUniversalTime()
                version = $g.Groups['version'].Value
                on      = [long]$g.Groups['on'].Value
                off     = [long]$g.Groups['off'].Value
                hudless = [long]$g.Groups['hudless'].Value
                failed  = [long]$g.Groups['failed'].Value
            })
            continue
        }
        $s = $smoothRe.Match($line)
        if ($s.Success) {
            $smoothLines.Add([pscustomobject]@{
                at = [datetime]::Parse($s.Groups['ts'].Value, $invariant).ToUniversalTime()
                f  = Read-Fields $s.Groups['kv'].Value
            })
            continue
        }
        $fk = $flickerRe.Match($line)
        if ($fk.Success) {
            $flickerLines.Add([pscustomobject]@{
                at = [datetime]::Parse($fk.Groups['ts'].Value, $invariant).ToUniversalTime()
                f  = Read-Fields $fk.Groups['kv'].Value
            })
            continue
        }
        $m = $lineRe.Match($line)
        if ($m.Success) {
            $row = [ordered]@{ at = [datetime]::Parse($m.Groups['ts'].Value, $invariant).ToUniversalTime() }
            foreach ($k in $fields) { $row[$k] = [double]::Parse($m.Groups[$k].Value, $invariant) }
            $rows.Add([pscustomobject]$row)
        } elseif ($line -match 'shader does not translate.*?([0-9a-f]{16})') {
            $untranslated[$Matches[1]] = 1
        } elseif (-not $worldSince -and $line -match '^(\S+Z)\s+INFO \S+: the world: the first frame of 500 draws') {
            # (lib.rs `world_frame`: what DARNER_KEYS_FROM=world counts the route from.)
            $worldSince = [datetime]::Parse($Matches[1], $invariant).ToUniversalTime()
        } elseif ($line -match 'host (mesh )?pipeline refused.*shaders=(\[.*?\])') {
            $refused[$Matches[2]] = 1
        } elseif ($line -match 'device removed|DEVICE_REMOVED|DEVICE_HUNG|unhandled exception|slow driver compile') {
            if ($notes.Count -lt 40) { $notes.Add((Hide-Paths ($line -replace '^\S+\s+', ''))) }
        }
    }
    $world = $rows | Where-Object { $_.draws -ge $worldDraws } | Select-Object -First 1
    $window = @()
    $dlssWin = @()
    $fgWin = @()
    $fsrWin = @()
    $smoothWin = @()
    $flickerWin = @()
    $frameTimes = [double[]]@()
    $load = [ordered]@{}
    if ($world) {
        $from = $world.at.AddSeconds($Warmup)
        $to = $from.AddSeconds($Seconds)
        $window = @($rows | Where-Object { $_.at -ge $from -and $_.at -le $to })
        # Every frame of the window, for the p99 frame time (the 99th percentile
        # of frame times; the 5-second lines average the long frames away).
        $frameTimes = [double[]]@(Get-WindowFrameTimes $times $world.at $from $to $notes)
        $dlssWin = @($dlssLines | Where-Object { $_.at -ge $from -and $_.at -le $to })
        $fgWin = @($fgLines | Where-Object { $_.at -ge $from -and $_.at -le $to })
        $fsrWin = @($fsrLines | Where-Object { $_.at -ge $from -and $_.at -le $to })
        $smoothWin = @($smoothLines | Where-Object { $_.at -ge $from -and $_.at -le $to })
        $flickerWin = @($flickerLines | Where-Object { $_.at -ge $from -and $_.at -le $to })
        $samplesPath = Join-Path $dir 'samples.csv'
        if (Test-Path -LiteralPath $samplesPath) {
            $samples = @(Import-Csv -LiteralPath $samplesPath | Where-Object {
                $at = [datetime]::Parse($_.at, $invariant).ToUniversalTime(); $at -ge $from -and $at -le $to
            })
            foreach ($k in ($sampleHead -split ',' | Select-Object -Skip 1)) {
                # Cells that are not numbers (empty, or an older run's [N/A]) are left out.
                $values = [double[]]@($samples | ForEach-Object {
                    $v = 0.0
                    if ([double]::TryParse("$($_.$k)", [Globalization.NumberStyles]::Float, $invariant, [ref]$v)) { $v }
                })
                if ($k -eq 'vram_mb') {
                    # A counter that underflows reads as a number of terabytes (run 20261128-112011:
                    # 17592181866181 MB): over 1 TB (1048576 MB) is no card's memory, so the sample
                    # is left out of the mean and the peak, and the summary says how many.
                    $kept = [double[]]@($values | Where-Object { $_ -le 1048576 })
                    if ($kept.Count -lt $values.Count) {
                        $notes.Add(('video memory: ' + ($values.Count - $kept.Count) + ' of ' + $values.Count +
                            ' samples over 1 TB left out of the mean and the peak (a counter that underflowed)'))
                    }
                    $values = $kept
                }
                $load[$k] = if ($values.Count) { [math]::Round(($values | Measure-Object -Average).Average, 1) } else { $null }
                if ($k -eq 'vram_mb') {
                    $load['vram_peak_mb'] = if ($values.Count) { [math]::Round(($values | Measure-Object -Maximum).Maximum, 0) } else { $null }
                }
            }
        }
        # A frame line lands every 5 to 6 s (the log is due after 5 s and looked at once a second): fewer, or
        # none near the window's end, means the run stopped early.
        $lastAt = if ($window.Count) { $window[-1].at } else { $from }
        $short = $window.Count -lt $Seconds / 7 -or $lastAt -lt $to.AddSeconds(-14)
        if ($short) {
            $notes.Insert(0, ('incomplete run: ' + $window.Count + ' frame lines in the window, about ' +
                (Format-Number ($Seconds / 5.5)) + ' expected'))
        }
    } else {
        $notes.Add('the world never started (no frame line with 500 draws or more)')
    }
    foreach ($n in @($facts.notes)) { if ($n) { $notes.Add($n) } }
    $alt = @($facts.switches.Keys | Where-Object { "$($facts.switches[$_])" -match '^alt' })
    if ($alt.Count) {
        $notes.Insert(0, ('switch ' + ($alt -join ', ') + ' alternates: this summary mixes the two regimes; ' +
            'compare them band by band from the log'))
    }
    $median = [ordered]@{}
    $mean = [ordered]@{}
    foreach ($k in $fields) {
        $values = [double[]]@($window | ForEach-Object { $_.$k })
        $median[$k] = Get-Median $values
        $mean[$k] = if ($values.Count) { ($values | Measure-Object -Average).Average } else { $null }
    }
    $p99 = Get-Percentile $frameTimes 0.99
    $p999 = Get-Percentile $frameTimes 0.999
    # What DLSS and frame generation did in the window: upscalings per frame (about 1 with DLSS on) and
    # presents with each backend on or off, and the generated-frame count that DLSS reports.
    $dlssUp = Get-Median ([double[]]@($dlssWin | ForEach-Object { $_.up }))
    $fgOn = ($fgWin | Measure-Object -Property on -Sum).Sum
    $fgOff = ($fgWin | Measure-Object -Property off -Sum).Sum
    $fgShown = ($fgWin | Measure-Object -Property shown -Sum).Sum
    # Each backend can report off for a present handled by the other. Keep the
    # counters separate. FSR's line has no count of generated frames shown.
    $framegen = [ordered]@{ presents_on = $fgOn; presents_off = $fgOff; frames_shown = $fgShown }
    foreach ($group in ($fsrWin | Group-Object version)) {
        $framegen['fsr' + $group.Name] = [ordered]@{
            presents_on = ($group.Group | Measure-Object -Property on -Sum).Sum
            presents_off = ($group.Group | Measure-Object -Property off -Sum).Sum
            presents_hudless = ($group.Group | Measure-Object -Property hudless -Sum).Sum
            prepare_failures = ($group.Group | Measure-Object -Property failed -Sum).Sum
        }
    }
    $fgActive = $fgOn -gt 0 -or $framegen.fsr3.presents_on -gt 0 -or $framegen.fsr4.presents_on -gt 0
    # Pauses, hitches and their variability (smoothness lines), flicker (flicker lines, with -Flicker).
    $smooth = $null
    if ($smoothWin.Count) {
        $minutes = Get-Minutes $smoothWin
        $presents = Get-FieldSum $smoothWin 'presents'
        $pauses = Get-FieldSum $smoothWin 'pauses'
        $hitches = Get-FieldSum $smoothWin 'hitches'
        # The mean frame-to-frame change, weighed by each line's presents.
        $weighed = ($smoothWin | ForEach-Object {
            $v = Get-Num $_.f['var_ms']; $n = Get-Num $_.f['presents']
            if ($null -ne $v -and $null -ne $n) { $v * $n }
        } | Measure-Object -Sum).Sum
        $displayWin = @($smoothWin | Where-Object { $_.f['display'] -eq 'dxgi' })
        # Older logs report spans over possibly several presents. Their
        # maxima cannot be used as consecutive-image gaps.
        $displayGapWin = @($displayWin | Where-Object { $_.f.ContainsKey('display_gap_samples') })
        $start = if ($first) { $first } else { $smoothWin[0].at }
        $gaps = @(Get-Events $smoothWin $start | Sort-Object value -Descending | Select-Object -First 10 | ForEach-Object {
            [ordered]@{ s = $_.s; ms = $_.value; kind = $(if ($_.tag -eq 'p') { 'pause' } else { 'hitch' }) } })
        $smooth = [ordered]@{
            lines              = $smoothWin.Count
            minutes            = if ($minutes) { [math]::Round($minutes, 2) } else { $null }
            presents           = $presents
            title_frames       = Get-FieldSum $smoothWin 'title_frames'
            repeated           = Get-FieldSum $smoothWin 'repeated'
            generated          = Get-FieldSum $smoothWin 'generated'
            pauses             = $pauses
            pauses_per_min     = Get-PerMinute $pauses $minutes
            hitches            = $hitches
            hitches_per_min    = Get-PerMinute $hitches $minutes
            longest_gap_ms     = Get-FieldMax $smoothWin 'longest_ms'
            variability_ms     = if ($presents -and $null -ne $weighed) { [math]::Round($weighed / $presents, 2) } else { $null }
            display_lines      = $displayWin.Count
            display_gap_samples = Get-FieldSum $displayGapWin 'display_gap_samples'
            display_gap_updates = Get-FieldSum $displayGapWin 'updates'
            display_longest_ms = Get-FieldMax $displayGapWin 'display_longest_ms'
            held_refreshes     = Get-FieldSum $displayWin 'held'
            dropped_presents   = Get-FieldSum $displayWin 'dropped'
            worst              = $gaps
        }
    }
    $flicker = $null
    if ($flickerWin.Count) {
        $minutes = Get-Minutes $flickerWin
        $start = if ($first) { $first } else { $flickerWin[0].at }
        $kinds = @{ f = 'flicker'; b = 'black flash'; z = 'frozen' }
        # The worst: most tiles first (a frozen frame names none).
        $worst = @(Get-Events $flickerWin $start | Sort-Object @{ Expression = { [double]$_.tag }; Descending = $true }, s |
            Select-Object -First 10 | ForEach-Object { [ordered]@{ s = $_.s; kind = $kinds[$_.raw]; tiles = [int]$_.tag } })
        $counts = @{}
        foreach ($n in 'frames', 'judged', 'skipped', 'flicker', 'black', 'frozen') { $counts[$n] = Get-FieldSum $flickerWin $n }
        $flicker = [ordered]@{
            lines          = $flickerWin.Count
            minutes        = if ($minutes) { [math]::Round($minutes, 2) } else { $null }
            frames         = $counts.frames
            judged         = $counts.judged
            skipped        = $counts.skipped
            flicker        = $counts.flicker
            flicker_per_min = Get-PerMinute $counts.flicker $minutes
            black          = $counts.black
            black_per_min  = Get-PerMinute $counts.black $minutes
            frozen         = $counts.frozen
            frozen_per_min = Get-PerMinute $counts.frozen $minutes
            worst          = $worst
        }
    }
    $asked = $facts.config
    if ($asked -and $window.Count) {
        if ($asked.dlss -eq 'off' -and $dlssUp -gt 0.5) { $notes.Add('DLSS was asked off but the log shows it upscaling') }
        if ($asked.dlss -ne 'off' -and -not ($dlssUp -gt 0.5)) { $notes.Add('DLSS was asked on but the log shows (almost) no upscalings by it') }
        if ($asked.frame_generation -match '^[2-6]$' -and -not $fgActive) { $notes.Add('frame generation was asked on but never presented with it on') }
        if ($asked.frame_generation -notmatch '^[2-6]$' -and $fgActive) { $notes.Add('frame generation was asked off but presented with it on: the fps count rendered frames') }
    }
    $bandRows = foreach ($b in $bands) {
        $in = @($window | Where-Object { $_.draws -ge $b[0] -and $_.draws -lt $b[1] })
        $bandMs = [double[]]@($in | ForEach-Object { $_.ms })
        $ms = Get-Median $bandMs
        [ordered]@{
            from = $b[0]; to = $b[1]; lines = $in.Count; fps = if ($ms) { [math]::Round(1000 / $ms, 1) } else { $null }
            ms = $ms; ms_p25 = Get-Percentile $bandMs 0.25; ms_p75 = Get-Percentile $bandMs 0.75
        }
    }
    $crashes = Get-RunCrashCount $dir $facts.crash_cutoff_unix
    if ($null -eq $crashes) { $notes.Add('crash records found, but the play log name for this run is unknown') }
    if ($crashes -and $facts.crash_cutoff_from_file) { $notes.Add('old run: crash attribution uses the saved summary file time as its upper bound') }
    # A soak: memory's slope over the window, and whether it measured all of it.
    $soak = $null
    if ($facts.soak) {
        $why = New-Object System.Collections.Generic.List[string]
        $memory = [ordered]@{}
        $measured = $null
        $routeFacts = $facts.soak.route
        $route = $null
        if ($routeFacts) {
            $route = [ordered]@{ period_s = $routeFacts.period_s; repetitions = $routeFacts.repetitions; covers_s = $routeFacts.covers_s
                keys_chars = $routeFacts.keys_chars; command_line_chars = $routeFacts.command_line_chars; s_at_window_start = $null }
        } else {
            $why.Add('not run with -Soak: the route was not repeated')
        }
        if (-not $world) {
            $why.Add('the world never started')
        } else {
            # Each counter in MiB (private_gb and commit_gb are GiB, nvidia-smi's vram_mb MiB) against hours from the
            # window's start, by the samples' own times. A cell that is not a number, or not a size, is left out, never 0.
            $scale = [ordered]@{ private_gb = 1024; commit_gb = 1024; vram_mb = 1 }
            $points = @{}
            foreach ($k in $scale.Keys) { $points[$k] = @{ t = [Collections.Generic.List[double]]::new(); v = [Collections.Generic.List[double]]::new() } }
            $lastSample = $null
            foreach ($s in $samples) {
                $at = [datetime]::Parse($s.at, $invariant).ToUniversalTime()
                $lastSample = $at
                foreach ($k in $scale.Keys) {
                    $x = Get-Num $s.$k
                    # (Over 1 TB is no card's memory, a counter that underflowed as for the load above, nor this PC's.)
                    if ($null -eq $x -or [double]::IsNaN($x) -or [double]::IsInfinity($x) -or $x -lt 0 -or $x * $scale[$k] -gt 1048576) { continue }
                    $points[$k].t.Add(($at - $from).TotalHours)
                    $points[$k].v.Add($x * $scale[$k])
                }
            }
            foreach ($k in $scale.Keys) { $memory[$k] = Get-Growth $points[$k].t $points[$k].v }
            $tolerance = [math]::Max(15, 3 * $SampleEvery)
            if ($lastSample) {
                $measured = [math]::Round(($lastSample - $from).TotalSeconds, 1)
                if ($measured -lt $Seconds - $tolerance) {
                    $why.Add("the samples end $measured s into the window")
                } else {
                    # A counter that stopped answering partway is as short as its last reading (the card's is optional).
                    foreach ($k in 'private_gb', 'commit_gb') {
                        $ts = $points[$k].t
                        if (-not $ts.Count) { $why.Add("no $k readings"); continue }
                        if ($null -eq $memory[$k].slope_mib_per_h) { $why.Add("too few $k readings for a slope"); continue }
                        $until = [math]::Round(3600 * $ts[$ts.Count - 1])
                        if ($until -lt $Seconds - $tolerance) { $why.Add("$k was read only until $until s into the window") }
                    }
                }
            } else {
                $why.Add('no samples of the load in the window')
                # How far a run got that ended before its window: the log's last line (2026-12-06: two device losses 15 s in).
                for ($i = $logLines.Count - 1; $i -ge 0; $i--) {
                    if (($logLines[$i] -replace "$([char]27)\[[0-9;]*m", '') -match '^(\S+Z)\s') {
                        $logEnd = [datetime]::Parse($Matches[1], $invariant).ToUniversalTime()
                        if ($logEnd -lt $from) {
                            $measured = 0
                            $why.Insert(0, "the run ended $([math]::Round(($logEnd - $world.at).TotalSeconds, 1)) s after the world's first frame, before the window opened at $Warmup s")
                        }
                        break
                    }
                }
            }
            # A run that ended early is weighed by the part it measured: its frame lines end with it (2026-12-06: 299 lines in 1551.7 s).
            $span = if ($null -ne $measured -and $measured -lt $Seconds - $tolerance) { $measured } else { $Seconds }
            $lastLine = if ($window.Count) { $window[-1].at } else { $from }
            $linesShort = if ($span -lt $Seconds) { $window.Count -lt $span / 7 -or $lastLine -lt $from.AddSeconds($span - 14) } else { $short }
            if ($linesShort) {
                $why.Add("the frame lines end early ($($window.Count) in the window, about $(Format-Number ($span / 5.5)) expected" +
                    $(if ($span -lt $Seconds) { " in the $(Format-Number $span) s measured" }) + ')')
            }
            if ($route -and $worldSince) {
                $route.s_at_window_start = [math]::Round(($from - $worldSince).TotalSeconds, 1)
                $end = $worldSince.AddSeconds([double]$route.covers_s)
                if ($end -lt $to) { $why.Add("the route ran out $([math]::Round(($end - $from).TotalSeconds)) s into the window") }
            } elseif ($route) {
                $notes.Add("soak: the log does not say when the world's first frame was, so the route's reach is not checked")
            }
        }
        if ("$($facts.exit)" -ne 'stopped by the script') { $why.Add("the run ended early (exit: $($facts.exit))") }
        if ($crashes) { $why.Add("$crashes crash record" + $(if ($crashes -ne 1) { 's' })) }
        $soak = [ordered]@{
            status             = $(if ($why.Count) { 'partial' } else { 'complete' })
            two_hours          = -not $why.Count -and $Seconds -ge 7200
            requested_s        = $Seconds
            warmup_s           = $Warmup
            measured_s         = $measured
            incomplete_because = @($why)
            route              = $route
            memory             = $memory
        }
    }
    $summary = [ordered]@{
        label           = $facts.label
        switches        = $facts.switches
        commit          = $facts.commit
        config          = $facts.config
        effective       = $facts.effective
        gpu             = $facts.gpu
        driver          = $facts.driver
        exit            = $facts.exit
        peak_private_gb = $facts.peak_private_gb
        world_after_s   = if ($world -and $first) { [math]::Round(($world.at - $first).TotalSeconds) } else { $null }
        window          = "$Warmup-$($Warmup + $Seconds) s after the world's first frame"
        lines           = $window.Count
        median          = $median
        mean            = $mean
        frame_time_selection = 'complete-intervals'
        frames          = $frameTimes.Count
        p99_ms          = $p99
        low1_fps        = if ($p99) { [math]::Round(1000 / $p99, 1) } else { $null }
        p999_ms         = $p999
        low01_fps       = if ($p999) { [math]::Round(1000 / $p999, 1) } else { $null }
        dlss_upscalings_per_frame = $dlssUp
        framegen        = $framegen
        smoothness      = $smooth
        flicker         = $flicker
        bands           = @($bandRows)
        load            = $load
        untranslated    = $untranslated.Count
        refused         = $refused.Count
        crashes         = $crashes
        crash_cutoff_unix = $facts.crash_cutoff_unix
        crash_cutoff_from_file = $facts.crash_cutoff_from_file
        notes           = $notes
    }
    if ($soak) {
        $summary.Insert($summary.Count - 1, 'soak', $soak)
        if ($soak.status -ne 'complete') { $notes.Insert(0, 'partial soak: ' + ($soak.incomplete_because -join '; ')) }
    }
    $summary | ConvertTo-Json -Depth 5 | Set-Content -Encoding UTF8 -LiteralPath (Join-Path $dir 'summary.json')

    $switchText = if ($facts.switches.Count) {
        ($facts.switches.Keys | Sort-Object | ForEach-Object { '`' + $_ + '=' + $facts.switches[$_] + '`' }) -join ' '
    } else { 'none' }
    $heads = ($metrics | ForEach-Object { $_.head }) -join ' | '
    $md = New-Object System.Collections.Generic.List[string]
    $md.Add('## ' + $facts.label)
    $md.Add('')
    $md.Add('- commit ' + $facts.commit + ', GPU ' + $facts.gpu + ', driver ' + $facts.driver)
    $md.Add('- switches: ' + $switchText)
    if ($facts.config) {
        $c = $facts.config
        $md.Add('- setup: ray tracing ' + $c.ray_tracing + ', DLSS ' + $c.dlss + ', frame generation ' + $c.frame_generation +
            ', pipeline book ' + $c.pipeline_book + '; fps and frame times are frames the title renders (not generated ones)')
    }
    $md.Add('- world after ' + $summary.world_after_s + ' s; window ' + $summary.window + ': ' + $window.Count + ' frame lines')
    $md.Add('- shaders not translated: ' + $untranslated.Count + '; host pipelines refused: ' + $refused.Count +
        '; crash records: ' + (Format-Number $summary.crashes) + '; exit: ' + $facts.exit + '; peak private memory: ' + $facts.peak_private_gb + ' GB')
    $md.Add('')
    $md.Add('| | ' + $heads + ' |')
    $md.Add('|---|' + ('---|' * $metrics.Count))
    $md.Add('| median | ' + (($metrics | ForEach-Object { Format-Number $median[$_.key] }) -join ' | ') + ' |')
    $md.Add('| mean | ' + (($metrics | ForEach-Object { Format-Number $mean[$_.key] }) -join ' | ') + ' |')
    $md.Add('')
    if ($frameTimes.Count) {
        $md.Add('- p99 frame time: ' + (Format-Number $p99) + ' ms (1 % low ' + (Format-Number $summary.low1_fps) +
            ' fps; 99th percentile of ' + $frameTimes.Count + ' frame times); p99.9 ' + (Format-Number $p999) +
            ' ms (0.1 % low ' + (Format-Number $summary.low01_fps) + ' fps)')
    } else {
        $md.Add('- p99 frame time: - (no usable complete frame intervals in the window)')
    }
    $telemetry = @(
        if ($dlssWin.Count) { 'DLSS upscalings per frame (median) ' + (Format-Number $dlssUp) }
        if ($fgWin.Count) {
            'frame generation: ' + (Format-Number $fgOn) + ' presents on, ' +
                (Format-Number $fgOff) + ' off, ' + (Format-Number $fgShown) + ' frames shown by it'
        }
    )
    if ($telemetry.Count) { $md.Add('- ' + ($telemetry -join '; ')) }
    foreach ($version in '3', '4') {
        $fsr = $framegen["fsr$version"]
        if ($fsr) {
            $md.Add("- FSR $version frame generation: " +
                (Format-Number $fsr.presents_on) + ' presents on, ' + (Format-Number $fsr.presents_off) + ' off, ' +
                (Format-Number $fsr.presents_hudless) + ' with hudless colour, ' +
                (Format-Number $fsr.prepare_failures) + ' prepare dispatches failed')
        }
    }
    if ($smooth) {
        $md.Add('- smoothness: ' + (Format-Number $smooth.pauses_per_min) + ' pauses (gaps over 150 ms) a minute, ' +
            (Format-Number $smooth.hitches_per_min) + ' hitches (over 50 ms and twice the median) a minute, longest gap ' +
            (Format-Number $smooth.longest_gap_ms) + ' ms, frame-to-frame variability ' + (Format-Number $smooth.variability_ms) +
            ' ms; ' + (Format-Number $smooth.presents) + ' presents (' + (Format-Number $smooth.title_frames) + ' title frames, ' +
            (Format-Number $smooth.repeated) + ' repeated, ' + (Format-Number $smooth.generated) + ' generated by the swap chain)')
        if ($smooth.display_lines) {
            $gap = if ($null -eq $smooth.display_longest_ms) { 'no measured consecutive-image gap' } else {
                'longest estimated gap between consecutive present IDs ' + (Format-Number $smooth.display_longest_ms) + ' ms'
            }
            if ($null -ne $smooth.display_gap_samples) {
                $gap += ' (' + $smooth.display_gap_samples + ' of ' + $smooth.display_gap_updates + ' DXGI update pairs qualified in current-format lines)'
            }
            $md.Add('- on the screen (DXGI, ' + $smooth.display_lines + ' of ' + $smooth.lines + ' lines): ' + $gap + ', ' +
                (Format-Number $smooth.held_refreshes) +
                ' refreshes held, ' + (Format-Number $smooth.dropped_presents) + ' presents dropped')
        } else {
            $md.Add('- on the screen: - (DXGI gave no frame statistics)')
        }
        if ($smooth.worst.Count) {
            $md.Add('- worst gaps (s into the run: ms): ' + (($smooth.worst | ForEach-Object {
                (Format-Number $_.s) + ': ' + (Format-Number $_.ms) + ' (' + $_.kind + ')' }) -join ', '))
        }
    } else {
        $md.Add('- smoothness: - (no smoothness lines; diagnostics builds write them unless DARNER_SMOOTHNESS=0)')
    }
    if ($flicker) {
        $md.Add('- flicker: ' + (Format-Number $flicker.flicker_per_min) + ' A-B-A events a minute, ' +
            (Format-Number $flicker.black_per_min) + ' black flashes a minute, ' + (Format-Number $flicker.frozen_per_min) +
            ' frozen frames a minute (' + (Format-Number $flicker.frames) + ' frames read, ' + (Format-Number $flicker.judged) +
            ' judged, ' + (Format-Number $flicker.skipped) + ' skipped)')
        if ($flicker.worst.Count) {
            $md.Add('- worst flicker (s into the run: kind, tiles of 144; frames in flicker\): ' + (($flicker.worst | ForEach-Object {
                (Format-Number $_.s) + ': ' + $_.kind + ', ' + $_.tiles }) -join '; '))
        }
    } elseif ($facts.config -and $facts.config.flicker_detect -eq 'on') {
        $md.Add('- flicker: - (asked for, but no flicker lines in the window)')
    }
    $md.Add('- by draws per frame (median frame line; IQR of ms/frame; frame lines): ' +
        (($bandRows | Where-Object { $_.lines } | ForEach-Object {
            (Format-Band @($_.from, $_.to)) + ' ' + (Format-Number $_.fps) + ' fps (' + (Format-Number $_.ms) +
                ' ms, IQR ' + (Format-Number $_.ms_p25) + '-' + (Format-Number $_.ms_p75) + ' ms; ' + $_.lines + ')' }) -join ', '))
    if ($load.Count) {
        $md.Add('- load, window mean: processor ' + (Format-Number $load.cpu_pct) + ' % of all cores, private ' +
            (Format-Number $load.private_gb) + ' GB, commit ' + (Format-Number $load.commit_gb) + ' GB, card ' +
            (Format-Number $load.gpu_pct) + ' % (busy share, not proof of a GPU limit), video memory ' + (Format-Number $load.vram_mb) +
            ' MB (peak ' + (Format-Number $load.vram_peak_mb) + '), ' + (Format-Number $load.power_w) + ' W')
    }
    if ($soak) {
        $state = if ($soak.status -ne 'complete') { 'PARTIAL (' + ($soak.incomplete_because -join '; ') + ')' }
            elseif ($soak.two_hours) { 'complete two-hour run' } else { 'complete, but not a two-hour soak' }
        $repeat = if ($soak.route) {
            '; route repeated ' + $soak.route.repetitions + ' times every ' + (Format-Decimal $soak.route.period_s) + ' s, ' +
                (Format-Decimal $soak.route.covers_s) + ' s from the world''s first frame'
        } else { '' }
        $md.Add('- soak: ' + $state + '; ' + (Format-Number $soak.measured_s) + ' of ' + $soak.requested_s + ' s measured' + $repeat)
        $names = [ordered]@{ private_gb = 'private (the title)'; commit_gb = 'commit (the PC)'; vram_mb = 'card (nvidia-smi, the whole card)' }
        $over = if ($soak.status -ne 'complete' -and $null -ne $soak.measured_s) { 'the ' + (Format-Number $soak.measured_s) + ' s of the window measured' } else { 'the window' }
        $md.Add('- memory growth over ' + $over + ', least squares (MiB an hour; R2; samples): ' + (($names.Keys | ForEach-Object {
            $g = $soak.memory[$_]
            $names[$_] + ' ' + $(if ($null -ne $g.slope_mib_per_h) { (Format-Number $g.slope_mib_per_h) + ' (' + (Format-Number $g.r2 '0.###') + '; ' + $g.samples + ')' } else { '- (' + $g.samples + ' samples)' })
        }) -join ', '))
        foreach ($k in $names.Keys) {
            $g = $soak.memory[$k]
            if (-not $g.samples) { continue }
            $md.Add('- ' + $names[$k] + ': ' + (Format-Number $g.first_mib) + ' MiB first, ' + (Format-Number $g.last_mib) + ' last (' +
                (Format-Number $g.change_mib) + '), peak ' + (Format-Number $g.peak_mib) + '; MiB an hour in the first half ' +
                (Format-Number $g.first_half_mib_per_h) + ', the second ' + (Format-Number $g.second_half_mib_per_h) + ', the last 30 minutes ' +
                $(if ($null -ne $g.last_30min_mib_per_h) { Format-Number $g.last_30min_mib_per_h } else { '- (under an hour measured)' }))
        }
        $md.Add('- (a slope is growth seen, not a leak: gone by the last 30 minutes is filling that levels off, falling then is memory given back, holding is sustained, a low R2 is memory going up and down)')
    }
    if ($notes.Count) {
        $md.Add('')
        $md.Add('Notes:')
        $md.Add('')
        foreach ($n in $notes) { $md.Add('- ' + $n) }
    }
    $md | Set-Content -Encoding UTF8 -LiteralPath (Join-Path $dir 'summary.md')
    $md | ForEach-Object { Write-Host $_ }
    return [bool]$world -and (-not $soak -or $soak.status -eq 'complete')
}

if ($Compare) {
    Show-Compare $Compare
    return
}

if ($From) {
    $oldSummary = Get-Item -LiteralPath (Join-Path $From 'summary.json')
    $old = Get-Content -Raw -LiteralPath $oldSummary.FullName | ConvertFrom-Json
    $switchTable = @{}
    if ($old.switches) { $old.switches.PSObject.Properties | ForEach-Object { $switchTable[$_.Name] = $_.Value } }
    $facts = @{
        label = $old.label; switches = $switchTable; commit = $old.commit; gpu = $old.gpu; driver = $old.driver
        exit = $old.exit; peak_private_gb = $old.peak_private_gb; config = $old.config; effective = $old.effective
        crash_cutoff_unix = $old.crash_cutoff_unix; crash_cutoff_from_file = $old.crash_cutoff_from_file
    }
    # A soak is summarised again as one, over its own window unless -Seconds or -Warmup say otherwise;
    # -Soak works the slopes out for any run (one without it says the route was not repeated).
    if ($old.soak) {
        if (-not $PSBoundParameters.ContainsKey('Seconds')) { $Seconds = $old.soak.requested_s }
        if (-not $PSBoundParameters.ContainsKey('Warmup')) { $Warmup = $old.soak.warmup_s }
        $facts.soak = @{ route = $old.soak.route }
    } elseif ($Soak) {
        $facts.soak = @{ route = $null }
    }
    if ($null -eq $facts.crash_cutoff_unix) {
        # Older runs recorded no process-exit time. Keep this upper bound stable across later -From calls.
        $facts.crash_cutoff_unix = ([DateTimeOffset]$oldSummary.LastWriteTimeUtc).ToUnixTimeSeconds()
        $facts.crash_cutoff_from_file = $true
    }
    if (-not (Write-Summary $From $facts)) { exit 1 }
    return
}

if ($Build) {
    Push-Location $root
    try {
        cargo build --profile diag -p darner --features diagnostics
        if ($LASTEXITCODE -ne 0) { throw 'build failed' }
    } finally { Pop-Location }
}
if (-not (Test-Path $darner)) {
    throw "no diagnostics build at $darner (cargo build --profile diag -p darner --features diagnostics, or -Build)"
}

# The configuration as `darner config` resolves it (darner.toml and the
# DARNER_*_DIR variables).
Push-Location $root
try { $config = & $darner config } finally { Pop-Location }
# A configured folder inside the repository (docs/asset-policy.md): stop.
$violation = @($config | Where-Object { "$_" -match 'POLICY VIOLATION' })
if ($violation.Count) { throw ('darner config: ' + ($violation -join '; ')) }
function Get-ConfigPath([string]$name) {
    foreach ($line in $config) {
        if ($line -match "^$name\s*:\s*(.+?)(\s+\(does not exist\))?$") { return $Matches[1] }
    }
    return $null
}
$gameDir = Get-ConfigPath 'game_dir'
$cacheDir = Get-ConfigPath 'cache_dir'
$dataDir = Get-ConfigPath 'data_dir'
if (-not $Exe) {
    if (-not $gameDir -or $gameDir -eq '(not set)') { throw 'no game_dir configured (darner.toml or DARNER_GAME_DIR), and no -Exe' }
    $exes = @(Get-ChildItem -LiteralPath $gameDir -Filter '*.exe' -File)
    if ($exes.Count -ne 1) { throw "game_dir holds $($exes.Count) executables; name one with -Exe" }
    $Exe = $exes[0].FullName
}
if (-not $Seed) { $Seed = $dataDir }
if (-not $Out) {
    # Beside cache_dir, not in it: a run's data folder inside cache_dir is
    # refused by `darner` (the cache may be deleted at any time).
    $Out = Join-Path (Split-Path -Parent $cacheDir) ('bench\{0}-{1}' -f (Get-Date -Format 'yyyyMMdd-HHmmss'), ($Label -replace '[^\w.-]', '_'))
}
# The run folder holds the title's log, frames and saves: never in the repository.
$outFull = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out).TrimEnd('\', '/') + '\'
$rootFull = [IO.Path]::GetFullPath($root).TrimEnd('\', '/') + '\'
if ($outFull.StartsWith($rootFull, [StringComparison]::OrdinalIgnoreCase)) {
    throw "the run folder $Out is inside the repository ($root); put it beside cache_dir or elsewhere (not inside cache_dir)"
}
$frames = Join-Path $Out 'frames'
$runData = Join-Path $Out 'data'
$keys = Join-Path $Out 'keys.txt'
# Logs go to stderr; stdout has the loader's few plain lines.
$log = Join-Path $Out 'darner.log'
$stdout = Join-Path $Out 'darner.out.txt'
$stdin = Join-Path $Out 'stdin.txt'
New-Item -ItemType Directory -Force -Path $frames | Out-Null
New-Item -ItemType File -Force -Path $keys | Out-Null
New-Item -ItemType File -Force -Path $stdin | Out-Null
if ($FirstBoot) {
    New-Item -ItemType Directory -Force -Path $runData | Out-Null
} elseif (Test-Path -LiteralPath $Seed) {
    Copy-Item -Recurse -Force -LiteralPath $Seed -Destination $runData
} else {
    throw "the seed data folder $Seed does not exist (no saves yet? run once with -FirstBoot)"
}

# What `darner play` is asked: the options, then -Switches (a later --set wins). `play` clears the other
# DARNER_* variables, so the run's own go here (DARNER_DATA_DIR is one it keeps: set below).
$playSet = [ordered]@{
    DARNER_KEYS_FILE     = $keys
    DARNER_CAPTURE       = $frames
    DARNER_PIPELINE_BOOK = $(if ($PipelineBook -eq 'on') { '1' } else { '0' })
}
if ($RayTracing -ne 'default') { $playSet['DARNER_BVH_BUILDER'] = $(if ($RayTracing -eq 'on') { '1' } else { '0' }) }
if ($FrameGen -eq 'off') {
    # (Over what the F1 menu's file may hold; the file itself is checked below.)
    $playSet['DARNER_FRAMEGEN'] = '0'
    $playSet['DARNER_FRAMEGEN_X'] = '0'
}
if ($Flicker) {
    $playSet['DARNER_FLICKER_DETECT'] = '1'
    # (The run folder, checked above to be outside the repository: the frames are the game's.)
    $playSet['DARNER_FLICKER_DIR'] = Join-Path $Out 'flicker'
}
$routeHash = $null
$soakRoute = $null
if ($Route) {
    $text = if (Test-Path -LiteralPath $Route -PathType Leaf) { Get-Content -Raw -LiteralPath $Route } else { $Route }
    $entries = @($text -split "`r?`n" | ForEach-Object { $_ -replace '#.*$', '' } | ForEach-Object { $_ -split ',' } |
        ForEach-Object { $_.Trim() } | Where-Object { $_ })
    foreach ($e in $entries) {
        if ($e -notmatch '^\d+(\.\d+)?(-\d+(\.\d+)?)?:\w+$') { throw "-Route: '$e' is not <seconds>:<key> or <from>-<to>:<key>" }
    }
    $playSet['DARNER_KEYS'] = $entries -join ','
    $playSet['DARNER_KEYS_FROM'] = 'world'
    $sha = [Security.Cryptography.SHA256]::Create()
    $routeHash = -join ($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($playSet['DARNER_KEYS'])) | Select-Object -First 8 | ForEach-Object { $_.ToString('x2') })
    if ($Soak) {
        # (The hash above is of the route as written, so a soak and a plain run of one route match.) The loop
        # stops 9 s past the window, counted from when it saw the first world frame line; the route counts
        # from the first world frame, a few seconds before: 120 s more covers that.
        $grown = Expand-Route $entries ($Warmup + $Seconds + 9 + 120)
        $playSet['DARNER_KEYS'] = $grown.keys
        $soakRoute = [ordered]@{
            period_s = [double]$grown.period; repetitions = $grown.count; covers_s = [double]($grown.period * $grown.count)
            keys_chars = $grown.keys.Length; command_line_chars = $null
        }
    }
}
foreach ($k in $Switches.Keys) { $playSet[$k] = [string]$Switches[$k] }
$playArgs = @('play', "`"$Exe`"", '--dlss', $Dlss)
if ($FrameGen -eq 'off') { $playArgs += '--no-framegen-ready' }
elseif ($FrameGen -ne 'ready') { $playArgs += @('--framegen', $FrameGen) }
foreach ($k in $playSet.Keys) { $playArgs += @('--set', "`"$k=$($playSet[$k])`"") }
# CreateProcessW takes 32,767 characters, and `play` keeps every --set again in DARNER_MENU_ARGS (its restart
# line, a variable with the same limit): stop here, with room to spare, rather than cut anything short.
$commandLine = ('"{0}" ' -f $darner) + ($playArgs -join ' ')
# (Windows PowerShell's Start-Process puts a space after every argument, the last one too.)
if ($PSVersionTable.PSVersion.Major -lt 6) { $commandLine += ' ' }
if ($commandLine.Length -gt 32000) {
    throw ("the command line to darner would be $($commandLine.Length) characters, over the 32,000 that fit" +
        $(if ($Soak) { ' (the route repeated for the soak): a route with fewer entries for its length, or a shorter -Seconds' } else { '' }))
}
if ($soakRoute) {
    $soakRoute.command_line_chars = $commandLine.Length
    Write-Host ('soak: the route repeated {0} times, every {1} s, {2} s from the world''s first frame ({3} characters of DARNER_KEYS)' -f
        $soakRoute.repetitions, (Format-Decimal $grown.period), (Format-Decimal ($grown.period * $grown.count)), $soakRoute.keys_chars)
    if ($CaptureEvery -gt 0) { Write-Host "soak: a frame is also captured every $CaptureEvery s for the whole run (-CaptureEvery 0: none)" }
}
$config = [ordered]@{
    ray_tracing      = $RayTracing
    dlss             = $Dlss
    frame_generation = $FrameGen
    pipeline_book    = $PipelineBook
    flicker_detect   = $(if ($Flicker) { 'on' } else { 'off' })
    route            = $(if (-not $Route) { $null } elseif (Test-Path -LiteralPath $Route -PathType Leaf) { "$(Split-Path -Leaf $Route) ($routeHash)" } else { "inline ($routeHash)" })
}

# Where `play` keeps its files (home() in play.rs). It starts in $root, so a relative DARNER_HOME is under that.
# (Not Join-Path below: it stops the script when DARNER_HOME is on a drive that is not there.)
$darnerHome = if ($env:DARNER_HOME) { [IO.Path]::Combine($root, $env:DARNER_HOME) } else { Join-Path $env:LOCALAPPDATA 'darner' }
# `play` reads the F1 menu's saved choices over its options (settings() in play.rs).
$menuNotes = New-Object System.Collections.Generic.List[string]
$menuFile = [IO.Path]::Combine($darnerHome, 'darner-settings.txt')
if (Test-Path -LiteralPath $menuFile) {
    $saved = @{}
    foreach ($l in Get-Content -LiteralPath $menuFile) {
        $n, $v = $l -split '=', 2
        if ($null -ne $v -and $n.Trim() -cmatch '^DARNER_[A-Z0-9_]+$') { $saved[$n.Trim()] = $v.Trim() }
    }
    $wantFg = if ($FrameGen -match '^[2-6]$') { $FrameGen } else { '0' }
    $clash = New-Object System.Collections.Generic.List[string]
    $expect = @{
        DARNER_MENU_CONSOLE = 'series-x'; DARNER_MENU_RES = '1440'; DARNER_MENU_DLSS = $Dlss; DARNER_MENU_FPS = '1000'
    }
    foreach ($k in $expect.Keys) {
        if ($saved.ContainsKey($k) -and $saved[$k] -ne $expect[$k]) { $clash.Add("$k=$($saved[$k]) (the run wants $($expect[$k]))") }
    }
    if ($saved.ContainsKey('DARNER_MENU_FRAMEGEN')) {
        $fg = $saved['DARNER_MENU_FRAMEGEN']
        if ($fg -eq '1') { $fg = '2' }
        if ($fg -ne $wantFg) { $clash.Add("DARNER_MENU_FRAMEGEN=$($saved['DARNER_MENU_FRAMEGEN']) (the run wants $wantFg)") }
    }
    if ($clash.Count -and -not $AllowMenuFile) {
        throw ("the F1 menu's saved choices in $menuFile would override the options: " + ($clash -join '; ') +
            '. Put them back in the menu, or pass -AllowMenuFile (the summary then records what play used).')
    }
    foreach ($c in $clash) { $menuNotes.Add("the F1 menu's file overrides the options: $c") }
    foreach ($k in $saved.Keys | Where-Object { $_ -notlike 'DARNER_MENU_*' } | Sort-Object) {
        $menuNotes.Add("the F1 menu's file sets $k=$($saved[$k]) (overridden by the run's own --set where it has one)")
    }
}
# Without NVIDIA's files `play` asks on its console whether to fetch them (and waits): looked for here as it
# does (streamline_dir in play.rs), so an unattended run stops with a message instead.
if ($Dlss -ne 'off') {
    $sl = @()
    if ($env:DARNER_STREAMLINE_DIR) { $sl += $env:DARNER_STREAMLINE_DIR }
    $here = Split-Path -Parent $darner
    $sl += [IO.Path]::Combine($darnerHome, 'nvidia-sdk\Streamline\bin\x64'), (Join-Path $here 'nvidia-sdk\Streamline\bin\x64'), $here
    if (-not ($sl | Where-Object { Test-Path -LiteralPath (Join-Path $_ 'sl.interposer.dll') })) {
        throw "no NVIDIA files (sl.interposer.dll) for -Dlss ${Dlss}: run 'darner get-dlss' first, or use -Dlss off"
    }
}

function Send-Keys([string[]]$names) {
    # Appended through a shared stream, not Add-Content: Windows PowerShell's
    # Add-Content also opens the file to read it and fails ("stream was not
    # readable") when that lands on one of the title's reads of the file
    # (DARNER_KEYS_FILE, every 50 ms). A clash left is retried.
    $bytes = [Text.Encoding]::ASCII.GetBytes((($names | ForEach-Object { "$_`r`n" }) -join ''))
    for ($try = 1; ; $try++) {
        try {
            $stream = [IO.File]::Open($keys, [IO.FileMode]::Append, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite)
            try { $stream.Write($bytes, 0, $bytes.Length) } finally { $stream.Dispose() }
            return
        } catch [IO.IOException] {
            # The title reads the file every 50 ms; past about 5 s of clashes
            # (a stalled title, say) the keys are dropped, not the run.
            if ($try -ge 200) { Write-Warning "keys not sent ($($names -join ' ')): $($_.Exception.Message)"; return }
            Start-Sleep -Milliseconds 25
        }
    }
}

# What a captured menu frame shows. The two screens that A alone does not
# pass are told apart by their layout, measured on the title's own frames
# (coordinates on a 1920x1080 capture, scaled to the capture's size): the
# legal notices (Copyright, Photosensitivity, a Next button) and the terms
# (two boxes to tick, a Confirm button). Returns `notices:<focus>`,
# `terms:<focus>:<privacy ticked>:<terms ticked>`, or `other`.
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;

public static class BenchScreen {
    const double W0 = 1920, H0 = 1080;

    public static string Classify(string path) {
        using (var bmp = new Bitmap(path)) {
            int w = bmp.Width, h = bmp.Height;
            var data = bmp.LockBits(new Rectangle(0, 0, w, h), ImageLockMode.ReadOnly, PixelFormat.Format24bppRgb);
            var px = new byte[data.Stride * h];
            Marshal.Copy(data.Scan0, px, 0, px.Length);
            bmp.UnlockBits(data);
            Func<int, int, double> lum = (x, y) => {
                int i = y * data.Stride + x * 3;
                return 0.114 * px[i] + 0.587 * px[i + 1] + 0.299 * px[i + 2];
            };
            Func<double, int> X = v => (int)Math.Round(v / W0 * w);
            Func<double, int> Y = v => (int)Math.Round(v / H0 * h);
            // Mean brightness of a row segment.
            Func<int, int, int, double> row = (y, x0, x1) => {
                double s = 0; for (int x = x0; x < x1; x++) s += lum(x, y); return s / Math.Max(1, x1 - x0);
            };
            // A horizontal outline at y: the rows around it differ.
            Func<double, double> edge = y0 => {
                int y = Y(y0), x0 = X(25), x1 = X(470); double best = 0;
                for (int d = -1; d <= 1; d++) best = Math.Max(best, Math.Abs(row(y + d + 1, x0, x1) - row(y + d - 1, x0, x1)));
                return best;
            };
            // The menu's focused entry is drawn white.
            Func<double, double, bool> focused = (a, b) => {
                double s = 0; int n = 0;
                for (int y = Y(a); y < Y(b); y++) { s += row(y, X(20), X(300)); n++; }
                return n > 0 && s / n > 180;
            };
            // A box is ticked when its inside holds a mark that stands out.
            Func<double, double, bool> ticked = (y0, y1) => {
                int x0 = X(50), x1 = X(71), a = Y(y0), b = Y(y1);
                var v = new System.Collections.Generic.List<double>();
                for (int y = a; y < b; y++) for (int x = x0; x < x1; x++) v.Add(lum(x, y));
                if (v.Count == 0) return false;
                v.Sort(); double median = v[v.Count / 2]; int far = 0;
                foreach (var p in v) if (Math.Abs(p - median) > 90) far++;
                return far > 0.05 * v.Count;
            };
            if (edge(374.5) > 100 && edge(437.5) > 100 && edge(543) < 10) {
                string f = focused(380, 432) ? "next" : focused(248, 304) ? "photo" : focused(180, 236) ? "copyright" : "none";
                return "notices:" + f;
            }
            if (edge(543) > 25 && edge(606) > 25 && edge(484) > 25 && edge(374.5) < 10) {
                string f = focused(549, 601) ? "confirm" : focused(448, 505) ? "terms" : focused(245, 340) ? "privacy" : "none";
                return "terms:" + f + ":" + (ticked(261, 282) ? 1 : 0) + ":" + (ticked(465, 487) ? 1 : 0);
            }
            return "other";
        }
    }
}
'@

# The key a menu screen needs, or $null to leave it to the A every few
# seconds. Ticking is a toggle, so the terms are only pressed on what the
# frame shows unticked.
function Get-MenuKey([string]$screen) {
    $part = $screen.Split(':')
    switch ($part[0]) {
        'notices' { if ($part[1] -eq 'next') { return 'Enter' } else { return 'Down' } }
        'terms' {
            $privacy = $part[2] -eq '1'
            $terms = $part[3] -eq '1'
            switch ($part[1]) {
                'privacy' { if ($privacy) { return 'Down' } else { return 'Enter' } }
                'terms' { if ($terms) { return 'Down' } else { return 'Enter' } }
                'confirm' { if ($privacy -and $terms) { return 'Enter' } else { return 'Up' } }
                default { return 'Down' }
            }
        }
    }
    return $null
}

# Asks for the next presented frame and returns its file (or $null).
function Get-Frame([double]$timeout = 5) {
    $since = Get-Date
    New-Item -ItemType File -Force -Path (Join-Path $frames 'now') | Out-Null
    while (((Get-Date) - $since).TotalSeconds -lt $timeout) {
        Start-Sleep -Milliseconds 250
        $new = Get-ChildItem -LiteralPath $frames -Filter 'frame-*.png' |
            Where-Object { $_.LastWriteTime -ge $since } | Sort-Object LastWriteTime | Select-Object -Last 1
        if ($new) {
            # The frame is written in one call; give it a moment to finish.
            Start-Sleep -Milliseconds 200
            return $new.FullName
        }
    }
    return $null
}

# The variables the run sets (DARNER_* and the switches), set inside the
# try below so its finally always puts the old values back.
$saved = @{}
$set = @{
    # (One of the variables `play` keeps; the others go through --set.)
    DARNER_DATA_DIR  = $runData
    # A plain log, whatever started the script (the lines are matched).
    NO_COLOR          = '1'
}

# Watches the log for the world's first frame line (read as it grows).
$offset = 0
$pending = ''
$worldAt = $null
function Watch-Log {
    if ($script:worldAt -or -not (Test-Path -LiteralPath $log)) { return }
    $stream = [System.IO.File]::Open($log, 'Open', 'Read', 'ReadWrite')
    try {
        if ($stream.Length -le $script:offset) { return }
        [void]$stream.Seek($script:offset, 'Begin')
        $text = $script:pending + (New-Object System.IO.StreamReader($stream)).ReadToEnd()
        $script:offset = $stream.Length
    } finally { $stream.Dispose() }
    $end = $text.LastIndexOf("`n")
    $script:pending = $text.Substring($end + 1)
    if ($end -lt 0) { return }
    foreach ($line in $text.Substring(0, $end).Split("`n")) {
        $m = $lineRe.Match(($line.TrimEnd("`r") -replace "$([char]27)\[[0-9;]*m", ''))
        if ($m.Success -and [int]$m.Groups['draws'].Value -ge $worldDraws) {
            $script:worldAt = Get-Date
            return
        }
    }
}

Write-Host "run folder: $Out"
Write-Host "title:      $Exe"
Write-Host ('setup:      ' + (($config.Keys | ForEach-Object { "$_=$($config[$_])" }) -join ' '))
Write-Host ('switches:   ' + (($Switches.Keys | Sort-Object | ForEach-Object { "$_=$($Switches[$_])" }) -join ' '))
$launched = Get-Date
$proc = $null
$exit = 'stopped by the script'
$peak = 0
# The load, every -SampleEvery s: the title's process (processor share of
# all cores, private memory), the PC's commit charge, and the card (busy
# share, memory used, power) where nvidia-smi answers; empty elsewhere.
$samplesPath = Join-Path $Out 'samples.csv'
$smi = Get-Command nvidia-smi -ErrorAction SilentlyContinue
$cores = [Environment]::ProcessorCount
$lastSample = 0
$lastCpu = $null
$smiLeft = $null
function Add-Sample($title) {
    $now = Get-Date
    # A reading that fails (the title gone between two reads, WMI busy) leaves its cell empty, never 0,
    # and the run goes on: one bad reading must not end a two-hour run without a summary.
    $cpu = ''
    $private = ''
    if ($title) {
        try {
            $used = $title.TotalProcessorTime.TotalSeconds
            if ($script:lastCpu -and $script:lastCpu.id -eq $title.Id) {
                $cpu = (100 * ($used - $script:lastCpu.used) / (($now - $script:lastCpu.at).TotalSeconds * $cores)).ToString('0.0', $invariant)
            }
            $script:lastCpu = @{ id = $title.Id; used = $used; at = $now }
            $private = ($title.PrivateMemorySize64 / 1GB).ToString('0.00', $invariant)
        } catch { }
    }
    $commit = ''
    try {
        $os = Get-CimInstance Win32_OperatingSystem
        $commit = (($os.TotalVirtualMemorySize - $os.FreeVirtualMemory) / 1MB).ToString('0.00', $invariant)
    } catch { }
    $card = @('', '', '')
    # nvidia-smi can hang while the card is in trouble: it gets 5 s, and one still running is waited
    # for (the card's cells left empty), not started again every sample.
    if ($smi -and -not ($script:smiLeft -and -not $script:smiLeft.HasExited)) {
        $answer = $null
        try {
            $info = [Diagnostics.ProcessStartInfo]::new($smi.Source, '--query-gpu=utilization.gpu,memory.used,power.draw --format=csv,noheader,nounits')
            $info.UseShellExecute = $false; $info.CreateNoWindow = $true
            $info.RedirectStandardOutput = $true; $info.RedirectStandardError = $true
            $p = [Diagnostics.Process]::Start($info)
            $read = $p.StandardOutput.ReadToEndAsync(); $null = $p.StandardError.ReadToEndAsync()
            if ($p.WaitForExit(5000)) { $answer = ($read.Result -split "`r?`n")[0]; $p.Dispose() } else { $script:smiLeft = $p }
        } catch { }
        if ($answer) {
            # Numbers only: a field the card does not report ([N/A], text) stays empty.
            $parts = @("$answer" -split ',')
            $card = @(for ($i = 0; $i -lt 3; $i++) {
                $v = 0.0
                if ($i -lt $parts.Count -and
                    [double]::TryParse($parts[$i].Trim(), [Globalization.NumberStyles]::Float, $invariant, [ref]$v)) {
                    $v.ToString('0.##', $invariant)
                } else { '' }
            })
        }
    }
    $row = @($now.ToUniversalTime().ToString('o', $invariant), $cpu, $private, $commit) + $card
    # (A file held by another program, a spreadsheet open on it, costs this row, not the run.)
    try { Add-Content -Encoding ASCII -LiteralPath $samplesPath -Value ($row -join ',') } catch { Write-Warning "a sample not written: $_" }
}
if ($SampleEvery -gt 0) { Set-Content -Encoding ASCII -LiteralPath $samplesPath -Value $sampleHead }

# The facts of the run, once the title is stopped, and its summary (true when it measured what was asked).
function Complete-Run {
    $crashCutoff = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    # What `play` finally used: the header of its own log file (named on its console, `Log: <file>`).
    $effective = [ordered]@{}
    try {
        $named = @(Get-Content -LiteralPath $stdout -ErrorAction SilentlyContinue | Where-Object { $_ -match '^Log: (.+)$' })
        if ($named.Count) {
            $playLog = ($named[0] -replace '^Log: ', '').Trim()
            $header = Get-Content -LiteralPath $playLog -TotalCount 1
            foreach ($token in ($header -split '\s+')) {
                $kv = $token -split '=', 2
                # (Names of folders and files are left out: user and machine names.)
                if ($kv.Count -eq 2 -and $kv[0] -cmatch '^DARNER_[A-Z0-9_]+$' -and $kv[1] -notmatch '[\\/:]' -and
                    $kv[0] -notmatch '_(DIR|FILE|PLAY|ARGS)$') { $effective[$kv[0]] = $kv[1] }
            }
        }
    } catch { Write-Warning "play's log header: $_" }
    if ($effective.Count -eq 0) {
        $menuNotes.Add("play's switches could not be read from its log header")
    } else {
        $bvh = $effective['DARNER_BVH_BUILDER']
        if ($RayTracing -eq 'on' -and $bvh -ne '1') { $menuNotes.Add("ray tracing was asked on but play's DARNER_BVH_BUILDER is '$bvh'") }
        if ($RayTracing -eq 'off' -and $bvh -eq '1') { $menuNotes.Add("ray tracing was asked off but play's DARNER_BVH_BUILDER is 1") }
    }
    $cards = @(Get-CimInstance Win32_VideoController)
    # `-dirty`: the build may hold changes that are not in the commit. No git (or
    # an error on stderr, which 'Stop' turns into a throw) leaves it empty.
    $commit = $null
    try { $commit = git -C $root describe --always --dirty 2>$null } catch { }
    $facts = @{
        label           = $Label
        switches        = $Switches
        commit          = $commit
        gpu             = ($cards | Select-Object -ExpandProperty Name) -join '; '
        driver          = ($cards | Select-Object -ExpandProperty DriverVersion) -join '; '
        exit            = $exit
        crash_cutoff_unix = $crashCutoff
        crash_cutoff_from_file = $false
        peak_private_gb = [math]::Round($peak / 1GB, 1)
        config          = $config
        effective       = $effective
        notes           = $menuNotes
        soak            = $(if ($Soak) { @{ route = $soakRoute } } else { $null })
    }
    return (Write-Summary $Out $facts)
}

$ended = $false
try {
    foreach ($k in $set.Keys) {
        $saved[$k] = [Environment]::GetEnvironmentVariable($k, 'Process')
        [Environment]::SetEnvironmentVariable($k, $set[$k], 'Process')
    }
    $launched = Get-Date
    # (Standard input from an empty file: `play` must not wait for an answer on a console.)
    $proc = Start-Process -FilePath $darner -ArgumentList $playArgs -WorkingDirectory $root `
        -RedirectStandardInput $stdin -RedirectStandardOutput $stdout -RedirectStandardError $log -PassThru -NoNewWindow
    # Taking the handle now keeps the exit code readable after the process ends.
    $null = $proc.Handle
    $lastPress = 0
    $lastCapture = 0
    $lastLook = 0
    $lastScreen = ''
    while ($true) {
        Start-Sleep -Milliseconds 500
        Watch-Log
        $t = ((Get-Date) - $launched).TotalSeconds
        if ($proc.HasExited) { $exit = $proc.ExitCode; break }
        # The title runs in a process `darner run` starts: the largest one.
        $title = Get-Process -Name darner -ErrorAction SilentlyContinue | Sort-Object PrivateMemorySize64 -Descending | Select-Object -First 1
        $mem = if ($title) { $title.PrivateMemorySize64 } else { 0 }
        if ($mem -gt $peak) { $peak = $mem }
        if ($SampleEvery -gt 0 -and $t - $lastSample -ge $SampleEvery) { Add-Sample $title; $lastSample = $t }
        if (-not $worldAt) {
            if ($t -gt $BootTimeout) { Write-Warning "the world did not start within $BootTimeout s"; break }
            if ($t -lt 10 -or $t - $lastLook -lt 2) { continue }
            $lastLook = $t
            $frame = Get-Frame
            $screen = if ($frame) { [BenchScreen]::Classify($frame) } else { 'other' }
            if ($screen -ne $lastScreen) {
                Write-Host ('{0,5:0}s  {1}' -f $t, $screen)
                $lastScreen = $screen
            } elseif ($frame) {
                # One frame per screen is kept, to see where a run stopped.
                Remove-Item -LiteralPath $frame -ErrorAction SilentlyContinue
            }
            $key = Get-MenuKey $screen
            if ($key) {
                Send-Keys @($key); $lastPress = $t
            } elseif ($t - $lastPress -ge 4) {
                Send-Keys @('Enter'); $lastPress = $t
            }
            continue
        }
        if ($CaptureEvery -gt 0 -and $t - $lastCapture -ge $CaptureEvery) {
            New-Item -ItemType File -Force -Path (Join-Path $frames 'now') | Out-Null
            $lastCapture = $t
        }
        if ($SkipCutscenes -and $t - $lastPress -ge 8) { Send-Keys @('Enter'); $lastPress = $t }
        # A frame line lands every 5 to 6 s: run past the window's end for the last one.
        if (((Get-Date) - $worldAt).TotalSeconds -ge $Warmup + $Seconds + 9) { break }
    }
    $ended = $true
} finally {
    # Stopping the title must not keep the variables from being put back.
    try {
        if ($proc -and -not $proc.HasExited) {
            Get-Process -Name darner -ErrorAction SilentlyContinue |
                Where-Object { $_.Id -eq $proc.Id -or $_.StartTime -ge $launched } |
                Stop-Process -Force -ErrorAction SilentlyContinue
            if (-not $proc.WaitForExit(30000)) { Write-Warning 'the title did not exit within 30 s of being stopped' }
        }
    } catch {
        Write-Warning "stopping the title: $_"
    } finally {
        foreach ($k in $saved.Keys) { [Environment]::SetEnvironmentVariable($k, $saved[$k], 'Process') }
    }
    # A soak stopped on the way (Ctrl+C, which runs only this block, or an error) still gets its
    # summary, as partial: two hours of samples are worth their slopes.
    if (-not $ended -and $Soak) {
        $exit = 'interrupted'
        try { $null = Complete-Run } catch { Write-Warning "summarising the interrupted run: $_" }
    }
}

if (-not (Complete-Run)) { exit 1 }
