@echo off
setlocal DisableDelayedExpansion
if not "%~2"=="" goto usage
if not "%2"=="" goto usage
if "%~1"=="--check" goto check
if not "%~1"=="" goto usage
if not "%1"=="" goto usage
set "MODE=--start-tunnel-unified"
goto launch

:check
set "MODE=--check-tunnel-unified"

:launch
for %%I in ("%~dp0..") do set "BASE=%%~fI"
if not "%BASE: =%"=="%BASE%" goto spaced
set "HOST=%BASE%\target\debug\sora-commander-rust.exe"
if not exist "%HOST%" goto missing
"%HOST%" %MODE% "%BASE%"
exit /b %errorlevel%

:spaced
echo [HOLD] The folder path contains a space. Use a checkout without spaces. 1>&2
exit /b 6

:missing
echo [HOLD] Rust Host executable missing. Build with cargo build --locked --offline. 1>&2
exit /b 3

:usage
echo Usage: start-tunnel-unified.cmd [--check] 1>&2
exit /b 2
