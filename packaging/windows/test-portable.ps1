# Run in a signed-in desktop session, using only a trusted, verified local ZIP.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Archive)

$ErrorActionPreference = 'Stop'
if ((Get-Process -Id $PID).SessionId -eq 0) {
    throw 'A graphical desktop session is required.'
}
$zip = (Resolve-Path -LiteralPath $Archive).Path
$folder = Join-Path $env:TEMP ("LANHub test " + [guid]::NewGuid().ToString('N'))
$profileBefore = $env:USERPROFILE
$overrideBefore = $env:LANHUB_HOME
function Get-TestWindow {
    Get-Process -Name lanhub -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq "$folder\ui\lanhub.exe" }
}
function Start-TestLauncher {
    $launcher = Start-Process -FilePath "$folder\LANHub.exe" -WorkingDirectory $folder -PassThru
    if (!$launcher.WaitForExit(12000) -or $launcher.ExitCode -ne 0) {
        throw "Portable launcher failed ($($launcher.ExitCode))."
    }
}
Expand-Archive -LiteralPath $zip -DestinationPath $folder
try {
    $env:USERPROFILE = $folder
    $env:LANHUB_HOME = $null
    Start-TestLauncher
    for ($i=0; $i -lt 100; $i++) {
        $window = Get-TestWindow
        if ($window -and $window.MainWindowHandle -ne 0 -and $window.Responding) { break }
        Start-Sleep -Milliseconds 150
    }
    if (!$window -or $window.MainWindowHandle -eq 0 -or !$window.Responding) {
        throw 'No responsive GPUI window.'
    }
    $status = & "$folder\lanhub-worker.exe" status | ConvertFrom-Json
    if (!$status.tray -or $status.enabled -or !(Test-Path "$folder\device.der") -or
        !(Test-Path "$folder\device.key")) { throw 'Unexpected portable state.' }
    $share = & "$folder\lanhub-worker.exe" input-status | ConvertFrom-Json
    if ($LASTEXITCODE -or $share.enabled -ne $false -or $share.running -ne $false -or
        $share.state -ne 'stopped' -or (Test-Path "$folder\input-share.json") -or
        !(Test-Path "$folder\lanhub-kvm.exe") -or !(Test-Path "$folder\LAN-MOUSE-LICENSE.txt")) {
        throw 'Invalid keyboard and mouse components or unexpected default grant.'
    }
    Write-Output "Opened $($window.MainWindowTitle), session $($window.SessionId), PID $($window.Id)"
    Start-TestLauncher
    Start-Sleep -Seconds 2
    $windows = @(Get-TestWindow)
    if ($windows.Count -ne 1 -or $windows[0].Id -ne $window.Id -or !$windows[0].Responding) {
        throw 'Second launch did not reuse the window.'
    }
} finally {
    try {
        if (Test-Path "$folder\native.pid") {
            & "$folder\lanhub-worker.exe" quit
        }
        for ($i=0; $i -lt 50; $i++) {
            $running = Get-Process -Name lanhub* -ErrorAction SilentlyContinue |
                Where-Object { $_.Path -and $_.Path.StartsWith("$folder\", [StringComparison]::OrdinalIgnoreCase) }
            if (!$running) { break }
            Start-Sleep -Milliseconds 200
        }
        if ($running) { throw "Portable process still active in $folder" }
        Remove-Item -LiteralPath $folder -Recurse -Force
    } finally {
        $env:USERPROFILE = $profileBefore
        $env:LANHUB_HOME = $overrideBefore
    }
}
Write-Output 'PASS portable launch, identity, GPUI window, second activation and shutdown.'
