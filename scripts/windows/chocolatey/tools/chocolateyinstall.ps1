$ErrorActionPreference = 'Stop'
if (![Environment]::Is64BitOperatingSystem) { throw 'Suzaku requires 64-bit Windows.' }
$msi = Join-Path $PSScriptRoot 'suzaku-windows-x86_64.msi'
# Chocolatey's embedded PowerShell host may not load Get-FileHash.
$sha256 = [System.Security.Cryptography.SHA256]::Create()
try {
    $stream = [System.IO.File]::OpenRead($msi)
    try {
        $digest = [System.BitConverter]::ToString($sha256.ComputeHash($stream)).Replace('-', '')
    } finally {
        $stream.Dispose()
    }
} finally {
    $sha256.Dispose()
}
if ($digest -ne '@SHA256@') {
    throw 'The bundled Suzaku installer does not match the release checksum.'
}
Install-ChocolateyInstallPackage -PackageName $env:ChocolateyPackageName -FileType msi -File $msi -SilentArgs '/qn /norestart ALLUSERS=1' -ValidExitCodes @(0, 3010, 1641)
