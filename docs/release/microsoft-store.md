# Microsoft Store releases

Suzaku uses a Windows Desktop x64 MSIX for [Microsoft Store product `9NDL6WX7CZ6B`](https://apps.microsoft.com/detail/9NDL6WX7CZ6B). The package contains the desktop app, local server, CLI and license. It requires Windows 10 build 19041 or later. Microsoft reviews the Win32 `runFullTrust` capability and signs the Store package. The standalone MSI and ZIP remain unsigned.

## Package

From a Windows checkout with Rust, Python 3.11 or newer and the Windows SDK, put the SDK's x64 MakeAppx on PATH and run `python -B scripts/windows/store/build.py`. Alternatively, dispatch the Release workflow with target `verify-store`. This produces a `microsoft-store-msix` artifact without publishing or accessing Partner Center. The MSIX is an unsigned submission artifact. Install the certified edition through Microsoft Store.

To lint and test the Store build locally on Windows before packaging, run:

```bash
cargo clippy -p phoenix-desktop --features microsoft-store --all-targets --no-deps --locked -- -D warnings
cargo nextest run -p phoenix-desktop --features microsoft-store --locked --profile ci
```

The MSIX version for `major.minor.patch` is `(major + 1).minor.(patch × 10).0`. Microsoft requires a nonzero major and reserves the last component. The gap allows a corrected package between releases. For example, Suzaku 0.1.2 uses 1.1.20.0. The Store build uses the packaged startup task and URL protocol and leaves software updates to Windows.

## App execution aliases and MCP

`scripts/windows/store/AppxManifest.xml` registers `uap5:AppExecutionAlias` entries for `suzakud.exe` and `suzaku-cli.exe` on separate hidden `Application` entries (`AppListEntry="none"`), so only Suzaku appears in the Start menu while both commands are directly runnable from `PATH` (`%LOCALAPPDATA%\Microsoft\WindowsApps`). In Microsoft Store builds, Settings displays `suzakud.exe --mcp-stdio` and copies `"command": "suzakud.exe"` instead of the versioned `WindowsApps` package path so external MCP clients launch with Suzaku's package identity and keep working after Store updates. Users can inspect or re-enable either alias in Windows under **Settings → Apps → Advanced app settings → App execution aliases**.

## Enable automatic submissions

1. Complete the initial submission, including IARC ratings, in Partner Center. Wait for publication.
2. Associate a personal Microsoft Entra tenant with the developer account. Register a dedicated application and assign it the [Partner Center role required by the submission API](https://learn.microsoft.com/windows/uwp/monetize/create-and-manage-submissions-using-windows-store-services). A Manager role can affect other products in the account.
3. Add a federated identity credential to the Entra application. Use issuer `https://token.actions.githubusercontent.com`, audience `api://AzureADTokenExchange` and the GitHub environment subject for this repository. Its [immutable subject](https://docs.github.com/actions/reference/security/oidc#immutable-subject-claims) is `repo:Fredddi43@11667112/suzaku@1511863644:environment:microsoft-store`. Check the subject again if the repository is renamed or transferred.
4. Restrict the GitHub environment `microsoft-store` to tags matching `v*`. Set environment variables `STORE_TENANT_ID` and `STORE_CLIENT_ID` to the two application registration IDs. No client secret or Azure subscription is needed for this exchange.

## Operation and recovery

A release tag on main runs version checks, CI and the Windows package build. After the GitHub release publishes, a separate job exchanges its GitHub identity for a short-lived token. It checks the live version, clones the published listing, replaces only the x64 package, uploads it and waits for Microsoft to acknowledge the commit. Certification and publication are separate steps. Check the [product overview](https://partner.microsoft.com/dashboard/products/9NDL6WX7CZ6B/overview) for their outcome.

With both IDs unset, the job warns that automated submission is inactive. A partial configuration or a failed commit fails the job. An existing draft or different pending review blocks submission. The workflow never deletes it. A retry for a version already in certification or published makes no changes. If an API-created draft needs repair, use the [submission API](https://learn.microsoft.com/windows/uwp/monetize/manage-app-submissions). Editing it in the dashboard can make further API changes impossible.
