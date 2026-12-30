# Runs in the current user's Windows PowerShell, from NSIS's private temporary
# directory. Only the package manifest embedded in this installer names files.
param(
    [Parameter(Mandatory)][ValidateSet('Install', 'Remove')][string]$Action,
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Digest,
    [Parameter(Mandatory)][string]$Executable
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$failure = 11
$locks = @()

function Get-LANHubHash([string]$Path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($Path)
    try {
        return [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '')
    } finally {
        $stream.Dispose()
        $sha.Dispose()
    }
}

# Refuse junctions and links before reading or writing anything beneath them.
function Assert-LANHubPath([string]$Path, [bool]$Directory) {
    try {
        $item = Get-Item -LiteralPath $Path -Force -ErrorAction Stop
    } catch [System.Management.Automation.ItemNotFoundException] {
        return
    }
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        ($item.PSIsContainer -ne $Directory)) { throw "Unsafe path: $Path" }
}

function Invoke-LANHubProgram([string]$Program, [string]$Argument) {
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.WorkingDirectory = $Root
    $info.FileName = Join-Path $Root $Program
    $info.Arguments = $Argument
    $info.EnvironmentVariables.Remove('LANHUB_HOME')
    $process = [Diagnostics.Process]::Start($info)
    try {
        if (-not $process.WaitForExit(90000)) {
            $process.Kill()
            throw "$Program timed out"
        }
        if ($process.ExitCode -ne 0) { throw "$Program failed" }
    } finally {
        $process.Dispose()
    }
}

# Read only actual files in the known shell folders. Never treat a key in
# .lanhub-integration.json as a path or remove a modified SendTo shortcut.
function Remove-LANHubLinks {
    $tray = Join-Path $Root 'lanhub-tray.exe'
    $shell = New-Object -ComObject WScript.Shell
    $manifest = Join-Path $Root '.lanhub-integration.json'
    $hashes = $null
    if ([IO.File]::Exists($manifest)) {
        try {
            Assert-LANHubPath $manifest $false
            $hashes = (ConvertFrom-Json -InputObject ([IO.File]::ReadAllText($manifest))).sendto
        } catch {
            $hashes = $null
        }
    }
    foreach ($folder in @('Programs', 'Startup', 'SendTo')) {
        $directory = [Environment]::GetFolderPath($folder)
        if (-not [IO.Directory]::Exists($directory)) { continue }
        Assert-LANHubPath $directory $true
        $pattern = if ($folder -eq 'SendTo') { 'LANHub - *.lnk' } else { 'LANHub.lnk' }
        foreach ($item in (Get-ChildItem -LiteralPath $directory -File -Filter $pattern)) {
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
            $link = $shell.CreateShortcut($item.FullName)
            if ($link.TargetPath -ne $tray -or $link.WorkingDirectory -ne $Root) { continue }
            $owned = switch ($folder) {
                'Programs' { $link.Arguments -eq 'settings' -and $link.Description -eq 'LANHub' }
                'Startup' { $link.Arguments -eq '' -and $link.Description -eq 'LANHub tray autostart' }
                'SendTo' {
                    $key = $item.Name.ToLowerInvariant()
                    $hashes -and ($link.Arguments -match '^send-id [0-9a-f-]{1,64}$') -and
                        ($hashes.$key -eq (Get-LANHubHash $item.FullName))
                }
            }
            if ($owned) { [IO.File]::Delete($item.FullName) }
        }
    }
}

# Use same-volume renames so a failed upgrade restores the previous binaries.
# Backups contain only replaced application files, never keys or settings.
function Install-LANHubFiles {
    $backup = Join-Path $Root ('.update-' + [Guid]::NewGuid().ToString('N'))
    [void][IO.Directory]::CreateDirectory($backup)
    $changes = New-Object 'System.Collections.Generic.List[object]'
    $new = $null
    try {
        foreach ($entry in $entries) {
            [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($entry.Path))
            $old = Join-Path $backup ($changes.Count.ToString() + '.old')
            $new = Join-Path $backup ($changes.Count.ToString() + '.new')
            [IO.File]::Copy($entry.Source, $new)
            if ($entry.Hash -ne (Get-LANHubHash $new)) { throw 'Payload check failed' }
            if ([IO.File]::Exists($entry.Path)) { [IO.File]::Move($entry.Path, $old) }
            $changes.Add([pscustomobject]@{ Path=$entry.Path; Old=$old; New=$new })
            [IO.File]::Move($new, $entry.Path)
        }
        $script:failure = 13
        if (-not $initialized) { Invoke-LANHubProgram 'lanhub-agent.exe' 'init' }
        if (-not ([IO.File]::Exists($keyPath) -and [IO.File]::Exists($certPath))) {
            throw 'Incomplete identity'
        }
        Invoke-LANHubProgram 'lanhub-worker.exe' 'integrate'
    } catch {
        for ($i = $changes.Count - 1; $i -ge 0; $i--) {
            $change = $changes[$i]
            if (-not [IO.File]::Exists($change.New)) { [IO.File]::Delete($change.Path) }
            if ([IO.File]::Exists($change.Old)) { [IO.File]::Move($change.Old, $change.Path) }
        }
        if ($new -and [IO.File]::Exists($new)) { [IO.File]::Delete($new) }
        [IO.Directory]::Delete($backup, $false)
        throw
    }
    foreach ($change in $changes) { [IO.File]::Delete($change.Old) }
    [IO.Directory]::Delete($backup, $false)
}

