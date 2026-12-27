# Ninja needs the host compiler environment for both C++ and CUDA builds.
$ErrorActionPreference = 'Stop'
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -version '[17,18)' `
    -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'Visual Studio 2022 C++ tools are required' }
Import-Module "$vs\Common7\Tools\Microsoft.VisualStudio.DevShell.dll"
Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments '-arch=x64 -host_arch=x64'
$env:CMAKE_GENERATOR = 'Ninja'
$env:LIBCLANG_PATH = "$env:ProgramFiles\LLVM\bin"
if (!(Test-Path "$env:LIBCLANG_PATH\libclang.dll")) { throw 'LLVM is required for bindgen' }
