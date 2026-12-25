# Contributing to Suzaku

Thank you for your interest in contributing to Suzaku!

Suzaku's source code and sideloadable desktop, iOS (`.ipa`), and Android (`.apk`) builds are open source under the **GNU Affero General Public License v3.0 only** ([`LICENSE`](LICENSE)). Official iOS App Store (and other store) builds may also be distributed as paid apps by the maintainer to fund ongoing development, which is why contributions require agreeing to the lightweight Contributor License Agreement below.

## Clean-Room Policy

Suzaku is developed strictly as a clean-room project:

- Submit only original work or permissively licensed open-source code (e.g., MIT, Apache-2.0, BSD) compatible with both `AGPL-3.0-only` and proprietary storefront distribution, with clear attribution and license notices.
- **Do not** copy, port, decompile, or include proprietary source code, binaries, shaders, icons, sound effects, or UI assets from third-party applications (such as Eagle, PureRef, or any other commercial software).
- Interoperability features (such as importing from or syncing with Eagle `.library` directories) must be implemented solely against user-owned data files and publicly documented formats, without inspecting proprietary binaries.

## Development Setup & Local Checks

The Rust toolchain is pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (`1.99.1` with `clippy` and `rustfmt`). On Linux, install `libxkbcommon-dev`, `libwayland-dev`, `libfontconfig1-dev`, `mesa-vulkan-drivers`, and `ffmpeg`/`ffprobe`.

Before opening or updating a pull request, run the checks that apply to your changes:

### Rust workspace

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### Mobile app (`mobile/`)

```bash
cd mobile
bun install --frozen-lockfile
bun run lint
bun run typecheck
node --test tests/*.test.mjs
```

### Android (`mobile/android/`)

```bash
cd mobile/android
./gradlew testDebugUnitTest :app:assembleDebug
```

### Website (`website/`)

```bash
node --test website/tests/*.test.mjs
```

### Plugin Registry (`registry/`)

```bash
node scripts/build_plugin_registry.mjs --validate
node --test scripts/test_plugin_registry.mjs
```

### Browser Extension (`extensions/browser/`)

```bash
node --test extensions/browser/tests/*.test.mjs
node --test scripts/test_publish_extensions.mjs
```

### GitHub Workflows & Shell Scripts

```bash
uvx --from actionlint-py==1.7.12.25 --with shellcheck-py==0.12.0.1 actionlint
git ls-files -z -- '*.sh' .githooks | xargs -0 uvx --from shellcheck-py==0.12.0.1 shellcheck -x --source-path=SCRIPTDIR
```

For details on the CI runner architecture and Linux bubblewrap/`pasta` sandbox, see [`docs/ci-self-hosted.md`](docs/ci-self-hosted.md).

You can enable the optional pre-commit hook to run local checks automatically:

```bash
git config core.hooksPath .githooks
```

## Pull Request Guidelines

- Keep pull requests focused on a single bug fix, feature, or improvement.
- Rebase feature branches onto `main` rather than merging `main` into your branch.
- Add or update unit/integration tests for behavioral changes.
- Keep documentation synchronized with current code; mark planned or unimplemented behavior explicitly.
- Complete the checklist in [`.github/PULL_REQUEST_TEMPLATE.md`](.github/PULL_REQUEST_TEMPLATE.md), including the CLA confirmation box.

## Contributor License Agreement (CLA)

Suzaku's full source code and sideloadable desktop, iOS (`.ipa`), and Android (`.apk`) builds remain open source under **AGPL-3.0-only**. To ensure Suzaku can also be distributed via storefronts whose terms are incompatible with AGPL-3.0-only (such as the Apple App Store), by submitting a pull request, patch, or other contribution ("Contribution") to this repository, you agree to the following terms:

1. **Definitions.** "You" means the individual or legal entity submitting a Contribution. "Maintainer" means Friedemann Lipphardt (and designated successors or assigns of the Suzaku project). "Contribution" means any original work of authorship, including modifications or additions to existing work, intentionally submitted to the repository for inclusion in Suzaku.
2. **Copyright License.** You retain copyright ownership of your Contribution. You hereby grant to the Maintainer a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable copyright license to reproduce, prepare derivative works of, publicly display, publicly perform, sublicense, and distribute your Contribution and such derivative works under:
   - the **GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)**, and
   - **proprietary or commercial distribution terms**, including distribution of official Suzaku builds on the Apple App Store, Google Play Store, and other application storefronts.
3. **Patent License.** You hereby grant to the Maintainer and to recipients of software distributed by the Maintainer a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable patent license to make, have made, use, offer to sell, sell, import, and otherwise transfer your Contribution, where such license applies only to those patent claims licensable by you that are necessarily infringed by your Contribution alone or by combination of your Contribution with the project to which it was submitted.
4. **Authority & Originality.** You represent that your Contribution is your original creation (or permissively licensed open-source code, such as MIT, Apache-2.0, or BSD, compatible with both `AGPL-3.0-only` and proprietary storefront distribution), that it complies with the Clean-Room Policy above, and that you have the legal authority to grant the licenses in this CLA (including permission from your employer, if applicable).
5. **No Warranty.** Unless required by applicable law or agreed to in writing, you provide your Contribution on an **"AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND**, either express or implied, including without limitation any warranties or conditions of title, non-infringement, merchantability, or fitness for a particular purpose.

### How to Sign

Confirm your agreement by checking the CLA box in the pull request template when opening a PR. No separate paperwork or third-party CLA bot account is required.
