# Builds the release exe with profile-guided optimisation: the compiler is told which code ran, and how often,
# in a run of yours, and lays out and inlines the program by that. No source differs. Three steps:
#
#   .\scripts\pgo.ps1 instrument
#       builds target\release\darner.exe so that it counts what runs (it is much slower while it counts).
#   then play or bench that exe with DARNER_EXIT_AFTER_WORLD_S=<seconds> set, once or several times
#   (start darner.exe itself: build-darner.ps1 -Build release runs cargo first, which builds the plain exe again):
#       the profile is written when the program ends by that switch, and only then (closing the window
#       writes none). Every run adds to the same profile, so a second scene widens it.
#   .\scripts\pgo.ps1 use
#       merges the profile and builds target\release\darner.exe with it. This build's last step works on one
#       core for 45 to 70 minutes (the plain release build takes 10-15). If it is done in minutes, the
#       profile did not apply.
#
# scripts\build-darner.ps1 -Build fullrelease does all three, stage 1 in target\pgo-stage1 and stage 2 in
# target\fullrelease (one -TargetDir each, so neither rebuilds what the other made), over two stages: the first is the
# instrumented run (it ends itself 300 s after the world is first drawn), the next builds with the profile and
# plays. Delete target\pgo-data to record a new profile.
# An exe built here with the profile in target\release is replaced at the next build-darner.ps1 -Build release.
# A later plain `cargo build --release --locked -p darner` gives the plain exe back. The profile stays usable
# after small source changes (a function that changed loses its counts, with a warning), not after large ones.
#
#   -Data <folder>        where the profile is kept (default target\pgo-data; no spaces in the path)
#   -TargetDir <folder>   cargo's target folder, to keep target\release\darner.exe as it is
#
# Merging needs llvm-profdata: `rustup component add llvm-tools` puts the toolchain's own beside rustc; one on
# the PATH or in Program Files\LLVM is taken otherwise.
param(
    [Parameter(Mandatory = $true, Position = 0)][ValidateSet('instrument', 'use')][string]$Step,
    [string]$Data = '',
    [string]$TargetDir = ''
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $Data) { $Data = Join-Path $root 'target\pgo-data' }
if ($Data -match '\s') { throw "the profile folder's path has a space in it ($Data): pass -Data <folder>" }
if (Get-Process darner -ErrorAction SilentlyContinue) { throw 'the game is running: close it first' }
New-Item -ItemType Directory -Force $Data | Out-Null
$build = @('build', '--release', '--locked', '-p', 'darner')
if ($TargetDir) { $build += @('--target-dir', $TargetDir) }
$exe = Join-Path $(if ($TargetDir) { $TargetDir } else { Join-Path $root 'target' }) 'release\darner.exe'
$flagsBefore = $env:RUSTFLAGS
Push-Location $root
try {
    if ($Step -eq 'instrument') {
        Get-ChildItem $Data -Filter '*.profraw' | Remove-Item -Force
        Remove-Item (Join-Path $Data 'merged.profdata') -Force -ErrorAction SilentlyContinue
        # (darner_pgo_gen: the bench exit writes the profile. A cfg, not a cargo feature: a feature changes
        # the crates' symbol names, and the profile would not match the build that uses it.)
        $env:RUSTFLAGS = "-Cprofile-generate=$Data --cfg darner_pgo_gen"
        & cargo @build
        if ($LASTEXITCODE -ne 0) { throw "the instrumented build failed ($LASTEXITCODE)" }
        # (The build's own tools were instrumented too and wrote profiles of themselves.)
        Get-ChildItem $Data -Filter '*.profraw' | Remove-Item -Force
        "instrumented: $exe"
        "now run $exe with DARNER_EXIT_AFTER_WORLD_S=<seconds> set, then: .\scripts\pgo.ps1 use"
    }
    else {
        $raw = @(Get-ChildItem $Data -Filter '*.profraw')
        if (-not $raw) { throw "no profile in $Data yet: run the instrumented exe with DARNER_EXIT_AFTER_WORLD_S=<seconds> set" }
        $profdata = $null
        $sysroot = (& rustc --print sysroot).Trim()
        $own = Get-ChildItem (Join-Path $sysroot 'lib\rustlib\*\bin\llvm-profdata.exe') -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($own) { $profdata = $own.FullName }
        if (-not $profdata) {
            $onPath = Get-Command llvm-profdata -ErrorAction SilentlyContinue
            if ($onPath) { $profdata = $onPath.Source }
        }
        if (-not $profdata) {
            $installed = Join-Path $env:ProgramFiles 'LLVM\bin\llvm-profdata.exe'
            if (Test-Path $installed) { $profdata = $installed }
        }
        if (-not $profdata) { throw 'no llvm-profdata: rustup component add llvm-tools' }
        $merged = Join-Path $Data 'merged.profdata'
        # Merged again only when a run added to the profile: build-darner.ps1 -Build fullrelease comes here at
        # every start, and a merged file written again could cost the 45 to 70 minute build once more.
        $newest = ($raw | Measure-Object LastWriteTimeUtc -Maximum).Maximum
        if ((Test-Path $merged) -and (Get-Item $merged).LastWriteTimeUtc -ge $newest) {
            "the profile is merged already ($merged)"
        } else {
            & $profdata merge -o $merged @($raw.FullName)
            if ($LASTEXITCODE -ne 0) { throw "merging the profile failed ($LASTEXITCODE), with $profdata" }
            "merged $($raw.Count) profile file(s) with $profdata"
        }
        $env:RUSTFLAGS = "-Cprofile-use=$merged"
        & cargo @build
        if ($LASTEXITCODE -ne 0) { throw "the build with the profile failed ($LASTEXITCODE)" }
        "built with the profile: $exe"
    }
}
finally {
    $env:RUSTFLAGS = $flagsBefore
    Pop-Location
}
