$ErrorActionPreference = 'Stop'
try {
    $p = Start-Process -FilePath "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -Verb RunAs -Wait -PassThru -ArgumentList '-NoProfile', '-ExecutionPolicy', 'Bypass', '-EncodedCommand', $env:UNLINK_SETUP_SCRIPT
} catch { exit 14 }
exit $p.ExitCode
