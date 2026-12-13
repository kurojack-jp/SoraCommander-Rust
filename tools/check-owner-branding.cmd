@echo off
setlocal DisableDelayedExpansion
for %%I in ("%~dp0..") do set "BASE=%%~fI"
set "HOST=%BASE%\target\debug\sora-commander-rust.exe"
if not exist "%HOST%" (
    echo [HOLD] Rust executable missing. Build with cargo build --locked --offline. 1>&2
    exit /b 3
)
"%HOST%" --check-owner-branding %*
exit /b %errorlevel%
