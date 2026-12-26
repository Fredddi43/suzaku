#!/usr/bin/env bash
# Validate a fully qualified third-party tap on a disposable macOS runner.
set -euo pipefail
[[ "$RUNNER_ENVIRONMENT" = github-hosted && "$RUNNER_OS" = macOS ]]
image=$1
version=$2
work="$RUNNER_TEMP/suzaku-brew"
mkdir -p "$work"/{tap/Casks,Applications}
cp homebrew/suzaku.rb "$work/tap/Casks/"
ruby -c "$work/tap/Casks/suzaku.rb"
git init -q -b main "$work/tap"
git -C "$work/tap" add Casks/suzaku.rb
git -C "$work/tap" -c user.name='Friedemann Lipphardt' -c user.email=fredddi43@gmail.com commit -q -m "Test Suzaku $version"
export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ANALYTICS=1 HOMEBREW_CASK_OPTS="--appdir=$work/Applications"
brew tap fredddi43/suzaku "file://$work/tap"
item=fredddi43/suzaku/suzaku
# A fully qualified install offers to trust this cask. The earlier cache
# lookup on a noninteractive runner needs the same, narrowly scoped trust.
brew trust --cask "$item"
# Seed the same cached download Homebrew will use once the release becomes public.
cache=$(brew --cache --cask "$item")
mkdir -p "$(dirname "$cache")"
cp "$image" "$cache"
brew install --cask "$item"
test -x "$work/Applications/Suzaku.app/Contents/MacOS/suzaku"
test "$(suzaku-cli --version)" = "suzaku-cli $version"
suzakud --help >/dev/null
brew uninstall --cask "$item"
test ! -d "$work/Applications/Suzaku.app"
brew untap fredddi43/suzaku
