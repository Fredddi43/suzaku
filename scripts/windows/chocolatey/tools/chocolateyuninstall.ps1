$ErrorActionPreference = 'Stop'
# A verified in-app upgrade can change the MSI product code. Leave per-user installs alone.
$products = @(Get-UninstallRegistryKey -SoftwareName 'Suzaku' | Where-Object {
    $_.PSPath -like '*HKEY_LOCAL_MACHINE\*' -and $_.Publisher -eq 'Suzaku' -and
    $_.WindowsInstaller -eq 1 -and $_.PSChildName -match '^\{[0-9a-f-]{36}\}$'
})
if ($products.Count -gt 1) { throw 'Found multiple system installations of Suzaku.' }
if ($products.Count -eq 1) {
    $code = $products[0].PSChildName
    Uninstall-ChocolateyPackage -PackageName $env:ChocolateyPackageName -FileType msi -SilentArgs "$code /qn /norestart" -ValidExitCodes @(0, 1605, 1614, 3010, 1641)
}
