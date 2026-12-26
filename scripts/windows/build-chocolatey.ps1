# Run after verification of the final, optionally signed MSI on a fresh Windows runner.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][version]$Version,
    [Parameter(Mandatory)][string]$Directory,
    [Parameter(Mandatory)][string]$Output
)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:GITHUB_ACTIONS -ne 'true' -or !$IsWindows) {
    throw 'The Chocolatey installation test requires a GitHub-hosted Windows runner.'
}
$msi = (Resolve-Path "$Directory/suzaku-windows-x86_64.msi").Path
$hash = (Get-FileHash -LiteralPath $msi -Algorithm SHA256).Hash
$work = Join-Path $env:RUNNER_TEMP 'suzaku-chocolatey'
Copy-Item -LiteralPath "$PSScriptRoot/chocolatey" -Destination $work -Recurse
Copy-Item -LiteralPath $msi -Destination "$work/tools/"
Copy-Item -LiteralPath "$PSScriptRoot/../../LICENSE" -Destination "$work/tools/LICENSE.txt"
$script = "$work/tools/chocolateyinstall.ps1"
(Get-Content -Raw -LiteralPath $script).Replace('@SHA256@', $hash) | Set-Content -LiteralPath $script -Encoding ascii
@"
This package includes the official Suzaku $Version Windows installer.
https://github.com/Fredddi43/suzaku/releases/download/v$Version/suzaku-windows-x86_64.msi
SHA-256 $hash
Verify with Get-FileHash -Algorithm SHA256 .\tools\suzaku-windows-x86_64.msi
"@ | Set-Content -LiteralPath "$work/tools/VERIFICATION.txt" -Encoding ascii
$null = New-Item -ItemType Directory -Path $Output -Force
$dest = (Resolve-Path $Output).Path
Push-Location $work
try {
    choco pack suzaku.nuspec --version "$Version" --output-directory "$dest"
    if ($LASTEXITCODE -ne 0 -or !(Test-Path "$dest/suzaku.$Version.nupkg")) { throw 'Chocolatey packaging failed' }
} finally {
    Pop-Location
}
$folder = Join-Path $env:ProgramFiles 'Suzaku'
if (Test-Path "$folder/suzaku.exe") { throw 'Unexpected machine installation before Chocolatey test' }
choco install suzaku --version "$Version" --source "$dest" --yes --no-progress
if ($LASTEXITCODE -notin @(0, 3010, 1641)) { throw "Chocolatey installation failed ($LASTEXITCODE)" }
if (!((Test-Path "$folder/suzaku.exe") -and (& "$folder/suzaku-cli.exe" --version) -eq "suzaku-cli $Version")) {
    throw 'The Chocolatey installation does not match the release'
}
if ((Get-FileHash -LiteralPath "$env:ChocolateyInstall/lib/suzaku/tools/suzaku-windows-x86_64.msi").Hash -ne $hash) {
    throw 'The Chocolatey package changed the verified MSI'
}
choco uninstall suzaku --yes --no-progress
if ($LASTEXITCODE -notin @(0, 3010, 1641) -or (Test-Path "$folder/suzaku.exe")) {
    throw "Chocolatey uninstall failed ($LASTEXITCODE)"
}
Write-Host "Verified the Chocolatey package, embedded MSI, installed version and uninstall."
