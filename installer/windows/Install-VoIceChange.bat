@echo off
chcp 65001 >nul
if exist "%~dp0installer_files\Install-VoIceChange.ps1" (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "%~dp0installer_files\Install-VoIceChange.ps1"
) else (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "%~dp0Install-VoIceChange.ps1"
)
