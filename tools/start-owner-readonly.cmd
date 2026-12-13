@echo off
setlocal DisableDelayedExpansion
for %%I in ("%~dp0..") do set "BASE=%%~fI"
if not "%BASE: =%"=="%BASE%" goto spaced
set "HOST=%BASE%\target\debug\sora-commander-rust.exe"
if not exist "%HOST%" goto missing
if not "%~2"=="" goto usage
if "%~1"=="" goto run
if "%~1"=="--doctor" goto doctor
if "%~1"=="--check-config" goto config
if not "%~1"=="--check" goto usage
"%HOST%" --check-allowed-roots "%BASE%"
exit /b %errorlevel%

:doctor
"%HOST%" --doctor "%BASE%"
exit /b %errorlevel%

:config
"%HOST%" --check-config "%BASE%"
exit /b %errorlevel%

:run
"%HOST%" --owner-settings "%BASE%"
exit /b %errorlevel%

:spaced
echo [HOLD] The folder path contains a space. Move Sora Commander to a folder without spaces.
exit /b 6

:missing
echo [HOLD] Rust Host executable missing. Build with cargo build --locked --offline. 1>&2
exit /b 3

:usage
echo Usage: start-owner-readonly.cmd [--check ^| --doctor ^| --check-config] 1>&2
exit /b 2
