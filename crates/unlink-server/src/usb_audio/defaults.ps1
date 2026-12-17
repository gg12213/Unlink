# Looks after the default audio devices while Unlink's USB headset is plugged in.
# The lines before this file set $take = @(playback, recording) and $name, a wildcard matching
# the headset's endpoints. Prints "ready" once the current defaults are noted, works until its
# input closes, then puts the noted defaults back.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
[Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDevice {
    int Activate();
    int OpenPropertyStore();
    int GetId([MarshalAs(UnmanagedType.LPWStr)] out string id);
}
[Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceEnumerator {
    int EnumAudioEndpoints();
    [PreserveSig] int GetDefaultAudioEndpoint(int flow, int role, out IMMDevice device);
}
[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")] class Enumerator { }
[Guid("F8679F50-850A-41CF-9C72-430F290290C8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IPolicyConfig {
    int a(); int b(); int c(); int d(); int e(); int f(); int g(); int h(); int i(); int j();
    int SetDefaultEndpoint([MarshalAs(UnmanagedType.LPWStr)] string id, int role);
}
[ComImport, Guid("870AF99C-171D-4F9E-AF0D-E63DF40C2BC9")] class PolicyConfig { }
public static class UnlinkAudio {
    public static string Get(int flow, int role) {
        IMMDevice d; string id;
        if (((IMMDeviceEnumerator)new Enumerator()).GetDefaultAudioEndpoint(flow, role, out d) != 0) return null;
        d.GetId(out id);
        return id.ToLowerInvariant();
    }
    public static void Set(string id, int role) { ((IPolicyConfig)new PolicyConfig()).SetDefaultEndpoint(id, role); }
}
'@

$before = @{}
foreach ($flow in 0, 1) {
    foreach ($role in 0, 1, 2) { $before["$flow$role"] = [UnlinkAudio]::Get($flow, $role) }
}

function Find-Headset {
    $found = @($null, $null)
    Get-PnpDevice -Class AudioEndpoint -PresentOnly -ErrorAction SilentlyContinue |
        Where-Object { $_.FriendlyName -like $name } |
        ForEach-Object {
            $id = ($_.InstanceId -replace '.*\\', '').ToLowerInvariant()
            if ($id -like '{0.0.0.*') { $found[0] = $id }
            elseif ($id -like '{0.0.1.*') { $found[1] = $id }
        }
    , $found
}

[Console]::Out.WriteLine('ready')
[Console]::Out.Flush()
$ours = @($null, $null)
$seen = $null
# Console.In reads synchronously even when asked not to; the raw stream does not.
$stdin = [Console]::OpenStandardInput()
$buffer = New-Object byte[] 16
$read = $stdin.ReadAsync($buffer, 0, 16)
try {
    while ($true) {
        if ($read.Wait(500)) {
            if ($read.Result -eq 0) { break }
            $read = $stdin.ReadAsync($buffer, 0, 16)
            continue
        }
        if (-not $ours[0] -or -not $ours[1]) {
            $ours = Find-Headset
            continue
        }
        if (-not $seen) { $seen = [DateTime]::UtcNow }
        # A taken device is held for the whole session (SteamVR moves the default microphone).
        # A device that is not taken is only handed back right after it appeared, so that
        # choosing it by hand later still works.
        $settling = ([DateTime]::UtcNow - $seen).TotalSeconds -lt 8
        foreach ($flow in 0, 1) {
            foreach ($role in 0, 1, 2) {
                try {
                    $now = [UnlinkAudio]::Get($flow, $role)
                    if ($take[$flow]) {
                        if ($now -ne $ours[$flow]) { [UnlinkAudio]::Set($ours[$flow], $role) }
                    } elseif ($settling -and $now -eq $ours[$flow] -and $before["$flow$role"]) {
                        [UnlinkAudio]::Set($before["$flow$role"], $role)
                    }
                } catch { }
            }
        }
    }
} finally {
    foreach ($flow in 0, 1) {
        foreach ($role in 0, 1, 2) {
            $was = $before["$flow$role"]
            try {
                $now = [UnlinkAudio]::Get($flow, $role)
                if ($was -and $now -ne $was -and (-not $now -or $now -eq $ours[$flow])) { [UnlinkAudio]::Set($was, $role) }
            } catch { }
        }
    }
}
