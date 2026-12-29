# This file is compiled into the worker. There are no parameters or external scripts.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$env:PSModulePath = "$PSHOME\Modules"
$env:Path = [Environment]::SystemDirectory + ';' + $PSHOME
$program = [Environment]::SystemDirectory + '\OpenSSH\sshd.exe'
$rule = 'OpenSSH-Server-In-TCP'
$guard = 'LANHub-OpenSSH-Setup-Block'
$capability = 'OpenSSH.Server~~~~0.0.1.0'

# Filtering a successful enumeration distinguishes a missing rule from a query error.
function Find-LocalRule([string]$name) {
    Get-NetFirewallRule -PolicyStore PersistentStore | Where-Object { $_.Name -eq $name }
}

# Recheck after UAC. Do not start a replacement service with arbitrary arguments.
function Read-Server {
    Get-CimInstance -ClassName Win32_Service -Filter "Name='sshd'"
}

# An independent allow rule can defeat a narrower scope on the new rule.
# Leave administrator-owned rules intact and refuse a conflicting setup.
function Test-RuleConflict {
    foreach ($entry in Get-NetFirewallRule -PolicyStore ActiveStore) {
        if ($entry.Name -eq $rule) { return $true }
        if ($entry.Enabled -ne 'True' -or $entry.Action -ne 'Allow' -or $entry.Direction -ne 'Inbound') { continue }
        $filter = $entry | Get-NetFirewallPortFilter
        if ($filter.Protocol -notin 'TCP','Any','6','256') { continue }
        foreach ($port in $filter.LocalPort) {
            if ($port -notin 'Any','22' -and -not ($port -match '^(\d+)-(\d+)$' -and
                [int]$Matches[1] -le 22 -and [int]$Matches[2] -ge 22)) { continue }
            $app = $entry | Get-NetFirewallApplicationFilter
            if ($app.Package -and $app.Package -ne 'Any') { continue }
            if ($app.Program -notin 'Any',$program,'%SystemRoot%\System32\OpenSSH\sshd.exe') { continue }
            if (($entry | Get-NetFirewallServiceFilter).Service -in 'Any','sshd') { return $true }
        }
    }
    return $false
}

try {
    $service = Read-Server
    if ($service -and $service.State -eq 'Running') { exit 0 }
    if (Find-LocalRule $guard) { exit 16 }
    if (-not $service) {
        $config = [Environment]::GetFolderPath('CommonApplicationData') + '\ssh\sshd_config'
        if ((Test-Path -LiteralPath $config) -or (Find-LocalRule $rule)) { exit 11 }
        if (Test-RuleConflict) { exit 11 }
        if (Get-NetTCPConnection -State Listen | Where-Object { $_.LocalPort -eq 22 }) { exit 11 }
        $profiles = @(Get-NetFirewallProfile -PolicyStore ActiveStore)
        if ($profiles.Count -ne 3 -or ($profiles | Where-Object {
            $_.Enabled -ne 'True' -or $_.DefaultInboundAction -eq 'Allow' -or $_.AllowLocalFirewallRules -eq 'False'
        })) { exit 12 }
        if ((Get-WindowsCapability -Online -Name $capability).State -ne 'NotPresent') { exit 13 }

        # DISM may add an unrestricted allow rule. Block the port before installation
        # and keep it blocked if the generated rule cannot be secured or disabled.
        New-NetFirewallRule -Name $guard -DisplayName $guard -Direction Inbound -Action Block -Enabled True -Profile Any -LocalPort 22 -Protocol TCP | Out-Null
        $errorCode = 12
        $attempted = $false
        try {
            $block = Get-NetFirewallRule -Name $guard -PolicyStore ActiveStore
            if ($block.Enabled -ne 'True' -or $block.Action -ne 'Block') { throw 'Block unavailable' }
            $errorCode = 13
            $attempted = $true
            $installation = Add-WindowsCapability -Online -Name $capability
            $errorCode = 12
            $policy = @{
                Name = $rule; Direction = 'Inbound'; Action = 'Allow'; Enabled = 'True'
                Protocol = 'TCP'; LocalPort = 22; Profile = @('Domain','Private')
                RemoteAddress = 'LocalSubnet'; Program = $program
            }
            if (Find-LocalRule $rule) {
                Set-NetFirewallRule @policy
            } else {
                New-NetFirewallRule @policy -DisplayName 'OpenSSH Server (sshd)' | Out-Null
            }
            $active = @(Get-NetFirewallRule -Name $rule -PolicyStore ActiveStore)
            $remote = @(($active | Get-NetFirewallAddressFilter).RemoteAddress)
            if ($active.Count -ne 1 -or $active[0].Enabled -ne 'True' -or [int]$active[0].Profile -ne 3 -or
                $remote.Count -ne 1 -or $remote[0] -ne 'LocalSubnet') { throw 'Unexpected scope' }
            $errorCode = 0
        } catch {
            if ($attempted) {
                try {
                    if (Find-LocalRule $rule) { Disable-NetFirewallRule -Name $rule | Out-Null }
                } catch { exit 16 }
            }
        }
        try { Remove-NetFirewallRule -Name $guard } catch { exit 16 }
        if ($errorCode) { exit $errorCode }
        if ($installation.RestartNeeded) { exit 15 }
        $service = Read-Server
    }
    if (-not $service -or $service.PathName.Trim('"') -ne $program) { exit 14 }
    if ($service.StartMode -ne 'Auto') { Set-Service -Name sshd -StartupType Automatic }
    if ($service.State -ne 'Running') { Start-Service -Name sshd }
    if ((Read-Server).State -ne 'Running') { exit 14 }
    exit 0
} catch { exit 10 }
