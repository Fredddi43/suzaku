# Build an x64 MSI from exactly the files in the portable release.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][version]$Version,
    [Parameter(Mandatory)][string]$Payload,
    [Parameter(Mandatory)][string]$Output
)
$ErrorActionPreference = 'Stop'
$wix = Join-Path $env:WIX 'bin'
$source = Join-Path $PSScriptRoot 'Suzaku.wxs'
$icon = (Resolve-Path "$PSScriptRoot/../../crates/phoenix-desktop/assets/suzaku.ico").Path
$object = [IO.Path]::ChangeExtension($Output, '.wixobj')
& "$wix/candle.exe" -nologo -arch x64 "-dVersion=$Version" "-dPayload=$Payload" "-dIcon=$icon" -out $object $source
if ($LASTEXITCODE) { throw "WiX failed to compile $source ($LASTEXITCODE)" }
& "$wix/light.exe" -nologo -ext WixUIExtension -cultures:en-us -spdb -out $Output $object
if ($LASTEXITCODE) { throw "WiX failed to link $Output ($LASTEXITCODE)" }
