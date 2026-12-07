@echo off
setlocal
title Darner - Optional: exclude the pipeline cache from Windows Defender (Run as Administrator)
set "DARNER_ROOT=%~dp0"
if "%DARNER_ROOT:~-1%"=="\" set "DARNER_ROOT=%DARNER_ROOT:~0,-1%"
set "PIPELINES=%DARNER_ROOT%\cache\pipelines"
if not "%DARNER_PIPELINE_CACHE_DIR%"=="" set "PIPELINES=%DARNER_PIPELINE_CACHE_DIR%"

net session >nul 2>&1
if errorlevel 1 (
    echo ====================================================================
    echo  ERROR: Please right-click this file and choose:
    echo         "Run as administrator"
    echo ====================================================================
    echo.
    pause
    exit /b 1
)

echo ====================================================================
echo  OPTIONAL: Windows Defender exclusion for the compiled pipeline cache
echo ====================================================================
echo.
echo  The first start writes about 75,000 small files (2.5 GB) to:
echo    %PIPELINES%
echo  Defender's real-time protection scans each one. Measured on a
echo  6-core PC it used about 4.5%% of all processor time during that
echo  first compilation, so expect a few percent at most.
echo.
echo  Only this one folder is excluded. It holds compiled shader data,
echo  no programs.
echo.
echo    [1] Add the exclusion
echo    [2] Remove the exclusion
echo    [3] Cancel
echo.
choice /c 123 /n /m "Press 1, 2 or 3: "
if errorlevel 3 exit /b 0
if errorlevel 2 (
    powershell -NoProfile -Command "Remove-MpPreference -ExclusionPath '%PIPELINES%'"
    echo Removed.
) else (
    powershell -NoProfile -Command "Add-MpPreference -ExclusionPath '%PIPELINES%'"
    echo Added.
)
echo.
pause