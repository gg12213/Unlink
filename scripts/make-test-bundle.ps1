# Builds a zip for a tester: the Unlink server, the SteamVR driver, and install instructions.
# Windows with Rust and Visual Studio (C++ workload). The zip is written to target\test-bundle.
# Usage: pwsh scripts/make-test-bundle.ps1
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# Build without this machine's paths in the binaries.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
$env:RUSTFLAGS = "--remap-path-prefix=$root=/src --remap-path-prefix=$cargoHome=/cargo --remap-path-prefix=$rustupHome=/rustup"
$env:CARGO_TARGET_DIR = Join-Path $root "target\bundle-build"
$ErrorActionPreference = "Continue"  # cargo logs progress on stderr
cargo build --release -p unlink-server
$ErrorActionPreference = "Stop"
if ($LASTEXITCODE -ne 0) { throw "server build failed" }

$pkg = Join-Path $root "target\bundle-driver"
if (Test-Path $pkg) { Remove-Item -Recurse -Force $pkg }
& (Join-Path $PSScriptRoot "build-driver.ps1") -Out "target/bundle-driver-build" -Install "target/bundle-driver"

$stage = Join-Path $root "target\test-bundle\Unlink"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item (Join-Path $env:CARGO_TARGET_DIR "release\unlink.exe") $stage
Copy-Item -Recurse (Join-Path $pkg "unlink") (Join-Path $stage "driver\unlink")
Copy-Item (Join-Path $PSScriptRoot "bundle\install-driver.ps1") $stage
Copy-Item (Join-Path $PSScriptRoot "bundle\uninstall-driver.ps1") $stage
Copy-Item (Join-Path $PSScriptRoot "bundle\TESTING.md") $stage
Copy-Item (Join-Path $root "driver\LICENSE.openvr") $stage

# The bundle must not carry this machine's user name or paths.
$names = @($env:USERNAME, $env:USERPROFILE) | Where-Object { $_ }
foreach ($f in Get-ChildItem -Recurse -File $stage) {
    $text = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($f.FullName))
    foreach ($n in $names) {
        if ($text.IndexOf($n, [StringComparison]::OrdinalIgnoreCase) -ge 0) { throw "$($f.Name) contains a local name or path; not packaging" }
    }
}
$zip = Join-Path $root "target\test-bundle\Unlink-test.zip"
if (Test-Path $zip) { Remove-Item $zip }
Compress-Archive -Path $stage -DestinationPath $zip
"Wrote $zip"
