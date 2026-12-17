@echo off
where cargo >nul 2>nul || (echo Install Rust first from https://rustup.rs, then run this again. & pause & exit /b 1)
cd /d "%~dp0"
cargo build --release && (echo. & echo Built: %~dp0target\release\slate.exe)
pause
