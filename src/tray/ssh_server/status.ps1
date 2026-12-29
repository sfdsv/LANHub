# Read service state without the administrator-only DISM capability API.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$env:PSModulePath = "$PSHOME\Modules"
$result = @{ installed = $false; running = $false; automatic = $false; port = 22; fingerprint = '' }
try {
    $service = Get-Service -Name sshd
} catch {
    if ($_.CategoryInfo.Category -ne 'ObjectNotFound') { throw }
    $service = $null
}
if ($service) {
    $result.installed = $true
    $result.running = $service.Status -eq 'Running'
    $result.automatic = $service.StartType -eq 'Automatic'
    $dir = [Environment]::GetFolderPath('CommonApplicationData') + '\ssh'
    # The effective listener takes precedence over Port in a file on disk.
    try {
        foreach ($line in [IO.File]::ReadLines("$dir\sshd_config")) {
            if ($line -match '^\s*Port(?:\s+|\s*=\s*)(\d{1,5})\s*(?:#.*)?$') {
                $port = [int]$Matches[1]
                if ($port -ge 1 -and $port -le 65535) { $result.port = $port }
                break
            }
        }
    } catch {}
    if ($result.running) {
        try {
            $serviceId = (Get-CimInstance -ClassName Win32_Service -Filter "Name='sshd'").ProcessId
            $listeners = Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetTCPConnection -Filter "State=2 AND OwningProcess=$serviceId"
            $ports = @($listeners | ForEach-Object { [int]$_.LocalPort })
            if ($ports.Count -gt 0 -and $ports -notcontains $result.port) { $result.port = $ports[0] }
        } catch {}
    }
    # Only standard public host keys are needed. Never read private keys.
    foreach ($key in 'ed25519','ecdsa','rsa') {
        try {
            $file = [IO.FileInfo]::new("$dir\ssh_host_" + $key + '_key.pub')
            if (-not $file.Exists -or $file.Length -gt 16384 -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) { continue }
            $parts = [IO.File]::ReadAllText($file.FullName).Trim() -split '\s+'
            $raw = [Convert]::FromBase64String($parts[1])
            if ($raw.Length -lt 32) { continue }
            $hash = [Security.Cryptography.SHA256]::Create()
            try { $result.fingerprint = 'SHA256:' + [Convert]::ToBase64String($hash.ComputeHash($raw)).TrimEnd('=') }
            finally { $hash.Dispose() }
            break
        } catch {}
    }
}
$result | ConvertTo-Json -Compress
