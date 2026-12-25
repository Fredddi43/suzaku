## Summary

<!-- Describe what this PR changes and why. Link any relevant issues. -->

## Verification

<!-- Check all that apply to your changes. -->

- [ ] Rust checks pass (`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`)
- [ ] Mobile checks pass (`bun run lint`, `bun run typecheck`, `node --test tests/*.test.mjs`)
- [ ] Android checks pass (`./gradlew testDebugUnitTest :app:assembleDebug`)
- [ ] Website tests pass (`node --test website/tests/*.test.mjs`)
- [ ] Plugin registry checks pass (`node scripts/build_plugin_registry.mjs --validate`, `node --test scripts/test_plugin_registry.mjs`)
- [ ] Browser extension tests pass (`node --test extensions/browser/tests/*.test.mjs`)
- [ ] Workflow / shell script checks pass (`actionlint`, `shellcheck`)
- [ ] Not applicable / docs-only change

## Contributor Agreement & Clean-Room Confirmation

- [ ] **Clean-room rule:** This contribution is original work (or properly attributed, permissively licensed open-source code such as MIT, Apache-2.0, or BSD compatible with both `AGPL-3.0-only` and proprietary storefront distribution) and contains no proprietary code or reverse-engineered assets from third-party apps.
- [ ] **CLA:** I have read and agree to the [Contributor License Agreement](https://github.com/Fredddi43/suzaku/blob/main/CONTRIBUTING.md#contributor-license-agreement-cla) in `CONTRIBUTING.md`, granting the project maintainer a perpetual, irrevocable license to distribute this contribution under both `AGPL-3.0-only` and proprietary App Store / storefront distribution terms.
