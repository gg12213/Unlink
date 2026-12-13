# Builds the SteamVR driver and runs its tests (Windows, Visual Studio with the C++ workload).
# Usage: pwsh scripts/build-driver.ps1 [-Out <build dir>] [-Install <package dir>]
param(
    [string]$Out = "target/driver-build",
    [string]$Install = ""
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path $vswhere)) { throw "vswhere.exe not found: install Visual Studio with the C++ workload" }
$vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vs) { throw "no Visual Studio with the C++ tools found" }

# Run inside the x64 developer environment so cl.exe and the Windows SDK are on the path.
$vcvars = Join-Path $vs "VC\Auxiliary\Build\vcvars64.bat"
$ide = Join-Path $vs "Common7\IDE\CommonExtensions\Microsoft\CMake"
$cmake = Join-Path $ide "CMake\bin\cmake.exe"
$ninja = Join-Path $ide "Ninja\ninja.exe"
$script = @"
set "PATH=$(Split-Path $vswhere);%PATH%"
call "$vcvars" >nul || exit /b 1
"$cmake" -S "$root\driver" -B "$root\$Out" -G Ninja -DCMAKE_MAKE_PROGRAM="$ninja" -DCMAKE_BUILD_TYPE=Release || exit /b 1
"$cmake" --build "$root\$Out" || exit /b 1
"$cmake" --build "$root\$Out" --target test -- || exit /b 1
"@
if ($Install) { $script += "`r`n`"$cmake`" --install `"$root\$Out`" --prefix `"$Install`" || exit /b 1" }
$bat = Join-Path ([IO.Path]::GetTempPath()) "unlink-build-driver.bat"
Set-Content -Path $bat -Value $script -Encoding ASCII
try { & $env:ComSpec /c $bat; if ($LASTEXITCODE -ne 0) { throw "driver build failed ($LASTEXITCODE)" } }
finally { Remove-Item $bat -ErrorAction SilentlyContinue }
