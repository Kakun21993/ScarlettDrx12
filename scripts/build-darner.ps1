# This script allows you to build your own darner.exe
#
#   .\scripts\build-darner.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe'
#   .\scripts\build-darner.ps1 -Exe ... -Dlss off            the title's own upscaling, no DLSS
#   .\scripts\build-darner.ps1 -Exe ... -Dlss balanced -FrameGen
#   .\scripts\build-darner.ps1 -Exe ... -SeriesS             Series S profile (1280x720 inside, faster, softer)
#   .\scripts\build-darner.ps1 -Exe ... -Build fast          Default - Rapidly builds the exe, with a noticable loss of performance.
#   .\scripts\build-darner.ps1 -Exe ... -Build release       the optimised build (10-15 minutes to build)
#   .\scripts\build-darner.ps1 -Exe ... -Build fullrelease   Build a full release (two stages, about 1 hour)
#   .\scripts\build-darner.ps1 -Exe ... -Build fullrelease -Rebuild   the same from stage 1 again: the profile and exe deleted first
#   .\scripts\build-darner.ps1 -Exe ... -Build diag          diagnostics build (slower; captures, timelines)
#   .\scripts\build-darner.ps1 -Exe ... -FrameGen -ForceMfg   3x DLSS frame generation on an RTX 40 through MFG Unlocker (a mod)
#   .\scripts\build-darner.ps1 -Exe ... -FgType fsr4 -FrameGen   AMD FSR 4 upscaling (quality) and FSR 4 frame generation (experimental)
#   .\scripts\build-darner.ps1 -Exe ... -WarmUsed            warm pipelines seen in earlier runs, then exit
#   .\scripts\build-darner.ps1 -Exe ... -More @{DARNER_AMBIENT_SPECULAR='0'}   add or override switches
#   .\scripts\build-darner.ps1 -Exe ... -Preload             every shader and pipeline made first, with a progress
#                                                             window over the title's splash screen (-Splash <file or
#                                                             URL> for another picture, -NoPreloadWindow for none)
#   .\scripts\build-darner.ps1 -Exe ... -Dlss off -NoMenu    as asked here, whatever the F1 menu saved (measuring runs)
#   .\scripts\build-darner.ps1 -Exe ... -More DARNER_AMBIENT_SPECULAR=0     the same where a hashtable
#       cannot be written (Steam's launch options); several pairs, comma-separated, in one -More
#
# In the game, F1 opens a settings menu (arrow keys pick and change, Enter does it). What it saves goes to
# darner-settings.txt under DARNER_HOME, or in the repository folder by default. The script reads it at each start.
#
# Build first (README). Run from a normal window, not as administrator. Each run writes a log to
# the logs folder under DARNER_HOME (default %LOCALAPPDATA%\darner).
# Every DARNER_... switch is described in a comment where the code reads it.
param(
    [Parameter(Mandatory)][string]$Exe,
    # fast (the default): the fast build in target\fast, roughly 3 minutes from an empty build, but not optimised
    # as one unit; release: the fully optimised one, 10-15 minutes to build, for performance tests;
    # fullrelease: release with profile-guided optimisation (scripts\pgo.ps1) in target\fullrelease, made over two
    # starts: the first plays an instrumented build that records the profile, the next builds with it.
    [ValidateSet('diag', 'fast', 'release', 'fullrelease')][string]$Build = 'fast',
    # The build's darner.exe and darner.pdb deleted before it is built; with fullrelease, also the recorded
    # profile (target\pgo-data), so stage 1 (the instrumented build and its recorded run) runs again.
    # Not passed on by the F1 menu's restart.
    [switch]$Rebuild,
    [switch]$SeriesS,
    # 1440: output and scene 2560x1440 (Series X, the image is patched); 1080to1440: scene 1920x1080 upscaled by
    # the title; 4k: the stock Series X output (3840x2160).
    [ValidateSet('1440', '1080to1440', '4k')][string]$Res = '1440',
    # DLSS Super Resolution in place of the title's upscaling; needs NVIDIA Streamline (README).
    [ValidateSet('off', 'dlaa', 'quality', 'balanced', 'performance', 'ultraperformance')][string]$Dlss = 'quality',
    # DLSS Frame Generation (RTX 40 or later, hardware-accelerated GPU scheduling on); needs DLSS.
    [switch]$FrameGen,
    # Frames shown for each one rendered with -FrameGen: 2 to 6 (more than 2 needs an RTX 50; the layer asks the
    # driver how many this card does and gives no more).
    [ValidateRange(2, 6)][int]$FrameGenX = 2,
    # Frame generation is made ready at every start with Streamline, on or off, so that the F1 menu switches it
    # and changes its amount while playing. Only with -FrameGenReady now: ready but off, Streamline's swap chain
    # held this PC's frames at 14 a second (20 without), so frame generation off is off unless asked.
    [switch]$FrameGenReady,
    # (The default now; still taken.)
    [switch]$NoFrameGenReady,
    # Which frame generation: auto (DLSS Frame Generation where it runs, else AMD's FSR 3), dlss, or fsr (FSR 3
    # even on an RTX 40/50; 2X only). FSR 3 needs AMD's FidelityFX DLLs (DARNER_FIDELITYFX_DIR, else
    # amd-sdk\FidelityFX\bin here, where Get-AMD-FSR.cmd puts them) and DLSS for the upscaling, on either console.
    # fsr4 (experimental, as `darner play --fg-type fsr4`): AMD's PC upscaler in place of DLSS (FSR 4 on RDNA 4,
    # DARNER_PC_FSR), its scene at -Dlss's size (quality where -Dlss is off), and with -FrameGen FSR 4 frame
    # generation (DARNER_FSR_FRAMEGEN=4, 2X). Same DLLs.
    [ValidateSet('auto', 'dlss', 'fsr', 'fsr4')][string]$FgType = 'auto',
    # Frames begin every 1/Fps s whatever the title asks (it asks 1/30). 1000, the default: no cap, a frame
    # begins as soon as the last is done. 30: the title's own rate.
    [ValidateRange(1, 1000)][int]$Fps = 1000,
    # -Fps also gives the title its own frame rate (DARNER_FRAME_INTERVAL_MS), so that its simulation steps by the
    # time that passed: with only our clock faster, each frame still moved game time 1/30 s and above 30 fps the game
    # ran fast. -FixedStep: our clock alone (DARNER_FRAME_INTERVAL_US), as before.
    [switch]$FixedStep,
    [switch]$ForceMfg,
    # Every shader and the loading pipelines made first (`darner preload`), then the game; the F1 menu's
    # PRELOAD SHADERS starts this again with it.
    [switch]$Preload,
    # The preload shows its progress in a window (scripts\preload-window.ps1) over the title's own splash screen
    # (SplashScreenImage in MicrosoftGame.config beside -Exe), or over the picture -Splash names: a file, or an
    # http(s) URL fetched once into splash under DARNER_HOME (default %LOCALAPPDATA%\darner). -NoPreloadWindow: in this window only.
    [string]$Splash = '',
    [switch]$NoPreloadWindow,
    [switch]$WarmUsed,
    # What the F1 menu saved (darner-settings.txt) is left out: this call's options stand. For runs
    # that are compared with each other: a saved DLSS mode went over "-Dlss off" otherwise.
    [switch]$NoMenu,
    # Switches to add or override: a hashtable (`-More @{DARNER_X='1'}`), or, where a hashtable
    # cannot be written — Steam's launch options hand every argument over as it was typed, and
    # anything else starting this with -File does too, and no parameter can be given twice —
    # `NAME=VALUE`, several of them comma-separated in one `-More`; `NAME=` unsets a switch.
    [object[]]$More = @(),
    # Overrides the saved preload worker count for this start. Zero uses each tool's default.
    [ValidateRange(0, 2147483647)][int]$PrecompileJobs,
    [string]$Language
)
$repo = Split-Path $PSScriptRoot -Parent
. (Join-Path $PSScriptRoot 'preload-window.ps1')
$preloadWindow = $null
# The F1 menu's "PRELOAD SHADERS" restarts this with -Preload (and DARNER_PRELOAD=1, read here before the
# switches below are cleared).
$preload = $Preload -or $env:DARNER_PRELOAD -eq '1'
# Its "CLEAR SHADER CACHE" restarts this with DARNER_CLEAR_SHADERS=1 (read here too): the shaders and pipelines
# made so far are deleted before the game starts (`darner clear-shaders`).
$clearShaders = $env:DARNER_CLEAR_SHADERS -eq '1'
# What the F1 menu saved: its own choices (DARNER_MENU_...) stand in for this script's options, and its
# switches go over the settings below. An empty value unsets a switch.
$homeDir = if ($env:DARNER_HOME) { $env:DARNER_HOME } else { Join-Path $env:LOCALAPPDATA 'darner' }
$homeDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($homeDir)
# The child starts from the repository folder. Keep the profile relative to this invocation.
if ($env:DARNER_HOME) { $env:DARNER_HOME = $homeDir }
$menuDir = if ($env:DARNER_HOME) { $homeDir } else { $repo }
$menuFile = Join-Path $menuDir 'darner-settings.txt'
$env:DARNER_MENU_FILE = $menuFile
if ($Language -and $Language.Trim()) { $env:DARNER_MENU_LANGUAGE = $Language.Trim() }
$darnerMessages = Get-DarnerMessages (Get-DarnerLanguage -SettingsFile $menuFile)
$menu = [ordered]@{}
if (-not $NoMenu -and (Test-Path -LiteralPath $menuFile)) {
    # F1 writes UTF-8 without a BOM. Keep compatibility with older local files.
    $settingsPath = (Get-Item -LiteralPath $menuFile).FullName
    $utf8 = [Text.UTF8Encoding]::new($false, $true)
    try {
        $text = $utf8.GetString([IO.File]::ReadAllBytes($settingsPath))
        $menuLines = $text.TrimStart([char]0xfeff) -split '\r\n|\n|\r'
    } catch [Text.DecoderFallbackException] {
        $menuLines = Get-Content -LiteralPath $menuFile
    }
    foreach ($line in $menuLines) {
        if ($line -match '^\s*(DARNER_[A-Z0-9_]+)\s*=(.*)$') { $menu[$Matches[1]] = $Matches[2].Trim() }
    }
}
$fpsWanted = $Fps
if ($menu.Contains('DARNER_MENU_CONSOLE')) { $SeriesS = $menu['DARNER_MENU_CONSOLE'] -eq 'series-s' }
if ($menu['DARNER_MENU_RES'] -in '1440', '1080to1440', '4k') { $Res = $menu['DARNER_MENU_RES'] }
$hasSavedDlss = $menu['DARNER_MENU_DLSS'] -in 'off', 'dlaa', 'quality', 'balanced', 'performance', 'ultraperformance'
if ($hasSavedDlss) { $Dlss = $menu['DARNER_MENU_DLSS'] }
$timesWanted = $FrameGenX
if ($menu.Contains('DARNER_MENU_FRAMEGEN')) {
    # 0: off; 2 to 6: that many frames shown for each one rendered (1, from an older file: 2).
    $FrameGen = $menu['DARNER_MENU_FRAMEGEN'] -match '^[1-6]$'
    if ($menu['DARNER_MENU_FRAMEGEN'] -match '^[2-6]$') { $timesWanted = [int]$menu['DARNER_MENU_FRAMEGEN'] }
}
if ($menu['DARNER_MENU_FG_TYPE'] -in 'auto', 'dlss', 'fsr', 'fsr4') { $FgType = $menu['DARNER_MENU_FG_TYPE'] }
# F1's FORCE 3X ON RTX 40: MFG Unlocker (github.com/dashdogy/MFG-Unlocker, someone else's MIT mod, fetched and
# checked by scripts\get-mfg-unlocker.ps1) loaded by darner.exe, and 3x where frame generation is on at 2x. The
# layer keeps 2x if the card still reports one generated frame at most.
if ($menu.Contains('DARNER_FORCE_MFG_RTX40')) { $ForceMfg = $menu['DARNER_FORCE_MFG_RTX40'] -eq '1' }
if ($ForceMfg -and $timesWanted -eq 2) { $timesWanted = 3 }
if ($menu['DARNER_MENU_FPS'] -match '^\d+$' -and [int]$menu['DARNER_MENU_FPS'] -ge 1 -and [int]$menu['DARNER_MENU_FPS'] -le 1000) { $fpsWanted = [int]$menu['DARNER_MENU_FPS'] }
# Pipeline workers raise shader-build throughput but also increase the startup memory peak.
# Use fewer on 16 GiB hosts; `-More` can still override this for a specific run.
$physicalRam = (Get-CimInstance -ClassName Win32_ComputerSystem -ErrorAction SilentlyContinue).TotalPhysicalMemory
$pipelineWorkers = '8'
if ($physicalRam) { $pipelineWorkers = if ($physicalRam -le 16GB) { '4' } else { '12' } }
$settings = @{
    # Submission and copy machinery
    # Left off: DARNER_RELAY=2, as fast as off on an RTX 5070 Ti (26.9 against 27.4 fps, the first cutscene's diner
    # and the prologue's cell, release, every pipeline warmed) with more frames over 50 ms, and the switch
    # fxceless/victory-fork #89 found characters' skin missing with on an RTX 5070 Laptop.
    DARNER_THIN = '1'; DARNER_JOIN_PARTS = '8'; DARNER_RELAY_COPY = '1'; DARNER_WIDE_BACK = '1'
    DARNER_CARD_REHASH_RUNS = '1'; DARNER_JOIN_COPIES = '1'; DARNER_CARD_STEPS = '2'
    # Not DARNER_CARD_AWAKE (a compute job kept running between submissions): slower in the game, 17.4 fps against
    # 19.0 on an RTX 4070 Ti SUPER, and it held a menu back (#771). -More @{DARNER_CARD_AWAKE='1'} turns it on.
    DARNER_CARD_BUFFERS_MIN_KB = '64'; DARNER_INDIRECT_WINDOW = '1'; DARNER_INDIRECT_BATCH = '2'
    DARNER_UPLOAD_AHEAD = '1'; DARNER_SHOW_AFTER = '1'; DARNER_MAP_THREADS = '1'
    # Shader writes into big write-combined copies stay on the card (-5 ms a frame)
    DARNER_WC_NO_BACK = '1'; DARNER_WC_NO_BACK_MIN_KB = '1024'
    # The title's page-mapping copies kept without Windows views (no cutscene freezes at scene cuts)
    DARNER_SOFT_VIEWS = 'copies'
    # Textures: pool with no blocks made ahead, 24 ms a pass with catch-up, levels not on demand (as play mode, #205)
    DARNER_TEXTURE_POOL = '1'; DARNER_RIPE_BLOCKS = '0'; DARNER_TEXTURE_NO_WAIT = '1'; DARNER_TEXTURE_CATCHUP = '1'
    DARNER_TEXTURE_STAGE_MS = '24'; DARNER_LEVELS_ON_DEMAND = '0'
    # DARNER_POOL_SMALL=auto, as play mode: small textures at 4 KiB in blocks of their own with a discrete NVIDIA
    # card (about 2.4 GB less on the card at the bench); other cards keep 64 KiB steps until tested
    DARNER_PRELUDE_UPLOADS = '1'; DARNER_SHOW_NEW_LATER = '1'; DARNER_POOL_SMALL = 'auto'; DARNER_TABLED_REREAD = '1'
    DARNER_QUEUE_HOST_TEXTURES = '0'
    # Descriptor heaps' records
    DARNER_HEAP_SYNC_FIRST = '1'; DARNER_SYNC_IN_PLACE = '1'; DARNER_SPANS_QUICK = '1'; DARNER_SYNC_FINE = '1'
    DARNER_HEAP_SYNC_AT_SUBMIT = '1'
    # A frame's texture passes within a budget from the frame's slack (8-16 ms, `auto`); helpers woken at each submission's
    # start (foxhound 0.2.0-pre.4, from its PR #13); the layer's threads a frame waits for above normal priority (foxhound
    # 0.2.0-pre.3). As `darner play`.
    DARNER_TEXSPK_PASS_MS = 'auto'; DARNER_PASSES_HOT = '1'; DARNER_HELPER_PRIORITY = '1'
    # Light without the title's ray tracing: an estimate of indirect light and of reflections
    DARNER_AMBIENT = '0.8'
    # Pixel programs keep the console's early depth test
    DARNER_EARLY_DEPTH = '1'
    # The heat-haze pass is left out (flickering shadows, 2026-12-07); the heap defragmentation runs (play.rs)
    DARNER_LEAVE_OUT = '731a39171b568298'
    # Hardware ray tracing, when asked, takes the legacy host side (play.rs)
    DARNER_HW_RT_HOST = 'legacy'
    # Pipelines the title makes are written down, so `darner warm` can make them ahead
    DARNER_PIPELINE_BOOK = '1'
    # Fewer makers on 16 GiB hosts reduce shader-build peak memory; `-More` can override.
    # Pipelines the library cannot hold are made again every start. The wait stays at 500 ms: at 50 ms a pass
    # a face needs is dropped.
    DARNER_PIPELINE_WORKERS = $pipelineWorkers
    # Memory stack (skornuta): unused texture slots given back, old allocators taken anew, small buffers packed
    DARNER_SLOT_EVICT = '1'
    DARNER_ALLOCATOR_TRIM = '1'
    DARNER_BUDGET_PACK = '1'
    # (Not DARNER_WAIT_RESIDENT, DARNER_AHEAD_CARD_PCT, DARNER_BUFFERS_KEPT or DARNER_AHEAD_NORMAL any more:
    # `darner play` does not set them, and a player's GPU hang after 25 minutes had them on, #205.)
}
# PCs with 16 GB of RAM or less: the host copies of title memory are cut on a 1 MiB grid, and an ask without a
# length (a root view) takes its 4 MiB cell from its own 256 KiB step on, not from the cell's start. Measured on an
# RTX 5060 Laptop (8 GB) with 16 GB of RAM, Series S, the prison's day room (diagnostics build, memory line): the
# windows 3,400 -> 2,598 MB, of them those asked for without a length 2,732 -> 980 MB, the card's share of the PC's
# memory 6.0 -> 5.2 GB, and the slowest tenth of seconds 3.7 -> 11.9 fps (median 14.0 -> 14.4); release build,
# median 16.0 -> 16.4 fps. -More @{DARNER_WINDOW_KB='4096'} restores the 4 MiB grid.
$ramGb = try { (Get-CimInstance Win32_ComputerSystem -ErrorAction Stop).TotalPhysicalMemory / 1GB } catch { 0 }
if ($ramGb -gt 0 -and $ramGb -le 16.5) {
    $settings.DARNER_WINDOW_KB = '1024'; $settings.DARNER_WINDOW_TAILS = '1'
}
if (-not $SeriesS) {
    if ($Res -eq '1440') { $settings.DARNER_NATIVE_1440P = '1' }
    elseif ($Res -eq '1080to1440') { $settings.DARNER_RENDER_1080P = '1' }
}
# Where darner.exe keeps NVIDIA's and AMD's files (its get-dlss and get-fsr, and its first start): DARNER_HOME,
# else %LOCALAPPDATA%\darner. Looked in after this repository's own folders, as darner.exe looks there before
# its own: without it, a PC set up with darner.exe ran this launcher without DLSS and said so only in this
# window (an RTX 5070 Ti, 2026-11-28: six measured runs with the title's own upscaling instead of DLSS Quality).
$darnerHome = if ($env:DARNER_HOME) { $env:DARNER_HOME } else { Join-Path $env:LOCALAPPDATA 'darner' }
if ($Dlss -ne 'off' -and $FgType -ne 'fsr4') {
    # NVIDIA's files: where DARNER_STREAMLINE_DIR says, else where Get-NVIDIA-DLSS.cmd puts them, else darner.exe's.
    $sl = if ($env:DARNER_STREAMLINE_DIR) { $env:DARNER_STREAMLINE_DIR } else {
        @((Join-Path $repo 'nvidia-sdk\Streamline\bin\x64'), (Join-Path $darnerHome 'nvidia-sdk\Streamline\bin\x64')) |
        Where-Object { Test-Path -LiteralPath (Join-Path $_ 'sl.interposer.dll') } | Select-Object -First 1
    }
    if (-not $sl) { $sl = Join-Path $repo 'nvidia-sdk\Streamline\bin\x64' }
    if (Test-Path -LiteralPath (Join-Path $sl 'sl.interposer.dll')) {
        # Absolute: the title is started from the repository's folder, where a relative path is not found.
        $sl = (Resolve-Path -LiteralPath $sl).ProviderPath
        $settings.DARNER_DLSS = '1'; $settings.DARNER_DLSS_MODE = $Dlss; $settings.DARNER_STREAMLINE_DIR = $sl
        if ($FrameGen) { $settings.DARNER_FRAMEGEN = '1'; $settings.DARNER_FRAMEGEN_X = [string]$timesWanted }
        elseif ($FrameGenReady -and -not $NoFrameGenReady) { $settings.DARNER_FRAMEGEN = '1'; $settings.DARNER_FRAMEGEN_X = '0' }   # ready, off
        # Frame generation takes 1.5 to 2 GB of the card's memory, which the layer otherwise fills with textures up
        # to nine tenths of its budget (on a 12 GB card it then ran out: no generated frames). On from the start, it
        # is left a fifth of the budget; ready but off, a little less is held back.
        if ($settings.DARNER_FRAMEGEN -eq '1') {
            $settings.DARNER_TEXTURE_ROOM_PERCENT = if ($FrameGen -and $timesWanted -gt 2) { '74' } elseif ($FrameGen) { '80' } else { '86' }
            # (held back only when a frame-generation backend was made available on this adapter)
            $settings.DARNER_FRAMEGEN_ROOM_RESERVE = '1'
        }
    }
    else {
        Write-Host ((Get-DarnerText 'launcher.sdk.nvidia_missing') -f $sl)
        Write-Host (Get-DarnerText 'launcher.sdk.nvidia_fetch')
    }
}
# AMD's FidelityFX DLLs: where DARNER_FIDELITYFX_DIR says, else where Get-AMD-FSR.cmd puts them, else darner.exe's.
$fx = if ($env:DARNER_FIDELITYFX_DIR) { $env:DARNER_FIDELITYFX_DIR } else {
    @((Join-Path $repo 'amd-sdk\FidelityFX\bin'), (Join-Path $darnerHome 'amd-fidelityfx')) |
    Where-Object { Test-Path -LiteralPath (Join-Path $_ 'amd_fidelityfx_framegeneration_dx12.dll') } | Select-Object -First 1
}
if (-not $fx) { $fx = Join-Path $repo 'amd-sdk\FidelityFX\bin' }
if (Test-Path -LiteralPath $fx) { $fx = (Resolve-Path -LiteralPath $fx).ProviderPath }
# -FgType fsr4: AMD's PC upscaler takes the title's upscalings, as `darner play --fg-type fsr4` sets it up
# (play.rs). Its scene at -Dlss's size, quality where that is off: with frame generation and no mode named the
# layer keeps the scene at the output's size, which on an RX 9070 XT (2026-11-29) rendered 2560x1440 with
# nothing upscaled and fell from about 22 to 3 fps once a save was loaded.
if ($FgType -eq 'fsr4') {
    $settings.DARNER_PC_FSR = '1'; $settings.DARNER_FIDELITYFX_DIR = $fx
    $settings.DARNER_DLSS_MODE = if ($Dlss -eq 'off') { 'quality' } else { $Dlss }
    if (-not (Test-Path -LiteralPath (Join-Path $fx 'amd_fidelityfx_upscaler_dx12.dll'))) {
        Write-Host ((Get-DarnerText 'launcher.sdk.fsr_missing') -f $fx)
        Write-Host (Get-DarnerText 'launcher.sdk.fsr_fetch')
    }
}
# AMD FSR 3 frame generation: made ready as DLSS Frame Generation is (on, or ready and off for the F1 menu).
# auto: the layer uses it only where DLSS Frame Generation does not run; fsr: DLSS Frame Generation is not asked;
# fsr4: FSR 4 frame generation on AMD's PC upscaler, without DLSS.
if ($FgType -ne 'dlss' -and ($FrameGen -or ($FrameGenReady -and -not $NoFrameGenReady))) {
    # Asked whatever is here: the layer checks the files and the card, and the start's notice (on the picture for
    # its first 30 s, and in this window) says what runs and why not. Without DLSS it stays off, on either
    # console: it needs DLSS for the upscaling.
    $settings.DARNER_FSR_FRAMEGEN = if ($FgType -eq 'fsr4') { '4' } else { '1' }; $settings.DARNER_FIDELITYFX_DIR = $fx
    if (-not (Test-Path -LiteralPath (Join-Path $fx 'amd_fidelityfx_framegeneration_dx12.dll'))) {
        Write-Host ((Get-DarnerText 'launcher.sdk.fsr3_missing') -f $fx)
        Write-Host (Get-DarnerText 'launcher.sdk.fsr3_fetch')
    }
    if ($FgType -in 'fsr', 'fsr4') { $settings.Remove('DARNER_FRAMEGEN') }
    if (-not $settings.DARNER_FRAMEGEN_X) { $settings.DARNER_FRAMEGEN_X = if ($FrameGen) { [string]$timesWanted } else { '0' } }
    if (-not $settings.DARNER_TEXTURE_ROOM_PERCENT) {
        $settings.DARNER_TEXTURE_ROOM_PERCENT = if ($FrameGen) { '80' } else { '86' }
        $settings.DARNER_FRAMEGEN_ROOM_RESERVE = '1'
    }
}
if ($FixedStep) { $settings.DARNER_FRAME_INTERVAL_US = [string][int][math]::Round(1000000 / $fpsWanted) }
elseif ($fpsWanted -ge 1000) {
    # No wait of ours, and the title told 59 (not its "no limit", which halves a per-frame scale of its own):
    # real speed from 15 to 59 rendered frames a second, measured 0.985x at 30-36.
    $settings.DARNER_FRAME_INTERVAL_MS = '0'; $settings.DARNER_TITLE_FPS = '59'
}
else { $settings.DARNER_FRAME_INTERVAL_MS = ([math]::Round(1000 / $fpsWanted, 3)).ToString([Globalization.CultureInfo]::InvariantCulture) }
if ($env:DARNER_PRELOAD_JOBS) { $settings.DARNER_PRELOAD_JOBS = $env:DARNER_PRELOAD_JOBS }
$asked = @{}   # switches the F1 menu or -More set: play mode's defaults never replace them
foreach ($k in $menu.Keys) {
    if ($k -like 'DARNER_MENU_*') { continue }
    if ($k -eq 'DARNER_FRAMEGEN_X' -and $menu.Contains('DARNER_MENU_FRAMEGEN')) { continue }
    $asked[$k] = $true
    if ($k -eq 'DARNER_TEXTURE_ROOM_PERCENT') { $settings.Remove('DARNER_FRAMEGEN_ROOM_RESERVE') }
    if ($menu[$k]) { $settings[$k] = $menu[$k] } else { $settings.Remove($k) }
}
# F1's RAY TRACING row, as darner.exe play does it (play.rs): one of the two switches, over older
# lines. Left out here, the choice never reached the game and the row showed nothing (#155).
if ($menu['DARNER_MENU_RT'] -in 'off', 'software', 'hardware') {
    $settings.Remove('DARNER_BVH_BUILDER'); $settings.Remove('DARNER_HW_RT')
    if ($menu['DARNER_MENU_RT'] -eq 'software') { $settings.DARNER_BVH_BUILDER = '1' }
    elseif ($menu['DARNER_MENU_RT'] -eq 'hardware') { $settings.DARNER_HW_RT = '1' }
}
# -More: a hashtable from a PowerShell window, or NAME=VALUE strings where one cannot be written
# (Steam's launch options, and anything else that starts this with -File, hand the arguments over
# as they were typed).
$moreSettings = [ordered]@{}
foreach ($item in $More) {
    if ($item -is [System.Collections.IDictionary]) {
        foreach ($k in $item.Keys) { $moreSettings["$k"] = "$($item[$k])" }
        continue
    }
    # A command line PowerShell did not split itself (Steam's, and -File's): the pairs may be
    # comma-separated there. A comma inside a value is left alone — DARNER_LEAVE_OUT has one —
    # so only a comma in front of another NAME= separates.
    foreach ($pair in ("$item" -split ',(?=\s*DARNER_[A-Z0-9_]+\s*=)')) {
        if ($pair -match '^\s*(DARNER_[A-Z0-9_]+)\s*=(.*)$') {
            $moreSettings[$Matches[1]] = $Matches[2].Trim()
        }
        elseif ("$pair") {
            Write-Host ((Get-DarnerText 'launcher.args.invalid_more') -f $pair)
        }
    }
}
foreach ($k in $moreSettings.Keys) {
    $asked[$k] = $true
    if ($k -eq 'DARNER_TEXTURE_ROOM_PERCENT') { $settings.Remove('DARNER_FRAMEGEN_ROOM_RESERVE') }
    if ($moreSettings[$k]) { $settings[$k] = $moreSettings[$k] } else { $settings.Remove($k) }
}
if ($env:DARNER_MENU_LANGUAGE) { $settings.DARNER_MENU_LANGUAGE = $env:DARNER_MENU_LANGUAGE }
if ($PSBoundParameters.ContainsKey('PrecompileJobs')) { $settings.DARNER_PRELOAD_JOBS = [string]$PrecompileJobs }
# Use the same choice in the preload child, which would otherwise read its own settings file.
if (-not $settings.DARNER_PRELOAD_JOBS) { $settings.DARNER_PRELOAD_JOBS = '0' }
# A held mouse that is not put back in the middle stops at the window's edge, and with it the turning.
if ($settings.DARNER_MOUSE_CAPTURE -eq '1' -and -not $settings.Contains('DARNER_MOUSE_WARP')) { $settings.DARNER_MOUSE_WARP = '1' }
# Mouse and keyboard (F1, MOUSE AND KEYBOARD), as darner.exe play does it (play.rs): the keys and
# sensitivity in bindings.ini in %LOCALAPPDATA%\darner (DARNER_HOME if set), written with the
# repository's defaults the first time, and the game started with it. Without that file named, the game
# had no mouse and keyboard however the menu was set, and KEY BINDINGS asked to turn them on (#1369).
# A DARNER_MNK_BINDINGS given with -More names another file.
if ($settings.DARNER_MNK -eq '1' -and -not $settings.DARNER_MNK_BINDINGS) {
    $mnkHome = if ($env:DARNER_HOME) { $env:DARNER_HOME } else { Join-Path $env:LOCALAPPDATA 'darner' }
    $bindings = Join-Path $mnkHome 'bindings.ini'
    if (-not (Test-Path -LiteralPath $bindings)) {
        New-Item -ItemType Directory -Force -Path $mnkHome | Out-Null
        # A copy that fails when the file is there, so the player's own keys are never written over
        # (a file made since the check above, or one the check could not see); as play.rs does it.
        try { [System.IO.File]::Copy((Join-Path $repo 'bindings.ini'), $bindings, $false) } catch { }
    }
    if (Test-Path -LiteralPath $bindings) {
        $settings.DARNER_MNK_BINDINGS = $bindings
        Write-Host ((Get-DarnerText 'launcher.input.bindings') -f $bindings)
    }
}
$console = if ($SeriesS) { 'series-s' } else { 'series-x' }
# For the menu: what it shows as the current choices, where it saves, and how it starts the game again
# (-More is not carried over a restart from the menu).
$settings.DARNER_MENU_CONSOLE = $console
$settings.DARNER_MENU_RES = $Res
$settings.DARNER_MENU_DLSS = if ($hasSavedDlss -or $settings.DARNER_DLSS -eq '1') { $Dlss } else { 'off' }
# F1's Series S PICTURE SIZE, as darner.exe play does it (play.rs `s_output_switches`): a larger output only
# with DLSS on, and the saved choice handed back to F1. Left out here, it never reached the game and F1
# showed 1920x1080 again after a restart (#22). A switch the settings file or -More names wins.
$sOut = $menu['DARNER_MENU_S_OUT']
if ($SeriesS -and $sOut -in '1440', '4k') {
    if ($settings.DARNER_DLSS -eq '1') {
        if (-not $asked.Contains('DARNER_NATIVE_1440P')) { $settings.DARNER_NATIVE_1440P = '1' }
        if ($sOut -eq '4k' -and -not $asked.Contains('DARNER_NATIVE_SIZE')) { $settings.DARNER_NATIVE_SIZE = '3840x2160' }
        $settings.DARNER_MENU_S_OUT = $sOut
    }
    else {
        Write-Host "PICTURE SIZE $sOut needs DLSS on: the game's 1920x1080 this start"
        $settings.DARNER_MENU_S_OUT = ''
    }
}
if ($ForceMfg -and $settings.DARNER_DLSS -eq '1') {
    $mfgDir = Join-Path $env:LOCALAPPDATA 'darner\mfg-unlocker'
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'get-mfg-unlocker.ps1') -To $mfgDir
    $mfgDll = Join-Path $mfgDir 'MFGUnlocker.dll'
    if (Test-Path -LiteralPath $mfgDll) {
        $settings.DARNER_MFG_UNLOCKER = '1'; $settings.DARNER_MFG_UNLOCKER_DLL = $mfgDll; $settings.DARNER_FORCE_MFG_RTX40 = '1'
    }
    else {
        Write-Warning (Get-DarnerText 'launcher.sdk.mfg_missing')
    }
}
$settings.DARNER_MENU_FRAMEGEN = if ($settings.DARNER_FRAMEGEN -eq '1' -or $settings.DARNER_FSR_FRAMEGEN -in '1', '4') { [string]$settings.DARNER_FRAMEGEN_X } else { '0' }
$settings.DARNER_MENU_FG_TYPE = $FgType
$settings.DARNER_MENU_RT = if ($settings.DARNER_HW_RT -eq '1') { 'hardware' } elseif ($settings.DARNER_BVH_BUILDER -eq '1') { 'software' } else { 'off' }
$settings.DARNER_MENU_FPS = [string]$fpsWanted
$settings.DARNER_MENU_FILE = $menuFile
$settings.DARNER_MENU_PLAY = $MyInvocation.MyCommand.Path
$settings.DARNER_MENU_CWD = $PWD.ProviderPath
$settings.DARNER_MENU_ARGS = "-Exe `$env:DARNER_MENU_EXE -Build $Build$(if ($FrameGenReady -and -not $NoFrameGenReady) { ' -FrameGenReady' })$(if ($FixedStep) { ' -FixedStep' })" +
$(if ($Splash) { " -Splash '$($Splash -replace "'", "''")'" }) + $(if ($NoPreloadWindow) { ' -NoPreloadWindow' })

if ($Build -eq 'fast') {
    # Said at every start, so a frame rate or a report from this build is not taken for a release build's;
    # before the build, so it is read while cargo works and not lost above its output.
    Write-Host ('This is not a release build: This is a fast build (target/fast), which makes' + "`n" +
        'compiling much faster, at the cost of a slight performance penalty. If you are' + "`n" +
        'testing performance, or creating a release build, generate a fully optimized' + "`n" +
        'build using the -Build release parameter (10-15 minutes).' + "`n" +
        'If this is a release for public consumption, use the ''fullrelease'' build type,' + "`n" +
        'which can take over 1 hour to run') -ForegroundColor Yellow
} elseif ($Build -eq 'fullrelease') {
    # Said before the build, as its first start alone can be an hour of building and recording.
    Write-Host ('This is a fullrelease build (target/fullrelease): it generates a completely optimized' + "`n" +
        'build, laid out by how the game runs (profile-guided optimization), for releases' + "`n" +
        'for public consumption. It takes a long time: an instrumented build and a recorded' + "`n" +
        'run first, then a build that can take over 1 hour. For performance testing, use' + "`n" +
        'a release build (-Build release, 10-15 minutes); for normal development, use' + "`n" +
        'the fast build (the default, no -Build).') -ForegroundColor Yellow
}
# fullrelease has folders of its own, one per stage: each builds with other compiler flags (pgo.ps1's RUSTFLAGS),
# and in one folder each would rebuild everything the other made; in target\release, so would every -Build
# release start. Stage 1 (instrumented) in target\pgo-stage1, stage 2 (the optimised exe) in target\fullrelease.
$pgoStage1Dir = Join-Path $repo 'target\pgo-stage1'
$pgoStage2Dir = Join-Path $repo 'target\fullrelease'
$darner = if ($Build -eq 'fullrelease') { Join-Path $pgoStage2Dir 'release\darner.exe' } else { Join-Path $repo "target\$Build\darner.exe" }
$pgoTraining = $false
$pgoStage2 = $false
# fullrelease's stage 2, run straight after stage 1's recorded run or at a start that finds the profile
# recorded: built with the profile, then where the exe is and a command to try it. The game is not
# started: a build for release is not played from here, it is the file to hand out (2026-12-04).
function Complete-FullRelease {
    # The game's switches from stage 1 are left in this window; the build reads none of them
    # (DARNER_BUILD_NAME only), but stage 2 is built as from a clean window all the same.
    Get-ChildItem Env:DARNER_* -ErrorAction SilentlyContinue | Where-Object { $_.Name -notin 'DARNER_HOME', 'DARNER_CONFIG' } |
        ForEach-Object { Remove-Item "Env:$($_.Name)" }
    Remove-Item Env:LLVM_PROFILE_FILE -ErrorAction SilentlyContinue
    # Before stage 2, whose own output is too long to find this in afterwards. rustc warns "function control
    # flow change detected (hash mismatch)" for each function changed since stage 1 recorded the profile,
    # and builds those without it.
    Write-Host (Get-DarnerText 'launcher.build.pgo_hash_mismatch') -ForegroundColor Yellow
    $began = Get-Date
    $final = Join-Path $pgoStage2Dir 'release\darner.exe'
    Push-Location -LiteralPath $repo
    try { & (Join-Path $PSScriptRoot 'pgo.ps1') use -TargetDir $pgoStage2Dir; $built = $true }
    catch { Write-Host "$_"; $built = $false }
    finally { Pop-Location }
    if (-not $built) { Write-Host ((Get-DarnerText 'launcher.build.failed') -f $final); exit 1 }
    if (-not (Test-Path -LiteralPath $final)) { Write-Host ((Get-DarnerText 'launcher.build.output_missing') -f $final); exit 1 }
    # The command takes the game's exe, not its folder (darner play does not look inside a folder).
    $game = $Exe
    if (Test-Path -LiteralPath $game -PathType Container) { $game = Join-Path $game 'game_scarlett_master.exe' }
    if (Test-Path -LiteralPath $game) { $game = (Resolve-Path -LiteralPath $game).ProviderPath }
    Write-Host ''
    Write-Host ((Get-DarnerText 'launcher.build.pgo_done') -f $final, ((Get-Date) - $began).TotalMinutes) -ForegroundColor Green
    Write-Host "  & '$final' play '$game'"
    exit 0
}
if ($Rebuild) {
    # -Rebuild: this build's exe and pdb go first. With fullrelease, everything of it: both stages' folders
    # whole, the recorded profile (target\pgo-data: the game's world-*.profraw, the merged profile and the
    # helpers' others\) and target\pgo (both stages shared it until 2026-12-04), so stage 1 is built and
    # recorded again from nothing. For a profile the code has since moved away from (the "hash mismatch"
    # warnings of stage 2).
    $gone = if ($Build -eq 'fullrelease') {
        @($pgoStage1Dir, $pgoStage2Dir, (Join-Path $repo 'target\pgo-data'), (Join-Path $repo 'target\pgo'))
    } else { @($darner, [IO.Path]::ChangeExtension($darner, 'pdb')) }
    foreach ($item in $gone) {
        if (-not (Test-Path -LiteralPath $item)) { continue }
        try { Remove-Item -LiteralPath $item -Recurse -Force -ErrorAction Stop; Write-Host "Rebuild: deleted $item" }
        catch { Write-Host "Rebuild: can't delete $item (is the game still running?): close it, then start this again."; exit 1 }
    }
}
if (Get-Command cargo -ErrorAction SilentlyContinue) {
    # cargo runs at every start, not only when darner.exe is missing: built once, the exe went on starting
    # after a git pull, and the game played was not the checkout's. Cargo rebuilds only what changed; with
    # nothing changed it compiles and links nothing (0.35 s for the release build, 2026-12-03).
    Write-Host (Get-DarnerText 'launcher.build.building')
    Push-Location -LiteralPath $repo
    try {
        if ($Build -eq 'diag') { cargo build --locked --profile diag -p darner --features diagnostics }
        elseif ($Build -eq 'fast') { cargo build --locked --profile fast -p darner }
        elseif ($Build -eq 'release') { cargo build --release --locked -p darner }
        else {
            # A profile of the game recorded (world-*.profraw, named below; pgo.ps1 keeps it until the next
            # instrument): built with it. None yet: the instrumented build, and this start records it. Any
            # *.profraw is not enough: the instrumented exe's quick runs here (play-defaults, shader-model)
            # write one each as they end, and a start whose game was closed early went on to the 45 to 70
            # minute build with that profile of a second's helper (2026-12-04).
            # pgo.ps1's merge needs llvm-profdata, which rustup ships as llvm-tools (not installed by default).
            # Asked for here, at the start: missing, the profile run went ahead and the merge failed after it.
            # From the repository's folder, so it goes to the toolchain rust-toolchain.toml pins.
            $sysroot = "$(& rustc --print sysroot)".Trim()
            if (-not (Get-ChildItem (Join-Path $sysroot 'lib\rustlib\*\bin\llvm-profdata.exe') -ErrorAction SilentlyContinue)) {
                if (-not (Get-Command rustup -ErrorAction SilentlyContinue)) { throw 'no llvm-profdata and no rustup to add it with: install llvm-tools for this toolchain' }
                Write-Host 'fullrelease: adding llvm-tools (llvm-profdata, to merge the profile) ...'
                rustup component add llvm-tools
                if ($LASTEXITCODE -ne 0) { throw "rustup component add llvm-tools failed ($LASTEXITCODE)" }
            }
            $pgo = Join-Path $PSScriptRoot 'pgo.ps1'
            if (Get-ChildItem (Join-Path $repo 'target\pgo-data') -Filter 'world-*.profraw' -ErrorAction SilentlyContinue) {
                # Recorded already (stage 2 not done, or done and this start looks again): stage 2, below.
                $pgoStage2 = $true
            }
            else {
                & $pgo instrument -TargetDir $pgoStage1Dir
                # This start plays stage 1's instrumented exe; stage 2's is built after it.
                $darner = Join-Path $pgoStage1Dir 'release\darner.exe'
                $pgoTraining = $true
            }
            $global:LASTEXITCODE = 0   # pgo.ps1 throws when a step fails
        }
    }
    catch {
        Write-Host "$_"; $global:LASTEXITCODE = 1
    }
    finally { Pop-Location }
    # A failed build leaves the last darner.exe in place: started anyway, it would play the old code.
    if ($LASTEXITCODE -ne 0) { Write-Host ((Get-DarnerText 'launcher.build.failed') -f $darner); exit 1 }
    if ($pgoStage2) { Complete-FullRelease }
    if (-not (Test-Path -LiteralPath $darner -PathType Leaf)) { Write-Host ((Get-DarnerText 'launcher.build.output_missing') -f $darner); exit 1 }
}
elseif (-not (Test-Path -LiteralPath $darner -PathType Leaf)) {
    Write-Host ((Get-DarnerText 'launcher.build.rust_missing') -f $darner); exit 1
}
if ($pgoTraining) {
    # The instrumented exe writes its profile only when DARNER_EXIT_AFTER_WORLD_S ends it (pgo.ps1), so this
    # start sets it unless -More or the F1 menu gave one; closing the window records nothing. It counts from
    # the first frame of the world, not from the start: the instrumented build took 3 min 5 s to get there
    # (Series S, 2026-12-04), and a window closed 8 minutes after the start was 24 s short.
    if (-not $asked.ContainsKey('DARNER_EXIT_AFTER_WORLD_S')) { $settings.DARNER_EXIT_AFTER_WORLD_S = '300' }
    # Unattended to the world as well: Enter (A on the stand-in pad) every 3 s from 10 s, for up to 15 minutes,
    # passes the start screens and continues the save, as scripts\bench.ps1 does; DARNER_KEYS_UNTIL=world
    # stops it at the world's first frame, where A would skip cutscenes and talk to people. Keys given with
    # -More are left alone.
    if (-not $asked.ContainsKey('DARNER_KEYS')) {
        $settings.DARNER_KEYS = ((10..900 | Where-Object { $_ % 3 -eq 1 }) | ForEach-Object { "${_}:Enter" }) -join ','
        $settings.DARNER_KEYS_UNTIL = 'world'
        $settings.Remove('DARNER_KEYS_FROM')
    }
    # The profile runtime writes where LLVM_PROFILE_FILE says. This exe's other runs here go to others\, which
    # pgo.ps1 does not read; the game's is named world-<pid> just before it starts (below).
    $pgoData = Join-Path $repo 'target\pgo-data'
    $env:LLVM_PROFILE_FILE = Join-Path $pgoData 'others\%p.profraw'
    Write-Host ((Get-DarnerText 'launcher.build.pgo_training') -f $settings.DARNER_EXIT_AFTER_WORLD_S) -ForegroundColor Yellow
}
if (-not (Test-Path -LiteralPath $Exe)) { Write-Host ((Get-DarnerText 'launcher.file_missing') -f $Exe); exit 1 }
# Absolute before the folder changes below: the title is started from the repository's folder, where a
# relative path would not be found (the check above looks from the folder the launcher was started in).
$Exe = (Resolve-Path -LiteralPath $Exe).ProviderPath
# If the dump's folder is provided, append the real exe to it, so it is used later (eg, with preloading
# shaders)
if (Test-Path -LiteralPath $Exe -PathType Container) {
    $inside = Join-Path $Exe 'game_scarlett_master.exe'
    if (-not (Test-Path -LiteralPath $inside -PathType Leaf)) { Write-Host ((Get-DarnerText 'launcher.game_exe_missing') -f $Exe); exit 1 }
    $Exe = $inside
}
# Every translated shader is SM 6.6. Windows 10's own Direct3D 12 stops at 6.5, and with no D3D12\D3D12Core.dll
# beside darner.exe it makes no device at all ("none"); `darner get-d3d12` fetches Microsoft's newer runtime
# there, as `darner play` does. Asked only while that folder is missing; nothing is fetched at 6.6 or above.
if (-not (Test-Path -LiteralPath (Join-Path (Split-Path -Parent $darner) 'D3D12\D3D12Core.dll'))) {
    $model = "$(& $darner shader-model 2>$null | Select-Object -Last 1)".Trim()
    if ($model -notmatch '^\d+\.\d+$' -or [version]$model -lt [version]'6.6') {
        $displayModel = if ($model -match '^\d+\.\d+$') { $model } else { Get-DarnerText 'launcher.sdk.no_device' }
        Write-Host ((Get-DarnerText 'launcher.sdk.shader_model_too_low') -f $displayModel)
        & $darner get-d3d12
        if ($LASTEXITCODE -ne 0 -and $model -match '^\d+\.\d+$') {
            Write-Host ((Get-DarnerText 'launcher.sdk.d3d12_fetch_failed') -f $darner)
            exit 1
        }
    }
}
# Play mode's own defaults (`darner play-defaults`, play.rs's SETTINGS) under this start's options, the F1 menu's
# choices and -More: the two ways in start the game alike and cannot drift apart again (#205).
$defaults = & $darner play-defaults 2>$null
if ($LASTEXITCODE -ne 0 -or -not $defaults) { throw "$darner play-defaults gave no settings: rebuild darner.exe" }
foreach ($line in $defaults) {
    if ("$line" -match '^(DARNER_[A-Z0-9_]+)=(.*)$' -and -not $asked.ContainsKey($Matches[1])) { $settings[$Matches[1]] = $Matches[2] }
}
$settings.DARNER_MENU_EXE = $Exe
# The optional ReShade host has its own application directory. DXGI and its
# add-ons are discovered next to that executable, including at process start.
# For an RTX 40, install the full add-on edition of ReShade and the optional
# mavismmg/MFGAdaUnlock-RenoDx add-on in target/<build>/ada-mfg. In a new
# PowerShell session set $env:NVIDIA_ADA_MFG='1' and $env:NVIDIA_FRAMEGEN_X='4',
# then run .\PLAY_FRAMEGEN.cmd 3. The multiplier override accepts 2 through 6.
if ($env:NVIDIA_ADA_MFG -eq '1') {
    $hostDir = Join-Path (Split-Path -Parent $darner) 'ada-mfg'
    foreach ($file in 'dxgi.dll', 'renodx-mfgunlock.addon64') {
        if (-not (Test-Path -LiteralPath (Join-Path $hostDir $file) -PathType Leaf)) {
            throw ((Get-DarnerText 'launcher.sdk.ada_host_file_missing') -f $file, $hostDir)
        }
    }
    $hostExe = Join-Path $hostDir 'darner.exe'
    if (-not (Test-Path -LiteralPath $hostExe) -or (Get-FileHash $darner).Hash -ne (Get-FileHash $hostExe).Hash) {
        Copy-Item -LiteralPath $darner -Destination $hostExe -Force -ErrorAction Stop
    }
    $darner = $hostExe
}
# Switches left over in this window are cleared; path settings and the card stay, as the launcher's KEPT
# keeps them (apps\darner\src\play.rs; darner.toml gives the paths otherwise). Cleared, DARNER_HOME sent
# the preload's and the game's caches to %LOCALAPPDATA% (#751).
$paths = 'DARNER_MENU_PAD', 'DARNER_HOME', 'DARNER_ADAPTER', 'DARNER_CONFIG', 'DARNER_GAME_DIR', 'DARNER_CACHE_DIR', 'DARNER_DATA_DIR', 'DARNER_STREAMLINE_DIR', 'DARNER_FIDELITYFX_DIR', 'DARNER_LOG'
Get-ChildItem Env:DARNER_* -ErrorAction SilentlyContinue | Where-Object { $_.Name -notin $paths } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
# Play mode's defaults that are part of the shader translation key (apps\darner\src\play.rs): without them
# a cache made by `darner preload` is never hit and every shader is translated again in play (#4067).
foreach ($k in 'DARNER_BVH_MISS', 'DARNER_NAN_SCRUB', 'DARNER_SAMPLED_MARKS') { if (-not $settings.ContainsKey($k)) { $settings[$k] = '1' } }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }

$logs = Join-Path $homeDir 'logs'; New-Item -ItemType Directory -Force $logs | Out-Null
$log = Join-Path $logs ('darner-nvidia-{0:yyyyMMdd-HHmmss}-{1}.log' -f (Get-Date), $PID)
$writer = [IO.StreamWriter]::new($log, $false, [Text.UTF8Encoding]::new($false)); $writer.AutoFlush = $true
$writer.WriteLine("# console=$console build=$Build preload=$preload warm-used=$WarmUsed switches: " + (($settings.GetEnumerator() | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ' '))
Write-Host "Log: $log"
Push-Location -LiteralPath $repo   # darner.toml is read from here
try {
    if ($clearShaders) {
        & $darner clear-shaders 2>&1 | ForEach-Object { $line = "$_"; $writer.WriteLine("# clear-shaders: $line"); $line }
    }
    if ($WarmUsed) {
        $warmArgs = @('warm', '--used')
        $workers = [uint64]0
        if ([uint64]::TryParse($settings.DARNER_PRELOAD_JOBS, [ref]$workers) -and $workers -gt 0) {
            $warmArgs += @('--jobs', [string]$workers)
        }
        & $darner @warmArgs 2>&1 | ForEach-Object { $line = "$_"; $writer.WriteLine($line); $line }
        exit $LASTEXITCODE
    }
    if ($preload) {
        # With this start's switches (the translations depend on them); its lines go to the log too.
        Write-Host (Get-DarnerText 'launcher.preload.begin')
        $began = Get-Date
        if (-not $NoPreloadWindow) {
            $preloadWindow = Start-PreloadWindow -Splash (Get-SplashImage $Exe $Splash $homeDir) -Icon (Get-SplashIcon $Exe) `
                -StateFile (Join-Path $homeDir 'preload-last.txt') -Messages $darnerMessages
        }
        # (Split-Path -LiteralPath with -Parent: no such parameter set in Windows PowerShell 5.1.)
        & $darner preload ([IO.Path]::GetDirectoryName($Exe)) 2>&1 | ForEach-Object {
            $line = "$_"; $writer.WriteLine("# preload: $line"); Update-PreloadWindow $preloadWindow $line; $line
        }
        $code = $LASTEXITCODE
        $minutes = ((Get-Date) - $began).TotalMinutes
        $how = if ($preloadWindow -and $preloadWindow.Skipped) { 'skipped (what it did is kept)' } elseif ($code -eq 0) { 'done' } else { "ended with code $code" }
        $said = 'Preload {0} after {1:N1} min. Starting the game.' -f $how, $minutes
        $writer.WriteLine("# $said")
        $displayHow = if ($preloadWindow -and $preloadWindow.Skipped) { Get-DarnerText 'launcher.preload.result_skipped' }
        elseif ($code -eq 0) { Get-DarnerText 'launcher.preload.result_done' }
        else { (Get-DarnerText 'launcher.preload.result_failed') -f $code }
        Write-Host ((Get-DarnerText 'launcher.preload.summary_with_start') -f $displayHow, $minutes)
        Complete-PreloadWindow $preloadWindow ((Get-DarnerText 'launcher.preload.summary') -f $displayHow, $minutes) ($code -eq 0)
    }
    # DLSS Enabler (winmm.dll beside darner.exe) stays off in a process with a console window or console output,
    # so the layer runs without a window and its output comes through a pipe.
    if ($pgoTraining) { $env:LLVM_PROFILE_FILE = Join-Path $pgoData 'world-%p.profraw' }
    $env:VFG_BIN = $darner; $env:VFG_EXE = $Exe
    $psi = [Diagnostics.ProcessStartInfo]::new('cmd.exe', ('/d /s /c ""%VFG_BIN%" run "%VFG_EXE%" --console {0} --execute 2>&1"' -f $console))
    $psi.UseShellExecute = $false; $psi.CreateNoWindow = $true; $psi.RedirectStandardOutput = $true
    $psi.StandardOutputEncoding = [Text.UTF8Encoding]::new($false); $psi.WorkingDirectory = $repo
    $p = [Diagnostics.Process]::Start($psi)
    # The DARNER_EXIT_AFTER_WORLD_S countdown in red, so a run that ends itself (fullrelease's profile run)
    # is not closed by hand just before its end. Its colour codes come off first: they would reset the red.
    $ansi = "$([char]27)\[[0-9;]*m"
    while ($null -ne ($line = $p.StandardOutput.ReadLine())) {
        $writer.WriteLine($line)
        if ($line -match 'scheduled exit') { Write-Host ($line -replace $ansi, '') -ForegroundColor Red } else { $line }
    }
    $p.WaitForExit()
    $global:LASTEXITCODE = $p.ExitCode
}
finally { Pop-Location; $writer.Dispose(); Close-PreloadWindow $preloadWindow }
if ($pgoTraining) {
    # Said either way, so a start that recorded nothing is not taken for one that did.
    if (Get-ChildItem $pgoData -Filter 'world-*.profraw' -ErrorAction SilentlyContinue) {
        # Stage 2 straight away: the run needed nobody, so the whole fullrelease needs nobody.
        Write-Host (Get-DarnerText 'launcher.build.pgo_recorded') -ForegroundColor Yellow
        Complete-FullRelease
    }
    else {
        Write-Host (Get-DarnerText 'launcher.build.pgo_not_recorded') -ForegroundColor Yellow
        exit 1
    }
}
# What `darner run` returned: a title that failed is a failed start for whoever called this script.
exit $LASTEXITCODE