try {
    $expected = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'LANHub'
    if ($Root -ne $expected) { throw 'Unexpected install location' }
    Assert-LANHubPath $Root $true
    if (Test-Path -LiteralPath (Join-Path $Root 'portable.flag')) { throw 'Portable directory' }
    $keyPath = Join-Path $Root 'device.key'
    $certPath = Join-Path $Root 'device.der'
    $uninstaller = Join-Path $Root 'Uninstall-LANHub.exe'
    Assert-LANHubPath $uninstaller $false
    if ($Action -eq 'Install') {
        Assert-LANHubPath $keyPath $false
        Assert-LANHubPath $certPath $false
        $initialized = [IO.File]::Exists($keyPath)
        if ($initialized -ne [IO.File]::Exists($certPath)) { throw 'Incomplete identity' }
        if ($initialized) {
            if ((Get-Item -LiteralPath $keyPath -Force).Length -eq 0 -or
                (Get-Item -LiteralPath $certPath -Force).Length -eq 0) { throw 'Empty identity' }
        } else {
            foreach ($name in @('devices.json', 'peer.der', 'profile', 'sent.json')) {
                if (Test-Path -LiteralPath (Join-Path $Root $name)) { throw 'Missing identity' }
            }
        }
        if ([IO.File]::Exists($uninstaller)) {
            $reg = Get-ItemProperty -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\LANHub'
            if ($reg.InstallLocation -ne $Root) { throw 'Unmanaged uninstaller' }
        }
    } elseif ((Get-LANHubHash $Executable) -ne (Get-LANHubHash $uninstaller)) {
        throw 'Uninstaller changed'
    }

    $failure = 12
    $manifest = Join-Path $PSScriptRoot 'files.sha256'
    if ((Get-LANHubHash $manifest) -ne $Digest) { throw 'Manifest check failed' }
    $directories = @{}
    $entries = foreach ($line in [IO.File]::ReadAllLines($manifest)) {
        if ($line -notmatch '^([0-9a-f]{64})  ([A-Za-z0-9_./-]+)$') { throw 'Bad file record' }
        $hash = $Matches[1]
        $relative = $Matches[2]
        $parts = $relative.Split('/')
        $dir = $Root
        for ($i = 0; $i -lt $parts.Count; $i++) {
            if ($parts[$i] -in @('', '.', '..')) { throw 'Invalid filename' }
            $dir = Join-Path $dir $parts[$i]
            $container = $i -lt ($parts.Count - 1)
            Assert-LANHubPath $dir $container
            if ($container) { $directories[$dir] = $true }
        }
        $source = Join-Path (Join-Path $PSScriptRoot 'payload') $relative
        if ($Action -eq 'Install' -and (Get-LANHubHash $source) -ne $hash) {
            throw 'Payload hash mismatch'
        }
        [pscustomobject]@{ Path=$dir; Hash=$hash; Source=$source }
    }
    $failure = 11
    if ($Action -eq 'Install' -and -not $initialized) {
        foreach ($entry in $entries) {
            if ([IO.File]::Exists($entry.Path)) { throw 'Unmanaged files in install directory' }
        }
    }

    $failure = 10
    # Never stop processes. Check only binaries from this installation.
    $programs = 'lanhub','lanhub-agent','lanhub-worker','lanhub-tray','lanhub-ntfs','lanhub-kvm'
    foreach ($process in (Get-Process -Name $programs -ErrorAction SilentlyContinue)) {
        if ($process.Path -and ($entries.Path -contains $process.Path)) { throw 'LANHub is running' }
    }
    [void][IO.Directory]::CreateDirectory($Root)
    foreach ($name in @('native.lock', 'agent.lock')) {
        $path = Join-Path $Root $name
        Assert-LANHubPath $path $false
        $locks += [IO.File]::Open($path, 'OpenOrCreate', 'ReadWrite', 'None')
    }
    if ($Action -eq 'Install') {
        $failure = 11
        Install-LANHubFiles
    } else {
        Remove-LANHubLinks
        foreach ($entry in $entries) {
            if ([IO.File]::Exists($entry.Path) -and (Get-LANHubHash $entry.Path) -eq $entry.Hash) {
                [IO.File]::Delete($entry.Path)
            }
        }
        foreach ($directory in ($directories.Keys | Sort-Object Length -Descending)) {
            if ([IO.Directory]::Exists($directory) -and
                [IO.Directory]::GetFileSystemEntries($directory).Length -eq 0) {
                [IO.Directory]::Delete($directory, $false)
            }
        }
    }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit $failure
} finally {
    foreach ($lock in $locks) { $lock.Dispose() }
}
exit 0
