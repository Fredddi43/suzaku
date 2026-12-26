cask "suzaku" do
  version "0.1.1"
  sha256 "b62ae0e1a7e879e7a77ac989972513fd2116f9a023df9ee1a62567d2e889ac94"

  url "https://github.com/Fredddi43/suzaku/releases/download/v#{version}/Suzaku-#{version}-macos-arm64-unnotarized.dmg"
  name "Suzaku"
  desc "Local media organizer and viewer for large libraries"
  homepage "https://fredddi43.github.io/suzaku/"

  auto_updates true
  depends_on arch: :arm64
  depends_on macos: ">= :ventura"

  app "Suzaku.app"
  binary "#{appdir}/Suzaku.app/Contents/MacOS/suzaku-cli"
  binary "#{appdir}/Suzaku.app/Contents/MacOS/suzakud"
end
