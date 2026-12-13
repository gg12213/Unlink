# Registers the Unlink driver with SteamVR. Close SteamVR first. Run from this folder.
$ErrorActionPreference = "Stop"
$driver = Join-Path $PSScriptRoot "driver\unlink"
if (-not (Test-Path (Join-Path $driver "driver.vrdrivermanifest"))) { throw "driver folder not found next to this script" }
if (Get-Process vrserver, vrcompositor, vrmonitor -ErrorAction SilentlyContinue) { throw "Close SteamVR first." }
$paths = Join-Path $env:LOCALAPPDATA "openvr\openvrpaths.vrpath"
if (-not (Test-Path $paths)) { throw "Start SteamVR once so it creates its settings, then run this again." }
$runtime = ((Get-Content $paths -Raw | ConvertFrom-Json).runtime)[0]
$reg = Join-Path $runtime "bin\win64\vrpathreg.exe"
if (-not (Test-Path $reg)) { throw "vrpathreg.exe not found in the SteamVR folder" }
& $reg adddriver $driver
& $reg show
"Done. Start 'unlink pair', then SteamVR (see TESTING.md)."
