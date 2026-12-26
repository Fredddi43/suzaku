# Exercise published assets in a disposable runner. This must never change local App Installer settings.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Directory)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:GITHUB_ACTIONS -ne 'true' -or !$IsWindows) {
    throw 'WinGet and Scoop tests require a GitHub-hosted Windows runner.'
}
$packages = (Resolve-Path $Directory).Path
$version = (Get-Content -Raw "$packages/suzaku.json" | ConvertFrom-Json).version
$work = (New-Item -ItemType Directory -Path "$env:RUNNER_TEMP/suzaku-managers").FullName

function Test-Programs([string]$Folder, [string]$Expected = $version) {
    foreach ($file in 'suzaku.exe', 'suzaku-cli.exe', 'suzakud.exe') {
        if ((Get-Item -LiteralPath "$Folder/$file").VersionInfo.ProductVersion -ne "$Expected.0") {
            throw "Wrong version of $Folder/$file"
        }
    }
    if ((& "$Folder/suzaku-cli.exe" --version) -ne "suzaku-cli $Expected") {
        throw "CLI did not start in $Folder"
    }
}

# Use the pinned Scoop checkout throughout, including during the update check.
$env:SCOOP = (Resolve-Path 'test-scoop').Path
$env:XDG_CONFIG_HOME = "$work/config"
$env:SCOOP_CACHE = "$work/cache"
$env:SCOOP_GLOBAL = "$work/global"
$scoop = "$env:SCOOP/apps/scoop/current/bin/scoop.ps1"
$bucket = "$env:SCOOP/buckets/suzaku/bucket"
if ($env:GITHUB_EVENT_NAME -eq 'workflow_dispatch') {
    # An independent check of the published commands, after the bucket has advanced.
    & pwsh -NoProfile -NonInteractive -File $scoop bucket add suzaku https://github.com/Fredddi43/suzaku.git
    if ($LASTEXITCODE) { throw 'Cannot add the public Scoop bucket' }
    # A Windows Git checkout can use CRLF.
    $checkedOut = (Get-Content -Raw "$bucket/suzaku.json").Replace("`r`n", "`n")
    if ($checkedOut -cne (Get-Content -Raw "$packages/suzaku.json")) { throw 'Stale Scoop bucket' }
} else {
    # The release job verifies the candidate before writing it to main.
    $null = New-Item -ItemType Directory -Path $bucket -Force
    Copy-Item -LiteralPath "$packages/suzaku.json" -Destination $bucket
}
& pwsh -NoProfile -NonInteractive -File $scoop install --no-update-scoop suzaku/suzaku
if ($LASTEXITCODE) { throw "Scoop install failed ($LASTEXITCODE)" }
$current = "$env:SCOOP/apps/suzaku/current"
Test-Programs $current
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Scoop Apps/Suzaku.lnk'
if (!(Test-Path $shortcut) -or !(Test-Path "$current/scoop-install.json") -or
    !(Test-Path "$current/scoop-manifest.json") -or
    (& "$env:SCOOP/shims/suzaku-cli.exe" --version) -ne "suzaku-cli $version") {
    throw 'Missing Scoop shortcut, receipts or shims'
}
& pwsh -NoProfile -NonInteractive -File $scoop uninstall suzaku
if ($LASTEXITCODE -or (Test-Path $current) -or (Test-Path $shortcut) -or (Test-Path "$env:SCOOP/shims/suzaku-cli.exe")) {
    throw 'Scoop uninstall failed'
}
Write-Host "Verified Scoop $version install, shortcut, shims, update receipts and uninstall."

& pwsh -NoProfile -NonInteractive -File $scoop config last_update ([DateTime]::Now.ToString('o'))
if ($LASTEXITCODE) { throw 'Cannot configure isolated Scoop instance' }

# The release tag still carries the preceding verified bucket entry. Simulate
# advancing that entry in the disposable bucket before publishing it on main.
$prior = "$PSScriptRoot/../../bucket/suzaku.json"
$previous = (Get-Content -Raw $prior | ConvertFrom-Json).version
if ([version]$previous -lt [version]$version) {
    Copy-Item -LiteralPath $prior -Destination "$bucket/suzaku.json" -Force
    & pwsh -NoProfile -NonInteractive -File $scoop install --no-update-scoop suzaku/suzaku
    if ($LASTEXITCODE) { throw "Cannot install Scoop $previous for the upgrade test" }
    Test-Programs $current $previous
    Copy-Item -LiteralPath "$packages/suzaku.json" -Destination "$bucket/suzaku.json" -Force
    & pwsh -NoProfile -NonInteractive -File $scoop update suzaku
    if ($LASTEXITCODE) { throw "Scoop upgrade from $previous failed" }
    Test-Programs $current
    if (!(Test-Path $shortcut) -or (& "$env:SCOOP/shims/suzaku-cli.exe" --version) -ne "suzaku-cli $version") {
        throw 'Scoop upgrade did not update the shortcut and command shims'
    }
    & pwsh -NoProfile -NonInteractive -File $scoop uninstall suzaku
    if ($LASTEXITCODE -or (Test-Path $current) -or (Test-Path $shortcut)) { throw 'Scoop upgrade uninstall failed' }
    Write-Host "Verified Scoop upgrade from $previous to $version and uninstall."
}

