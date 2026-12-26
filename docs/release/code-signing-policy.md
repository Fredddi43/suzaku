# Code signing policy

> **Status:** Suzaku has not been approved by SignPath Foundation yet, and Windows releases currently ship without an Authenticode signature. This page is the policy that will apply from the first signed release. Until then, Windows shows an unknown publisher, and [checksums](#verify-a-download) are the way to check a download.

Once the project is approved, signed releases will carry this notice:

> Free code signing provided by [SignPath.io](https://about.signpath.io), certificate by [SignPath Foundation](https://signpath.org)

## What will be signed

- The Windows installer `suzaku-windows-x86_64.msi` and all three executables in both the installer and the portable `suzaku-windows-x86_64.zip`. These are `suzaku.exe`, `suzakud.exe` and `suzaku-cli.exe`.
- Only release builds that GitHub Actions makes from this repository's source, from a version tag (`v*`) on a commit in `main`. Local builds, pull request builds and builds of other branches are never signed.
- Only the project's own executables. Third-party binaries are not signed with this certificate.

WinGet downloads that MSI, and Chocolatey bundles the same file. Scoop downloads the portable ZIP. Both manifests pin the corresponding package by its SHA-256 checksum.

The macOS, Linux, iOS and Android builds are outside this policy.

## Team roles

| Role | What they do | Members |
| --- | --- | --- |
| Committers | Change the source code in this repository | [Friedemann Lipphardt](https://github.com/Fredddi43) (maintainer) |
| Reviewers | Review every change proposed by someone who is not a committer before it is merged | [Friedemann Lipphardt](https://github.com/Fredddi43) |
| Approvers | Approve each signing request by hand after checking its tag and build | [Friedemann Lipphardt](https://github.com/Fredddi43) |

Everyone with a role must use multi-factor authentication on both GitHub and SignPath. This page is updated before a role changes hands.

## Privacy policy

Suzaku requires no account and has no usage analytics. The [privacy policy](https://fredddi43.github.io/suzaku/privacy.html) covers the app and website.

Official desktop downloads check GitHub daily for newer releases and download available updates by default. You can switch off **Automatic updates** under **Settings → General → Software updates** and check manually. [GitHub](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement) receives the IP address, a common updater user agent and the requested file path, which can identify the package and version. Checks send no library data or unique device ID.

Suzaku checks the update manifest's Ed25519 signature and verifies the selected package's size and SHA-256 digest before installing on quit. Windows Authenticode separately identifies the publisher to Windows. Until SignPath approves the project, Windows may show an unknown publisher warning even for an update verified by Suzaku.

The desktop app and its background server talk to each other on your computer. Other connections depend on the features you use.

| When you… | Suzaku contacts… |
| --- | --- |
| turn on phone access | your local network or tailnet: it accepts connections from paired devices, and announces itself on the local network with Bonjour |
| add an AI provider, then test it or list its models, chat, or ask for an image description | the provider you added. Chat sends your text and item details such as names, counts, ratings and folders. An image description sends a scaled-down copy of the image, and the app asks first when the provider is not on this computer |
| download an AI or tagging model or its runtime | Hugging Face or GitHub |
| add or refresh a plugin source, or install a plugin | the address of that source or plugin, for example GitHub |
| save an item from a web address, for example with the browser extension | that address |
| connect Intiface for script playback | the Intiface address you set, on this computer by default |
| set up a Handy device for script playback | Handy's cloud service, which receives the script file and playback commands |
| open a link | your web browser opens it |

Those services handle what they receive under their own privacy policies. Plugins that run their own programs can make their own connections, so check a plugin before you install it.

## Verify a download

1. Download the file and `SHA256SUMS.txt` from the same [GitHub release](https://github.com/Fredddi43/suzaku/releases).
2. In PowerShell, compare the SHA-256 of your package with the corresponding line in `SHA256SUMS.txt`. Run the command for the file you downloaded.

   ```powershell
   Get-FileHash .\suzaku-windows-x86_64.msi -Algorithm SHA256
   Get-FileHash .\suzaku-windows-x86_64.zip -Algorithm SHA256
   ```

3. For a signed release, verify the installer before opening it. For the portable ZIP, check each extracted executable. `Status` must be `Valid` and the signer must be SignPath Foundation.

   ```powershell
   Get-AuthenticodeSignature .\suzaku-windows-x86_64.msi | Format-List Status, SignerCertificate
   Get-AuthenticodeSignature .\suzaku.exe, .\suzakud.exe, .\suzaku-cli.exe | Format-List Status, SignerCertificate
   ```

## Report a problem

If a file claims to be a signed Suzaku release but the signature or checksum does not match, or a signed file behaves like malware, don't run it. Report it privately through [GitHub Security Advisories](https://github.com/Fredddi43/suzaku/security/advisories/new). Include the download address, the file's SHA-256 and what you saw. See the [security policy](../../SECURITY.md) for how reports are handled. For signed files you can also contact SignPath Foundation through [signpath.org](https://signpath.org).
