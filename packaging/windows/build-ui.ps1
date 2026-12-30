# Build the GUI only. Keep the MSVC environment and Cargo flags in the child.
[CmdletBinding()]
param(
    [ValidateRange(1, 64)]
    [int]$Jobs = 2,
    [switch]$Offline
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT' -or ![Environment]::Is64BitProcess) {
    throw 'Run in 64-bit Windows PowerShell or PowerShell 7 on Windows.'
}
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
$project = Join-Path $repo 'desktop-ui'
$target = Join-Path $project 'target'
$vswhere = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
if (!(Test-Path -LiteralPath $vswhere -PathType Leaf)) {
    throw 'Install Visual Studio Build Tools with the x64 MSVC toolset.'
}
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'No x64 MSVC installation found.' }
$dev = Join-Path $vs 'Common7\Tools\VsDevCmd.bat'
$kits = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots').KitsRoot10
$fxc = Get-ChildItem -Path (Join-Path $kits 'bin\*\x64\fxc.exe') -File |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
    Select-Object -First 1
if (!$fxc) { throw 'Install the Windows SDK with x64 fxc.exe and rc.exe.' }

$info = New-Object System.Diagnostics.ProcessStartInfo
$info.UseShellExecute = $false
$info.FileName = Join-Path $env:SystemRoot 'System32\cmd.exe'
$info.WorkingDirectory = $project
$vars = $info.EnvironmentVariables
$vars['LANHUB_MSVC_ENV'] = $dev
$vars['LANHUB_UI_SRC'] = $project
$vars['GPUI_FXC_PATH'] = $fxc.FullName
$vars['CARGO_TARGET_DIR'] = $target
# Pin this build's read-only helper before the UI can request elevation for it.
$scanner = Join-Path $repo 'target\x86_64-pc-windows-msvc\release\lanhub-ntfs.exe'
if (!(Test-Path -LiteralPath $scanner -PathType Leaf)) {
    throw 'Build the x64 release lanhub-ntfs.exe before building the Windows UI.'
}
$vars['LANHUB_NTFS_SHA256'] = (Get-FileHash -Algorithm SHA256 -LiteralPath $scanner).Hash.ToLowerInvariant()
$remap = @()
foreach ($path in @($env:USERPROFILE, $env:CARGO_HOME, $repo)) {
    if ($path) {
        $remap += "--remap-path-prefix=$path=C:\lanhub-build"
        $remap += "--remap-path-prefix=\\?\$path=C:\lanhub-build"
    }
}
$vars['CARGO_ENCODED_RUSTFLAGS'] = $remap -join [char]31
$info.Arguments = '/d /c call "%LANHUB_MSVC_ENV%" -no_logo -arch=amd64 -host_arch=amd64 && cd /d "%LANHUB_UI_SRC%" && where rc.exe && cargo.exe build --release --locked --target x86_64-pc-windows-msvc'
$info.Arguments += " --jobs $Jobs"
if ($Offline) { $info.Arguments += ' --offline' }
$process = [System.Diagnostics.Process]::Start($info)
try {
    $process.WaitForExit()
    if ($process.ExitCode -ne 0) { throw "UI build failed ($($process.ExitCode))." }
} finally {
    $process.Dispose()
}
Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $target 'x86_64-pc-windows-msvc\release\lanhub-ui.exe')
