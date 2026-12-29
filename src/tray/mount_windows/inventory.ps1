# A read-only inventory. Never enumerate drive contents or contact a remote host.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$env:PSModulePath = "$PSHOME\Modules"
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$session = [Diagnostics.Process]::GetCurrentProcess().SessionId
$services = @(Get-CimInstance Win32_Service -Filter "Name='WinFsp.Launcher' OR Name LIKE '%sshfs%' OR DisplayName LIKE '%sshfs%' OR PathName LIKE '%sshfs%'" | Select-Object Name,ProcessId,State)
$procs = @(Get-CimInstance Win32_Process -Filter "(Name='sshfs.exe' OR Name='sshfs-win.exe') AND (SessionId=$session OR SessionId=0)" | Select-Object -First 128 ProcessId,ParentProcessId,SessionId,Name,CommandLine)
$mappings = @()
try {
    $drives = (New-Object -ComObject WScript.Network).EnumNetworkDrives()
    for ($i=0; $i -lt $drives.Count; $i+=2) {
        $mappings += @{ target=$drives.Item($i); source=$drives.Item($i+1) }
    }
} catch {}
@{ session=$session; services=$services; processes=$procs; mappings=$mappings } | ConvertTo-Json -Compress -Depth 4
