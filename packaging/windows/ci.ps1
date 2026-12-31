# Run on the x64 Windows runner. Never collect files from an installed profile.
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..\..')
$vswhere = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'No MSVC installation found' }
$crt = Get-ChildItem -Path "$vs\VC\Redist\MSVC\*\x64\Microsoft.VC14*.CRT\vcruntime140.dll" -File |
    Sort-Object { $_.VersionInfo.FileVersionRaw } -Descending |
    Select-Object -First 1
if (!$crt) { throw 'Missing x64 VC runtime' }
$signature = Get-AuthenticodeSignature -LiteralPath $crt.FullName
# The Visual Studio redistributable can carry a Microsoft compatibility signature.
$subject = $signature.SignerCertificate.Subject
$publisher = '^CN=Microsoft (Corporation|Windows Software Compatibility Publisher|Windows), O=Microsoft Corporation,'
if ($signature.Status -ne 'Valid' -or $subject -notmatch $publisher) {
    throw "Unexpected VC runtime signature ($($signature.Status)): $subject"
}
Write-Host "Verified VC runtime $($crt.VersionInfo.FileVersionRaw), $subject"

$target = 'x86_64-pc-windows-msvc'
$env:RUSTUP_TOOLCHAIN = "1.100.0-$target"
$env:CARGO_NET_RETRY = '5'
rustup toolchain install $env:RUSTUP_TOOLCHAIN --profile minimal --no-self-update
if ($LASTEXITCODE) { throw 'Rust toolchain installation failed' }

$env:CARGO_TARGET_DIR = Join-Path $PWD 'target'
$flags = @('-Ctarget-feature=+crt-static')
foreach ($dir in @($env:USERPROFILE, $env:CARGO_HOME, $PWD.Path)) {
    if ($dir) {
        $flags += "--remap-path-prefix=$dir=C:\lanhub-build"
        $flags += "--remap-path-prefix=\\?\$dir=C:\lanhub-build"
    }
}
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]31
cargo build --locked --release --bins --target $target --jobs 2
if ($LASTEXITCODE) { throw 'Backend build failed' }
cargo test --locked --release --bin lanhub --target $target --jobs 2
if ($LASTEXITCODE) { throw 'Windows clipboard tests failed' }
cargo test --locked --release --bin lanhub-tray --target $target --jobs 2 -- 'agent::'
if ($LASTEXITCODE) { throw 'Windows clipboard startup tests failed' }
cargo test --locked --release --bin lanhub-worker --target $target --jobs 2 -- 'jobs::recovery::tests::'
if ($LASTEXITCODE) { throw 'Windows transfer recovery tests failed' }
cargo test --locked --release --bin lanhub-ntfs --target $target --jobs 2
if ($LASTEXITCODE) { throw 'Windows NTFS helper tests failed' }
cargo test --locked --release -p lanhub-ntfs --features scanner --target $target --jobs 2
if ($LASTEXITCODE) { throw 'Windows NTFS index tests failed' }

# Launch directly, without shell verbs, a consent dialog or any valid scan request.
$invalid = [Diagnostics.ProcessStartInfo]::new()
$invalid.FileName = Join-Path $PWD "target\$target\release\lanhub-ntfs.exe"
$invalid.Arguments = '--invalid'
$invalid.UseShellExecute = $false
$probe = [Diagnostics.Process]::Start($invalid)
try {
    if (!$probe.WaitForExit(10000)) {
        $probe.Kill()
        throw 'NTFS helper did not exit after an invalid request'
    }
    if ($probe.ExitCode -ne 2) { throw "NTFS helper returned $($probe.ExitCode) for invalid arguments" }
} finally {
    $probe.Dispose()
}
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
& "$PSScriptRoot\build-ui.ps1" -Jobs 2

$out = Join-Path $PWD 'win-payload'
New-Item -ItemType Directory -Path "$out\ui" -Force | Out-Null
Copy-Item "target\$target\release\lanhub.exe" "$out\lanhub-agent.exe"
foreach ($program in 'lanhub-tray','lanhub-worker','lanhub-ntfs','lanhub-kvm') {
    Copy-Item "target\$target\release\$program.exe" $out
}
Copy-Item "vendor\input-capture\LICENSE" "$out\LAN-MOUSE-LICENSE.txt"
Copy-Item "LICENSE" "$out\LICENSE.txt"
Copy-Item "desktop-ui\target\$target\release\lanhub-ui.exe" "$out\ui\lanhub.exe"
Copy-Item $crt.FullName "$out\ui\vcruntime140.dll"
