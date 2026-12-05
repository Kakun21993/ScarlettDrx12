# Starts the title with the settings this fork is played with (README.md, "How to run it").
# It runs as the Series S, at 1280x720.
#   scripts\play.ps1 -Exe <path of your own copy's executable>
# -Safe         without the newer, faster ways (the first thing to try when something is wrong)
# -RayTracing   the title's own ray-traced indirect light: lit interiors, about a third slower
# -Build        target\diag (the default, the build all measurements are of) or target\release
# -More         other settings: -More @{DARNER_PANEL='1'}
# Device-removed data keeps page faults only (DARNER_D3D12_DRED=faults): the runtime's breadcrumbs
# after every command (=light) cost an RTX 2080 Ti about 37 ms of card time a frame. For a device
# loss: -More @{DARNER_D3D12_DRED='light'}
# Run it from a normal window, not as administrator: the driver then keeps its shader cache elsewhere.
# These are the settings docs\findings.md was measured with. scripts\build-darner.ps1 and darner.exe play set
# more since (the heaps' records at the submit, write-combined copies left on the card, the texture pool's): to
# compare with those, pass them with -More.
param(
    [Parameter(Mandatory)][string]$Exe,
    [switch]$Safe,
    [switch]$RayTracing,
    [ValidateSet('diag', 'release')][string]$Build = 'diag',
    [hashtable]$More = @{}
)
$settings = @{
    DARNER_TEXTURE_NO_WAIT = '1'; DARNER_RELAY = '2'; DARNER_WIDE_BACK = '1'; DARNER_CARD_REHASH_RUNS = '1'
    DARNER_JOIN_COPIES = '1'; DARNER_INDIRECT_WINDOW = '1'; DARNER_RELAY_COPY = '1'; DARNER_CARD_STEPS = '2'
    DARNER_INDIRECT_BATCH = '2'; DARNER_MAP_THREADS = '1'; DARNER_TITLE_PRIORITIES = '0'; DARNER_CARD_AWAKE = '0'
    DARNER_SHOW_AFTER = '1'; DARNER_AMBIENT = '0.8'; DARNER_D3D12_DRED = 'faults'; DARNER_SKIP_PIPELINES = 'none'
    DARNER_DISPLAY_MODE = '1280x720'
}
if ($Safe) {
    $settings.DARNER_UNDER_WIDE = '0'; $settings.DARNER_LAND_ECHO = '0'
} else {
    $settings.DARNER_THIN = '1'; $settings.DARNER_JOIN_PARTS = '8'; $settings.DARNER_UPLOAD_AHEAD = '1'
}
if ($RayTracing) { $settings.DARNER_BVH_BUILDER = '1' }
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }

$darner = Join-Path $PSScriptRoot "..\target\$Build\darner.exe"
if (-not (Test-Path $darner)) { Write-Host "No $darner. Build it first (README.md)."; exit 1 }
if (-not (Test-Path $Exe)) { Write-Host "No $Exe."; exit 1 }
# (Other settings left over in this window go; where your files are, and which card, stay: the launcher's KEPT,
# apps\darner\src\play.rs. Without DARNER_HOME here the files went to %LOCALAPPDATA%, #751.)
$paths = 'DARNER_MENU_PAD', 'DARNER_HOME', 'DARNER_ADAPTER', 'DARNER_CONFIG', 'DARNER_GAME_DIR', 'DARNER_CACHE_DIR', 'DARNER_DATA_DIR', 'DARNER_STREAMLINE_DIR', 'DARNER_FIDELITYFX_DIR', 'DARNER_LOG'
Get-ChildItem Env:DARNER_* | Where-Object { $_.Name -notin $paths } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }
$Exe = (Resolve-Path $Exe).Path
Push-Location (Join-Path $PSScriptRoot '..')   # darner.toml is looked for here
try { & $darner run $Exe --console series-s --execute } finally { Pop-Location }
exit $LASTEXITCODE
