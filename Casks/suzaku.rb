cask "suzaku" do
  version "0.1.3"
  sha256 "d729c286d52e6bf588638006ef04a4f762f4f6e28f8a775e1e85310517742170"

  url "https://github.com/Fredddi43/suzaku/releases/download/v#{version}/Suzaku-#{version}-macos-arm64.dmg"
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
