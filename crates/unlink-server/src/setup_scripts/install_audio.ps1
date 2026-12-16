# Runs elevated. unlink prepends $wanted (package names) and $rootDeviceSource (C#).
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = $null
$reboot = $false
function Stop-With([int]$code, [string]$why) {
    Write-Host $why
    if ($work -and (Test-Path -LiteralPath $work)) { Remove-Item -Recurse -Force -LiteralPath $work -ErrorAction SilentlyContinue }
    Start-Sleep -Seconds 6
    exit $code
}
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { Stop-With 15 'Only 64-bit x86 Windows is supported.' }
$steam = $null
foreach ($k in 'HKLM:\SOFTWARE\WOW6432Node\Valve\Steam', 'HKLM:\SOFTWARE\Valve\Steam') {
    $p = (Get-ItemProperty -Path $k -ErrorAction SilentlyContinue).InstallPath
    if ($p -and (Test-Path -LiteralPath $p)) { $steam = $p; break }
}
if (-not $steam) { Stop-With 10 'Steam was not found.' }
# Work in a folder only administrators can write, and verify the copies, not the originals.
$work = Join-Path $env:SystemRoot ('Temp\unlink-setup-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $work | Out-Null
& "$env:SystemRoot\System32\icacls.exe" $work /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' | Out-Null
if ($LASTEXITCODE -ne 0) { Stop-With 16 'Could not secure the temporary folder.' }
foreach ($name in $wanted) {
    $files = @("$name.inf", "$name.sys", ($name.ToLower() + '.cat'))
    $loose = Join-Path $steam 'drivers\Windows10\x64'
    $dir = Join-Path $work $name
    New-Item -ItemType Directory -Path $dir | Out-Null
    if (Test-Path -LiteralPath (Join-Path $loose "$name.inf")) {
        foreach ($f in $files) { Copy-Item -LiteralPath (Join-Path $loose $f) -Destination $dir }
    } else {
        $pack = Join-Path $steam 'bin\drivers.exe'
        if (-not (Test-Path -LiteralPath $pack)) { Stop-With 10 "Steam's driver package (bin\drivers.exe) was not found." }
        $entries = $files | ForEach-Object { "drivers/Windows10/x64/$_" }
        & "$env:SystemRoot\System32\tar.exe" -xf $pack -C $dir --strip-components 3 @entries
        if ($LASTEXITCODE -ne 0) { Stop-With 17 "Could not extract $name from Steam's driver package." }
    }
    foreach ($f in $files) {
        $sig = Get-AuthenticodeSignature -LiteralPath (Join-Path $dir $f)
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch 'O=(Microsoft Corporation|Valve)') { Stop-With 11 "$f does not have a valid Microsoft or Valve signature." }
    }
    $inf = Join-Path $dir "$name.inf"
    & "$env:SystemRoot\System32\pnputil.exe" /add-driver $inf /install
    $code = $LASTEXITCODE
    if ($code -eq 3010) { $reboot = $true } elseif ($code -ne 0 -and $code -ne 259) { Stop-With 12 "pnputil failed with code $code." }
    # These are root-enumerated devices: pnputil stages the package but does not create them.
    $hwid = "ROOT\$name"
    $present = Get-PnpDevice -Class MEDIA -PresentOnly | Where-Object {
        (Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName DEVPKEY_Device_HardwareIds).Data -contains $hwid
    }
    if (-not $present) {
        Add-Type -TypeDefinition $rootDeviceSource
        $result = [UnlinkRootDevice]::Create($hwid, $inf)
        if ($result -eq 3010) { $reboot = $true } elseif ($result -ne 0) { Stop-With 13 "Windows could not create the $name device (error $result)." }
    }
    Write-Host "$name is installed."
}
Remove-Item -Recurse -Force -LiteralPath $work -ErrorAction SilentlyContinue
if ($reboot) { exit 3010 }
exit 0
