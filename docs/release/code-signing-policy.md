# Code signing policy

The Windows MSI and the executables in both the installer and portable ZIP will remain **unsigned**. Windows may display “Unknown publisher” or a Microsoft Defender SmartScreen warning. Suzaku has no plans to purchase a Windows code signing certificate.

Download Windows packages from the [official Suzaku repository](https://github.com/Fredddi43/suzaku/releases/latest) and [verify the checksum](#verify-a-download) before opening them. A matching checksum confirms the file matches the release. It does not establish the publisher’s identity.

WinGet downloads the same MSI, and Chocolatey bundles it. Scoop downloads the portable ZIP. The WinGet and Scoop manifests pin the corresponding package by its SHA-256 checksum.

The [Microsoft Store package](microsoft-store.md) uses a separate MSIX build. Microsoft signs the package for Store distribution and manages updates. The standalone downloads keep their existing signing policy.

## Privacy policy

Suzaku requires no account and has no usage analytics. The [privacy policy](https://fredddi43.github.io/suzaku/privacy.html) covers the app and website.

Direct desktop downloads check GitHub daily for newer releases and download available updates by default. You can switch off **Automatic updates** under **Settings → General → Software updates** and check manually. [GitHub](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement) receives the IP address, a common updater user agent and the requested file path, which can identify the package and version. Checks send no library data or unique device ID.

Suzaku checks the update manifest's Ed25519 signature and verifies the selected package's size and SHA-256 digest before installing on quit. Windows Authenticode separately identifies the publisher to Windows. Windows may still show an unknown publisher warning for an update that Suzaku has verified.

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

3. If the hashes differ, do not open the download. Delete it and download a fresh copy from the same release.

## Report a problem

If a checksum still differs or a file behaves unexpectedly, report it privately through [GitHub Security Advisories](https://github.com/Fredddi43/suzaku/security/advisories/new). Include the download address, the file’s SHA-256 and what you saw. See the [security policy](../../SECURITY.md) for how reports are handled.
