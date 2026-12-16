$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Get-PnpDevice -Class AudioEndpoint -PresentOnly | Where-Object { $_.Status -eq 'OK' } | ForEach-Object {
    if ($_.InstanceId -like '*{0.0.0.*') { 'render=' + $_.FriendlyName }
    elseif ($_.InstanceId -like '*{0.0.1.*') { 'capture=' + $_.FriendlyName }
}
Get-PnpDevice -Class MEDIA -PresentOnly | ForEach-Object { 'media=' + $_.FriendlyName + '|' + $_.Problem }
$steam = $null
foreach ($k in 'HKLM:\SOFTWARE\WOW6432Node\Valve\Steam', 'HKLM:\SOFTWARE\Valve\Steam') {
    $p = (Get-ItemProperty -Path $k -ErrorAction SilentlyContinue).InstallPath
    if ($p -and (Test-Path -LiteralPath $p)) { $steam = $p; break }
}
if ($steam) {
    'steam=' + $steam
    if ((Test-Path -LiteralPath "$steam\bin\drivers.exe") -or (Test-Path -LiteralPath "$steam\drivers\Windows10\x64\SteamStreamingSpeakers.inf")) { 'steam_audio_packages=1' }
}
$paths = "$env:LOCALAPPDATA\openvr\openvrpaths.vrpath"
if (Test-Path -LiteralPath $paths) {
    $vr = Get-Content -Raw -LiteralPath $paths | ConvertFrom-Json
    $dirs = @($vr.external_drivers)
    foreach ($r in @($vr.runtime)) {
        if ($r -and (Test-Path -LiteralPath "$r\bin\win64\vrpathreg.exe")) {
            'steamvr=' + $r
            $dirs += "$r\drivers\unlink"
        }
    }
    foreach ($d in $dirs) {
        if (-not $d) { continue }
        try {
            $m = Join-Path $d 'driver.vrdrivermanifest'
            if ((Test-Path -LiteralPath $m) -and (Get-Content -Raw -LiteralPath $m | ConvertFrom-Json).name -eq 'unlink') { 'unlink_driver=' + $d }
        } catch { }
    }
}
'done'
