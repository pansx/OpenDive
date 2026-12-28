@echo off
setlocal
cd /d "%~dp0"

set "EXE="
if exist "target\release\opendive.exe" if exist "target\release\opendive_hook.dll" (
    set "EXE=%~dp0target\release\opendive.exe"
)
if not defined EXE if exist "target\debug\opendive.exe" if exist "target\debug\opendive_hook.dll" (
    set "EXE=%~dp0target\debug\opendive.exe"
)

if not defined EXE (
    echo [OpenDive] Binary not found, building release workspace...
    cargo build --workspace --release
    if errorlevel 1 (
        echo [OpenDive] Build failed.
        pause
        exit /b 1
    )
    set "EXE=%~dp0target\release\opendive.exe"
)

if "%~1"=="" (
    start "" "%EXE%" --panel
) else (
    start "" "%EXE%" %*
)
exit /b 0
