@echo off
setlocal DisableDelayedExpansion
if not "%~2"=="" exit /b 2
set "MODE=--config-builder"
if "%~1"=="--check-package" set "MODE=--check-config-builder-package"
if "%~1"=="--build-package" set "MODE=--build-config-builder-package"
if not "%~1"=="" if "%MODE%"=="--config-builder" exit /b 2
for %%I in ("%~dp0..") do set "BASE=%%~fI"
set "HOST=%BASE%\target\debug\sora-commander-rust.exe"
if not exist "%HOST%" (
    echo [HOLD] Rust executable missing. Build with cargo build --locked --offline. 1>&2
    exit /b 3
)
"%HOST%" %MODE% "%BASE%"
exit /b %errorlevel%