if ($env:GITHUB_EVENT_NAME -eq 'workflow_dispatch') {
    # A direct manifest install saves the public URL for updates without a repository clone.
    & pwsh -NoProfile -NonInteractive -File $scoop bucket rm suzaku
    if ($LASTEXITCODE) { throw 'Cannot remove the test bucket' }
    $url = 'https://raw.githubusercontent.com/Fredddi43/suzaku/main/bucket/suzaku.json'
    & pwsh -NoProfile -NonInteractive -File $scoop install --no-update-scoop $url
    if ($LASTEXITCODE) { throw 'Cannot install the public Scoop manifest' }
    Test-Programs $current
    if ((Get-Content -Raw "$current/scoop-install.json" | ConvertFrom-Json).url -cne $url) {
        throw 'Scoop did not record the update URL'
    }
    & pwsh -NoProfile -NonInteractive -File $scoop update suzaku
    if ($LASTEXITCODE) { throw 'Public Scoop manifest update check failed' }
    Test-Programs $current
    & pwsh -NoProfile -NonInteractive -File $scoop uninstall suzaku
    if ($LASTEXITCODE -or (Test-Path $current)) { throw 'Direct Scoop uninstall failed' }
    Write-Host "Verified public bucket and direct Scoop manifest install, update URL and uninstall."
}

# Windows Server images may not ship a recent App Installer. Use Microsoft's signed
# bundle and dependencies, pinned to a release that understands manifest schema 1.28.
function Get-InstallerFile([string]$Name, [string]$Hash) {
    $path = Join-Path $work $Name
    curl.exe -fsSL --retry 3 --proto '=https' --proto-redir '=https' -o $path "https://github.com/microsoft/winget-cli/releases/download/v1.30.320/$Name"
    if ($LASTEXITCODE -or (Get-FileHash -LiteralPath $path).Hash -ne $Hash) {
        throw "Microsoft download failed verification: $Name"
    }
}
$client = Get-Command winget.exe -ErrorAction SilentlyContinue
if (!$client -or [version]((& winget.exe --version).TrimStart('v')) -lt [version]'1.28.0') {
    Get-InstallerFile 'DesktopAppInstaller_Dependencies.zip' '30201a7a84d2204ec2f22729794f86f726cde5c6f33437d1e54a2bc113b500a0'
    Get-InstallerFile 'Microsoft.DesktopAppInstaller_8wekyb3d8bbwe.msixbundle' 'b2e5161a4e767b18965712a709ddb1b9c01e277a315deb0e125637fa2e627a3c'
    Expand-Archive -LiteralPath "$work/DesktopAppInstaller_Dependencies.zip" -DestinationPath "$work/dependencies"
    Push-Location $work
    try {
        powershell.exe -NoProfile -NonInteractive -Command {
            $ErrorActionPreference = 'Stop'
            $files = Get-ChildItem -Path '.\dependencies\x64\*.appx'
            Add-AppxPackage -Path '.\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe.msixbundle' -DependencyPath $files.FullName
        }
        if ($LASTEXITCODE) { throw "Cannot install App Installer ($LASTEXITCODE)" }
    } finally { Pop-Location }
}
$env:PATH += ";$env:LOCALAPPDATA\Microsoft\WindowsApps"
$manifest = "$work/winget"
Expand-Archive -LiteralPath "$packages/suzaku-winget.zip" -DestinationPath $manifest
winget.exe --version
winget.exe validate --manifest $manifest
if ($LASTEXITCODE) { throw "WinGet validation failed ($LASTEXITCODE)" }
$code = (Select-String -Path "$manifest/Suzaku.Suzaku.installer.yaml" -Pattern "^ProductCode: '(\{[A-F0-9-]+\})'$").Matches.Groups[1].Value
if (!$code) { throw 'Missing WinGet product code' }
winget.exe settings --enable LocalManifestFiles
if ($LASTEXITCODE) { throw 'Cannot enable local WinGet manifests on disposable runner' }
try {
    foreach ($scope in 'machine', 'user') {
        $folder = if ($scope -eq 'machine') { "$env:ProgramFiles/Suzaku" } else { "$env:LOCALAPPDATA/Programs/Suzaku" }
        if (Test-Path "$folder/suzaku.exe") { throw "Unexpected existing $scope installation" }
        winget.exe install --manifest $manifest --scope $scope --silent --disable-interactivity
        if ($LASTEXITCODE) { throw "WinGet $scope install failed ($LASTEXITCODE)" }
        Test-Programs $folder
        $process = Start-Process msiexec.exe -ArgumentList '/x', $code, '/qn', '/norestart' -Wait -PassThru
        if ($process.ExitCode -or (Test-Path "$folder/suzaku.exe")) { throw "WinGet $scope uninstall failed" }
        Write-Host "Verified WinGet $version $scope install, registered product code and uninstall."
    }
} finally {
    winget.exe settings --disable LocalManifestFiles
}
