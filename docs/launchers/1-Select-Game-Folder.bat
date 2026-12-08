@echo off
setlocal
title Darner - Step 1: Select Game Folder
set "DARNER_ROOT=%~dp0"
if "%DARNER_ROOT:~-1%"=="\" set "DARNER_ROOT=%DARNER_ROOT:~0,-1%"

echo ====================================================================
echo  STEP 1: Select the folder containing game_scarlett_master.exe
echo ====================================================================
echo.
powershell.exe -NoProfile -ExecutionPolicy Bypass -STA -Command "Add-Type -AssemblyName System.Windows.Forms; $dlg = New-Object System.Windows.Forms.FolderBrowserDialog; $dlg.Description = 'Select the game folder containing game_scarlett_master.exe'; $dlg.ShowNewFolderButton = $false; if ($dlg.ShowDialog() -eq 'OK') { $sel = $dlg.SelectedPath.TrimEnd('\'); if (Test-Path -LiteralPath (Join-Path $sel 'game_scarlett_master.exe')) { [IO.File]::WriteAllText((Join-Path $env:DARNER_ROOT 'game-dir.txt'), $sel + \"`r`n\", [Text.UTF8Encoding]::new($false)); Write-Host ('OK! Saved game folder: ' + $sel) -ForegroundColor Green } else { Write-Host ('ERROR: game_scarlett_master.exe not found in: ' + $sel) -ForegroundColor Red; exit 1 } } else { Write-Host 'Cancelled.' -ForegroundColor Yellow; exit 2 }"
if errorlevel 1 (
    echo.
    echo You can also create game-dir.txt manually in this folder with the full path to the game folder.
)
echo.
pause