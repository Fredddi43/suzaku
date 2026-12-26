$ErrorActionPreference = 'Stop'
if (![Environment]::Is64BitOperatingSystem) { throw 'Suzaku requires 64-bit Windows.' }
$msi = Join-Path $PSScriptRoot 'suzaku-windows-x86_64.msi'
if ((Get-FileHash -LiteralPath $msi -Algorithm SHA256).Hash -ne '@SHA256@') {
    throw 'The bundled Suzaku installer does not match the release checksum.'
}
Install-ChocolateyInstallPackage -PackageName $env:ChocolateyPackageName -FileType msi -File $msi -SilentArgs '/qn /norestart ALLUSERS=1' -ValidExitCodes @(0, 3010, 1641)
