@echo off
rem Downloads the AMD files for FSR 3 frame generation and the FSR 4 upscaler (about 85 MB) from AMD's own GitHub
rem (the FidelityFX SDK) and puts them where the launcher looks for them (amd-sdk\ in this folder).
rem Run it once. They are AMD's files under AMD's licence, which is saved beside them; this repository
rem does not contain them. They are used on cards without DLSS frame generation, and for FSR 4 upscaling.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\get-amd-fsr.ps1" %*
echo.
pause
