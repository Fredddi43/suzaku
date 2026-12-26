# Exercise the actual installer only on disposable GitHub-hosted Windows machines.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][version]$Version,
    [Parameter(Mandatory)][string]$Directory,
    [switch]$Signed
)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:GITHUB_ACTIONS -ne 'true' -or !$IsWindows) {
    throw 'Installer tests require a GitHub-hosted Windows runner.'
}
$msi = (Resolve-Path "$Directory/suzaku-windows-x86_64.msi").Path
$work = New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP 'suzaku-installer-test')
Expand-Archive -LiteralPath "$Directory/suzaku-windows-x86_64.zip" -DestinationPath $work
$portable = Join-Path $work 'suzaku-windows-x86_64'
$executables = @('suzaku.exe', 'suzakud.exe', 'suzaku-cli.exe')

function Test-SuzakuSignature([string]$Path) {
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($Signed) {
        if ($signature.Status -ne 'Valid' -or
            $signature.SignerCertificate.GetNameInfo('SimpleName', $false) -ne 'SignPath Foundation') {
            throw "Missing or untrusted SignPath Foundation signature on $Path"
        }
    } elseif ($signature.Status -ne 'NotSigned') {
        throw "Expected an unsigned build of $Path, got $($signature.Status)"
    }
}

function Test-SuzakuFiles([string]$Folder) {
    foreach ($file in $executables) {
        $path = Join-Path $Folder $file
        $info = (Get-Item -LiteralPath $path).VersionInfo
        if ($info.ProductName -ne 'Suzaku' -or $info.ProductVersion -ne "$Version.0" -or
            $info.FileVersion -ne "$Version.0" -or $info.OriginalFilename -ne $file) {
            throw "Incorrect Windows product or version information for $path ($($info.ProductName) $($info.ProductVersion))"
        }
        Test-SuzakuSignature $path
    }
    foreach ($file in $executables + @('LICENSE', 'README.md')) {
        if ($Signed -and $file.EndsWith('.exe')) { continue } # Signed copies can have different timestamps.
        if ((Get-FileHash -LiteralPath "$Folder/$file").Hash -ne (Get-FileHash -LiteralPath "$portable/$file").Hash) {
            throw "Installed file differs from the portable package: $file"
        }
    }
}

function Invoke-SuzakuInstaller([string]$Action, [string]$Package, [string]$Scope, [string]$Step) {
    $log = Join-Path $work "$Scope-$Step.log"
    # Exercise the same passive Windows Installer UI that the in-app updater requests.
    $ui = if ($Step -eq 'upgrade') { '/passive' } else { '/qn' }
    $arguments = @($Action, ('"{0}"' -f $Package), $ui, '/norestart', '/l*v', ('"{0}"' -f $log))
    if ($Scope -eq 'user') { $arguments += @('ALLUSERS=2', 'MSIINSTALLPERUSER=1', 'SUZAKUAUTOUPDATE=0') }
    elseif ($Step -eq 'upgrade') { $arguments += 'ALLUSERS=2' }
    $process = Start-Process msiexec.exe -ArgumentList $arguments -Wait -PassThru
    if ($process.ExitCode -ne 0) {
        Select-String -Path $log -Pattern 'Return value 3|error [0-9]{4}' -Context 8,1 | Select-Object -First 4
        throw "Windows Installer failed at $Scope $Step with code $($process.ExitCode)"
    }
}

Test-SuzakuSignature $msi
Test-SuzakuFiles $portable
# Build a lower-version package with the same upgrade code to exercise real major upgrades.
$previous = Join-Path $work 'previous.msi'
& "$PSScriptRoot/build-installer.ps1" -Version '0.0.0' -Payload $portable -Output $previous
foreach ($scope in @('machine', 'user')) {
    if ($scope -eq 'machine') {
        $registry = 'HKLM:\Software\Suzaku'
        $folder = Join-Path $env:ProgramFiles 'Suzaku'
        $shortcut = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'Suzaku.lnk'
    } else {
        $registry = 'HKCU:\Software\Suzaku'
        $folder = Join-Path $env:LOCALAPPDATA 'Programs/Suzaku'
        $shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Suzaku.lnk'
    }
    if ((Test-Path $folder) -or (Test-Path $shortcut)) { throw "Unexpected existing installation in $folder" }
    Invoke-SuzakuInstaller '/i' $previous $scope 'install'
    if (!(Test-Path "$folder/suzaku.exe")) { throw "Initial $scope install did not use $folder" }
    $updates = [int]($scope -eq 'machine')
    if ((Get-ItemPropertyValue -Path $registry -Name DefaultAutomaticUpdates) -ne $updates) {
        throw "Incorrect initial $scope update preference"
    }
    Invoke-SuzakuInstaller '/i' $msi $scope 'upgrade'
    Test-SuzakuFiles $folder
    $installDir = Get-ItemPropertyValue -Path $registry -Name DesktopInstallDir
    if ((Get-ItemPropertyValue -Path $registry -Name DefaultAutomaticUpdates) -ne $updates) {
        throw "The $scope upgrade changed the default update preference"
    }
    if ([IO.Path]::TrimEndingDirectorySeparator((Resolve-Path -LiteralPath $installDir).Path) -ne
        [IO.Path]::TrimEndingDirectorySeparator((Resolve-Path -LiteralPath $folder).Path)) {
        throw "Incorrect $scope updater registration"
    }
    if (!(Test-Path $shortcut)) { throw "Missing Start menu shortcut at $shortcut" }
    # Removing an installed program must never remove unrelated user files.
    Set-Content -LiteralPath "$folder/keep-me.txt" -Value 'User data'
    Invoke-SuzakuInstaller '/x' $msi $scope 'uninstall'
    foreach ($file in $executables + @('LICENSE', 'README.md')) {
        if (Test-Path "$folder/$file") { throw "Uninstall left $file in $folder" }
    }
    if ((Test-Path $shortcut) -or !(Test-Path "$folder/keep-me.txt")) { throw "Unsafe $scope uninstall" }
    if ($null -ne (Get-ItemPropertyValue -Path $registry -Name DesktopInstallDir -ErrorAction SilentlyContinue) -or
        $null -ne (Get-ItemPropertyValue -Path $registry -Name DefaultAutomaticUpdates -ErrorAction SilentlyContinue)) {
        throw "Uninstall left the $scope update registration"
    }
    Remove-Item -LiteralPath "$folder/keep-me.txt"
    Write-Host "Verified $scope installation, upgrade, file metadata, Start menu shortcut and uninstall."
}
