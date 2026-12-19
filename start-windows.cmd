@echo off
setlocal
where wsl.exe >nul 2>&1
if errorlevel 1 (
    echo Install WSL 2 and Debian first. See README.md.
    pause
    exit /b 1
)
if not "%~1"=="" (
    set "AE5_INPUT=%~f1"
    set "WSLENV=AE5_INPUT/p:%WSLENV%"
)
wsl.exe -d Debian --cd ~ --exec bash ./ae5-rig/simulator/run
if errorlevel 1 (
    echo Check Debian, WSLg and the build in ~/ae5-rig. See README.md.
    pause
    exit /b 1
)
