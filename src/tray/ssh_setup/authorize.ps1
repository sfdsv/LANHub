# The transport has already authenticated the selected remote account.
$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
$admin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$allowShared = @SHARED@
if ($admin -and !$allowShared) { exit 41 }
if ($admin) {
    $dir = Join-Path $env:ProgramData 'ssh'
    $name = 'administrators_authorized_keys'
} else {
    $dir = Join-Path $env:USERPROFILE '.ssh'
    $name = 'authorized_keys'
}
$path = Join-Path $dir $name
foreach ($p in @($dir, $path)) {
    try { $attributes = [IO.File]::GetAttributes($p) }
    catch [IO.FileNotFoundException] { continue }
    catch [IO.DirectoryNotFoundException] { continue }
    catch { exit 42 }
    if ($attributes -band [IO.FileAttributes]::ReparsePoint) { exit 42 }
    if (($p -eq $dir) -ne [bool]($attributes -band [IO.FileAttributes]::Directory)) { exit 42 }
}
if (!$admin) { [IO.Directory]::CreateDirectory($dir) | Out-Null }
$allowed = @('S-1-5-18','S-1-5-32-544')
if ($admin -and ![IO.File]::Exists($path)) {
    $acl = [Security.AccessControl.FileSecurity]::new()
    $acl.SetAccessRuleProtection($true, $false)
    foreach ($sid in $allowed) {
        $identity = [Security.Principal.SecurityIdentifier]::new($sid)
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($identity,'FullControl','Allow'))
    }
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    $file = [IO.FileStream]::new($path, [IO.FileMode]::CreateNew, [Security.AccessControl.FileSystemRights]::Write, [IO.FileShare]::None, 4096, [IO.FileOptions]::None, $acl)
    $file.Dispose()
}
if ($admin) {
    $acl = Get-Acl -LiteralPath $path
    $rules = $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
    if ($rules | Where-Object { $_.AccessControlType -eq 'Allow' -and $_.IdentityReference.Value -notin $allowed }) { exit 42 }
}
$stream = [IO.File]::Open($path, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::Read)
try {
    $reader = [IO.StreamReader]::new($stream, [Text.Encoding]::UTF8, $true, 4096, $true)
    try {
        $data = $reader.ReadToEnd()
        if ($reader.CurrentEncoding.CodePage -ne 65001 -or $data.Contains([string][char]0)) { exit 42 }
    } finally { $reader.Dispose() }
    if ($data.Contains('@KEY@')) { exit 0 }
    $line = [Text.Encoding]::ASCII.GetBytes([Environment]::NewLine + 'ssh-ed25519 @KEY@ LANHub' + [Environment]::NewLine)
    $stream.Position = $stream.Length
    $stream.Write($line, 0, $line.Length)
} finally { $stream.Dispose() }
