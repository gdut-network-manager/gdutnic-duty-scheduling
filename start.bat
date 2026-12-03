@echo off
setlocal
cd /d "%~dp0"

set "BIN=%~dp0server\target\release\gdutnic-server.exe"
if not exist "%BIN%" (
    echo [start] Building Rust Release server...
    pushd server
    cargo build --release || exit /b 1
    popd
)

"%BIN%" init-data || exit /b 1
"%BIN%" check-database || exit /b 1
"%BIN%" serve
