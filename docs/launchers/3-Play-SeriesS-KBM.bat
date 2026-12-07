@echo off
setlocal
title Darner - Series S (Keyboard + Mouse)
set "DARNER_ROOT=%~dp0"
if "%DARNER_ROOT:~-1%"=="\" set "DARNER_ROOT=%DARNER_ROOT:~0,-1%"

if not exist "%DARNER_ROOT%\game-dir.txt" (
    echo ERROR: game-dir.txt not found!
    echo Please run 1-Select-Game-Folder.bat first to choose your game folder.
    pause
    exit /b 1
)

set /p "DARNER_GAME_DIR="<"%DARNER_ROOT%\game-dir.txt"
set "DARNER_GAME_DIR=%DARNER_GAME_DIR:"=%"
if "%DARNER_GAME_DIR:~-1%"=="\" set "DARNER_GAME_DIR=%DARNER_GAME_DIR:~0,-1%"
set "DARNER_GAME_EXE=%DARNER_GAME_DIR%\game_scarlett_master.exe"

if not exist "%DARNER_GAME_EXE%" (
    echo ERROR: game_scarlett_master.exe not found at:
    echo   %DARNER_GAME_EXE%
    echo Please re-run 1-Select-Game-Folder.bat and pick the correct folder.
    pause
    exit /b 1
)

if not exist "%DARNER_ROOT%\cache" mkdir "%DARNER_ROOT%\cache"
if not exist "%DARNER_ROOT%\data" mkdir "%DARNER_ROOT%\data"
if not exist "%DARNER_ROOT%\logs" mkdir "%DARNER_ROOT%\logs"
if not exist "%DARNER_ROOT%\mods" mkdir "%DARNER_ROOT%\mods"

set "DARNER_CACHE_DIR=%DARNER_ROOT%\cache"
set "DARNER_DATA_DIR=%DARNER_ROOT%\data"
set "DARNER_DLSS_PATH=%DARNER_ROOT%\bin\dlss"
set "DARNER_FSR_PATH=%DARNER_ROOT%\bin\fsr"
set "DARNER_SHADER_REPLACE=%DARNER_ROOT%\bin\shader-replace"
set "DARNER_CONTROLS=mnk"
set "DARNER_CONTROLS_INI=%DARNER_ROOT%\controls.ini"
set "DARNER_PROMPTS=keys"
set "DARNER_MOUSE_CAMERA=direct"
set "DARNER_KEYBOARD_DRIVING=1"
set "DARNER_VEHICLE_AUTO_CENTER=0"
set "DARNER_DISPLAY_MODE=borderless"
set "DARNER_PRELOAD_THREADS=high"

echo Starting Darner (Series S, Keyboard + Mouse)...
echo Game:     %DARNER_GAME_DIR%
echo Mode:     Keyboard + Mouse (PC key prompts, direct 1:1 mouse, keyboard driving)
echo Data:     %DARNER_DATA_DIR%
echo Cache:    %DARNER_CACHE_DIR%
echo In-game:  F10 = Settings, F9 = Overlay, F7 = 1st-Person, Alt+Enter = Fullscreen
echo.

pushd "%DARNER_ROOT%"
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$log = Join-Path (Join-Path $env:DARNER_ROOT 'logs') ('darner-seriess-kbm-{0:yyyyMMdd-HHmmss}.log' -f (Get-Date)); Write-Host ('Log: ' + $log); & (Join-Path $env:DARNER_ROOT 'bin\darner.exe') run $env:DARNER_GAME_EXE --console series-s --execute 2>&1 | Tee-Object -FilePath $log; exit $LASTEXITCODE"
set "RC=%ERRORLEVEL%"
popd
if not "%RC%"=="0" pause
exit /b %RC%