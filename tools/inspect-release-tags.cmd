@echo off
setlocal DisableDelayedExpansion
if not "%~2"=="" exit /b 2
set "MODE="
if "%~1"=="--verify-evidence" set "MODE=--verify-evidence"
if "%~1"=="--verify-checkout" set "MODE=--verify-checkout"
if "%~1"=="--preview-update" set "MODE=--preview-update"
if "%~1"=="--read-checkout" set "MODE=--read-checkout"
if "%~1"=="--preview-local" set "MODE=--preview-local"
if "%~1"=="--verify-idle" set "MODE=--verify-idle"
if not "%~1"=="" if not defined MODE exit /b 2
for %%I in ("%~dp0..") do set "BASE=%%~fI"
set "HOST=%BASE%\target\debug\sora-commander-rust.exe"
if not exist "%HOST%" (
    echo [HOLD] Rust executable missing. Build with cargo build --locked --offline. 1>&2
    exit /b 3
)
if "%MODE%"=="--read-checkout" goto local_checkout
if "%MODE%"=="--preview-local" goto local_checkout
"%HOST%" --inspect-release-tags %MODE%
exit /b %errorlevel%

:local_checkout
"%HOST%" --inspect-release-tags %MODE% "%BASE%"
exit /b %errorlevel%
