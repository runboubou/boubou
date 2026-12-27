# Ninja needs the host compiler environment for both C++ and CUDA builds.
$ErrorActionPreference = 'Stop'
# CUDA 12.8 needs the v143 toolset. The hosted VS 2026 image also ships it.
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -version '[17,19)' `
    -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs -or !(Test-Path "$vs\VC\Tools\MSVC\14.44.*")) { throw 'MSVC 14.44 C++ tools are required' }
Import-Module "$vs\Common7\Tools\Microsoft.VisualStudio.DevShell.dll"
Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments '-arch=x64 -host_arch=x64 -vcvars_ver=14.44'
$env:CMAKE_GENERATOR = 'Ninja'
if (!$env:LIBCLANG_PATH) { $env:LIBCLANG_PATH = "$env:ProgramFiles\LLVM\bin" }
if (!(Test-Path "$env:LIBCLANG_PATH\libclang.dll")) { throw 'LLVM is required for bindgen' }
