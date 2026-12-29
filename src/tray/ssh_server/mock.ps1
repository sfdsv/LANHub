# Linux-only simulation: each command which could change state is replaced.
$scenario = $env:LANHUB_TEST_SCENARIO
$global:present = $scenario -in 'running','stopped','custom'
$global:running = $scenario -eq 'running'
$global:ruleCreated = $scenario -eq 'existing-rule'
$global:guardCreated = $false
function Record([string]$action) { [Console]::WriteLine($action) }
function Get-CimInstance {
    if ($global:present) {
        return @{
            State = if ($global:running) { 'Running' } else { 'Stopped' }
            PathName = if ($scenario -eq 'custom') { 'other.exe' } else { $program }
            StartMode = 'Manual'
        }
    }
}
function Get-NetFirewallRule($PolicyStore,$Name) {
    if (-not $Name -and $PolicyStore -eq 'ActiveStore' -and $scenario -in 'other-rule','range-rule','other-app') {
        [pscustomobject]@{ Name='Other'; Direction='Inbound'; Enabled='True'; Action='Allow' }
    }
    if ($global:guardCreated -and (-not $Name -or $Name -eq $guard)) {
        [pscustomobject]@{ Name=$guard; Enabled='True'; Action='Block' }
    }
    if ($global:ruleCreated -and (-not $Name -or $Name -eq $rule)) {
        [pscustomobject]@{ Name=$rule; Enabled='True'; Profile=3 }
    }
}
function Get-NetFirewallPortFilter {
    @{ Protocol='TCP'; LocalPort=if ($scenario -eq 'range-rule') { '20-24' } else { '22' } }
}
function Get-NetFirewallApplicationFilter {
    @{ Program=if ($scenario -eq 'other-app') { 'unrelated.exe' } else { 'Any' } }
}
function Get-NetFirewallServiceFilter { @{ Service='Any' } }
function Test-Path { return $scenario -eq 'config' }
function Get-NetTCPConnection { if ($scenario -eq 'occupied') { @{ LocalPort=22 } } }
function Get-NetFirewallProfile {
    1..3 | ForEach-Object { @{ Enabled='True'; DefaultInboundAction='Block' } }
}
function Get-WindowsCapability { @{ State='NotPresent' } }
function Add-WindowsCapability {
    if (-not $global:guardCreated) { throw 'Unprotected install' }
    Record 'add'
    $global:present = $true
    $global:ruleCreated = $scenario -ne 'no-rule'
    if ($scenario -eq 'dism-error') { throw 'DISM error' }
    @{ RestartNeeded = $scenario -eq 'restart' }
}
function New-NetFirewallRule($Name,$Action,$Profile,$RemoteAddress,$LocalPort,$Protocol,$Direction,$Enabled) {
    if ($Name -eq $guard) {
        Record "guard $Action $LocalPort $Protocol $Direction $Enabled"
        $global:guardCreated = $true
    } else {
        $global:ruleCreated = $true
        Record "new $Action $Profile $RemoteAddress $LocalPort $Protocol $Direction $Enabled"
    }
}
function Set-NetFirewallRule($Name,$Action,$Profile,$RemoteAddress,$LocalPort,$Protocol,$Direction,$Enabled) {
    Record "edit $Action $Profile $RemoteAddress $LocalPort $Protocol $Direction $Enabled"
}
function Get-NetFirewallAddressFilter {
    @{ RemoteAddress = if ($scenario -in 'broad','unsafe') { 'Any' } else { 'LocalSubnet' } }
}
function Disable-NetFirewallRule($Name) {
    if ($scenario -eq 'unsafe') { throw 'cannot disable' }
    Record "disable $Name"
}
function Remove-NetFirewallRule($Name) { Record "remove $Name" }
function Set-Service($Name,$StartupType) { Record "set $Name $StartupType" }
function Start-Service($Name) { Record "start $Name"; $global:running = $true }
