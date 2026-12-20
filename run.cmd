@echo off
setlocal
cd /d "%~dp0"

if not "%~1"=="" set "PORT=%~1"
if "%PORT%"=="" set "PORT=3000"

if not exist "bin\duo-judge.exe" (
  echo Khong tim thay bin\duo-judge.exe
  echo Hay build bang: cargo build --release
  pause
  exit /b 1
)

echo Duo Judge: http://127.0.0.1:%PORT%
"bin\duo-judge.exe"
if errorlevel 1 pause
