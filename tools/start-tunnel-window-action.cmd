@echo off
setlocal DisableDelayedExpansion
for %%I in ("%~dp0..") do set "BASE=%%~fI"
if not "%BASE: =%"=="%BASE%" goto spaced
set "HOST=%BASE%\target\debug\sora-commander-rust.exe"
if not exist "%HOST%" goto missing
if not [%2]==[] goto usage
if [%1]==[] goto run
if not "%~1"=="--check" goto usage
"%HOST%" --check-tunnel-window-action "%BASE%"
exit /b %errorlevel%

:run
"%HOST%" --start-tunnel-window-action "%BASE%"
set "RESULT=%errorlevel%"
pause
exit /b %RESULT%

:spaced
echo [HOLD] The folder path contains a space. Move Sora Commander to a folder without spaces.
exit /b 6

:missing
echo [HOLD] Rust Host executable missing. Build with cargo build --locked --offline. 1>&2
exit /b 3

:usage
echo Usage: start-tunnel-window-action.cmd [--check] 1>&2
exit /b 2
