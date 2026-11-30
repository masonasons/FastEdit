@echo off
rem Run cargo inside the Visual Studio 2022 x64 toolchain environment.
rem Usage: build.cmd build ^| build.cmd run ^| build.cmd test ^| build.cmd build --release
setlocal
set "VCVARS=%ProgramFiles(x86)%\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
if not exist "%VCVARS%" set "VCVARS=%ProgramFiles%\Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvars64.bat"
if not exist "%VCVARS%" (
  echo Visual Studio 2022 with the C++ workload and ATL is required.
  exit /b 1
)
set "PATH=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer;%USERPROFILE%\.cargo\bin;%PATH%"
call "%VCVARS%" >nul || exit /b 1
set "CMAKE_GENERATOR=Visual Studio 17 2022"
cargo %*
