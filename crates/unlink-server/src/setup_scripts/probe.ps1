$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$usbip = @(Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -match '^USBip' })
if ($usbip.Count) { 'usbip_version=' + $usbip[0].DisplayVersion }
if (Test-Path -LiteralPath "$env:ProgramFiles\USBip\usbip.exe") { 'usbip_exe=yes' }
if (Test-Path -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Services\usbip2_ude') { 'usbip_driver=yes' }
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
