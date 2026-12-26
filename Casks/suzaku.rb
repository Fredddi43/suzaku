cask "suzaku" do
  version "0.1.2"
  sha256 "1c88dc46cfcaab35ce41166cb5db6c486e6694fc46dd234de871ac37f275b01d"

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
