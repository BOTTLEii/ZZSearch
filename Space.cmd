@echo off
if not exist "%~dp0Packages\ZZSearch.exe" (
    echo Build the standalone package first with ./DesktopSearch/Build.ps1 -Standalone
    pause
    exit /b 1
)
start "" "%~dp0Packages\ZZSearch.exe" --space-local
